//! SSH profile form (multi-hop, auth selector) and the mandatory host
//! fingerprint verification modal (Phase 5, child 2).
//!
//! * [`form`]: `SshProfileFormState` + `render_ssh_profile_form` (embedded in the
//!   connection-profile modal) and the persisted [`SshProfileSettings`].
//! * [`host_key_modal`]: first-connect Accept/Reject prompt and the hard
//!   mismatch error (Close only).
//! * [`known_hosts`]: `known_hosts.json` pins + the pure [`decide`] helper.
//! * [`verifier`]: [`AppHostKeyVerifier`] (`HostKeyVerifier` impl) and `Q3`
//!   mapping helpers for the entry hop.
//! * [`secrets`]: [`CredentialSshSecrets`] (`SshSecretSource` impl) and the
//!   masked secret prompt.

pub mod form;
pub mod host_key_modal;
pub mod known_hosts;
pub mod secrets;
pub mod verifier;

pub use form::{
    AgentStatus, DEFAULT_SSH_PORT, SshAuthKind, SshField, SshFieldError, SshFormAction,
    SshFormError, SshHopField, SshHopFormState, SshProfileFormState, SshProfileSettings,
    render_ssh_profile_form,
};
pub use host_key_modal::{
    HostKeyModalAction, HostKeyModalKind, HostKeyModalState, render_host_key_modal,
};
pub use known_hosts::{
    HostKeyDecision, KNOWN_HOSTS_FILE_NAME, KnownHostsError, KnownHostsStore, PinOutcome, decide,
    known_host_key, known_host_key_for_check, known_host_key_for_hop,
};
pub use secrets::{
    CredentialSshSecrets, SshSecretPolicy, SshSecretPromptAction, SshSecretPromptRequest,
    SshSecretPromptState, render_ssh_secret_prompt, secret_kind_for_hop, secret_kind_label,
    ssh_credential_id,
};
pub use verifier::{
    AppHostKeyVerifier, HostKeyMismatchNotice, HostKeyPromptRequest, HostKeyUiRequest,
    SharedKnownHosts, q3_pinned_fingerprint, q3_receive_host_key, q3_verdict_input,
    seed_pinned_fingerprint, shared_known_hosts,
};
