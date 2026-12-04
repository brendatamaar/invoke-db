// -*- mode: Bluespec; -*-
/**
 * Q3 — Connection Profile, Metadata Connection & Shared SSH Tunnel
 *
 * Invoke DB · Tahap V (V.3) · see docs/PLAN.md §3.A (Q3), docs/PRD.md (Koneksi / Sesi).
 *
 * Sans-I/O contract
 * -----------------
 * The model is written around ONE pure function
 *
 *     pure def stepCore(s: CoreState, inp: Input): StepResult   // = (NextState, List[Effect])
 *
 * which maps 1-to-1 to Rust `crates/db-core`:
 *
 *     fn step(state: ProfileCore, input: Input) -> (ProfileCore, Vec<Effect>)
 *
 * Every Quint action (`appStart`, `connectProfile`, ...) is a thin wrapper that
 * feeds exactly one `Input` into `step`, then records `lastInput` and
 * `lastEffects` so that each ITF state is a conformance check point:
 *
 *     state[i+1].core == stepCore(state[i].core, state[i+1].lastInput).state
 *     state[i+1].lastEffects == stepCore(state[i].core, state[i+1].lastInput).effects
 *
 * `step` is TOTAL: an input that is not legal in the current state is ignored
 * (state unchanged, no effects). This mirrors the Rust core, which must accept any
 * stale/out-of-order event coming from the async interpreter (russh, drivers, UI).
 *
 * Scope: a single connection profile. The async shell (db-transport / db-pg / UI)
 * only interprets `Effect`s and reports results back as `Input`s.
 *
 * Model-only (ghost) variable: `prevActiveSessionCount` — number of active
 * sessions in the PRE-state of the last step. It exists only so that
 * `InvNoCloseTunnelWithActiveSessions` can be stated as a state invariant over a
 * step. The Rust conformance runner ignores it.
 */
module connection_tunnel {

  // ===========================================================================
  // Domain
  // ===========================================================================

  type SessionId = int
  /// Host-key fingerprint. 0 (`NoFingerprint`) means "none".
  type Fingerprint = int

  type ProfileState =
    | Disconnected
    | ConnectingTunnel
    | AwaitingHostFingerprint
    | Connected
    | Closing
    | Dropped

  type TransportKind = Direct | SshTunnel

  /// Owner of one DB connection. Under `SshTunnel` each owner gets its own
  /// `direct-tcpip` channel on the single shared SSH connection; under `Direct`
  /// each owner gets its own TCP connection.
  type ConnOwner = MetadataConn | SessionConn(SessionId)

  /// Inputs to the pure core (`db_core::connection::Input`).
  type Input =
    | NoInput                         // only in the initial ITF state
    | AppStart                        // app lifecycle: first frame / boot
    | ConnectProfile(TransportKind)   // user clicks "Connect"
    | ReceiveHostKey(Fingerprint)     // russh check_server_key callback
    | AcceptHostKey                   // user accepts fingerprint prompt
    | RejectHostKey                   // user rejects fingerprint prompt
    | TunnelEstablished               // SSH connection authenticated & ready
    | OpenMetadataConn                // schema browser needs metadata conn
    | OpenTabSession(SessionId)       // tab runs its first query (lazy session)
    | CloseTabSession(SessionId)      // tab session closed (after Q1 close-tab flow)
    | RequestDisconnectProfile        // user clicks "Disconnect" (voluntary)
    | TunnelNetworkDrop               // SSH connection lost (involuntary)
    | TeardownComplete                // interpreter finished executing close effects

  /// Effects emitted by the pure core (`db_core::connection::Effect`).
  type Effect =
    | StartSshHandshake               // open the ONE SSH connection of this profile
    | PromptHostFingerprint(Fingerprint) // show mandatory fingerprint prompt (first connect)
    | PinHostKey(Fingerprint)         // persist accepted fingerprint (known hosts)
    | ConfirmHostKey                  // answer `true` to russh check_server_key
    | AbortSshHandshake               // abort the in-progress SSH connection
    | NotifyHostKeyMismatch(Fingerprint) // pinned key differs: hard fail, no bypass
    | OpenDbConnection(ConnOwner)     // new TCP conn (Direct) / new channel (SshTunnel)
    | CloseDbConnection(ConnOwner)
    | RejectDisconnect(int)           // disconnect refused: N tab sessions still active
    | CloseSshTunnel                  // voluntary close of the shared SSH connection
    | NotifyProfileDropped(Set[SessionId]) // involuntary loss; sessions to fail (Q1 connectionLost)
    | ReportActiveCount(int)          // UI indicator "koneksi aktif per profil"

  /// Pure core state (`db_core::connection::ProfileCore`).
  type CoreState = {
    profileState: ProfileState,
    transportKind: TransportKind,
    hostFingerprintVerified: bool,
    tunnelCount: int,
    metadataConnOpen: bool,
    activeSessionIds: Set[SessionId],
    reportedActiveCount: int,
    appStarted: bool,
    pinnedFingerprint: Fingerprint,
    pendingFingerprint: Fingerprint,
  }

  type StepResult = { state: CoreState, effects: List[Effect] }

  // ===========================================================================
  // Constants (finite domains for simulation / bounded model checking)
  // ===========================================================================

  pure val NoFingerprint: Fingerprint = 0
  pure val SESSION_IDS: Set[SessionId] = Set(1, 2, 3)
  pure val FINGERPRINTS: Set[Fingerprint] = Set(1, 2)
  pure val TRANSPORT_KINDS: Set[TransportKind] = Set(Direct, SshTunnel)

  // ===========================================================================
  // Pure core (Sans-I/O) — this is what Rust implements
  // ===========================================================================

  pure def activeCount(sessions: Set[SessionId], metadataOpen: bool): int =
    sessions.size() + (if (metadataOpen) 1 else 0)

  /// Set insert / remove over the fixed SESSION_IDS domain. Same semantics as
  /// union/exclude, but keeps Apalache's symbolic sets at <= |SESSION_IDS| cells.
  /// Rust: BTreeSet::insert / BTreeSet::remove.
  pure def addSession(sessions: Set[SessionId], sid: SessionId): Set[SessionId] =
    SESSION_IDS.filter(x => x == sid or sessions.contains(x))

  pure def removeSession(sessions: Set[SessionId], sid: SessionId): Set[SessionId] =
    SESSION_IDS.filter(x => x != sid and sessions.contains(x))

  pure def initialCore: CoreState = {
    profileState: Disconnected,
    transportKind: Direct,
    hostFingerprintVerified: false,
    tunnelCount: 0,
    metadataConnOpen: false,
    activeSessionIds: Set(),
    reportedActiveCount: 0,
    appStarted: false,
    pinnedFingerprint: NoFingerprint,
    pendingFingerprint: NoFingerprint,
  }

  /// Input not legal in this state: state unchanged, no effects.
  pure def ignore(s: CoreState): StepResult = { state: s, effects: List() }

  /// Recompute the active-connection indicator and emit `ReportActiveCount`
  /// whenever it changes (always appended LAST in the effect list).
  pure def finish(s: CoreState, n: CoreState, effs: List[Effect]): StepResult = {
    val cnt = activeCount(n.activeSessionIds, n.metadataConnOpen)
    if (cnt != s.reportedActiveCount)
      { state: { ...n, reportedActiveCount: cnt }, effects: effs.append(ReportActiveCount(cnt)) }
    else
      { state: n, effects: effs }
  }

  /// Tunnel count after the profile's SSH connection is gone.
  pure def releaseTunnel(s: CoreState): int =
    if (s.transportKind == SshTunnel) s.tunnelCount - 1 else s.tunnelCount

  pure def stepAppStart(s: CoreState): StepResult =
    // Boot never connects anything (PRD: "Tidak ada koneksi otomatis saat aplikasi dibuka").
    if (not(s.appStarted)) finish(s, { ...s, appStarted: true }, List())
    else ignore(s)

  pure def stepConnectProfile(s: CoreState, kind: TransportKind): StepResult =
    if (s.appStarted and (s.profileState == Disconnected or s.profileState == Dropped))
      if (kind == Direct)
        // Direct: nothing to establish up-front; DB connections are opened lazily.
        finish(s, { ...s,
          profileState: Connected,
          transportKind: Direct,
          hostFingerprintVerified: false,
          pendingFingerprint: NoFingerprint,
        }, List())
      else
        finish(s, { ...s,
          profileState: ConnectingTunnel,
          transportKind: SshTunnel,
          hostFingerprintVerified: false,
          tunnelCount: s.tunnelCount + 1,
          pendingFingerprint: NoFingerprint,
        }, List(StartSshHandshake))
    else ignore(s)

  pure def stepReceiveHostKey(s: CoreState, fp: Fingerprint): StepResult =
    if (s.profileState == ConnectingTunnel and not(s.hostFingerprintVerified) and fp != NoFingerprint)
      if (s.pinnedFingerprint == NoFingerprint)
        // First connect: mandatory prompt.
        finish(s, { ...s,
          profileState: AwaitingHostFingerprint,
          pendingFingerprint: fp,
        }, List(PromptHostFingerprint(fp)))
      else if (s.pinnedFingerprint == fp)
        // Known host, fingerprint matches the pinned one: verified.
        finish(s, { ...s, hostFingerprintVerified: true }, List(ConfirmHostKey))
      else
        // Pinned fingerprint changed: hard failure, no bypass option.
        finish(s, { ...s,
          profileState: Disconnected,
          hostFingerprintVerified: false,
          tunnelCount: s.tunnelCount - 1,
          pendingFingerprint: NoFingerprint,
        }, List(AbortSshHandshake, NotifyHostKeyMismatch(fp)))
    else ignore(s)

  pure def stepAcceptHostKey(s: CoreState): StepResult =
    if (s.profileState == AwaitingHostFingerprint)
      finish(s, { ...s,
        profileState: ConnectingTunnel,
        hostFingerprintVerified: true,
        pinnedFingerprint: s.pendingFingerprint,
        pendingFingerprint: NoFingerprint,
      }, List(PinHostKey(s.pendingFingerprint), ConfirmHostKey))
    else ignore(s)

  pure def stepRejectHostKey(s: CoreState): StepResult =
    if (s.profileState == AwaitingHostFingerprint)
      finish(s, { ...s,
        profileState: Disconnected,
        hostFingerprintVerified: false,
        tunnelCount: s.tunnelCount - 1,
        pendingFingerprint: NoFingerprint,
      }, List(AbortSshHandshake))
    else ignore(s)

  pure def stepTunnelEstablished(s: CoreState): StepResult =
    // No bypass: an established-tunnel report without a verified host key is ignored.
    if (s.profileState == ConnectingTunnel and s.hostFingerprintVerified)
      finish(s, { ...s, profileState: Connected }, List())
    else ignore(s)

  pure def stepOpenMetadataConn(s: CoreState): StepResult =
    if (s.profileState == Connected and not(s.metadataConnOpen))
      finish(s, { ...s, metadataConnOpen: true }, List(OpenDbConnection(MetadataConn)))
    else ignore(s)

  pure def stepOpenTabSession(s: CoreState, sid: SessionId): StepResult =
    if (s.profileState == Connected and not(s.activeSessionIds.contains(sid)))
      finish(s, { ...s, activeSessionIds: addSession(s.activeSessionIds, sid) },
             List(OpenDbConnection(SessionConn(sid))))
    else ignore(s)

  pure def stepCloseTabSession(s: CoreState, sid: SessionId): StepResult =
    if (s.profileState == Connected and s.activeSessionIds.contains(sid))
      finish(s, { ...s, activeSessionIds: removeSession(s.activeSessionIds, sid) },
             List(CloseDbConnection(SessionConn(sid))))
    else ignore(s)

  pure def stepRequestDisconnect(s: CoreState): StepResult =
    if (s.profileState == Connected)
      if (s.activeSessionIds.size() > 0)
        // Tunnel/transport is never closed voluntarily while tab sessions are active.
        { state: s, effects: List(RejectDisconnect(s.activeSessionIds.size())) }
      else {
        val closeMeta = if (s.metadataConnOpen) List(CloseDbConnection(MetadataConn)) else List()
        val closeTunnel = if (s.transportKind == SshTunnel) List(CloseSshTunnel) else List()
        finish(s, { ...s, profileState: Closing, metadataConnOpen: false },
               closeMeta.concat(closeTunnel))
      }
    else if (s.profileState == ConnectingTunnel or s.profileState == AwaitingHostFingerprint)
      // Cancel an in-progress SSH connect (no sessions can exist yet).
      finish(s, { ...s,
        profileState: Disconnected,
        hostFingerprintVerified: false,
        tunnelCount: s.tunnelCount - 1,
        pendingFingerprint: NoFingerprint,
      }, List(AbortSshHandshake))
    else if (s.profileState == Dropped)
      // Acknowledge a dropped profile.
      finish(s, { ...s, profileState: Disconnected }, List())
    else ignore(s)

  pure def stepTeardownComplete(s: CoreState): StepResult =
    if (s.profileState == Closing)
      finish(s, { ...s,
        profileState: Disconnected,
        hostFingerprintVerified: false,
        tunnelCount: releaseTunnel(s),
      }, List())
    else ignore(s)

  pure def stepTunnelNetworkDrop(s: CoreState): StepResult =
    if (s.transportKind == SshTunnel and
        (s.profileState == ConnectingTunnel or
         s.profileState == AwaitingHostFingerprint or
         s.profileState == Connected))
      // Involuntary: every channel dies with the SSH connection. Sessions are
      // failed cleanly (Q1 `connectionLost`) and the profile lands in Dropped.
      finish(s, { ...s,
        profileState: Dropped,
        hostFingerprintVerified: false,
        tunnelCount: s.tunnelCount - 1,
        metadataConnOpen: false,
        activeSessionIds: Set(),
        pendingFingerprint: NoFingerprint,
      }, List(NotifyProfileDropped(s.activeSessionIds)))
    else ignore(s)

  /// THE Sans-I/O step function (Rust: `step`): step(state, Input) -> (NextState, Vec<Effect>).
  pure def stepCore(s: CoreState, inp: Input): StepResult =
    match inp {
      | NoInput => ignore(s)
      | AppStart => stepAppStart(s)
      | ConnectProfile(kind) => stepConnectProfile(s, kind)
      | ReceiveHostKey(fp) => stepReceiveHostKey(s, fp)
      | AcceptHostKey => stepAcceptHostKey(s)
      | RejectHostKey => stepRejectHostKey(s)
      | TunnelEstablished => stepTunnelEstablished(s)
      | OpenMetadataConn => stepOpenMetadataConn(s)
      | OpenTabSession(sid) => stepOpenTabSession(s, sid)
      | CloseTabSession(sid) => stepCloseTabSession(s, sid)
      | RequestDisconnectProfile => stepRequestDisconnect(s)
      | TunnelNetworkDrop => stepTunnelNetworkDrop(s)
      | TeardownComplete => stepTeardownComplete(s)
    }

  // ===========================================================================
  // State variables (one per CoreState field + trace bookkeeping)
  // ===========================================================================

  var profileState: ProfileState
  var transportKind: TransportKind
  var hostFingerprintVerified: bool
  var tunnelCount: int
  var metadataConnOpen: bool
  var activeSessionIds: Set[SessionId]
  var reportedActiveCount: int
  var appStarted: bool
  var pinnedFingerprint: Fingerprint
  var pendingFingerprint: Fingerprint

  /// Conformance bookkeeping.
  var lastInput: Input
  var lastEffects: List[Effect]
  /// Ghost (model-only): |activeSessionIds| in the pre-state of the last step.
  var prevActiveSessionCount: int

  val core: CoreState = {
    profileState: profileState,
    transportKind: transportKind,
    hostFingerprintVerified: hostFingerprintVerified,
    tunnelCount: tunnelCount,
    metadataConnOpen: metadataConnOpen,
    activeSessionIds: activeSessionIds,
    reportedActiveCount: reportedActiveCount,
    appStarted: appStarted,
    pinnedFingerprint: pinnedFingerprint,
    pendingFingerprint: pendingFingerprint,
  }

  action setCore(c: CoreState): bool = all {
    profileState' = c.profileState,
    transportKind' = c.transportKind,
    hostFingerprintVerified' = c.hostFingerprintVerified,
    tunnelCount' = c.tunnelCount,
    metadataConnOpen' = c.metadataConnOpen,
    activeSessionIds' = c.activeSessionIds,
    reportedActiveCount' = c.reportedActiveCount,
    appStarted' = c.appStarted,
    pinnedFingerprint' = c.pinnedFingerprint,
    pendingFingerprint' = c.pendingFingerprint,
  }

  /// Commit the pure result `r` of feeding `inp` into the core, and record both
  /// for ITF replay. Callers pass `r == stepCore(core, inp)`; each action calls
  /// the per-input handler directly (identical to the `stepCore` dispatch) so
  /// Apalache does not have to encode the full 13-way `match` in every action.
  /// `InvStepCoreDispatch` checks that both agree on every reachable state.
  action applyResult(inp: Input, r: StepResult): bool = all {
    setCore(r.state),
    lastInput' = inp,
    lastEffects' = r.effects,
    prevActiveSessionCount' = activeSessionIds.size(),
  }

  /// Feed one Input through the full pure dispatch `stepCore`.
  action applyInput(inp: Input): bool = applyResult(inp, stepCore(core, inp))

  // ===========================================================================
  // Init & actions
  // ===========================================================================

  action init = all {
    setCore(initialCore),
    lastInput' = NoInput,
    lastEffects' = List(),
    prevActiveSessionCount' = 0,
  }

  /// Boot is a lifecycle event that happens exactly once.
  action appStart = all { not(appStarted), applyResult(AppStart, stepAppStart(core)) }
  action connectProfile(kind: TransportKind): bool =
    applyResult(ConnectProfile(kind), stepConnectProfile(core, kind))
  action receiveHostKey(fp: Fingerprint): bool =
    applyResult(ReceiveHostKey(fp), stepReceiveHostKey(core, fp))
  action acceptHostKey = applyResult(AcceptHostKey, stepAcceptHostKey(core))
  action rejectHostKey = applyResult(RejectHostKey, stepRejectHostKey(core))
  action tunnelEstablished = applyResult(TunnelEstablished, stepTunnelEstablished(core))
  action openMetadataConn = applyResult(OpenMetadataConn, stepOpenMetadataConn(core))
  action openTabSession(sid: SessionId): bool =
    applyResult(OpenTabSession(sid), stepOpenTabSession(core, sid))
  action closeTabSession(sid: SessionId): bool =
    applyResult(CloseTabSession(sid), stepCloseTabSession(core, sid))
  action requestDisconnectProfile =
    applyResult(RequestDisconnectProfile, stepRequestDisconnect(core))
  action tunnelNetworkDrop = applyResult(TunnelNetworkDrop, stepTunnelNetworkDrop(core))
  action teardownComplete = applyResult(TeardownComplete, stepTeardownComplete(core))

  /// Any input may arrive at any time (stale / out-of-order inputs included);
  /// `step` must handle all of them.
  action step = any {
    appStart,
    nondet kind = oneOf(TRANSPORT_KINDS) connectProfile(kind),
    nondet fp = oneOf(FINGERPRINTS) receiveHostKey(fp),
    acceptHostKey,
    rejectHostKey,
    tunnelEstablished,
    openMetadataConn,
    nondet sid = oneOf(SESSION_IDS) openTabSession(sid),
    nondet sid = oneOf(SESSION_IDS) closeTabSession(sid),
    requestDisconnectProfile,
    tunnelNetworkDrop,
    teardownComplete,
  }


  // ===========================================================================
  // Helpers for invariants
  // ===========================================================================

  pure def hasEffect(effs: List[Effect], e: Effect): bool =
    effs.foldl(false, (acc, x) => acc or x == e)

  /// Effects that voluntarily tear down the shared SSH connection.
  pure def closesTunnelVoluntarily(effs: List[Effect]): bool =
    hasEffect(effs, CloseSshTunnel) or hasEffect(effs, AbortSshHandshake)

  val noResources: bool = and {
    tunnelCount == 0,
    activeSessionIds == Set(),
    not(metadataConnOpen),
  }

  // ===========================================================================
  // Mandatory invariants (PLAN.md §3.A Q3)
  // ===========================================================================

  /// 1. No auto-connect on startup: the initial state and the state right after
  ///    `appStart` are Disconnected with no tunnel, no sessions, no metadata conn,
  ///    and boot emits no effect. Disconnected is always resource-free.
  val InvNoAutoConnectOnStartup: bool = and {
    not(appStarted) implies and {
      profileState == Disconnected,
      noResources,
      lastEffects == List(),
    },
    lastInput == AppStart implies and {
      profileState == Disconnected,
      noResources,
      lastEffects == List(),
    },
    profileState == Disconnected implies noResources,
  }

  /// 2. While tab sessions are active the tunnel is never closed voluntarily:
  ///    - a step that voluntarily closes/aborts the SSH connection started with
  ///      zero active sessions;
  ///    - `requestDisconnectProfile` with active sessions is rejected and changes
  ///      nothing but emitting `RejectDisconnect(n)`;
  ///    - sessions only live on an established (shared) tunnel, so the
  ///      involuntary `tunnelNetworkDrop` clears them into `Dropped`.
  val InvNoCloseTunnelWithActiveSessions: bool = and {
    closesTunnelVoluntarily(lastEffects) implies
      (prevActiveSessionCount == 0 and activeSessionIds.size() == 0),
    (lastInput == RequestDisconnectProfile and prevActiveSessionCount > 0) implies and {
      profileState == Connected,
      activeSessionIds.size() == prevActiveSessionCount,
      lastEffects == List(RejectDisconnect(prevActiveSessionCount)),
    },
    activeSessionIds.size() > 0 implies and {
      profileState == Connected,
      transportKind == SshTunnel implies tunnelCount == 1,
    },
  }

  /// 3. One shared SSH connection per profile; Direct never owns a tunnel; all
  ///    sessions + metadata ride on the single tunnel (as channels).
  val InvSingleSharedTunnelPerProfile: bool = and {
    tunnelCount >= 0,
    tunnelCount <= 1,
    transportKind == Direct implies tunnelCount == 0,
    (transportKind == SshTunnel and
      (profileState == ConnectingTunnel or profileState == AwaitingHostFingerprint or
       profileState == Connected or profileState == Closing)) implies tunnelCount == 1,
    (transportKind == SshTunnel and
      (profileState == Disconnected or profileState == Dropped)) implies tunnelCount == 0,
  }

  /// 4. Mandatory host verification (no bypass): an SSH profile is Connected only
  ///    with a verified host key, and "verified" always means the presented key
  ///    equals a pinned (user-accepted) fingerprint.
  val InvMandatoryHostVerification: bool = and {
    (transportKind == SshTunnel and profileState == Connected) implies hostFingerprintVerified,
    hostFingerprintVerified implies and {
      transportKind == SshTunnel,
      pinnedFingerprint != NoFingerprint,
    },
    profileState == AwaitingHostFingerprint implies and {
      not(hostFingerprintVerified),
      pendingFingerprint != NoFingerprint,
    },
  }

  /// 5. The active-connection indicator is exact.
  val InvActiveCountAccurate: bool =
    reportedActiveCount == activeCount(activeSessionIds, metadataConnOpen)

  /// Model-consistency check (simulator): on every reachable state, the
  /// per-input handlers used by the actions agree with the `stepCore` dispatch
  /// for every input in the finite domain. So the traces are exactly what the
  /// Rust `step` must produce.
  val InvStepCoreDispatch: bool = and {
    stepCore(core, NoInput) == ignore(core),
    stepCore(core, AppStart) == stepAppStart(core),
    TRANSPORT_KINDS.forall(k => stepCore(core, ConnectProfile(k)) == stepConnectProfile(core, k)),
    FINGERPRINTS.forall(fp => stepCore(core, ReceiveHostKey(fp)) == stepReceiveHostKey(core, fp)),
    stepCore(core, AcceptHostKey) == stepAcceptHostKey(core),
    stepCore(core, RejectHostKey) == stepRejectHostKey(core),
    stepCore(core, TunnelEstablished) == stepTunnelEstablished(core),
    stepCore(core, OpenMetadataConn) == stepOpenMetadataConn(core),
    SESSION_IDS.forall(sid => stepCore(core, OpenTabSession(sid)) == stepOpenTabSession(core, sid)),
    SESSION_IDS.forall(sid => stepCore(core, CloseTabSession(sid)) == stepCloseTabSession(core, sid)),
    stepCore(core, RequestDisconnectProfile) == stepRequestDisconnect(core),
    stepCore(core, TunnelNetworkDrop) == stepTunnelNetworkDrop(core),
    stepCore(core, TeardownComplete) == stepTeardownComplete(core),
  }

  val InvAll: bool = and {
    InvNoAutoConnectOnStartup,
    InvNoCloseTunnelWithActiveSessions,
    InvSingleSharedTunnelPerProfile,
    InvMandatoryHostVerification,
    InvActiveCountAccurate,
  }

  // ===========================================================================
  // Witness tests (deterministic): prove the paths are reachable, i.e. the
  // invariants above are not vacuously true.
  //
  // Style (keeps exported ITF traces replayable 1 state = 1 Input, no stutter
  // states): each `.then(all { assert(P), act })` asserts P on the state reached
  // by the PREVIOUS step, then performs `act`. The post-state of the final step
  // is asserted through the pure core: `after(inp)` = stepCore(core, inp).
  // Every test ends with `.expect(InvAll)`: Quint 0.25.1 omits the last recorded
  // state from `quint test --out-itf` traces, and this final check absorbs that,
  // so the exported trace keeps every Input step (and no stutter state).
  // ===========================================================================

  /// Pure result of feeding `inp` into the current core state.
  def after(inp: Input): StepResult = stepCore(core, inp)

  /// appStart -> connect(Direct) -> metadata -> tab 1 -> close tab 1 -> disconnect -> teardown
  run directProfileTest =
    init
      .then(all {
        assert(InvAll and profileState == Disconnected and noResources and lastEffects == List()),
        appStart,
      })
      .then(all {
        assert(InvAll and profileState == Disconnected and noResources and lastEffects == List()),
        connectProfile(Direct),
      })
      .then(all {
        assert(InvAll and profileState == Connected and transportKind == Direct and
               tunnelCount == 0 and lastEffects == List()),
        openMetadataConn,
      })
      .then(all {
        assert(InvAll and metadataConnOpen and reportedActiveCount == 1 and
               lastEffects == List(OpenDbConnection(MetadataConn), ReportActiveCount(1))),
        openTabSession(1),
      })
      .then(all {
        assert(InvAll and activeSessionIds == Set(1) and reportedActiveCount == 2 and
               lastEffects == List(OpenDbConnection(SessionConn(1)), ReportActiveCount(2))),
        closeTabSession(1),
      })
      .then(all {
        assert(InvAll and activeSessionIds == Set() and reportedActiveCount == 1 and
               lastEffects == List(CloseDbConnection(SessionConn(1)), ReportActiveCount(1))),
        requestDisconnectProfile,
      })
      .then(all {
        assert(InvAll and profileState == Closing and not(metadataConnOpen) and tunnelCount == 0 and
               lastEffects == List(CloseDbConnection(MetadataConn), ReportActiveCount(0))),
        assert(after(TeardownComplete).state.profileState == Disconnected and
               after(TeardownComplete).state.tunnelCount == 0 and
               after(TeardownComplete).state.reportedActiveCount == 0 and
               after(TeardownComplete).effects == List()),
        teardownComplete,
      })
      .expect(InvAll)

  /// SSH: one shared tunnel, disconnect blocked while tab sessions are active.
  run sshSharedTunnelGuardTest =
    init
      .then(appStart)
      .then(connectProfile(SshTunnel))
      .then(all {
        assert(InvAll and profileState == ConnectingTunnel and tunnelCount == 1 and
               lastEffects == List(StartSshHandshake)),
        receiveHostKey(1),
      })
      .then(all {
        assert(InvAll and profileState == AwaitingHostFingerprint and pendingFingerprint == 1 and
               not(hostFingerprintVerified) and lastEffects == List(PromptHostFingerprint(1))),
        acceptHostKey,
      })
      .then(all {
        assert(InvAll and profileState == ConnectingTunnel and hostFingerprintVerified and
               pinnedFingerprint == 1 and lastEffects == List(PinHostKey(1), ConfirmHostKey)),
        tunnelEstablished,
      })
      .then(all {
        assert(InvAll and profileState == Connected and tunnelCount == 1),
        openMetadataConn,
      })
      .then(openTabSession(1))
      .then(openTabSession(2))
      .then(all {
        assert(InvAll and activeSessionIds == Set(1, 2) and reportedActiveCount == 3 and
               tunnelCount == 1),
        requestDisconnectProfile,
      })
      .then(all {
        // Blocked: nothing closed, sessions and tunnel intact.
        assert(InvAll and profileState == Connected and tunnelCount == 1 and
               activeSessionIds == Set(1, 2) and metadataConnOpen and
               lastEffects == List(RejectDisconnect(2))),
        closeTabSession(1),
      })
      .then(all {
        assert(InvAll and activeSessionIds == Set(2) and tunnelCount == 1 and
               lastEffects == List(CloseDbConnection(SessionConn(1)), ReportActiveCount(2))),
        requestDisconnectProfile,
      })
      .then(all {
        assert(InvAll and profileState == Connected and lastEffects == List(RejectDisconnect(1))),
        closeTabSession(2),
      })
      .then(all {
        assert(InvAll and activeSessionIds == Set() and reportedActiveCount == 1 and tunnelCount == 1),
        requestDisconnectProfile,
      })
      .then(all {
        // Succeeds: metadata conn + shared tunnel closed, no session left.
        assert(InvAll and profileState == Closing and
               lastEffects == List(CloseDbConnection(MetadataConn), CloseSshTunnel, ReportActiveCount(0))),
        assert(after(TeardownComplete).state.profileState == Disconnected and
               after(TeardownComplete).state.tunnelCount == 0 and
               not(after(TeardownComplete).state.hostFingerprintVerified)),
        teardownComplete,
      })
      .expect(InvAll)

  /// SSH: user rejects the fingerprint -> Disconnected, no tunnel, not verified.
  run hostFingerprintRejectTest =
    init
      .then(appStart)
      .then(connectProfile(SshTunnel))
      .then(receiveHostKey(1))
      .then(all {
        assert(InvAll and profileState == AwaitingHostFingerprint and tunnelCount == 1),
        rejectHostKey,
      })
      .then(all {
        assert(InvAll and profileState == Disconnected and tunnelCount == 0 and
               not(hostFingerprintVerified) and pinnedFingerprint == NoFingerprint and
               lastEffects == List(AbortSshHandshake)),
        // A stale "tunnel established" after the reject is ignored (no bypass).
        assert(after(TunnelEstablished).state == core and after(TunnelEstablished).effects == List()),
        tunnelEstablished,
      })
      .expect(InvAll)

  /// Unverified tunnel report is ignored, before and during the prompt (no bypass).
  run noBypassTest =
    init
      .then(appStart)
      .then(connectProfile(SshTunnel))
      .then(tunnelEstablished)
      .then(all {
        assert(InvAll and profileState == ConnectingTunnel and lastEffects == List()),
        receiveHostKey(2),
      })
      .then(all {
        assert(after(TunnelEstablished).state == core and after(TunnelEstablished).effects == List()),
        tunnelEstablished,
      })
      .expect(InvAll)

  /// Involuntary drop with active sessions -> Dropped; reconnect to a known host
  /// (pinned key, no prompt); later a changed key is a hard failure.
  run tunnelDropAndPinnedHostTest =
    init
      .then(appStart)
      .then(connectProfile(SshTunnel))
      .then(receiveHostKey(1))
      .then(acceptHostKey)
      .then(tunnelEstablished)
      .then(openMetadataConn)
      .then(openTabSession(3))
      .then(tunnelNetworkDrop)
      .then(all {
        assert(InvAll and profileState == Dropped and noResources and reportedActiveCount == 0 and
               lastEffects == List(NotifyProfileDropped(Set(3)), ReportActiveCount(0))),
        connectProfile(SshTunnel),
      })
      .then(receiveHostKey(1))
      .then(all {
        assert(InvAll and profileState == ConnectingTunnel and hostFingerprintVerified and
               lastEffects == List(ConfirmHostKey)),
        tunnelEstablished,
      })
      .then(all {
        assert(InvAll and profileState == Connected),
        requestDisconnectProfile,
      })
      .then(teardownComplete)
      .then(connectProfile(SshTunnel))
      .then(all {
        assert(after(ReceiveHostKey(2)).state.profileState == Disconnected and
               after(ReceiveHostKey(2)).state.tunnelCount == 0 and
               after(ReceiveHostKey(2)).effects == List(AbortSshHandshake, NotifyHostKeyMismatch(2))),
        receiveHostKey(2),
      })
      .expect(InvAll)

  /// Connecting again while a tunnel exists never opens a second tunnel.
  run singleTunnelTest =
    init
      .then(appStart)
      .then(connectProfile(SshTunnel))
      .then(all {
        assert(after(ConnectProfile(SshTunnel)).state == core and
               after(ConnectProfile(SshTunnel)).effects == List()),
        connectProfile(SshTunnel),
      })
      .then(all {
        assert(InvAll and tunnelCount == 1),
        assert(after(ConnectProfile(Direct)).state == core and
               after(ConnectProfile(Direct)).effects == List()),
        connectProfile(Direct),
      })
      .expect(InvAll)

  /// Before appStart nothing can connect.
  run noConnectBeforeBootTest =
    init
      .then(all {
        assert(after(ConnectProfile(Direct)).state == core and
               after(ConnectProfile(Direct)).effects == List()),
        connectProfile(Direct),
      })
      .expect(InvAll)
}
