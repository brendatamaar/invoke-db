//! App-side [`HostKeyVerifier`]: known-hosts pins + the mandatory UI prompt,
//! and the `Q3` (`db_core::connection`) mapping helpers for the entry hop.
//!
//! Flow per hop (EVERY hop of the chain goes through [`AppHostKeyVerifier::verify`]):
//! * pinned == presented → [`HostKeyVerdict::Accept`] (no UI).
//! * pinned != presented → [`HostKeyUiRequest::Mismatch`] notice, then
//!   [`HostKeyVerdict::Reject`]. Never prompts.
//! * no pin → [`HostKeyUiRequest::Prompt`] and wait for the user. Accept pins
//!   and persists the key; Reject, a dropped reply, or a closed UI channel all
//!   reject.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use db_core::connection::{Fingerprint, ProfileCore, ProfileInput};
use db_core::driver::BoxFuture;
use db_transport::ssh::{
    HostKeyCheck, HostKeyFingerprint, HostKeyVerdict, HostKeyVerifier, SshTunnelConfig,
};
use tokio::sync::oneshot;

use super::known_hosts::{
    HostKeyDecision, KnownHostsStore, PinOutcome, known_host_key_for_check, known_host_key_for_hop,
};

/// Shared, mutable known-hosts store (one per app).
pub type SharedKnownHosts = Arc<Mutex<KnownHostsStore>>;

/// Wrap a loaded store for sharing between the UI and verifiers.
pub fn shared_known_hosts(store: KnownHostsStore) -> SharedKnownHosts {
    Arc::new(Mutex::new(store))
}

fn lock(store: &SharedKnownHosts) -> MutexGuard<'_, KnownHostsStore> {
    // A poisoned lock only means another thread panicked mid-update; the map
    // itself is still a valid BTreeMap, so keep going.
    store.lock().unwrap_or_else(|p| p.into_inner())
}

/// First-connect prompt: the UI must answer through `reply`
/// (dropping it = Reject).
pub struct HostKeyPromptRequest {
    pub profile_id: String,
    pub profile_name: String,
    /// Total hops in the chain (for "hop 2 of 3" display).
    pub hop_count: usize,
    pub check: HostKeyCheck,
    pub reply: oneshot::Sender<HostKeyVerdict>,
}

impl HostKeyPromptRequest {
    /// `true` for `hops[0]`, whose key also drives the profile-level `Q3` core.
    pub fn is_entry_hop(&self) -> bool {
        self.check.hop_index == 0
    }
}

impl fmt::Debug for HostKeyPromptRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostKeyPromptRequest")
            .field("profile_id", &self.profile_id)
            .field("hop_count", &self.hop_count)
            .field("check", &self.check)
            .finish_non_exhaustive()
    }
}

/// Pinned key changed: hard error shown to the user. Informational only, the
/// verifier has already rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyMismatchNotice {
    pub profile_id: String,
    pub profile_name: String,
    pub hop_count: usize,
    pub check: HostKeyCheck,
    pub pinned: HostKeyFingerprint,
}

/// Messages from verifiers (tokio side) to the GPUI side.
#[derive(Debug)]
pub enum HostKeyUiRequest {
    Prompt(HostKeyPromptRequest),
    Mismatch(HostKeyMismatchNotice),
    /// The user accepted a key but writing `known_hosts.json` failed. The pin
    /// is kept in memory for this run; the user will be asked again next start.
    PersistFailed {
        profile_id: String,
        host_key: String,
        message: String,
    },
    /// The ENTRY hop (`hops[0]`) matched its known-hosts pin and was accepted
    /// without a prompt. Lets the UI feed `ReceiveHostKey` into the `Q3` core
    /// (seeded with the same pin) so the core still gates `TunnelEstablished`.
    EntryTrusted {
        profile_id: String,
        fingerprint: HostKeyFingerprint,
    },
}

/// [`HostKeyVerifier`] backed by [`KnownHostsStore`] + the mandatory prompt.
/// Create one per connect attempt (it carries the profile identity).
#[derive(Clone)]
pub struct AppHostKeyVerifier {
    profile_id: String,
    profile_name: String,
    hop_count: usize,
    store: SharedKnownHosts,
    ui: async_channel::Sender<HostKeyUiRequest>,
}

impl fmt::Debug for AppHostKeyVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppHostKeyVerifier")
            .field("profile_id", &self.profile_id)
            .field("hop_count", &self.hop_count)
            .finish_non_exhaustive()
    }
}

impl AppHostKeyVerifier {
    pub fn new(
        profile_id: impl Into<String>,
        profile_name: impl Into<String>,
        hop_count: usize,
        store: SharedKnownHosts,
        ui: async_channel::Sender<HostKeyUiRequest>,
    ) -> Self {
        Self {
            profile_id: profile_id.into(),
            profile_name: profile_name.into(),
            hop_count,
            store,
            ui,
        }
    }

    /// Convenience: `Arc<dyn HostKeyVerifier>` for [`db_transport::ssh::SshTunnel::connect`].
    pub fn into_shared(self) -> Arc<dyn HostKeyVerifier> {
        Arc::new(self)
    }

    fn decision(&self, check: &HostKeyCheck) -> HostKeyDecision {
        lock(&self.store).decide_check(check)
    }

    /// Pin after the user accepted. Re-checks the store because another
    /// profile may have pinned the same host concurrently.
    fn pin_accepted(&self, check: &HostKeyCheck) -> Result<(), HostKeyFingerprint> {
        let host_key = known_host_key_for_check(check);
        let save_result = {
            let mut store = lock(&self.store);
            match store.pin(host_key.clone(), check.fingerprint.clone()) {
                PinOutcome::Conflict { pinned } => return Err(pinned),
                PinOutcome::AlreadyPinned => Ok(()),
                PinOutcome::Pinned => store.save(),
            }
        };
        if let Err(err) = save_result {
            let _ = self.ui.try_send(HostKeyUiRequest::PersistFailed {
                profile_id: self.profile_id.clone(),
                host_key,
                message: err.to_string(),
            });
        }
        Ok(())
    }

    async fn notify_mismatch(&self, check: HostKeyCheck, pinned: HostKeyFingerprint) {
        let _ = self
            .ui
            .send(HostKeyUiRequest::Mismatch(HostKeyMismatchNotice {
                profile_id: self.profile_id.clone(),
                profile_name: self.profile_name.clone(),
                hop_count: self.hop_count,
                check,
                pinned,
            }))
            .await;
    }

    async fn verify_inner(&self, check: HostKeyCheck) -> HostKeyVerdict {
        match self.decision(&check) {
            HostKeyDecision::Trusted => {
                if check.hop_index == 0 {
                    let _ = self
                        .ui
                        .send(HostKeyUiRequest::EntryTrusted {
                            profile_id: self.profile_id.clone(),
                            fingerprint: check.fingerprint.clone(),
                        })
                        .await;
                }
                HostKeyVerdict::Accept
            }
            HostKeyDecision::Mismatch { pinned } => {
                self.notify_mismatch(check, pinned).await;
                HostKeyVerdict::Reject
            }
            HostKeyDecision::PromptRequired => {
                let (reply, answer) = oneshot::channel();
                let request = HostKeyPromptRequest {
                    profile_id: self.profile_id.clone(),
                    profile_name: self.profile_name.clone(),
                    hop_count: self.hop_count,
                    check: check.clone(),
                    reply,
                };
                if self
                    .ui
                    .send(HostKeyUiRequest::Prompt(request))
                    .await
                    .is_err()
                {
                    return HostKeyVerdict::Reject;
                }
                match answer.await {
                    Ok(HostKeyVerdict::Accept) => match self.pin_accepted(&check) {
                        Ok(()) => HostKeyVerdict::Accept,
                        Err(pinned) => {
                            self.notify_mismatch(check, pinned).await;
                            HostKeyVerdict::Reject
                        }
                    },
                    Ok(HostKeyVerdict::Reject) | Err(_) => HostKeyVerdict::Reject,
                }
            }
        }
    }
}

impl HostKeyVerifier for AppHostKeyVerifier {
    fn verify(&self, check: HostKeyCheck) -> BoxFuture<'_, HostKeyVerdict> {
        Box::pin(self.verify_inner(check))
    }
}

// =============================================================================
// Q3 mapping (entry hop = hops[0])
// =============================================================================

/// `russh check_server_key` on the entry hop → `Q3` input.
pub fn q3_receive_host_key(fingerprint: &HostKeyFingerprint) -> ProfileInput {
    ProfileInput::ReceiveHostKey(fingerprint.to_core())
}

/// User verdict on the entry-hop prompt → `Q3` input.
pub fn q3_verdict_input(verdict: HostKeyVerdict) -> ProfileInput {
    match verdict {
        HostKeyVerdict::Accept => ProfileInput::AcceptHostKey,
        HostKeyVerdict::Reject => ProfileInput::RejectHostKey,
    }
}

/// Core fingerprint pinned for the entry hop of `config`
/// ([`Fingerprint::NONE`] when unpinned or the chain is empty).
pub fn q3_pinned_fingerprint(store: &KnownHostsStore, config: &SshTunnelConfig) -> Fingerprint {
    config
        .entry_hop()
        .and_then(|hop| store.lookup(&known_host_key_for_hop(hop)))
        .map_or(Fingerprint::NONE, HostKeyFingerprint::to_core)
}

/// Seed `core.pinned_fingerprint` from the store before `ConnectProfile`.
pub fn seed_pinned_fingerprint(
    core: &mut ProfileCore,
    store: &KnownHostsStore,
    config: &SshTunnelConfig,
) {
    core.pinned_fingerprint = q3_pinned_fingerprint(store, config);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh_ui::known_hosts::tests::{fp, temp_known_hosts_path};
    use db_core::connection::{ProfileEffect, ProfileState, TransportKind, step};
    use db_transport::ssh::{SshAuthMethod, SshHop};

    fn check(hop_index: usize, host: &str, f: &HostKeyFingerprint) -> HostKeyCheck {
        HostKeyCheck {
            hop_index,
            host: host.into(),
            port: 22,
            fingerprint: f.clone(),
        }
    }

    fn setup(
        tag: &str,
    ) -> (
        AppHostKeyVerifier,
        SharedKnownHosts,
        async_channel::Receiver<HostKeyUiRequest>,
    ) {
        let store = shared_known_hosts(KnownHostsStore::new(temp_known_hosts_path(tag)));
        let (tx, rx) = async_channel::unbounded();
        let v = AppHostKeyVerifier::new("p1", "Prod", 3, store.clone(), tx);
        (v, store, rx)
    }

    fn cleanup(store: &SharedKnownHosts) {
        let path = lock(store).path().to_path_buf();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn trusted_key_accepts_without_ui() {
        let (v, store, rx) = setup("trusted");
        let a = fp("ssh-ed25519", "AAAA");
        lock(&store).pin("bastion:22", a.clone());
        assert_eq!(
            v.verify(check(0, "bastion", &a)).await,
            HostKeyVerdict::Accept
        );
        // No prompt: only the informational entry-hop notice for the Q3 core.
        assert_trusted_notice(&rx, &a);
        assert!(rx.is_empty());
        // A trusted NON-entry hop produces nothing at all.
        lock(&store).pin("jump:22", a.clone());
        assert_eq!(v.verify(check(1, "jump", &a)).await, HostKeyVerdict::Accept);
        assert!(rx.is_empty());
    }

    fn assert_trusted_notice(rx: &async_channel::Receiver<HostKeyUiRequest>, expected: &HostKeyFingerprint) {
        match rx.try_recv().unwrap() {
            HostKeyUiRequest::EntryTrusted { profile_id, fingerprint } => {
                assert_eq!(&fingerprint, expected);
                assert!(!profile_id.is_empty());
            }
            other => panic!("expected EntryTrusted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn mismatch_never_prompts_and_rejects() {
        let (v, store, rx) = setup("mismatch");
        let a = fp("ssh-ed25519", "AAAA");
        let b = fp("ssh-ed25519", "BBBB");
        lock(&store).pin("bastion:22", a.clone());
        assert_eq!(
            v.verify(check(0, "Bastion", &b)).await,
            HostKeyVerdict::Reject
        );
        match rx.try_recv().unwrap() {
            HostKeyUiRequest::Mismatch(n) => {
                assert_eq!(n.pinned, a);
                assert_eq!(n.check.fingerprint, b);
                assert_eq!(n.profile_name, "Prod");
            }
            other => panic!("expected mismatch notice, got {other:?}"),
        }
        assert!(rx.is_empty(), "mismatch must never produce a prompt");
        // Pin unchanged.
        assert_eq!(lock(&store).lookup("bastion:22"), Some(&a));
    }

    async fn answer_next(
        rx: &async_channel::Receiver<HostKeyUiRequest>,
        verdict: Option<HostKeyVerdict>,
    ) -> usize {
        match rx.recv().await.unwrap() {
            HostKeyUiRequest::Prompt(req) => {
                let idx = req.check.hop_index;
                if let Some(v) = verdict {
                    req.reply.send(v).unwrap();
                } // else: drop the reply
                idx
            }
            other => panic!("expected prompt, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn prompt_accept_pins_and_persists() {
        let (v, store, rx) = setup("accept");
        let a = fp("ssh-ed25519", "AAAA");
        let (verdict, _) = tokio::join!(
            v.verify(check(0, "bastion", &a)),
            answer_next(&rx, Some(HostKeyVerdict::Accept))
        );
        assert_eq!(verdict, HostKeyVerdict::Accept);
        assert_eq!(lock(&store).lookup("bastion:22"), Some(&a));
        let path = lock(&store).path().to_path_buf();
        let reloaded = KnownHostsStore::load(&path).unwrap();
        assert_eq!(reloaded.lookup("bastion:22"), Some(&a));
        // Second connect does not prompt (only the entry-hop trusted notice).
        assert_eq!(
            v.verify(check(0, "bastion", &a)).await,
            HostKeyVerdict::Accept
        );
        assert_trusted_notice(&rx, &a);
        assert!(rx.is_empty());
        cleanup(&store);
    }

    #[tokio::test]
    async fn prompt_reject_does_not_pin() {
        let (v, store, rx) = setup("reject");
        let a = fp("ssh-ed25519", "AAAA");
        let (verdict, _) = tokio::join!(
            v.verify(check(0, "bastion", &a)),
            answer_next(&rx, Some(HostKeyVerdict::Reject))
        );
        assert_eq!(verdict, HostKeyVerdict::Reject);
        assert!(lock(&store).is_empty());
    }

    #[tokio::test]
    async fn dropped_reply_rejects() {
        let (v, store, rx) = setup("dropped");
        let a = fp("ssh-ed25519", "AAAA");
        let (verdict, _) = tokio::join!(v.verify(check(0, "bastion", &a)), answer_next(&rx, None));
        assert_eq!(verdict, HostKeyVerdict::Reject);
        assert!(lock(&store).is_empty());
    }

    #[tokio::test]
    async fn closed_ui_channel_rejects() {
        let (v, _store, rx) = setup("closed");
        drop(rx);
        let a = fp("ssh-ed25519", "AAAA");
        assert_eq!(
            v.verify(check(0, "bastion", &a)).await,
            HostKeyVerdict::Reject
        );
    }

    #[tokio::test]
    async fn every_hop_is_checked() {
        let (v, store, rx) = setup("hops");
        let hosts = ["entry", "middle", "last"];
        let mut seen = Vec::new();
        for (i, host) in hosts.iter().enumerate() {
            let key = fp("ssh-ed25519", &format!("K{i}"));
            let (verdict, idx) = tokio::join!(
                v.verify(check(i, host, &key)),
                answer_next(&rx, Some(HostKeyVerdict::Accept))
            );
            assert_eq!(verdict, HostKeyVerdict::Accept);
            seen.push(idx);
        }
        assert_eq!(seen, vec![0, 1, 2]);
        assert_eq!(lock(&store).len(), 3);
        // A changed key on a NON-entry hop is still a hard mismatch.
        let evil = fp("ssh-ed25519", "EVIL");
        assert_eq!(
            v.verify(check(2, "last", &evil)).await,
            HostKeyVerdict::Reject
        );
        assert!(
            matches!(rx.try_recv().unwrap(), HostKeyUiRequest::Mismatch(n) if n.check.hop_index == 2)
        );
        cleanup(&store);
    }

    #[tokio::test]
    async fn concurrent_conflicting_pin_rejects() {
        let (v, store, rx) = setup("race");
        let a = fp("ssh-ed25519", "AAAA");
        let b = fp("ssh-ed25519", "BBBB");
        let responder = async {
            match rx.recv().await.unwrap() {
                HostKeyUiRequest::Prompt(req) => {
                    // Another profile pins a different key while the prompt is open.
                    lock(&store).pin("bastion:22", b.clone());
                    req.reply.send(HostKeyVerdict::Accept).unwrap();
                }
                other => panic!("unexpected {other:?}"),
            }
        };
        let (verdict, ()) = tokio::join!(v.verify(check(0, "bastion", &a)), responder);
        assert_eq!(verdict, HostKeyVerdict::Reject);
        assert!(matches!(
            rx.try_recv().unwrap(),
            HostKeyUiRequest::Mismatch(_)
        ));
        assert_eq!(lock(&store).lookup("bastion:22"), Some(&b));
    }

    #[test]
    fn q3_mapping_and_seed() {
        let a = fp("ssh-ed25519", "AAAA");
        assert_eq!(
            q3_receive_host_key(&a),
            ProfileInput::ReceiveHostKey(a.to_core())
        );
        assert_eq!(
            q3_verdict_input(HostKeyVerdict::Accept),
            ProfileInput::AcceptHostKey
        );
        assert_eq!(
            q3_verdict_input(HostKeyVerdict::Reject),
            ProfileInput::RejectHostKey
        );

        let cfg = SshTunnelConfig {
            hops: vec![
                SshHop::new("Entry", 22, "u", SshAuthMethod::Agent),
                SshHop::new("db-gw", 22, "u", SshAuthMethod::Password),
            ],
            keepalive_secs: 30,
            connect_timeout_ms: 1000,
        };
        let mut store = KnownHostsStore::new(temp_known_hosts_path("seed"));
        let mut core = ProfileCore::initial();
        seed_pinned_fingerprint(&mut core, &store, &cfg);
        assert_eq!(core.pinned_fingerprint, Fingerprint::NONE);

        store.pin("db-gw:22", fp("ssh-ed25519", "ZZZZ")); // non-entry hop: irrelevant
        seed_pinned_fingerprint(&mut core, &store, &cfg);
        assert_eq!(core.pinned_fingerprint, Fingerprint::NONE);

        store.pin("entry:22", a.clone());
        seed_pinned_fingerprint(&mut core, &store, &cfg);
        assert_eq!(core.pinned_fingerprint, a.to_core());

        // End-to-end through the Q3 core: pinned + same key → confirm, no prompt.
        let (s, _) = step(&core, ProfileInput::AppStart);
        let (s, _) = step(&s, ProfileInput::ConnectProfile(TransportKind::SshTunnel));
        let (s, eff) = step(&s, q3_receive_host_key(&a));
        assert!(eff.contains(&ProfileEffect::ConfirmHostKey));
        assert_ne!(s.profile_state, ProfileState::AwaitingHostFingerprint);
    }
}
