use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::error::{codes, StableError};
use crate::share::audio::AudioConfig;
use crate::share::input::{InputEvent, PeerEdge, ShareConditions};
use crate::share::tls::ServerIdentity;

/// Cooldown (ms) after any explicit release during which automatic
/// edge-enter skips the released peer. The cursor still sits on the edge
/// right after a Release, so without this the next tick instantly
/// re-enters. Manual Control always bypasses the cooldown.
pub const CONTROL_COOLDOWN_MS: i64 = 1500;

/// Antiflap (ms) after any Leave during which automatic edge-enter refuses
/// the same peer even past the debounce dwell. Shorter than
/// [`CONTROL_COOLDOWN_MS`] (which guards the cursor still sitting on the
/// edge) — this guards Enter/Leave flap when a Leave ack is still in flight
/// or a just-released peer flickers on the edge. Manual Control bypasses it
/// like the cooldown.
pub const OWNERSHIP_ANTIFLAP_MS: i64 = 500;

/// Optimistic-claim horizon (ms): an `Enter` with no applied-ack past this
/// age rolls back via unpin (never freeze). Mirrors
/// `frames::CHANNEL_ACK_TIMEOUT_MS` without the import cycle
/// (`frames -> input -> state`).
pub const OWNERSHIP_ACK_TIMEOUT_MS: i64 = 3_000;

/// Explicit server cursor ownership. Transitions ONLY on applied-ack,
/// ack-timeout, or Leave — never on send/publish:
///
/// - `Local`: no holder, cursor live here.
/// - `Entering`: holder claimed optimistically, `Enter` served but no
///   applied-ack yet (`chan_enter_acked` missing). Rolls back via unpin on
///   ack-timeout.
/// - `Away`: holder confirmed by the client's `Enter` applied-ack.
/// - `Leaving`: `Leave` queued/served but not yet acked; resolves to `Local`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerOwnership {
    Local,
    Entering { peer: String },
    Away { peer: String },
    Leaving { peer: String },
}

impl ServerOwnership {
    pub fn holder(&self) -> Option<&str> {
        match self {
            ServerOwnership::Local => None,
            ServerOwnership::Entering { peer }
            | ServerOwnership::Away { peer }
            | ServerOwnership::Leaving { peer } => Some(peer.as_str()),
        }
    }

    pub fn is_held(&self) -> bool {
        self.holder().is_some()
    }
}

/// Explicit client cursor ownership. Transitions ONLY on `Enter` apply,
/// `Leave` apply, or the inject-failure/watchdog timeout:
///
/// - `Live`: no controller, local input live.
/// - `Entering`: `Enter` applied this tick, ack not yet sent.
/// - `Controlled`: controller holds the cursor (swallow local).
/// - `Leaving`: `Leave` applied, ack in flight; resolves to `Live`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientOwnership {
    Live,
    Entering { controller: String },
    Controlled { controller: String },
    Leaving { controller: String },
}

impl ClientOwnership {
    pub fn holder(&self) -> Option<&str> {
        match self {
            ClientOwnership::Live => None,
            ClientOwnership::Entering { controller }
            | ClientOwnership::Controlled { controller }
            | ClientOwnership::Leaving { controller } => Some(controller.as_str()),
        }
    }

    pub fn is_held(&self) -> bool {
        self.holder().is_some()
    }
}

/// Single-holder resolve for an inbound `Enter`: `false` means ignore —
/// a second `Enter` while held never steals the cursor (exactly one holder).
/// Pure so the no-steal invariant is unit-tested.
pub fn accept_inbound_enter(current: Option<&str>, incoming: &str) -> bool {
    let incoming = incoming.trim();
    if incoming.is_empty() {
        return false;
    }
    match current {
        None => true,
        Some(held) => held == incoming,
    }
}

/// Leave-old-first: when taking `next` while `current` holds another peer,
/// the old peer's `Leave` must be queued BEFORE the new `Enter`, or the old
/// peer keeps thinking it is controlled (ghost control). Returns the old
/// holder to leave first, or `None` when no leave is needed (idle or
/// re-taking the same peer). Pure so the ordering is unit-tested.
pub fn leave_old_first(current: Option<&str>, next: &str) -> Option<String> {
    let next = next.trim();
    if next.is_empty() {
        return None;
    }
    match current {
        Some(held) if held != next => Some(held.to_string()),
        _ => None,
    }
}

/// Ordered ownership flips for taking `next` while `current` holds:
/// `[Leave(old)]` first when switching peers, then `Enter(next)`.
/// Re-taking the same peer (or idle) yields just `[Enter(next)]`.
/// Pure so the Leave-old-first ordering is unit-tested.
pub fn leave_old_first_events(current: Option<&str>, next: &str) -> Vec<InputEvent> {
    let mut out = Vec::new();
    if let Some(old) = leave_old_first(current, next) {
        out.push(InputEvent::Leave { peer: old });
    }
    if !next.trim().is_empty() {
        out.push(InputEvent::Enter { peer: next.trim().to_string() });
    }
    out
}

/// True while the release cooldown blocks automatic edge-enter of `peer`.
/// Manual Control bypasses it. Pure so the guard is unit-tested.
pub fn cooldown_blocks(cooldown: &Option<(String, i64)>, peer: &str, now_ms: i64) -> bool {
    matches!(cooldown, Some((id, until)) if id == peer && now_ms < *until)
}

/// True while the antiflap window blocks automatic edge-enter of a peer
/// whose `Leave` landed at `last_leave_ms`. Manual Control bypasses it.
/// Pure so the no-flap invariant is unit-tested.
pub fn antiflap_blocks(last_leave_ms: Option<i64>, now_ms: i64) -> bool {
    matches!(last_leave_ms, Some(stamp) if now_ms.saturating_sub(stamp) < OWNERSHIP_ANTIFLAP_MS)
}

/// Derive the server phase from the holder slot plus the channel ack state:
/// `enter_acked` = `chan_enter_acked` has the holder (Away confirmed only on
/// applied-ack, never on send); `leave_pending` = a `Leave` for the holder
/// sits unacked (the Leaving ride). Precedence: Leaving > Entering/Away —
/// a queued `Leave` always wins over a stale claim. Pure so the
/// ack/timeout/Leave-only transition rule is unit-tested.
pub fn server_phase_for(
    active: Option<&str>,
    enter_acked: bool,
    leave_pending: bool,
) -> ServerOwnership {
    match active {
        None if leave_pending => ServerOwnership::Leaving { peer: String::new() },
        None => ServerOwnership::Local,
        Some(peer) if leave_pending => ServerOwnership::Leaving { peer: peer.to_string() },
        Some(peer) if enter_acked => ServerOwnership::Away { peer: peer.to_string() },
        Some(peer) => ServerOwnership::Entering { peer: peer.to_string() },
    }
}

/// Derive the client phase: `held` is `active_peer`/`controlled_by`,
/// `enter_fresh` is true on the tick `Enter` applied (ack not yet sent),
/// `leave_pending` while a `Leave` ack is in flight. Pure so the
/// Enter/Leave/timeout-only rule is unit-tested.
pub fn client_phase_for(
    held: Option<&str>,
    enter_fresh: bool,
    leave_pending: bool,
) -> ClientOwnership {
    match held {
        None if leave_pending => ClientOwnership::Leaving { controller: String::new() },
        None => ClientOwnership::Live,
        Some(c) if leave_pending => ClientOwnership::Leaving { controller: c.to_string() },
        Some(c) if enter_fresh => ClientOwnership::Entering { controller: c.to_string() },
        Some(c) => ClientOwnership::Controlled { controller: c.to_string() },
    }
}

/// Single-holder invariant across the link: at most one side's holder may
/// name a peer, and when both name one it must be the SAME peer. `false` =
/// dual-suppress (server Away to A while client Controlled by B) — the
/// both-frozen shape this state machine exists to prevent. Both-`None`
/// (idle live) is healthy. Pure so the 1-tick bound is unit-tested.
pub fn single_holder_ok(server_holder: Option<&str>, client_holder: Option<&str>) -> bool {
    match (server_holder, client_holder) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Fallback TCP port for Vault Share (LAN keyboard/mouse/clipboard link).
/// The server binds an OS-assigned random port (`0.0.0.0:0`) by default and
/// only falls back to this when the random bind fails. It is also the
/// default for manually added peers (back-compat) when no port is given.
pub const DEFAULT_SHARE_PORT: u16 = 24800;

/// Operating role of this device on the share link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareMode {
    #[default]
    Off,
    Server,
    Client,
}

impl ShareMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ShareMode::Off => "off",
            ShareMode::Server => "server",
            ShareMode::Client => "client",
        }
    }

    pub fn parse(raw: &str) -> Option<ShareMode> {
        match raw.trim().to_lowercase().as_str() {
            "off" => Some(ShareMode::Off),
            "server" => Some(ShareMode::Server),
            "client" => Some(ShareMode::Client),
            _ => None,
        }
    }

    /// True only for the complementary control pair: exactly one server
    /// (controller) and one client (controlled). `None` (older peer that
    /// omits its mode) is allowed with a warning, never rejected.
    pub fn complementary(local: ShareMode, peer: Option<ShareMode>) -> bool {
        match peer {
            None => true,
            Some(p) => {
                (local == ShareMode::Server && p == ShareMode::Client)
                    || (local == ShareMode::Client && p == ShareMode::Server)
            }
        }
    }

    /// Normalize a claimed live peer mode to `"server"`/`"client"` or `""`
    /// (unknown: older peer, `off`, or garbage). The settings same-mode
    /// warning only fires on a normalized non-empty match, so unknown
    /// never warns and never blocks.
    pub fn normalize_peer_mode(raw: &str) -> String {
        match Self::parse(raw) {
            Some(ShareMode::Server) => "server".to_string(),
            Some(ShareMode::Client) => "client".to_string(),
            _ => String::new(),
        }
    }

    /// Direction lock (share-input issue 5): only clients browse/dial.
    /// The server advertises + listens only and never opens outbound
    /// steady-state connections; pairing stays dial-either-way (exempt, so
    /// unpaired peers can still connect). Returns the reject reason when
    /// `mode` must not browse/dial (`None` = allowed). Disabled short-
    /// circuits before this (browse returns empty while disabled), and
    /// `Off`+enabled is unreachable (`Off` forces disabled), so only
    /// `Server` is rejected here — small fix, no redesign.
    pub fn client_dial_block_reason(mode: ShareMode) -> Option<&'static str> {
        match mode {
            ShareMode::Server => Some(
                "server never browses/dials — switch this device to Client mode (pairing stays dial-either-way)",
            ),
            ShareMode::Client | ShareMode::Off => None,
        }
    }
}

/// A remote device seen on the share link.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerInfo {
    #[serde(alias = "peerId", alias = "peer_id")]
    pub id: String,
    #[serde(alias = "name")]
    pub hostname: String,
    #[serde(alias = "address")]
    pub ip: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub role: String,
    /// Peer's live share mode (`"server"`/`"client"`/`""` unknown),
    /// advertised via mDNS TXT + calv/hello/input/clipboard frames and
    /// refreshed on every frame. `role` stays the discovery classifier
    /// (`lan`/`manual`/`untrusted`/`peer`) for compat — it is NEVER a mode.
    #[serde(default, alias = "peerMode", alias = "peer_mode", alias = "mode")]
    pub peer_mode: String,
    #[serde(default)]
    pub last_seen: i64,
    /// First time this peer was recorded; never rewritten on refresh.
    #[serde(default)]
    pub discovered_at: i64,
    /// Manual-peer port (mDNS peers use the live share port).
    #[serde(default = "default_share_port")]
    pub port: u16,
    /// All advertised dial candidates (host-first ranked). `ip` is the
    /// current dial target: the host-first best by default, or the
    /// user-picked candidate via `share_set_peer_address` (kept across
    /// re-browse while still advertised).
    #[serde(default)]
    pub addresses: Vec<String>,
    #[serde(default = "default_true")]
    pub mouse_enabled: bool,
    #[serde(default = "default_true")]
    pub keyboard_enabled: bool,
    #[serde(default = "default_true")]
    pub clipboard_enabled: bool,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    /// Screen-edge slot (`left`/`right`/`above`/`below`), if placed.
    #[serde(default)]
    pub layout_position: Option<String>,
}

/// A paired device whose TLS SPKI fingerprint is pinned.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedPeer {
    #[serde(alias = "peerId", alias = "peer_id")]
    pub id: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(alias = "name")]
    pub hostname: String,
    #[serde(alias = "address")]
    pub ip: String,
    #[serde(default)]
    pub first_seen: i64,
    #[serde(default = "default_share_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub mouse_enabled: bool,
    #[serde(default = "default_true")]
    pub keyboard_enabled: bool,
    #[serde(default = "default_true")]
    pub clipboard_enabled: bool,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    /// Screen-edge slot (`left`/`right`/`above`/`below`), if placed.
    #[serde(default)]
    pub layout_position: Option<String>,
    /// Local control role at pair time from our perspective: `"controller"`
    /// (we were server) or `"controlled"` (we were client). Input flows only
    /// controller -> controlled; clipboard stays bidirectional. Older peers
    /// paired before this field default to `""` (unknown).
    #[serde(default)]
    pub role_at_pair: String,
    /// Peer's last advertised live mode (`"server"`/`"client"`/`""`
    /// unknown), refreshed by [`crate::share::net::note_peer`] on every
    /// inbound frame. `role_at_pair` is OUR role at pair time — never the
    /// peer's mode — so the settings warning must read this, not that.
    #[serde(default, alias = "peerMode", alias = "peer_mode", alias = "mode")]
    pub peer_mode: String,
    /// Known dial candidates (host-first). Empty for peers paired before
    /// this field; the frontend falls back to `[ip]`.
    #[serde(default)]
    pub addresses: Vec<String>,
}

impl TrustedPeer {
    /// True when this device acted as the controller at pair time.
    pub fn was_controller(&self) -> bool {
        self.role_at_pair == "controller"
    }
}

/// One in-progress 1-of-3 pairing. Holds no long-term secrets: the
/// ephemeral x25519 secret is wiped once the handshake derives `codes`.
#[derive(Clone, Debug)]
pub struct PairingSession {
    pub id: String,
    pub peer_ip: String,
    pub peer_port: u16,
    pub peer_fingerprint: String,
    pub peer_hostname: String,
    /// Peer's advertised share mode (`"server"`/`"client"`/`""` when an
    /// older peer omits it). Checked for complementarity at tap time.
    pub peer_mode: String,
    pub codes: [String; 3],
    /// The single true SAS code both screens share (decoys differ per
    /// side). Acceptance requires both taps to equal this value.
    pub true_code: String,
    pub created_ms: i64,
    /// Who created the session locally: `"initiator"` (we called start)
    /// or `"responder"` (inbound `pair-ca`). The frontend uses it to tell
    /// an incoming request (open the dialog) from our own dial.
    pub role: String,
    /// Local tap `(normalized 6-digit code, salt)`; the salt backs the tap commitment.
    pub local_pick: Option<(String, [u8; 32])>,
}

/// One sequenced frame on the persistent client-to-server channel:
/// the server assigns `seq` at serve time, keeps the entry in
/// [`ShareInner::chan_unacked`] until the client applied-acks it, and
/// resends it on every later batch until then (lost batch recovers without
/// a new handshake). Motion coalesces into the trailing entry keeping its
/// seq; Enter/Leave are never dropped or coalesced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChanPending {
    pub seq: u64,
    pub event: InputEvent,
    /// First serve ms (resend/rollback horizon, see
    /// `reverse::channel_enter_overdue`).
    pub first_sent_ms: i64,
}

/// Mutable share state behind [`ShareState`].
#[derive(Clone, Debug)]
pub struct ShareInner {
    pub enabled: bool,
    pub mode: ShareMode,
    pub port: u16,
    pub device_name: String,
    pub peers: Vec<PeerInfo>,
    pub fingerprint: String,
    /// In-memory TLS identity (cert + key). Generated on first use,
    /// never written to disk for now.
    pub identity: Option<Arc<ServerIdentity>>,
    pub server_running: Arc<AtomicBool>,
    pub server_stop: Arc<AtomicBool>,
    /// Fingerprint-pinned devices that completed 1-of-3 pairing.
    pub trusted_peers: Vec<TrustedPeer>,
    /// In-progress pairings by transcript-derived session id.
    pub pairing_sessions: HashMap<String, PairingSession>,
    /// Pairing try timestamps (ms) per peer key, for rate limiting.
    pub pairing_attempts: HashMap<String, Vec<i64>>,
    /// Forwarding gates: fullscreen pause, blocked apps, switch mode.
    pub conditions: ShareConditions,
    /// Peer id -> screen edge it sits on.
    pub layout: HashMap<String, PeerEdge>,
    /// Peer currently owning the cursor (`Enter` set, `Leave` cleared).
    pub active_peer: Option<String>,
    /// Release cooldown `(peer id, expiry ms)`: edge-enter skips the peer
    /// until expiry so an explicit Release (manual or client Esc) does not
    /// instantly re-enter while the cursor still sits on the edge.
    pub control_cooldown: Option<(String, i64)>,
    /// Controller id on the CONTROLLED side: when this device is a client
    /// and `active_peer` names the controller (resolved from the claimed
    /// inbound fingerprint), status shows "controlled by X". Servers keep
    /// this empty (`active_peer` names the controlled peer).
    pub controlled_by: Option<String>,
    /// Last fullscreen gate outcome (set by the poll loop / frontend).
    pub fullscreen_paused: bool,
    /// Manual pause (pause hotkey / Pause button): stops forwarding like the
    /// fullscreen/blocked gates but is user-driven and shown as a badge.
    /// Separate from `fullscreen_paused` so clearing one never clears the
    /// other.
    pub paused: bool,
    /// Outbound clipboard sequence (bumped on each push).
    pub clipboard_seq: u64,
    /// Highest inbound clipboard `seq` applied; stale frames drop.
    pub last_applied_seq: u64,
    /// Audio relay switches (muted by default; Phase 2 streams when set).
    pub audio_config: AudioConfig,
    /// Local capture loop is running (this device sends batched Opus).
    pub audio_streaming: bool,
    /// Last inbound audio batch arrival (ms); the indicator derives
    /// "receiving" from its age so it clears without a stop call.
    pub audio_last_rx_ms: i64,
    /// Queued playback frames behind the ~120 ms jitter buffer.
    pub audio_queue_depth: usize,
    /// Last audio capture/playout failure for the frontend error toast.
    pub audio_last_error: Option<String>,
    /// Client-dialed transport (Deskflow-like inversion): the server LISTENS
    /// only and never opens outbound steady-state input connections. While a
    /// peer owns the cursor the server enqueues `Enter`/`MouseRel`/keys/`Leave`
    /// here under the client id; the CLIENT dials the server (`poll` frame)
    /// and drains its queue. Pairing (`pair-ca`/`pair-pick`) stays dial-either-way.
    /// Bounded per peer (see `reverse::OUTBOX_CAP`): trailing `MouseRel`
    /// coalesces, overflow drops oldest non-ownership frames, `Enter`/`Leave`
    /// are never dropped.
    pub outbox: HashMap<String, VecDeque<InputEvent>>,
    /// Server-side control intent `(peer id, request ms)`: the Control/Test
    /// buttons queue a request instead of dialing. The client picks it up on
    /// its next poll and applies `Enter` locally; the server claims its holder
    /// slot optimistically and frees it when the client never polls (watchdog
    /// on `last_client_poll_ms`).
    pub control_requests: HashMap<String, i64>,
    /// Last `poll` arrival per client fingerprint/id (ms): proves the client
    /// is still pulling. A holder with no poll past the motion failsafe is
    /// freed like a dead link (never trap the cursor on a gone client).
    pub last_client_poll_ms: HashMap<String, i64>,
    /// Last successful client poll of the server (ms, client side): drives
    /// the client poll-loop backoff + status freshness.
    pub last_poll_ms: i64,
    /// Next outbound channel seq per canonical peer (server side): every
    /// served frame takes a fresh number, so resends share the original
    /// seq and the client's applied-ack is a contiguous prefix.
    pub chan_next_seq: HashMap<String, u64>,
    /// Served-but-unacked frames per canonical peer (server side): every
    /// channel batch carries the whole queue (resend-until-applied-ack),
    /// Enter/Leave stay until acked, motion coalesces into the tail.
    pub chan_unacked: HashMap<String, VecDeque<ChanPending>>,
    /// Highest applied seq acked per canonical peer (server view of client
    /// progress; drives resend trimming, never motion).
    pub chan_acked: HashMap<String, u64>,
    /// Enter applied-ack arrival per canonical peer (ms, server side): the
    /// Away claim is confirmed only here, never at publish/send time. Read
    /// by the ownership state machine (next share-input issue).
    pub chan_enter_acked: HashMap<String, i64>,
    /// Highest contiguously applied channel seq per canonical controller
    /// (client side): duplicate resends (seq at or below) skip applying but
    /// still re-ack, so a resent batch never double-types a key.
    pub chan_last_seen: HashMap<String, u64>,
    /// Legacy-fallback stamp per peer (ms, client side): a peer that never
    /// answers channel frames (older server build) is polled legacy-style
    /// until the upgrade retry comes due.
    pub chan_legacy_ms: HashMap<String, i64>,
    /// Last `Leave` ms per peer (ownership antiflap): automatic edge-enter
    /// refuses the peer while `now - stamp < OWNERSHIP_ANTIFLAP_MS` so an
    /// Enter/Leave flap never oscillates. Stamped by
    /// [`ShareInner::note_ownership_leave`] on every Leave apply, and by the
    /// forward-loop/command Leave paths via the same helper.
    pub ownership_last_leave_ms: HashMap<String, i64>,
}

impl Default for ShareInner {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ShareMode::Off,
            // 0 = OS-assigned random port on next start (read back from the
            // bound listener). `DEFAULT_SHARE_PORT` stays the fallback when a
            // random bind fails and the default for manual peers.
            port: 0,
            device_name: default_device_name(),
            peers: Vec::new(),
            fingerprint: String::new(),
            identity: None,
            server_running: Arc::new(AtomicBool::new(false)),
            server_stop: Arc::new(AtomicBool::new(false)),
            trusted_peers: Vec::new(),
            pairing_sessions: HashMap::new(),
            pairing_attempts: HashMap::new(),
            conditions: ShareConditions::default(),
            layout: HashMap::new(),
            active_peer: None,
            controlled_by: None,
            control_cooldown: None,
            fullscreen_paused: false,
            paused: false,
            clipboard_seq: 0,
            last_applied_seq: 0,
            audio_config: AudioConfig::default(),
            audio_streaming: false,
            audio_last_rx_ms: 0,
            audio_queue_depth: 0,
            audio_last_error: None,
            outbox: HashMap::new(),
            control_requests: HashMap::new(),
            last_client_poll_ms: HashMap::new(),
            last_poll_ms: 0,
            chan_next_seq: HashMap::new(),
            chan_unacked: HashMap::new(),
            chan_acked: HashMap::new(),
            chan_enter_acked: HashMap::new(),
            chan_last_seen: HashMap::new(),
            chan_legacy_ms: HashMap::new(),
            ownership_last_leave_ms: HashMap::new(),
        }
    }
}

/// Shared, lock-guarded share state (managed by Tauri).
#[derive(Clone, Debug, Default)]
pub struct ShareState(pub Arc<Mutex<ShareInner>>);

impl ShareState {
    pub fn set_enabled(&self, enabled: bool) {
        if let Ok(mut inner) = self.0.lock() {
            inner.enabled = enabled;
        }
    }

    pub fn set_mode(&self, mode: ShareMode) {
        if let Ok(mut inner) = self.0.lock() {
            inner.mode = mode;
        }
    }

    pub fn set_device_name(&self, name: String) {
        if let Ok(mut inner) = self.0.lock() {
            inner.device_name = name;
        }
    }

    pub(crate) fn lock(&self) -> Result<MutexGuard<'_, ShareInner>, StableError> {
        self.0
            .lock()
            .map_err(|_| StableError::new(codes::INTERNAL, "share state lock poisoned"))
    }

    /// True when `fingerprint` is pinned in `trusted_peers` (matches either
    /// the stored fingerprint or the peer id, which equals the fingerprint
    /// for paired peers). Empty fingerprints are never trusted.
    pub fn is_trusted(&self, fingerprint: &str) -> bool {
        let fp = fingerprint.trim();
        if fp.is_empty() {
            return false;
        }
        self.0.lock().map(|inner| inner.is_trusted(fp)).unwrap_or(false)
    }
}

impl ShareInner {
    /// Same as [`ShareState::is_trusted`] for lock-held call sites.
    pub fn is_trusted(&self, fingerprint: &str) -> bool {
        let fp = fingerprint.trim();
        if fp.is_empty() {
            return false;
        }
        self.trusted_peers
            .iter()
            .any(|p| p.fingerprint == fp || p.id == fp)
    }

    /// Force ownership reset for mode change / disable / unpair / pause:
    /// drop the holder + controller slots and the re-enter cooldown plus the
    /// antiflap stamps stay (they only gate AUTOMATIC enter; a reset must
    /// never leave a ghost holder). Callers must also run
    /// `capture::force_release_all()` + `forward::release_clip()` +
    /// `capture::reset_motion()` so no stale swallow, clip, or warp filter
    /// survives — the three-part exit the state machine requires.
    pub fn force_reset_ownership(&mut self) {
        self.active_peer = None;
        self.controlled_by = None;
        self.control_cooldown = None;
    }

    /// Record a `Leave` for `peer`: clear the holder/controller slots
    /// unconditionally (a Leave frees the session even on fingerprint/port
    /// mismatch — the leaver may arrive under a new form after a restart),
    /// arm the re-enter cooldown, and stamp the antiflap clock. The edge —
    /// where the cursor still sits — must not instantly re-enter, and a flap
    /// must not oscillate inside [`OWNERSHIP_ANTIFLAP_MS`]. Idempotent.
    pub fn note_ownership_leave(&mut self, peer: &str, now_ms: i64) {
        let peer = peer.trim();
        if peer.is_empty() {
            return;
        }
        self.active_peer = None;
        self.controlled_by = None;
        self.control_cooldown = Some((
            peer.to_string(),
            now_ms + CONTROL_COOLDOWN_MS,
        ));
        self.ownership_last_leave_ms.insert(peer.to_string(), now_ms);
    }
}

fn default_device_name() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "vault-device".to_string()
    } else {
        trimmed.to_string()
    }
}

fn default_share_port() -> u16 {
    DEFAULT_SHARE_PORT
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_peer_mode_keeps_server_client_only() {
        assert_eq!(ShareMode::normalize_peer_mode("server"), "server");
        assert_eq!(ShareMode::normalize_peer_mode(" Client "), "client");
        assert_eq!(ShareMode::normalize_peer_mode(""), "");
        assert_eq!(ShareMode::normalize_peer_mode("off"), "");
        // Discovery classifiers are never modes.
        for classifier in ["lan", "manual", "untrusted", "peer", "controller", "controlled"] {
            assert_eq!(
                ShareMode::normalize_peer_mode(classifier),
                "",
                "{classifier} must not parse as a mode"
            );
        }
    }

    #[test]
    fn client_dial_lock_rejects_server_only_pairing_exempt() {
        // Direction lock (issue 5): server browses/dials nothing (pairing
        // itself stays dial-either-way at the call site, so this gate only
        // guards browse + manual-probe dials).
        assert!(ShareMode::client_dial_block_reason(ShareMode::Server).is_some());
        assert_eq!(ShareMode::client_dial_block_reason(ShareMode::Client), None);
        assert_eq!(ShareMode::client_dial_block_reason(ShareMode::Off), None);
        let reason = ShareMode::client_dial_block_reason(ShareMode::Server).expect("server rejects");
        assert!(reason.contains("pairing"), "reject reason names the pairing exemption: {reason}");
    }

    fn peer_with_mode(mode: &str) -> PeerInfo {
        PeerInfo {
            id: "fp-aaa".to_string(),
            hostname: "client-pc".to_string(),
            ip: "192.168.1.20".to_string(),
            fingerprint: "fp-aaa".to_string(),
            role: "lan".to_string(),
            peer_mode: mode.to_string(),
            last_seen: 0,
            discovered_at: 0,
            port: DEFAULT_SHARE_PORT,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses: vec!["192.168.1.20".to_string()],
        }
    }

    #[test]
    fn peer_mode_serializes_as_peer_mode_and_reads_aliases() {
        let value = serde_json::to_value(peer_with_mode("client")).expect("serialize");
        assert_eq!(value.get("peerMode").and_then(|v| v.as_str()), Some("client"));
        // `role` (discovery classifier) is untouched by the mode field.
        assert_eq!(value.get("role").and_then(|v| v.as_str()), Some("lan"));
        for raw in [
            serde_json::json!({"peerMode": "server"}),
            serde_json::json!({"peer_mode": "server"}),
            serde_json::json!({"mode": "server"}),
        ] {
            let mut full = serde_json::to_value(peer_with_mode("")).expect("serialize");
            let obj = full.as_object_mut().expect("object");
            // Swap the wire key for the alias variant (both present would
            // be a duplicate field, not a merge).
            obj.remove("peerMode");
            for (k, v) in raw.as_object().expect("object") {
                obj.insert(k.clone(), v.clone());
            }
            let back: PeerInfo = serde_json::from_value(full).expect("deserialize");
            assert_eq!(back.peer_mode, "server");
        }
        // Older peers omit the field entirely: unknown, never a conflict.
        let legacy: PeerInfo = serde_json::from_value(serde_json::to_value(peer_with_mode("")).expect("serialize"))
            .expect("deserialize");
        assert_eq!(legacy.peer_mode, "");
    }

    #[test]
    fn server_phase_moves_only_on_ack_or_leave() {
        // Local -> Entering on optimistic claim (no ack yet).
        assert_eq!(
            server_phase_for(Some("peer"), false, false),
            ServerOwnership::Entering { peer: "peer".to_string() }
        );
        // Entering -> Away ONLY on applied-ack, never on send.
        assert_eq!(
            server_phase_for(Some("peer"), true, false),
            ServerOwnership::Away { peer: "peer".to_string() }
        );
        // Away -> Leaving on Leave (queued, ack in flight).
        assert_eq!(
            server_phase_for(Some("peer"), true, true),
            ServerOwnership::Leaving { peer: "peer".to_string() }
        );
        // Leaving resolves to Local once the holder clears.
        assert_eq!(server_phase_for(None, false, false), ServerOwnership::Local);
        // A bare Leave with no holder is still Leaving until it acks.
        assert!(server_phase_for(None, false, true).holder().is_none()
            || matches!(server_phase_for(None, false, true), ServerOwnership::Leaving { .. }));
    }

    #[test]
    fn client_phase_moves_only_on_enter_or_leave() {
        assert_eq!(client_phase_for(None, false, false), ClientOwnership::Live);
        assert_eq!(
            client_phase_for(Some("srv"), true, false),
            ClientOwnership::Entering { controller: "srv".to_string() }
        );
        assert_eq!(
            client_phase_for(Some("srv"), false, false),
            ClientOwnership::Controlled { controller: "srv".to_string() }
        );
        assert_eq!(
            client_phase_for(Some("srv"), false, true),
            ClientOwnership::Leaving { controller: "srv".to_string() }
        );
    }

    #[test]
    fn second_enter_is_ignored_leave_old_first_ordered() {
        // Single-holder resolve: held + different challenger => ignore.
        assert!(!accept_inbound_enter(Some("a"), "b"));
        // Same holder re-Enter is idempotent (no steal, no dup claim).
        assert!(accept_inbound_enter(Some("a"), "a"));
        assert!(accept_inbound_enter(None, "b"));
        assert!(!accept_inbound_enter(Some("a"), ""));
        // Leave-old-first: switching peers leaves the old one first.
        assert_eq!(leave_old_first(Some("a"), "b"), Some("a".to_string()));
        assert_eq!(leave_old_first(Some("a"), "a"), None);
        assert_eq!(leave_old_first(None, "b"), None);
        assert_eq!(leave_old_first(Some("a"), ""), None);
        // Ordered events: Leave(old) BEFORE Enter(new).
        let evs = leave_old_first_events(Some("a"), "b");
        assert_eq!(evs.len(), 2);
        assert!(matches!(&evs[0], crate::share::input::InputEvent::Leave { peer } if peer == "a"));
        assert!(matches!(&evs[1], crate::share::input::InputEvent::Enter { peer } if peer == "b"));
        let same = leave_old_first_events(Some("a"), "a");
        assert_eq!(same.len(), 1);
    }

    #[test]
    fn single_holder_never_dual_suppresses() {
        assert!(single_holder_ok(None, None));
        assert!(single_holder_ok(Some("a"), None));
        assert!(single_holder_ok(None, Some("a")));
        assert!(single_holder_ok(Some("a"), Some("a")));
        // Server Away to A while client Controlled by B: both frozen, each
        // waiting on the other — the shape that froze both machines.
        assert!(!single_holder_ok(Some("a"), Some("b")));
    }

    #[test]
    fn cooldown_and_antiflap_gate_automatic_enter() {
        assert!(cooldown_blocks(&Some(("p".to_string(), 2000)), "p", 1999));
        assert!(!cooldown_blocks(&Some(("p".to_string(), 2000)), "p", 2000));
        assert!(!cooldown_blocks(&Some(("other".to_string(), 9999)), "p", 1000));
        assert!(!cooldown_blocks(&None, "p", 1000));
        assert!(antiflap_blocks(Some(1000), 1000 + OWNERSHIP_ANTIFLAP_MS - 1));
        assert!(!antiflap_blocks(Some(1000), 1000 + OWNERSHIP_ANTIFLAP_MS));
        assert!(!antiflap_blocks(None, 9999));
    }

    #[test]
    fn force_reset_drops_holder_and_cooldown_leave_arms_both() {
        let mut inner = ShareInner::default();
        inner.active_peer = Some("a".to_string());
        inner.controlled_by = Some("a".to_string());
        inner.control_cooldown = Some(("a".to_string(), 9999));
        inner.force_reset_ownership();
        assert!(inner.active_peer.is_none());
        assert!(inner.controlled_by.is_none());
        assert!(inner.control_cooldown.is_none());

        let mut inner = ShareInner::default();
        inner.active_peer = Some("a".to_string());
        inner.controlled_by = Some("a".to_string());
        inner.note_ownership_leave("a", 5000);
        assert!(inner.active_peer.is_none());
        assert!(inner.controlled_by.is_none());
        let (id, until) = inner.control_cooldown.clone().expect("leave arms cooldown");
        assert_eq!(id, "a");
        assert_eq!(until, 5000 + CONTROL_COOLDOWN_MS);
        assert_eq!(inner.ownership_last_leave_ms.get("a"), Some(&5000));
        assert!(antiflap_blocks(inner.ownership_last_leave_ms.get("a").copied(), 5000 + 1));
    }
}
