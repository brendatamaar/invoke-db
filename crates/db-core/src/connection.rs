//! Q3 Sans-I/O connection profile, metadata, and shared SSH tunnel state machine.
//!
//! 1-to-1 translation of `specs/quint/connection_tunnel.qnt` (`stepCore`,
//! `finish` and every handler). [`step`] is total: an input that is not legal
//! in the current state is ignored (state unchanged, no effects).
//! `ReportActiveCount` is always appended LAST whenever the active-connection
//! count changes.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Identifier of one tab session on this profile.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct SessionId(pub u64);

/// Host-key fingerprint. [`Fingerprint::NONE`] (0) means "none".
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct Fingerprint(pub u64);

impl Fingerprint {
    /// Quint `NoFingerprint`.
    pub const NONE: Self = Self(0);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProfileState {
    Disconnected,
    ConnectingTunnel,
    AwaitingHostFingerprint,
    Connected,
    Closing,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransportKind {
    Direct,
    SshTunnel,
}

/// Owner of one DB connection. Under `SshTunnel` each owner gets its own
/// `direct-tcpip` channel on the single shared SSH connection; under `Direct`
/// each owner gets its own TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ConnOwner {
    MetadataConn,
    SessionConn(SessionId),
}

/// Pure core state of one connection profile (Quint `CoreState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCore {
    pub profile_state: ProfileState,
    pub transport_kind: TransportKind,
    pub host_fingerprint_verified: bool,
    pub tunnel_count: usize,
    pub metadata_conn_open: bool,
    pub active_session_ids: BTreeSet<SessionId>,
    pub reported_active_count: usize,
    pub app_started: bool,
    pub pinned_fingerprint: Fingerprint,
    pub pending_fingerprint: Fingerprint,
}

impl ProfileCore {
    /// State before boot (Quint `initialCore`).
    #[must_use]
    pub fn initial() -> Self {
        Self {
            profile_state: ProfileState::Disconnected,
            transport_kind: TransportKind::Direct,
            host_fingerprint_verified: false,
            tunnel_count: 0,
            metadata_conn_open: false,
            active_session_ids: BTreeSet::new(),
            reported_active_count: 0,
            app_started: false,
            pinned_fingerprint: Fingerprint::NONE,
            pending_fingerprint: Fingerprint::NONE,
        }
    }
}

impl Default for ProfileCore {
    fn default() -> Self {
        Self::initial()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileInput {
    /// App lifecycle: first frame / boot.
    AppStart,
    /// User clicks "Connect".
    ConnectProfile(TransportKind),
    /// russh `check_server_key` callback.
    ReceiveHostKey(Fingerprint),
    /// User accepts the fingerprint prompt.
    AcceptHostKey,
    /// User rejects the fingerprint prompt.
    RejectHostKey,
    /// SSH connection authenticated & ready.
    TunnelEstablished,
    /// Schema browser needs the metadata connection.
    OpenMetadataConn,
    /// Tab runs its first query (lazy session).
    OpenTabSession(SessionId),
    /// Tab session closed (after the Q1 close-tab flow).
    CloseTabSession(SessionId),
    /// User clicks "Disconnect" (voluntary).
    RequestDisconnectProfile,
    /// SSH connection lost (involuntary).
    TunnelNetworkDrop,
    /// Interpreter finished executing close effects.
    TeardownComplete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileEffect {
    /// Open the ONE SSH connection of this profile.
    StartSshHandshake,
    /// Show the mandatory fingerprint prompt (first connect).
    PromptHostFingerprint(Fingerprint),
    /// Persist the accepted fingerprint (known hosts).
    PinHostKey(Fingerprint),
    /// Answer `true` to russh `check_server_key`.
    ConfirmHostKey,
    /// Abort the in-progress SSH connection.
    AbortSshHandshake,
    /// Pinned key differs: hard fail, no bypass.
    NotifyHostKeyMismatch(Fingerprint),
    /// New TCP conn (Direct) / new channel (`SshTunnel`).
    OpenDbConnection(ConnOwner),
    CloseDbConnection(ConnOwner),
    /// Disconnect refused: N tab sessions still active.
    RejectDisconnect(usize),
    /// Voluntary close of the shared SSH connection.
    CloseSshTunnel,
    /// Involuntary loss; sessions to fail (Q1 `ConnectionLost`).
    NotifyProfileDropped(BTreeSet<SessionId>),
    /// UI indicator "active connections per profile".
    ReportActiveCount(usize),
}

type StepResult = (ProfileCore, Vec<ProfileEffect>);

// =============================================================================
// Pure helpers
// =============================================================================

fn active_count(sessions: &BTreeSet<SessionId>, metadata_open: bool) -> usize {
    sessions.len() + usize::from(metadata_open)
}

/// Input not legal in this state: state unchanged, no effects.
fn ignore(s: &ProfileCore) -> StepResult {
    (s.clone(), Vec::new())
}

/// Recompute the active-connection indicator and emit `ReportActiveCount`
/// whenever it changes (always appended LAST in the effect list).
fn finish(s: &ProfileCore, mut n: ProfileCore, mut effects: Vec<ProfileEffect>) -> StepResult {
    let cnt = active_count(&n.active_session_ids, n.metadata_conn_open);
    if cnt != s.reported_active_count {
        n.reported_active_count = cnt;
        effects.push(ProfileEffect::ReportActiveCount(cnt));
    }
    (n, effects)
}

/// The profile's SSH connection is gone (one tunnel fewer). Saturating keeps
/// `step` total on states the model never reaches.
fn tunnel_released(s: &ProfileCore) -> usize {
    s.tunnel_count.saturating_sub(1)
}

/// Tunnel count after a voluntary teardown (Quint `releaseTunnel`).
fn release_tunnel(s: &ProfileCore) -> usize {
    if s.transport_kind == TransportKind::SshTunnel {
        tunnel_released(s)
    } else {
        s.tunnel_count
    }
}

/// Abort an in-progress SSH connect back to `Disconnected`.
fn aborted(s: &ProfileCore) -> ProfileCore {
    ProfileCore {
        profile_state: ProfileState::Disconnected,
        host_fingerprint_verified: false,
        tunnel_count: tunnel_released(s),
        pending_fingerprint: Fingerprint::NONE,
        ..s.clone()
    }
}

// =============================================================================
// Per-input handlers
// =============================================================================

fn step_app_start(s: &ProfileCore) -> StepResult {
    // Boot never connects anything (no automatic connection on app open).
    if s.app_started {
        ignore(s)
    } else {
        finish(
            s,
            ProfileCore {
                app_started: true,
                ..s.clone()
            },
            Vec::new(),
        )
    }
}

fn step_connect_profile(s: &ProfileCore, kind: TransportKind) -> StepResult {
    if !(s.app_started
        && matches!(
            s.profile_state,
            ProfileState::Disconnected | ProfileState::Dropped
        ))
    {
        return ignore(s);
    }
    match kind {
        // Direct: nothing to establish up-front; DB connections are opened lazily.
        TransportKind::Direct => finish(
            s,
            ProfileCore {
                profile_state: ProfileState::Connected,
                transport_kind: TransportKind::Direct,
                host_fingerprint_verified: false,
                pending_fingerprint: Fingerprint::NONE,
                ..s.clone()
            },
            Vec::new(),
        ),
        TransportKind::SshTunnel => finish(
            s,
            ProfileCore {
                profile_state: ProfileState::ConnectingTunnel,
                transport_kind: TransportKind::SshTunnel,
                host_fingerprint_verified: false,
                tunnel_count: s.tunnel_count + 1,
                pending_fingerprint: Fingerprint::NONE,
                ..s.clone()
            },
            vec![ProfileEffect::StartSshHandshake],
        ),
    }
}

fn step_receive_host_key(s: &ProfileCore, fp: Fingerprint) -> StepResult {
    if !(s.profile_state == ProfileState::ConnectingTunnel
        && !s.host_fingerprint_verified
        && fp != Fingerprint::NONE)
    {
        return ignore(s);
    }
    if s.pinned_fingerprint == Fingerprint::NONE {
        // First connect: mandatory prompt.
        finish(
            s,
            ProfileCore {
                profile_state: ProfileState::AwaitingHostFingerprint,
                pending_fingerprint: fp,
                ..s.clone()
            },
            vec![ProfileEffect::PromptHostFingerprint(fp)],
        )
    } else if s.pinned_fingerprint == fp {
        // Known host, fingerprint matches the pinned one: verified.
        finish(
            s,
            ProfileCore {
                host_fingerprint_verified: true,
                ..s.clone()
            },
            vec![ProfileEffect::ConfirmHostKey],
        )
    } else {
        // Pinned fingerprint changed: hard failure, no bypass option.
        finish(
            s,
            aborted(s),
            vec![
                ProfileEffect::AbortSshHandshake,
                ProfileEffect::NotifyHostKeyMismatch(fp),
            ],
        )
    }
}

fn step_accept_host_key(s: &ProfileCore) -> StepResult {
    if s.profile_state != ProfileState::AwaitingHostFingerprint {
        return ignore(s);
    }
    finish(
        s,
        ProfileCore {
            profile_state: ProfileState::ConnectingTunnel,
            host_fingerprint_verified: true,
            pinned_fingerprint: s.pending_fingerprint,
            pending_fingerprint: Fingerprint::NONE,
            ..s.clone()
        },
        vec![
            ProfileEffect::PinHostKey(s.pending_fingerprint),
            ProfileEffect::ConfirmHostKey,
        ],
    )
}

fn step_reject_host_key(s: &ProfileCore) -> StepResult {
    if s.profile_state != ProfileState::AwaitingHostFingerprint {
        return ignore(s);
    }
    finish(s, aborted(s), vec![ProfileEffect::AbortSshHandshake])
}

fn step_tunnel_established(s: &ProfileCore) -> StepResult {
    // No bypass: an established-tunnel report without a verified host key is ignored.
    if s.profile_state == ProfileState::ConnectingTunnel && s.host_fingerprint_verified {
        finish(
            s,
            ProfileCore {
                profile_state: ProfileState::Connected,
                ..s.clone()
            },
            Vec::new(),
        )
    } else {
        ignore(s)
    }
}

fn step_open_metadata_conn(s: &ProfileCore) -> StepResult {
    if s.profile_state == ProfileState::Connected && !s.metadata_conn_open {
        finish(
            s,
            ProfileCore {
                metadata_conn_open: true,
                ..s.clone()
            },
            vec![ProfileEffect::OpenDbConnection(ConnOwner::MetadataConn)],
        )
    } else {
        ignore(s)
    }
}

fn step_open_tab_session(s: &ProfileCore, sid: SessionId) -> StepResult {
    if s.profile_state == ProfileState::Connected && !s.active_session_ids.contains(&sid) {
        let mut n = s.clone();
        n.active_session_ids.insert(sid);
        finish(
            s,
            n,
            vec![ProfileEffect::OpenDbConnection(ConnOwner::SessionConn(sid))],
        )
    } else {
        ignore(s)
    }
}

fn step_close_tab_session(s: &ProfileCore, sid: SessionId) -> StepResult {
    if s.profile_state == ProfileState::Connected && s.active_session_ids.contains(&sid) {
        let mut n = s.clone();
        n.active_session_ids.remove(&sid);
        finish(
            s,
            n,
            vec![ProfileEffect::CloseDbConnection(ConnOwner::SessionConn(
                sid,
            ))],
        )
    } else {
        ignore(s)
    }
}

fn step_request_disconnect(s: &ProfileCore) -> StepResult {
    match s.profile_state {
        ProfileState::Connected => {
            if !s.active_session_ids.is_empty() {
                // The transport is never closed voluntarily while tab sessions are active.
                return (
                    s.clone(),
                    vec![ProfileEffect::RejectDisconnect(s.active_session_ids.len())],
                );
            }
            let mut effects = Vec::with_capacity(3);
            if s.metadata_conn_open {
                effects.push(ProfileEffect::CloseDbConnection(ConnOwner::MetadataConn));
            }
            if s.transport_kind == TransportKind::SshTunnel {
                effects.push(ProfileEffect::CloseSshTunnel);
            }
            finish(
                s,
                ProfileCore {
                    profile_state: ProfileState::Closing,
                    metadata_conn_open: false,
                    ..s.clone()
                },
                effects,
            )
        }
        // Cancel an in-progress SSH connect (no sessions can exist yet).
        ProfileState::ConnectingTunnel | ProfileState::AwaitingHostFingerprint => {
            finish(s, aborted(s), vec![ProfileEffect::AbortSshHandshake])
        }
        // Acknowledge a dropped profile.
        ProfileState::Dropped => finish(
            s,
            ProfileCore {
                profile_state: ProfileState::Disconnected,
                ..s.clone()
            },
            Vec::new(),
        ),
        ProfileState::Disconnected | ProfileState::Closing => ignore(s),
    }
}

fn step_teardown_complete(s: &ProfileCore) -> StepResult {
    if s.profile_state != ProfileState::Closing {
        return ignore(s);
    }
    finish(
        s,
        ProfileCore {
            profile_state: ProfileState::Disconnected,
            host_fingerprint_verified: false,
            tunnel_count: release_tunnel(s),
            ..s.clone()
        },
        Vec::new(),
    )
}

fn step_tunnel_network_drop(s: &ProfileCore) -> StepResult {
    let live = matches!(
        s.profile_state,
        ProfileState::ConnectingTunnel
            | ProfileState::AwaitingHostFingerprint
            | ProfileState::Connected
    );
    if !(s.transport_kind == TransportKind::SshTunnel && live) {
        return ignore(s);
    }
    // Involuntary: every channel dies with the SSH connection. Sessions are
    // failed cleanly (Q1 `ConnectionLost`) and the profile lands in Dropped.
    finish(
        s,
        ProfileCore {
            profile_state: ProfileState::Dropped,
            host_fingerprint_verified: false,
            tunnel_count: tunnel_released(s),
            metadata_conn_open: false,
            active_session_ids: BTreeSet::new(),
            pending_fingerprint: Fingerprint::NONE,
            ..s.clone()
        },
        vec![ProfileEffect::NotifyProfileDropped(
            s.active_session_ids.clone(),
        )],
    )
}

/// Total, pure transition function of one connection profile (Quint `stepCore`).
#[must_use]
pub fn step(state: &ProfileCore, input: ProfileInput) -> (ProfileCore, Vec<ProfileEffect>) {
    match input {
        ProfileInput::AppStart => step_app_start(state),
        ProfileInput::ConnectProfile(kind) => step_connect_profile(state, kind),
        ProfileInput::ReceiveHostKey(fp) => step_receive_host_key(state, fp),
        ProfileInput::AcceptHostKey => step_accept_host_key(state),
        ProfileInput::RejectHostKey => step_reject_host_key(state),
        ProfileInput::TunnelEstablished => step_tunnel_established(state),
        ProfileInput::OpenMetadataConn => step_open_metadata_conn(state),
        ProfileInput::OpenTabSession(sid) => step_open_tab_session(state, sid),
        ProfileInput::CloseTabSession(sid) => step_close_tab_session(state, sid),
        ProfileInput::RequestDisconnectProfile => step_request_disconnect(state),
        ProfileInput::TunnelNetworkDrop => step_tunnel_network_drop(state),
        ProfileInput::TeardownComplete => step_teardown_complete(state),
    }
}

#[cfg(test)]
mod tests {
    use super::ProfileEffect as E;
    use super::ProfileInput as I;
    use super::*;

    const fn sid(n: u64) -> SessionId {
        SessionId(n)
    }

    const fn fp(n: u64) -> Fingerprint {
        Fingerprint(n)
    }

    fn set(ids: &[u64]) -> BTreeSet<SessionId> {
        ids.iter().copied().map(SessionId).collect()
    }

    struct Harness {
        s: ProfileCore,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                s: ProfileCore::initial(),
            }
        }

        fn apply(&mut self, input: ProfileInput) -> Vec<ProfileEffect> {
            let pre = self.s.clone();
            let (next, effs) = step(&pre, input);
            check(&pre, input, &next, &effs);
            self.s = next;
            effs
        }

        fn booted() -> Self {
            let mut h = Self::new();
            assert!(h.apply(I::AppStart).is_empty());
            h
        }

        fn ssh_connected() -> Self {
            let mut h = Self::booted();
            h.apply(I::ConnectProfile(TransportKind::SshTunnel));
            h.apply(I::ReceiveHostKey(fp(1)));
            h.apply(I::AcceptHostKey);
            h.apply(I::TunnelEstablished);
            assert_eq!(h.s.profile_state, ProfileState::Connected);
            h
        }
    }

    fn no_resources(s: &ProfileCore) -> bool {
        s.tunnel_count == 0 && s.active_session_ids.is_empty() && !s.metadata_conn_open
    }

    /// The five mandatory Q3 invariants, checked after every step.
    fn check(pre: &ProfileCore, input: ProfileInput, s: &ProfileCore, effs: &[E]) {
        // InvNoAutoConnectOnStartup
        if !s.app_started {
            assert_eq!(s.profile_state, ProfileState::Disconnected);
            assert!(no_resources(s));
            assert!(effs.is_empty());
        }
        // The model's `appStart` action is only enabled before boot.
        if input == I::AppStart && !pre.app_started {
            assert_eq!(s.profile_state, ProfileState::Disconnected);
            assert!(no_resources(s));
            assert!(effs.is_empty());
        }
        if s.profile_state == ProfileState::Disconnected {
            assert!(no_resources(s));
        }
        // InvNoCloseTunnelWithActiveSessions
        if effs.contains(&E::CloseSshTunnel) || effs.contains(&E::AbortSshHandshake) {
            assert!(pre.active_session_ids.is_empty() && s.active_session_ids.is_empty());
        }
        if input == I::RequestDisconnectProfile && !pre.active_session_ids.is_empty() {
            assert_eq!(s.profile_state, ProfileState::Connected);
            assert_eq!(s.active_session_ids, pre.active_session_ids);
            assert_eq!(effs, [E::RejectDisconnect(pre.active_session_ids.len())]);
        }
        if !s.active_session_ids.is_empty() {
            assert_eq!(s.profile_state, ProfileState::Connected);
            if s.transport_kind == TransportKind::SshTunnel {
                assert_eq!(s.tunnel_count, 1);
            }
        }
        // InvSingleSharedTunnelPerProfile
        assert!(s.tunnel_count <= 1);
        match (s.transport_kind, s.profile_state) {
            (TransportKind::Direct, _) => assert_eq!(s.tunnel_count, 0),
            (
                TransportKind::SshTunnel,
                ProfileState::ConnectingTunnel
                | ProfileState::AwaitingHostFingerprint
                | ProfileState::Connected
                | ProfileState::Closing,
            ) => assert_eq!(s.tunnel_count, 1),
            (TransportKind::SshTunnel, ProfileState::Disconnected | ProfileState::Dropped) => {
                assert_eq!(s.tunnel_count, 0);
            }
        }
        // InvMandatoryHostVerification
        if s.transport_kind == TransportKind::SshTunnel
            && s.profile_state == ProfileState::Connected
        {
            assert!(s.host_fingerprint_verified);
        }
        if s.host_fingerprint_verified {
            assert_eq!(s.transport_kind, TransportKind::SshTunnel);
            assert_ne!(s.pinned_fingerprint, Fingerprint::NONE);
        }
        if s.profile_state == ProfileState::AwaitingHostFingerprint {
            assert!(!s.host_fingerprint_verified);
            assert_ne!(s.pending_fingerprint, Fingerprint::NONE);
        }
        // InvActiveCountAccurate
        assert_eq!(
            s.reported_active_count,
            active_count(&s.active_session_ids, s.metadata_conn_open)
        );
        // ReportActiveCount, when present, is the last effect.
        if let Some(pos) = effs
            .iter()
            .position(|e| matches!(e, E::ReportActiveCount(_)))
        {
            assert_eq!(pos, effs.len() - 1);
        }
    }

    #[test]
    fn initial_matches_spec() {
        let s = ProfileCore::initial();
        assert_eq!(s.profile_state, ProfileState::Disconnected);
        assert_eq!(s.transport_kind, TransportKind::Direct);
        assert!(!s.app_started);
        assert!(no_resources(&s));
        assert_eq!(s.pinned_fingerprint, Fingerprint::NONE);
        assert_eq!(ProfileCore::default(), s);
    }

    #[test]
    fn direct_profile() {
        let mut h = Harness::booted();
        assert!(h.apply(I::ConnectProfile(TransportKind::Direct)).is_empty());
        assert_eq!(h.s.profile_state, ProfileState::Connected);
        assert_eq!(h.s.tunnel_count, 0);
        assert_eq!(
            h.apply(I::OpenMetadataConn),
            vec![
                E::OpenDbConnection(ConnOwner::MetadataConn),
                E::ReportActiveCount(1)
            ]
        );
        assert_eq!(
            h.apply(I::OpenTabSession(sid(1))),
            vec![
                E::OpenDbConnection(ConnOwner::SessionConn(sid(1))),
                E::ReportActiveCount(2)
            ]
        );
        assert_eq!(
            h.apply(I::CloseTabSession(sid(1))),
            vec![
                E::CloseDbConnection(ConnOwner::SessionConn(sid(1))),
                E::ReportActiveCount(1)
            ]
        );
        assert_eq!(
            h.apply(I::RequestDisconnectProfile),
            vec![
                E::CloseDbConnection(ConnOwner::MetadataConn),
                E::ReportActiveCount(0)
            ]
        );
        assert_eq!(h.s.profile_state, ProfileState::Closing);
        assert!(h.apply(I::TeardownComplete).is_empty());
        assert_eq!(h.s.profile_state, ProfileState::Disconnected);
        assert_eq!(h.s.tunnel_count, 0);
    }

    #[test]
    fn ssh_shared_tunnel_guard() {
        let mut h = Harness::booted();
        assert_eq!(
            h.apply(I::ConnectProfile(TransportKind::SshTunnel)),
            vec![E::StartSshHandshake]
        );
        assert_eq!(h.s.tunnel_count, 1);
        assert_eq!(
            h.apply(I::ReceiveHostKey(fp(1))),
            vec![E::PromptHostFingerprint(fp(1))]
        );
        assert_eq!(h.s.profile_state, ProfileState::AwaitingHostFingerprint);
        assert_eq!(h.s.pending_fingerprint, fp(1));
        assert_eq!(
            h.apply(I::AcceptHostKey),
            vec![E::PinHostKey(fp(1)), E::ConfirmHostKey]
        );
        assert!(h.s.host_fingerprint_verified);
        assert_eq!(h.s.pinned_fingerprint, fp(1));
        assert_eq!(h.s.pending_fingerprint, Fingerprint::NONE);
        assert!(h.apply(I::TunnelEstablished).is_empty());
        h.apply(I::OpenMetadataConn);
        h.apply(I::OpenTabSession(sid(1)));
        h.apply(I::OpenTabSession(sid(2)));
        assert_eq!(h.s.reported_active_count, 3);
        assert_eq!(h.s.tunnel_count, 1);
        assert_eq!(
            h.apply(I::RequestDisconnectProfile),
            vec![E::RejectDisconnect(2)]
        );
        assert!(h.s.metadata_conn_open);
        assert_eq!(
            h.apply(I::CloseTabSession(sid(1))),
            vec![
                E::CloseDbConnection(ConnOwner::SessionConn(sid(1))),
                E::ReportActiveCount(2)
            ]
        );
        assert_eq!(
            h.apply(I::RequestDisconnectProfile),
            vec![E::RejectDisconnect(1)]
        );
        h.apply(I::CloseTabSession(sid(2)));
        assert_eq!(
            h.apply(I::RequestDisconnectProfile),
            vec![
                E::CloseDbConnection(ConnOwner::MetadataConn),
                E::CloseSshTunnel,
                E::ReportActiveCount(0)
            ]
        );
        assert_eq!(h.s.profile_state, ProfileState::Closing);
        assert_eq!(h.s.tunnel_count, 1);
        assert!(h.apply(I::TeardownComplete).is_empty());
        assert_eq!(h.s.profile_state, ProfileState::Disconnected);
        assert_eq!(h.s.tunnel_count, 0);
        assert!(!h.s.host_fingerprint_verified);
        // Pinned fingerprint survives teardown.
        assert_eq!(h.s.pinned_fingerprint, fp(1));
    }

    #[test]
    fn host_fingerprint_reject() {
        let mut h = Harness::booted();
        h.apply(I::ConnectProfile(TransportKind::SshTunnel));
        h.apply(I::ReceiveHostKey(fp(1)));
        assert_eq!(h.apply(I::RejectHostKey), vec![E::AbortSshHandshake]);
        assert_eq!(h.s.profile_state, ProfileState::Disconnected);
        assert_eq!(h.s.tunnel_count, 0);
        assert_eq!(h.s.pinned_fingerprint, Fingerprint::NONE);
        let before = h.s.clone();
        assert!(h.apply(I::TunnelEstablished).is_empty());
        assert_eq!(h.s, before);
    }

    #[test]
    fn no_bypass() {
        let mut h = Harness::booted();
        h.apply(I::ConnectProfile(TransportKind::SshTunnel));
        assert!(h.apply(I::TunnelEstablished).is_empty());
        assert_eq!(h.s.profile_state, ProfileState::ConnectingTunnel);
        h.apply(I::ReceiveHostKey(fp(2)));
        let before = h.s.clone();
        assert!(h.apply(I::TunnelEstablished).is_empty());
        assert_eq!(h.s, before);
        // A second host key while awaiting the prompt is ignored.
        assert!(h.apply(I::ReceiveHostKey(fp(1))).is_empty());
        // NONE fingerprint is never accepted.
        let mut h2 = Harness::booted();
        h2.apply(I::ConnectProfile(TransportKind::SshTunnel));
        assert!(h2.apply(I::ReceiveHostKey(Fingerprint::NONE)).is_empty());
    }

    #[test]
    fn drop_and_pinned_host() {
        let mut h = Harness::ssh_connected();
        h.apply(I::OpenMetadataConn);
        h.apply(I::OpenTabSession(sid(3)));
        assert_eq!(
            h.apply(I::TunnelNetworkDrop),
            vec![E::NotifyProfileDropped(set(&[3])), E::ReportActiveCount(0)]
        );
        assert_eq!(h.s.profile_state, ProfileState::Dropped);
        assert!(no_resources(&h.s));
        // Reconnect to a known host: no prompt.
        assert_eq!(
            h.apply(I::ConnectProfile(TransportKind::SshTunnel)),
            vec![E::StartSshHandshake]
        );
        assert_eq!(h.apply(I::ReceiveHostKey(fp(1))), vec![E::ConfirmHostKey]);
        assert_eq!(h.s.profile_state, ProfileState::ConnectingTunnel);
        assert!(h.s.host_fingerprint_verified);
        // Already verified: further host keys ignored.
        assert!(h.apply(I::ReceiveHostKey(fp(2))).is_empty());
        h.apply(I::TunnelEstablished);
        assert_eq!(h.s.profile_state, ProfileState::Connected);
        h.apply(I::RequestDisconnectProfile);
        h.apply(I::TeardownComplete);
        h.apply(I::ConnectProfile(TransportKind::SshTunnel));
        // Changed key: hard failure.
        assert_eq!(
            h.apply(I::ReceiveHostKey(fp(2))),
            vec![E::AbortSshHandshake, E::NotifyHostKeyMismatch(fp(2))]
        );
        assert_eq!(h.s.profile_state, ProfileState::Disconnected);
        assert_eq!(h.s.tunnel_count, 0);
        assert_eq!(h.s.pinned_fingerprint, fp(1));
    }

    #[test]
    fn dropped_acknowledged_by_disconnect_request() {
        let mut h = Harness::ssh_connected();
        h.apply(I::TunnelNetworkDrop);
        assert!(h.apply(I::RequestDisconnectProfile).is_empty());
        assert_eq!(h.s.profile_state, ProfileState::Disconnected);
        // Drop with no sessions still notifies (empty set), no count change.
        let mut h2 = Harness::ssh_connected();
        assert_eq!(
            h2.apply(I::TunnelNetworkDrop),
            vec![E::NotifyProfileDropped(BTreeSet::new())]
        );
    }

    #[test]
    fn drop_during_handshake_and_cancel_connect() {
        let mut h = Harness::booted();
        h.apply(I::ConnectProfile(TransportKind::SshTunnel));
        h.apply(I::ReceiveHostKey(fp(1)));
        assert_eq!(
            h.apply(I::TunnelNetworkDrop),
            vec![E::NotifyProfileDropped(BTreeSet::new())]
        );
        assert_eq!(h.s.profile_state, ProfileState::Dropped);
        assert_eq!(h.s.pending_fingerprint, Fingerprint::NONE);
        // Connect from Dropped, then user cancels the connect.
        h.apply(I::ConnectProfile(TransportKind::SshTunnel));
        assert_eq!(
            h.apply(I::RequestDisconnectProfile),
            vec![E::AbortSshHandshake]
        );
        assert_eq!(h.s.profile_state, ProfileState::Disconnected);
        assert_eq!(h.s.tunnel_count, 0);
    }

    #[test]
    fn direct_ignores_tunnel_drop() {
        let mut h = Harness::booted();
        h.apply(I::ConnectProfile(TransportKind::Direct));
        let before = h.s.clone();
        assert!(h.apply(I::TunnelNetworkDrop).is_empty());
        assert_eq!(h.s, before);
    }

    #[test]
    fn single_tunnel() {
        let mut h = Harness::booted();
        h.apply(I::ConnectProfile(TransportKind::SshTunnel));
        let before = h.s.clone();
        assert!(
            h.apply(I::ConnectProfile(TransportKind::SshTunnel))
                .is_empty()
        );
        assert!(h.apply(I::ConnectProfile(TransportKind::Direct)).is_empty());
        assert_eq!(h.s, before);
        assert_eq!(h.s.tunnel_count, 1);
    }

    #[test]
    fn no_connect_before_boot() {
        let mut h = Harness::new();
        for input in [
            I::ConnectProfile(TransportKind::Direct),
            I::ConnectProfile(TransportKind::SshTunnel),
            I::OpenMetadataConn,
            I::OpenTabSession(sid(1)),
            I::RequestDisconnectProfile,
        ] {
            assert!(h.apply(input).is_empty());
            assert_eq!(h.s, ProfileCore::initial());
        }
        h.apply(I::AppStart);
        // Boot happens once.
        let before = h.s.clone();
        assert!(h.apply(I::AppStart).is_empty());
        assert_eq!(h.s, before);
    }

    #[test]
    fn duplicate_session_open_and_unknown_close_ignored() {
        let mut h = Harness::booted();
        h.apply(I::ConnectProfile(TransportKind::Direct));
        h.apply(I::OpenTabSession(sid(1)));
        assert!(h.apply(I::OpenTabSession(sid(1))).is_empty());
        assert!(h.apply(I::CloseTabSession(sid(9))).is_empty());
        assert!(h.apply(I::OpenMetadataConn).len() == 2);
        assert!(h.apply(I::OpenMetadataConn).is_empty());
        // Sessions cannot be opened while closing.
        h.apply(I::CloseTabSession(sid(1)));
        h.apply(I::RequestDisconnectProfile);
        assert!(h.apply(I::OpenTabSession(sid(2))).is_empty());
        assert!(h.apply(I::RequestDisconnectProfile).is_empty());
    }

    /// Deterministic pseudo-random exploration checking every invariant.
    #[test]
    fn random_walk_preserves_invariants() {
        let mut seed: u64 = 0xdead_beef_cafe_f00d;
        let mut rand = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..400 {
            let mut h = Harness::new();
            for _ in 0..50 {
                let input = match rand(12) {
                    0 => I::AppStart,
                    1 => I::ConnectProfile(if rand(2) == 0 {
                        TransportKind::Direct
                    } else {
                        TransportKind::SshTunnel
                    }),
                    2 => I::ReceiveHostKey(fp(rand(3))),
                    3 => I::AcceptHostKey,
                    4 => I::RejectHostKey,
                    5 => I::TunnelEstablished,
                    6 => I::OpenMetadataConn,
                    7 => I::OpenTabSession(sid(rand(3) + 1)),
                    8 => I::CloseTabSession(sid(rand(3) + 1)),
                    9 => I::RequestDisconnectProfile,
                    10 => I::TunnelNetworkDrop,
                    _ => I::TeardownComplete,
                };
                h.apply(input);
            }
        }
    }
}
