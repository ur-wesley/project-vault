//! Thin Tauri commands for Vault Share: validate, delegate to
//! state/net, return [`StableError`]. No auto-start; off by default.
//!
//! Parameter convention (frontend contract): every caller-supplied value is
//! `Option`al with `snake_case` + `camelCase` aliases (`peer_id`/`peerId`,
//! `ip`/`address`, ...) so the Svelte frontend (`share.ts`) never fails on
//! a missing/renamed key. Required values are resolved after merge and
//! rejected with a [`StableError`] when absent.
//!
//! Budget note: this module is intentionally over the 400-line warn budget
//! (command-per-frontend-call surface). Splitting it further would scatter
//! the contract in one place the frontend mirrors 1:1; the split-off
//! `frames` module already covers the transport half.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::error::{codes, StableError};
use crate::share::audio::AudioConfig;
use crate::share::clipboard::ClipboardPayload;
use crate::share::discovery;
use crate::share::input::{InputEvent, PeerEdge, ShareConditions};
use crate::share::net;
use crate::share::pairing;
use crate::share::state::{PeerInfo, ShareMode, ShareState, TrustedPeer, DEFAULT_SHARE_PORT};
use crate::share::tls;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ShareStatusDto {
    pub enabled: bool,
    pub mode: String,
    pub port: u16,
    pub device_name: String,
    pub peers: Vec<PeerInfo>,
    pub fingerprint: String,
    pub server_running: bool,
    pub active_peer: Option<String>,
    /// Manual pause flag (pause hotkey / Pause button). Displayed as a
    /// badge; defaults so older frontends keep working.
    #[serde(default)]
    pub paused: bool,
    #[serde(default, alias = "controlled_by")]
    pub controlled_by: Option<String>,
    #[serde(default, alias = "controlled_peer_id")]
    pub controlled_peer_id: Option<String>,
    #[serde(default, alias = "controller_id")]
    pub controller_id: Option<String>,
    pub layout: HashMap<String, String>,
    /// Edge-pin holder badge (issue 4): the peer currently owning the cursor
    /// (`active_peer` on servers, `controlled_by`/`active_peer` on clients).
    /// `None` while live/local. Defaults so older frontends keep working.
    #[serde(default)]
    pub holder: Option<String>,
    /// Server ownership phase for the holder (`local`/`entering`/`away`/
    /// `leaving`): `Away` confirms only on the client's applied-ack, never
    /// on send. Defaults so older frontends keep working.
    #[serde(default)]
    pub ownership: String,
    /// Last client poll arrival for the holder (ms, server side) or last
    /// successful client poll of the server (ms, client side). `0` = never.
    #[serde(default, alias = "last_poll_ms")]
    pub last_poll_ms: i64,
    /// Queued frames waiting for the holder (outbox + unacked resend queue).
    /// Grows while the client stalls; `0` is healthy.
    #[serde(default, alias = "queue_depth")]
    pub queue_depth: usize,
    /// Consecutive inject/motion failure streak (client inject fails +
    /// server motion-send fails). Trips the auto-release at the watchdog
    /// horizon; `0` is healthy.
    #[serde(default, alias = "fail_count")]
    pub fail_count: u32,
    /// True once the server saw the client's applied-ack for the holder's
    /// `Enter` (Away confirmed). `false` while Entering or idle.
    #[serde(default, alias = "applied_enter")]
    pub applied_enter: bool,
}

fn build_status(state: &ShareState) -> Result<ShareStatusDto, StableError> {
    let identity = tls::ensure_identity(state)?;
    // Snapshot under one lock, then drop the guard BEFORE the health reads
    // below: the `reverse`/`forward` helpers lock the same mutex, so holding
    // `inner` across them would deadlock (std Mutex is not reentrant).
    let (
        active,
        controlled_peer_id,
        controller_id,
        holder,
        holder_ref,
        mode,
        last_poll_ms,
        enabled,
        port,
        device_name,
        peers,
        server_running,
        paused,
        layout,
    ) = {
        let inner = state.lock()?;
        let active = inner.active_peer.clone();
        let (controlled_peer_id, controller_id) = match inner.mode {
            crate::share::state::ShareMode::Server => (active.clone(), None),
            crate::share::state::ShareMode::Client => {
                (None, inner.controlled_by.clone().or(active.clone()))
            }
            _ => (None, None),
        };
        let holder = active.clone().or(inner.controlled_by.clone());
        let holder_ref = holder.clone().unwrap_or_default();
        let last_poll_ms = if inner.mode == crate::share::state::ShareMode::Client {
            inner.last_poll_ms
        } else if holder_ref.is_empty() {
            0
        } else {
            inner
                .last_client_poll_ms
                .get(&holder_ref)
                .copied()
                .or_else(|| {
                    inner.trusted_peers.iter().find_map(|p| {
                        if p.id == holder_ref || p.fingerprint == holder_ref {
                            inner.last_client_poll_ms.get(&p.id).copied().or_else(|| {
                                inner.last_client_poll_ms.get(&p.fingerprint).copied()
                            })
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or(0)
        };
        (
            active,
            controlled_peer_id,
            controller_id,
            holder,
            holder_ref,
            inner.mode,
            last_poll_ms,
            inner.enabled,
            inner.port,
            inner.device_name.clone(),
            inner.peers.clone(),
            inner.server_running.load(Ordering::SeqCst),
            inner.paused,
            inner
                .layout
                .iter()
                .map(|(id, edge)| (id.clone(), edge.as_str().to_string()))
                .collect::<HashMap<String, String>>(),
        )
    };
    // Health block (issue 4, read-only observability: no state machine or
    // channel change here — pure reads of the poll clock, queues, fail
    // streaks and the applied-ack flag). Guard dropped above: safe to lock.
    let queue_depth = if holder_ref.is_empty() {
        0
    } else {
        crate::share::reverse::queued_len(state, &holder_ref)
            + crate::share::reverse::unacked_len(state, &holder_ref)
    };
    let fail_count = crate::share::input::inject_fail_count()
        .saturating_add(crate::share::forward::motion_fail_count());
    let applied_enter = if holder_ref.is_empty() {
        false
    } else {
        crate::share::reverse::enter_ack_confirmed(state, &holder_ref)
    };
    let ownership = if holder_ref.is_empty() {
        "local".to_string()
    } else {
        match crate::share::forward::server_ownership(state, &holder_ref) {
            crate::share::state::ServerOwnership::Local => "local".to_string(),
            crate::share::state::ServerOwnership::Entering { .. } => "entering".to_string(),
            crate::share::state::ServerOwnership::Away { .. } => "away".to_string(),
            crate::share::state::ServerOwnership::Leaving { .. } => "leaving".to_string(),
        }
    };
    Ok(ShareStatusDto {
        enabled,
        mode: mode.as_str().to_string(),
        port,
        device_name,
        peers,
        fingerprint: identity.fingerprint.clone(),
        server_running,
        active_peer: active,
        paused,
        controlled_by: controller_id.clone(),
        controlled_peer_id,
        controller_id,
        layout,
        holder,
        ownership,
        last_poll_ms,
        queue_depth,
        fail_count,
        applied_enter,
    })
}

fn fail(what: impl Into<String>) -> StableError {
    StableError::new(codes::INTERNAL, what.into())
}

/// First present, trimmed, non-empty string.
fn pick_str(a: Option<String>, b: Option<String>) -> Option<String> {
    a.or(b)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn opt_bool(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    a.or(b)
}

/// Look up a known peer (discovered first, then trusted) by id, ip or
/// fingerprint. Returns `(ip, port, fingerprint)`. A stored port of 0 falls
/// back to [`DEFAULT_SHARE_PORT`] (back-compat), never to our own live
/// (random) port.
fn find_peer_target(state: &ShareState, want: &str) -> Option<(String, u16, String)> {
    let inner = state.lock().ok()?;
    if let Some(p) = inner
        .peers
        .iter()
        .find(|p| p.ip == want || p.id == want || p.fingerprint == want)
    {
        let peer_port = if p.port == 0 { DEFAULT_SHARE_PORT } else { p.port };
        return Some((p.ip.clone(), peer_port, p.fingerprint.clone()));
    }
    inner
        .trusted_peers
        .iter()
        .find(|p| p.ip == want || p.id == want || p.fingerprint == want)
        .map(|p| {
            let peer_port = if p.port == 0 { DEFAULT_SHARE_PORT } else { p.port };
            (p.ip.clone(), peer_port, p.fingerprint.clone())
        })
}

/// Split a user-typed `ip` that may carry its own `:port` suffix
/// (`192.168.1.20:51234`). Only single-colon hosts split, so IPv6 literals
/// never break; an explicit `port` argument always wins.
fn split_ip_port(raw: &str, port: Option<u16>) -> (String, Option<u16>) {
    let trimmed = raw.trim().to_string();
    if port.is_some() {
        return (trimmed, port);
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        // `[v6]:port` form.
        if let Some(end) = rest.find(']') {
            let host = rest[..end].to_string();
            let tail = rest[end + 1..].trim();
            if let Some(p) = tail.strip_prefix(':') {
                if let Ok(n) = p.trim().parse::<u16>() {
                    if n != 0 {
                        return (host, Some(n));
                    }
                }
            }
            return (host, None);
        }
        return (trimmed, None);
    }
    // Only split when there is exactly one colon (IPv4/hostname + port).
    if trimmed.bytes().filter(|b| *b == b':').count() == 1 {
        if let Some(idx) = trimmed.rfind(':') {
            let (host, tail) = trimmed.split_at(idx);
            if let Ok(n) = tail[1..].trim().parse::<u16>() {
                if n != 0 && !host.trim().is_empty() {
                    return (host.trim().to_string(), Some(n));
                }
            }
        }
    }
    (trimmed, None)
}

/// Newest pairing session id, if any.
fn latest_session(state: &ShareState) -> Option<String> {
    state.lock().ok().and_then(|inner| {
        inner
            .pairing_sessions
            .values()
            .max_by_key(|s| s.created_ms)
            .map(|s| s.id.clone())
    })
}

#[tauri::command]
pub async fn share_get_status(state: State<'_, ShareState>) -> Result<ShareStatusDto, StableError> {
    build_status(&state)
}

#[tauri::command]
pub async fn share_set_enabled(
    state: State<'_, ShareState>,
    enabled: bool,
) -> Result<ShareStatusDto, StableError> {
    let mode = {
        let inner = state.lock()?;
        if inner.mode == ShareMode::Off && enabled {
            ShareMode::Server
        } else {
            inner.mode
        }
    };
    let port = state.lock()?.port;
    state.set_mode(mode);
    state.set_enabled(enabled);
    // The TLS listener is transport only: it stays up whenever Share is
    // enabled regardless of mode. Steady-state input is client-dialed only
    // (server LISTENS, client DIALS `poll` and pulls its outbox; the server
    // never opens outbound input connections — see `reverse`). Pairing stays
    // dial-either-way. Mode only gates publish (server) vs inject (client).
    // Stop only on disable.
    if enabled {
        if let Err(e) = net::start_server((*state).clone(), port).await {
            state.set_enabled(false);
            return Err(e);
        }
        // Live edge-forward loop (60 Hz cursor poll + hook buttons/keys).
        // Idempotent: exits itself when Share is disabled or leaves server.
        crate::share::forward::ensure_forward_loop((*state).clone());
        // Controlled clients never run the forward loop: their Esc /
        // lock-hotkey release waits in its own watcher (idempotent).
        crate::share::forward::ensure_release_watcher((*state).clone());
        // Client-dialed pull loop (idempotent): a controlled client dials
        // its server at ~30 Hz and applies the queued batch locally.
        crate::share::reverse::ensure_client_poll_loop((*state).clone());
        // The bind stores the actual (possibly random) port in state before
        // returning: log it so "connecting fails" reports can compare the
        // dial target against what is really listening, then re-announce
        // the fresh port over mDNS (stale ports are the #1 dial failure).
        let actual = state.lock().map(|inner| inner.port).unwrap_or(0);
        eprintln!("[share] server listening on 0.0.0.0:{} (requested {})", actual, port);
    } else {
        net::stop_server(&state)?;
        // Disable drops control everywhere (ownership force-reset): clear
        // ownership + the three-part exit (swallow flags + anchor/motion
        // reset + OS confine) — never trap the cursor or swallow input off.
        if let Ok(mut inner) = state.lock() {
            inner.force_reset_ownership();
        }
        crate::share::capture::force_release_all();
        crate::share::forward::release_clip();
        crate::share::capture::reset_motion();
    }
    discovery::sync_advertise(&state);
    build_status(&state)
}

#[tauri::command]
pub async fn share_set_mode(
    state: State<'_, ShareState>,
    mode: String,
) -> Result<ShareStatusDto, StableError> {
    let parsed = ShareMode::parse(&mode).ok_or_else(|| {
        StableError::new(
            codes::INTERNAL,
            format!(
                "invalid share mode '{}': expected off, server or client",
                mode
            ),
        )
    })?;
    let port = state.lock()?.port;
    let enabled = state.lock()?.enabled;
    let prev = state.lock()?.mode;
    state.set_mode(parsed);
    match parsed {
        ShareMode::Off => {
            state.set_enabled(false);
            net::stop_server(&state)?;
            // Share is off: drop any cursor ownership (force-reset) plus the
            // three-part exit — never hold control or swallow input off.
            if let Ok(mut inner) = state.lock() {
                inner.force_reset_ownership();
            }
            crate::share::capture::force_release_all();
            crate::share::forward::release_clip();
            crate::share::capture::reset_motion();
        }
        ShareMode::Server => {
            // Leaving client mode drops the inbound hold WITH its slot: on
            // a controlled client `active_peer` names the CONTROLLER, not a
            // controlled peer — keeping it would ghost-hold and forward to
            // the old controller. Server→Server keeps outgoing control.
            let kept = if let Ok(mut inner) = state.lock() {
                if prev == ShareMode::Client || inner.controlled_by.is_some() {
                    inner.active_peer = None;
                }
                inner.controlled_by = None;
                inner.active_peer.clone()
            } else {
                None
            };
            crate::share::capture::force_release_all();
            crate::share::forward::release_clip();
            crate::share::capture::reset_motion();
            // Server→Server keeps the holder: re-assert AWAY now (the
            // forward tick re-asserts every tick, but the session must never
            // sit claimed without suppress between the switch and the next
            // tick — that gap is dual-live input on both machines).
            if kept.is_some() {
                crate::share::capture::set_away(true);
            }
            if enabled {
                if let Err(e) = net::start_server((*state).clone(), port).await {
                    state.set_enabled(false);
                    return Err(e);
                }
                crate::share::forward::ensure_forward_loop((*state).clone());
                crate::share::forward::ensure_release_watcher((*state).clone());
            } else {
                net::stop_server(&state)?;
            }
        }
        ShareMode::Client => {
            // Client still listens (pairing responder + server Leave-ack path
            // aside, steady-state input arrives via OUR polls, not server
            // dials). Stopping here would break pairing + presence.
            // Leaving server mode drops outgoing control AND any inbound
            // ghost: `active_peer` on a controlled client names the
            // CONTROLLER, so keeping either slot would ghost-hold. Inbound
            // holds are re-asserted by the next Enter (ownership force-reset).
            if let Ok(mut inner) = state.lock() {
                inner.force_reset_ownership();
            }
            crate::share::capture::force_release_all();
            crate::share::forward::release_clip();
            crate::share::capture::reset_motion();
            if enabled {
                if let Err(e) = net::start_server((*state).clone(), port).await {
                    state.set_enabled(false);
                    return Err(e);
                }
                // Client release watcher: Esc / lock-hotkey while controlled
                // dials Leave to the controller (client->server is the
                // correct direction). Plus the poll loop that pulls queued
                // input from the server (no forward loop on clients).
                crate::share::forward::ensure_release_watcher((*state).clone());
                crate::share::reverse::ensure_client_poll_loop((*state).clone());
            } else {
                net::stop_server(&state)?;
            }
        }
    }
    discovery::sync_advertise(&state);
    build_status(&state)
}

/// Rename this device (1-64 chars). Accepts `device_name` or `deviceName`.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_set_device_name(
    state: State<'_, ShareState>,
    device_name: Option<String>,
    deviceName: Option<String>,
) -> Result<ShareStatusDto, StableError> {
    let name = pick_str(device_name, deviceName)
        .ok_or_else(|| fail("share device name: missing deviceName"))?;
    if name.chars().count() > 64 {
        return Err(fail(
            "share device name: must be 1-64 characters".to_string(),
        ));
    }
    state.set_device_name(name);
    discovery::sync_advertise(&state);
    build_status(&state)
}

#[tauri::command]
pub async fn share_get_fingerprint(state: State<'_, ShareState>) -> Result<String, StableError> {
    Ok(tls::ensure_identity(&state)?.fingerprint.clone())
}

/// Browse the LAN for Vault Share devices (mDNS). Empty while disabled.
/// Client-only: a server rejects with a reason (it advertises + listens
/// only). Pairing is exempt and dials either way.
#[tauri::command]
pub async fn share_discover_peers(
    state: State<'_, ShareState>,
    timeout_secs: Option<u64>,
) -> Result<Vec<PeerInfo>, StableError> {
    let found = discovery::browse_peers(&state, timeout_secs).await?;
    Ok(found.into_iter().map(PeerInfo::from).collect())
}

/// Verify `ip:port` by TLS probe + pinned connect, then record the peer.
/// Accepts `ip` or `address`, each optionally carrying its own `:port`
/// suffix (`192.168.1.20:51234`, the form the status card shows); an
/// explicit `port` argument wins, else [`DEFAULT_SHARE_PORT`].
/// Client-only dial: a server rejects with a reason (it listens only;
/// pairing via `share_pairing_start` stays dial-either-way and is exempt).
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_add_manual_peer(
    state: State<'_, ShareState>,
    ip: Option<String>,
    address: Option<String>,
    port: Option<u16>,
) -> Result<PeerInfo, StableError> {
    use std::net::IpAddr;
    use std::str::FromStr;
    let raw = pick_str(ip, address)
        .ok_or_else(|| fail("share manual peer: missing ip/address"))?;
    let (host, embedded) = split_ip_port(&raw, port);
    let port = embedded.unwrap_or(DEFAULT_SHARE_PORT);
    IpAddr::from_str(host.trim()).map_err(|_| {
        StableError::new(
            codes::INTERNAL,
            "share manual peer: invalid ip address (expected 192.168.1.20 or 192.168.1.20:port)".to_string(),
        )
    })?;
    if port == 0 {
        return Err(StableError::new(
            codes::INTERNAL,
            "share manual peer: port must be 1-65535".to_string(),
        ));
    }
    if let Some(reason) = ShareMode::client_dial_block_reason(state.lock()?.mode) {
        return Err(StableError::new(
            codes::INTERNAL,
            format!("share manual peer: {}", reason),
        ));
    }
    eprintln!("[share] manual peer probe {}:{} (typed {:?})", host.trim(), port, raw.trim());
    let fingerprint = net::fetch_peer_fingerprint(host.trim(), port).await?;
    let presence = net::FramePresence::from_state(&state, &tls::ensure_identity(&state)?.fingerprint.clone());
    let _verified = net::connect_tls(host.trim(), port, &fingerprint, &presence).await?;
    Ok(net::note_manual_peer(&state, host.trim(), port, &fingerprint))
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PairingStartDto {
    pub session_id: String,
    pub codes: Vec<String>,
}

/// Start asymmetric pairing. Either `ip` (+ optional `port`, or a combined
/// `ip:port` string) for a direct dial, or `peer_id`/`peerId` to resolve a
/// known peer first. The caller becomes the PICKER: the returned `codes`
/// are the 3 options to tap (true + 2 decoys); the dialed device becomes
/// the SHOWER showing the single true code.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_pairing_start(
    state: State<'_, ShareState>,
    ip: Option<String>,
    port: Option<u16>,
    peer_id: Option<String>,
    peerId: Option<String>,
) -> Result<PairingStartDto, StableError> {
    let (dial_ip, dial_port) = if let Some(raw) = pick_str(ip, None) {
        let (host, embedded) = split_ip_port(&raw, port);
        (host, embedded.unwrap_or(DEFAULT_SHARE_PORT))
    } else if let Some(want) = pick_str(peer_id, peerId) {
        find_peer_target(&state, &want)
            .map(|(ip, port, _)| (ip, port))
            .ok_or_else(|| fail(format!("share pairing: unknown peer '{want}'")))?
    } else {
        return Err(fail("share pairing: pass ip or peerId"));
    };
    let (session_id, codes) =
        pairing::run_initiator(&state, dial_ip.trim(), dial_port).await?;
    Ok(PairingStartDto {
        session_id,
        codes: codes.to_vec(),
    })
}

/// Codes for a session. With no `session_id` the newest session is used
/// (responder side never called start). Asymmetric: the SHOWER
/// (`responder`) gets the single true code to display read-only; the
/// PICKER (`initiator`) gets the 3 options. Back-compat: an older client
/// that shows every returned code as a button still works (1 button on
/// the shower, 3 on the picker).
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_pairing_codes(
    state: State<'_, ShareState>,
    session_id: Option<String>,
    sessionId: Option<String>,
) -> Result<Vec<String>, StableError> {
    pairing::sweep_pairing_sessions(&state);
    let sid = pick_str(session_id, sessionId)
        .or_else(|| latest_session(&state))
        .ok_or_else(|| fail("share pairing: unknown session"))?;
    state
        .lock()?
        .pairing_sessions
        .get(sid.trim())
        .map(|s| {
            if s.role == "responder" {
                vec![s.true_code.clone()]
            } else {
                s.codes.to_vec()
            }
        })
        .ok_or_else(|| fail("share pairing: unknown session"))
}

/// Progress snapshot for one pairing session. Asymmetric phases:
/// - `pick_3`: this device is the PICKER (initiator) — tap the option that
///   matches the code on the other screen (3 buttons).
/// - `show_single`: this device is the SHOWER (responder) — display the
///   one code read-only, no tap needed here.
/// - `verifying`: our tap is in, waiting for the peer to answer.
/// - `idle`: no session.
///   `show_codes` is the legacy alias of `pick_3`/`show_single` (older
///   frontends treat any non-idle phase as "show the codes grid"). The
///   frontend polls this while the dialog is open (progress text) and while
///   it is closed (an inbound `responder` session means the other device
///   dialed us: open the dialog).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PairingStatusDto {
    pub phase: String,
    pub message: String,
    pub session_id: Option<String>,
    pub codes: Vec<String>,
    pub role: String,
}

/// Progress for a session. With no `session_id` the newest session is used;
/// `idle` when there is none (responder side polls this with no id).
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_pairing_status(
    state: State<'_, ShareState>,
    session_id: Option<String>,
    sessionId: Option<String>,
) -> Result<PairingStatusDto, StableError> {
    pairing::sweep_pairing_sessions(&state);
    let idle = |message: &str| PairingStatusDto {
        phase: "idle".to_string(),
        message: message.to_string(),
        session_id: None,
        codes: Vec::new(),
        role: String::new(),
    };
    let sid = match pick_str(session_id, sessionId).or_else(|| latest_session(&state)) {
        Some(sid) => sid,
        None => return Ok(idle("No pairing in progress.")),
    };
    let session = state
        .lock()?
        .pairing_sessions
        .get(sid.trim())
        .cloned();
    match session {
        None => Ok(idle("Pairing expired or was cancelled.")),
        Some(s) => {
            let peer = if s.peer_hostname.is_empty() {
                s.peer_ip.clone()
            } else {
                s.peer_hostname.clone()
            };
            let (phase, message, codes) = if s.local_pick.is_some() {
                (
                    "verifying",
                    format!("Code sent. Waiting for {peer}…"),
                    s.codes.to_vec(),
                )
            } else if s.role == "responder" {
                (
                    "show_single",
                    format!("Show this code to {peer}. Waiting for them to pick it — no tap needed here."),
                    vec![s.true_code.clone()],
                )
            } else {
                (
                    "pick_3",
                    format!("Tap the code shown on {peer}'s screen."),
                    s.codes.to_vec(),
                )
            };
            Ok(PairingStatusDto {
                phase: phase.to_string(),
                message,
                session_id: Some(s.id.clone()),
                codes,
                role: s.role.clone(),
            })
        }
    }
}

/// Tap an option (PICKER side): true when the tapped code equals the true
/// SAS code agreed in the handshake (then pinned). The shower never taps:
/// it auto-answers with the true code. Accepts
/// `picked_code`/`pickedCode`/`code`; with no `session_id` the newest
/// session is used.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_pairing_pick(
    state: State<'_, ShareState>,
    session_id: Option<String>,
    sessionId: Option<String>,
    picked_code: Option<String>,
    pickedCode: Option<String>,
    code: Option<String>,
) -> Result<bool, StableError> {
    let sid = pick_str(session_id, sessionId)
        .or_else(|| latest_session(&state))
        .ok_or_else(|| fail("share pairing: unknown session"))?;
    let picked = pick_str(picked_code, pickedCode)
        .or_else(|| pick_str(code, None))
        .ok_or_else(|| fail("share pairing: missing code"))?;
    pairing::run_pick(&state, sid.trim(), picked.trim()).await
}

/// Abort a session (ephemerals drop with it). With no `session_id` all
/// sessions are cancelled.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_pairing_cancel(
    state: State<'_, ShareState>,
    session_id: Option<String>,
    sessionId: Option<String>,
) -> Result<(), StableError> {
    pairing::sweep_pairing_sessions(&state);
    match pick_str(session_id, sessionId) {
        Some(sid) => {
            state.lock()?.pairing_sessions.remove(sid.trim());
        }
        None => {
            state.lock()?.pairing_sessions.clear();
        }
    }
    Ok(())
}

/// Fingerprint-pinned devices that completed pairing.
#[tauri::command]
pub async fn share_list_trusted(
    state: State<'_, ShareState>,
) -> Result<Vec<TrustedPeer>, StableError> {
    Ok(state.lock()?.trusted_peers.clone())
}

/// Drop a pinned device; returns the remaining list.
/// Accepts `id`, `peer_id` or `peerId`.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_unpair(
    state: State<'_, ShareState>,
    id: Option<String>,
    peerId: Option<String>,
    peer_id: Option<String>,
) -> Result<Vec<TrustedPeer>, StableError> {
    let want = pick_str(id, peerId)
        .or_else(|| pick_str(peer_id, None))
        .ok_or_else(|| fail("share unpair: missing id"))?;
    let mut inner = state.lock()?;
    // Ids/fingerprints going away: the holder may be recorded under either
    // form (fingerprint merge keeps the first-seen id), so match all of
    // them — a missed match here is a ghost "controlling" + trapped cursor.
    let removed: Vec<(String, String)> = inner
        .trusted_peers
        .iter()
        .filter(|p| p.id == want || p.fingerprint == want)
        .map(|p| (p.id.clone(), p.fingerprint.clone()))
        .collect();
    inner
        .trusted_peers
        .retain(|p| p.id != want && p.fingerprint != want);
    // Release hygiene: the layout slot may be keyed by the trusted id while
    // the caller passes the fingerprint (or vice versa after a fingerprint
    // merge) — drop slots matching any removed id/fingerprint, not just the
    // raw `want`, so no stale edge re-enters a gone peer.
    inner.layout.retain(|k, _| {
        k != &want && !removed.iter().any(|(id, fp)| k == id || (!fp.is_empty() && k == fp))
    });
    // Unpairing the controller / controlled peer ends the session: clear
    // ownership + the swallow flag so no ghost "controlling" lingers and
    // no stale clip traps the cursor.
    let held = inner.active_peer.clone().or(inner.controlled_by.clone());
    let removed_held = held.as_deref().is_some_and(|a| {
        a == want || removed.iter().any(|(id, fp)| a == id || (!fp.is_empty() && a == fp))
    });
    if removed_held {
        inner.force_reset_ownership();
        crate::share::capture::force_release_all();
        crate::share::forward::release_clip();
        crate::share::capture::reset_motion();
    }
    Ok(inner.trusted_peers.clone())
}

/// Current forwarding gates (fullscreen pause, blocked apps, switch mode).
#[tauri::command]
pub async fn share_get_conditions(
    state: State<'_, ShareState>,
) -> Result<ShareConditions, StableError> {
    Ok(state.lock()?.conditions.clone())
}

/// Replace the forwarding gates. Also arms the client release hotkey in
/// the capture hook (`lock_hotkey` + always-Esc releases a controlled
/// client); unknown labels fall back to Esc-only.
#[tauri::command]
pub async fn share_set_conditions(
    state: State<'_, ShareState>,
    conditions: ShareConditions,
) -> Result<ShareConditions, StableError> {
    state.lock()?.conditions = conditions.clone();
    crate::share::capture::set_lock_vk(crate::share::capture::parse_lock_vk(
        &conditions.lock_hotkey,
    ));
    Ok(conditions)
}

/// Place a peer on a screen edge (`left`/`right`/`above`/`below`, with
/// `top`/`bottom` accepted as aliases). Returns the layout as strings.
///
/// Accepts flat `{peer_id|peerId, position}` or a `{layout: {...}}`
/// wrapper object from the frontend.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_set_layout(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    peerId: Option<String>,
    position: Option<String>,
    layout: Option<serde_json::Value>,
) -> Result<HashMap<String, String>, StableError> {
    let mut pid = pick_str(peer_id, peerId);
    let mut pos = pick_str(position, None);
    if let Some(obj) = layout {
        if obj.is_object() {
            let get = |keys: &[&str]| {
                keys.iter()
                    .filter_map(|k| obj.get(*k))
                    .filter_map(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .find(|s| !s.is_empty())
            };
            if pid.is_none() {
                pid = get(&["peerId", "peer_id", "peer", "id"]);
            }
            if pos.is_none() {
                pos = get(&["position", "edge"]);
            }
        }
    }
    let pid = pid.ok_or_else(|| fail("share layout: missing peerId"))?;
    let pos_raw = pos.ok_or_else(|| fail("share layout: missing position"))?;
    let edge = PeerEdge::parse(&pos_raw).ok_or_else(|| {
        fail(format!(
            "invalid share position '{pos_raw}': expected left, right, above or below"
        ))
    })?;
    let mut inner = state.lock()?;
    inner.layout.insert(pid.trim().to_string(), edge);
    if let Some(peer) = inner.trusted_peers.iter_mut().find(|p| p.id == pid) {
        peer.layout_position = Some(edge.as_str().to_string());
    }
    if let Some(peer) = inner.peers.iter_mut().find(|p| p.id == pid) {
        peer.layout_position = Some(edge.as_str().to_string());
    }
    Ok(inner
        .layout
        .iter()
        .map(|(id, edge)| (id.clone(), edge.as_str().to_string()))
        .collect())
}

/// Per-peer input/clipboard/audio gates. Accepts a `flags` object
/// (`{mouseEnabled, keyboardEnabled, clipboardEnabled, audioEnabled}` in
/// either case style) and/or flat top-level booleans; flat wins.
#[allow(non_snake_case)]
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn share_set_peer_flags(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    peerId: Option<String>,
    flags: Option<serde_json::Value>,
    mouse_enabled: Option<bool>,
    mouseEnabled: Option<bool>,
    keyboard_enabled: Option<bool>,
    keyboardEnabled: Option<bool>,
    clipboard_enabled: Option<bool>,
    clipboardEnabled: Option<bool>,
    audio_enabled: Option<bool>,
    audioEnabled: Option<bool>,
) -> Result<TrustedPeer, StableError> {
    #[derive(Debug, Default, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FlagsPatch {
        #[serde(default, alias = "mouse_enabled")]
        mouse_enabled: Option<bool>,
        #[serde(default, alias = "keyboard_enabled")]
        keyboard_enabled: Option<bool>,
        #[serde(default, alias = "clipboard_enabled")]
        clipboard_enabled: Option<bool>,
        #[serde(default, alias = "audio_enabled")]
        audio_enabled: Option<bool>,
    }

    let pid = pick_str(peer_id, peerId).ok_or_else(|| fail("share flags: missing peerId"))?;
    let mut patch = flags
        .map(serde_json::from_value::<FlagsPatch>)
        .transpose()
        .map_err(|e| fail(format!("share flags: bad flags object: {e}")))?
        .unwrap_or_default();
    patch.mouse_enabled = opt_bool(mouse_enabled, mouseEnabled).or(patch.mouse_enabled);
    patch.keyboard_enabled =
        opt_bool(keyboard_enabled, keyboardEnabled).or(patch.keyboard_enabled);
    patch.clipboard_enabled =
        opt_bool(clipboard_enabled, clipboardEnabled).or(patch.clipboard_enabled);
    patch.audio_enabled = opt_bool(audio_enabled, audioEnabled).or(patch.audio_enabled);

    let mut inner = state.lock()?;
    let peer = inner
        .trusted_peers
        .iter_mut()
        .find(|p| p.id == pid || p.fingerprint == pid || p.ip == pid)
        .ok_or_else(|| fail(format!("share flags: unknown peer '{pid}'")))?;
    if let Some(v) = patch.mouse_enabled {
        peer.mouse_enabled = v;
    }
    if let Some(v) = patch.keyboard_enabled {
        peer.keyboard_enabled = v;
    }
    if let Some(v) = patch.clipboard_enabled {
        peer.clipboard_enabled = v;
    }
    if let Some(v) = patch.audio_enabled {
        peer.audio_enabled = v;
    }
    let updated = peer.clone();
    if let Some(known) = inner.peers.iter_mut().find(|p| p.id == updated.id) {
        known.mouse_enabled = updated.mouse_enabled;
        known.keyboard_enabled = updated.keyboard_enabled;
        known.clipboard_enabled = updated.clipboard_enabled;
        known.audio_enabled = updated.audio_enabled;
    }
    Ok(updated)
}

/// Pick the dial IP for a known peer from its advertised candidates
/// (the frontend `ip:port` picker). Validates the IP parses; records it as
/// `PeerInfo.ip` (and on the trusted entry) so every later dial
/// (`find_peer_target`) uses it. Re-browse keeps the choice while it is
/// still advertised (see `remember_peers`); the live port is untouched.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_set_peer_address(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    peerId: Option<String>,
    ip: Option<String>,
    address: Option<String>,
) -> Result<ShareStatusDto, StableError> {
    use std::net::IpAddr;
    use std::str::FromStr;
    let pid = pick_str(peer_id, peerId).ok_or_else(|| fail("share peer address: missing peerId"))?;
    let raw = pick_str(ip, address).ok_or_else(|| fail("share peer address: missing ip/address"))?;
    // Accept `ip:port` form (the picker shows `ip:port`); the port half is
    // ignored — the live advertised port always wins.
    let (host, _) = split_ip_port(&raw, None);
    let host = host.trim().to_string();
    IpAddr::from_str(host.as_str()).map_err(|_| {
        StableError::new(
            codes::INTERNAL,
            "share peer address: invalid ip address".to_string(),
        )
    })?;
    let mut inner = state.lock()?;
    let found = inner
        .peers
        .iter_mut()
        .find(|p| p.id == pid || p.fingerprint == pid || p.ip == pid)
        .map(|p| {
            p.ip = host.clone();
            if !p.addresses.contains(&host) {
                p.addresses.push(host.clone());
                p.addresses.sort_by_key(|c| (crate::share::discovery::rank_ip_str(c), c.clone()));
            }
        })
        .is_some();
    if !found {
        // Trusted-only entries (paired before discovery) still get a dial
        // target so the picker works before the first browse.
        let trusted = inner
            .trusted_peers
            .iter_mut()
            .find(|p| p.id == pid || p.fingerprint == pid || p.ip == pid);
        match trusted {
            Some(t) => {
                t.ip = host.clone();
                if !t.addresses.contains(&host) {
                    t.addresses.push(host.clone());
                    t.addresses.sort_by_key(|c| (crate::share::discovery::rank_ip_str(c), c.clone()));
                }
            }
            None => return Err(fail(format!("share peer address: unknown peer '{pid}'"))),
        }
    }
    drop(inner);
    build_status(&state)
}

/// Send one input event to a peer (testing / edge-switch path). The target
/// is `peer_ip` (or `peerId` alias) when given (id, ip or fingerprint),
/// else the entered peer. The target must be paired (fingerprint-pinned).
/// Only the controller (local mode Server) may send: clients receive.
/// Forwarding gates apply, except `Enter`/`Leave` ownership flips and
/// `force: true` (manual Control button) skip the fullscreen/blocked-app
/// pause while still requiring the share to be serving.
///
/// Client-dialed: the server ENQUEUES into the peer outbox for the client to
/// pull on `poll` — it never dials out (see `reverse`). The Control button
/// is therefore a *request*, not a dial.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_send_input(
    state: State<'_, ShareState>,
    event: serde_json::Value,
    peer_ip: Option<String>,
    peerId: Option<String>,
    force: Option<bool>,
) -> Result<(), StableError> {
    let ev: InputEvent = serde_json::from_value(event).map_err(|e| {
        StableError::new(codes::INTERNAL, format!("share input: bad event: {e}"))
    })?;
    let force = force.unwrap_or(false);
    let ownership_flip = matches!(
        ev,
        InputEvent::Enter { .. } | InputEvent::Leave { .. }
    );
    let (conds, enabled, mode, paused) = {
        let inner = state.lock()?;
        (
            inner.conditions.clone(),
            inner.enabled,
            inner.mode,
            inner.fullscreen_paused || inner.paused,
        )
    };
    if mode != crate::share::state::ShareMode::Server {
        return Err(StableError::new(
            codes::INTERNAL,
            "share input: not the controller — switch this device to Server mode",
        ));
    }
    let blocked = crate::share::input::foreground_app_blocked(&conds.blocked_apps);
    let live_paused = paused || crate::share::input::fullscreen_blocks(&conds);
    let gated = !crate::share::input::should_forward(enabled, mode, live_paused, blocked);
    if gated && !(force || ownership_flip) {
        return Err(StableError::new(
            codes::INTERNAL,
            "share input: forwarding is paused (fullscreen, blocked app, or share not serving)",
        ));
    }
    if gated && (force || ownership_flip) && !(enabled && mode == crate::share::state::ShareMode::Server) {
        return Err(StableError::new(
            codes::INTERNAL,
            "share input: enable Share as server first",
        ));
    }
    let (_ip, _port, fingerprint, peer_id) = {
        let inner = state.lock()?;
        let wanted = peer_ip
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| pick_str(peerId, None))
            .or_else(|| inner.active_peer.clone());
        let found = wanted.as_deref().and_then(|want| {
            inner
                .peers
                .iter()
                .find(|p| p.ip == want || p.id == want || p.fingerprint == want)
                .map(|p| (p.ip.clone(), p.port, p.fingerprint.clone(), p.id.clone()))
                .or_else(|| {
                    inner
                        .trusted_peers
                        .iter()
                        .find(|p| p.ip == want || p.id == want || p.fingerprint == want)
                        .map(|p| (p.ip.clone(), p.port, p.fingerprint.clone(), p.id.clone()))
                })
        });
        match found {
            Some((ip, peer_port, fingerprint, pid)) => {
                let port = if peer_port == 0 { DEFAULT_SHARE_PORT } else { peer_port };
                (ip, port, fingerprint, pid)
            }
            None => {
                return Err(StableError::new(
                    codes::INTERNAL,
                    "share input: no target peer (pass peer_ip or enter a peer first)",
                ));
            }
        }
    };
    if fingerprint.is_empty() {
        return Err(StableError::new(
            codes::INTERNAL,
            "share input: target peer is not paired",
        ));
    }
    // Explicit single-holder resolve: Leave-old-first ordering — switching
    // peers enqueues Leave(old) BEFORE Enter(new), or the old peer keeps
    // thinking it is controlled (ghost control). Client-dialed: queue only.
    if let InputEvent::Enter { peer } = &ev {
        let cur = state.lock().ok().and_then(|inner| inner.active_peer.clone());
        if let Some(old) = crate::share::state::leave_old_first(cur.as_deref(), peer) {
            crate::share::reverse::publish(&state, &old, InputEvent::Leave { peer: old.clone() });
            eprintln!("[share] enter peer={peer} reason=leave-old-first old={old} (queued Leave before Enter)");
        }
    }
    // Force-without-Enter must never claim AWAY bare: a claimed server that
    // never queued Enter leaves the client without CONTROLLED, so one live
    // keyboard acts on BOTH machines at once (dual-live). Queue Enter first
    // (futile-claim guarded like the edge loop) and claim — the client pulls
    // it on its next poll. The only `force: true` sender is the frontend
    // nudge button (`useShareModel.onNudgeMouse`: one bare MouseRel), which
    // now takes control properly instead of splitting input across both sides.
    let force_takeover = force
        && !ownership_flip
        && state.lock().map(|inner| inner.active_peer.is_none()).unwrap_or(false);
    if force_takeover {
        if let Some(reason) = crate::share::forward::enter_block_reason(&state, &peer_id) {
            return Err(fail(format!(
                "share input: cannot take control of '{peer_id}': {reason} (cursor stays local)"
            )));
        }
        crate::share::reverse::publish(
            &state,
            &peer_id,
            InputEvent::Enter {
                peer: peer_id.clone(),
            },
        );
        crate::share::reverse::request_control(&state, &peer_id, crate::share::net::now_ms());
        if let Ok(mut inner) = state.lock() {
            inner.active_peer = Some(peer_id.clone());
            inner.controlled_by = None;
            // Manual intent beats the anti-re-enter guard (same as Control).
            inner.control_cooldown = None;
            // Grace window for the first client poll.
            inner.last_client_poll_ms.insert(peer_id.clone(), crate::share::net::now_ms());
        }
        crate::share::capture::set_away(true);
    }
    // Client-dialed publish: enqueue (ownership flips + motion/keys alike) —
    // the client pulls on `poll`. Never dials out.
    crate::share::reverse::publish(&state, &peer_id, ev.clone());
    // Track cursor ownership locally for ownership flips so status shows it.
    let mut claimed = false;
    if let Ok(mut inner) = state.lock() {
        match &ev {
            InputEvent::Enter { peer } => {
                inner.active_peer = Some(peer.clone());
                // Controller-side send: `Enter.peer` names the controlled
                // peer (`controlled_by` stays empty on servers).
                inner.controlled_by = None;
                claimed = true;
            }
            InputEvent::Leave { .. } => {
                // Ownership transition Leaving -> Local via the shared helper:
                // holder slots clear, cooldown + antiflap arm (the cursor
                // still sits on the edge). Three-part exit so no stale clip
                // traps the cursor on the way out.
                inner.note_ownership_leave(&peer_id, crate::share::net::now_ms());
                crate::share::capture::force_release_all();
                crate::share::forward::release_clip();
                crate::share::capture::reset_motion();
            }
            _ => {}
        }
    }
    if claimed {
        // Immediacy, same as manual Control: the hooks suppress locally
        // from here instead of up to 16 ms later (the forward loop
        // re-asserts away every tick).
        crate::share::capture::set_away(true);
    }
    Ok(())
}

/// Take (`peer_id`) or release (`None`) manual control of a paired peer:
/// queues a control-*request* for the client to pull (client-dialed: the
/// server never dials out), ensures a layout slot (default `right`), and
/// tracks the holder locally for status display. Controller-only: refuses
/// unless local mode is Server. The frontend Control button is therefore a
/// *request*, not a dial — the client picks it up on its next poll.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_set_active_peer(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    peerId: Option<String>,
) -> Result<ShareStatusDto, StableError> {
    let want = pick_str(peer_id, peerId);
    if want.is_some() && state.lock()?.mode != ShareMode::Server {
        return Err(fail("share control: not the controller — switch this device to Server mode"));
    }
    if let Some(w) = want {
        let (_ip, _port, fingerprint, pid) = {
            find_peer_target(&state, &w).map(|(ip, port2, fp)| (ip, port2, fp, w.clone())).unwrap_or((String::new(), DEFAULT_SHARE_PORT, String::new(), w.clone()))
        };
        if fingerprint.is_empty() {
            return Err(fail(format!("share control: unknown peer '{pid}'")));
        }
        // Explicit single-holder resolve: Leave-old-first ordering — taking a
        // new peer while another is held queues Leave(old) BEFORE Enter(new);
        // overwriting the slot would ghost-hold the old peer (two cursors on
        // one link). Re-taking the same peer skips the Leave.
        // Client-dialed: queue only, never dial.
        let current = state.lock().ok().and_then(|i| i.active_peer.clone());
        if let Some(old) = crate::share::state::leave_old_first(current.as_deref(), &pid) {
            crate::share::reverse::publish(&state, &old, InputEvent::Leave { peer: old.clone() });
            eprintln!("[share] control peer={pid} reason=leave-old-first old={old} (queued Leave before Enter)");
        }
        // Default layout slot so edge switching agrees with manual control.
        let edge_missing = state.lock().map(|i| !i.layout.contains_key(&pid)).unwrap_or(true);
        if edge_missing {
            if let Ok(mut inner) = state.lock() {
                inner.layout.insert(pid.clone(), crate::share::input::PeerEdge::Right);
            }
        }
        // Client-dialed request: queue Enter + record intent, claim the holder
        // slot immediately. The client applies Enter on its next poll; if it
        // never polls, the poll-stall watchdog frees the holder. No dial, so
        // no timeout and no rollback needed on the error path.
        crate::share::reverse::publish(
            &state,
            &pid,
            InputEvent::Enter { peer: pid.clone() },
        );
        crate::share::reverse::request_control(&state, &pid, crate::share::net::now_ms());
        if let Ok(mut inner) = state.lock() {
            inner.active_peer = Some(pid);
            // Manual Control bypasses the post-release cooldown (the user
            // clicked: that intent beats the anti-re-enter guard).
            inner.control_cooldown = None;
        }
        // Immediacy: the forward loop re-asserts away every tick, but the
        // hooks suppress locally from here instead of up to 16 ms later.
        crate::share::capture::set_away(true);
    } else if let Some(current) = state.lock().ok().and_then(|i| i.active_peer.clone()) {
        // Manual release: local state clears FIRST (the way out of a freeze
        // must be instant), then Leave is QUEUED for the client to pull —
        // no dial, never stalls. Shared Leave helper arms cooldown + antiflap.
        crate::share::reverse::publish(
            &state,
            &current,
            InputEvent::Leave {
                peer: current.clone(),
            },
        );
        if let Ok(mut inner) = state.lock() {
            inner.note_ownership_leave(&current, crate::share::net::now_ms());
        }
        // Manual release drops the clip now (the loop also unpins on its
        // next tick via the missing-holder check — this is the immediate
        // half so the cursor never sits in a stale strip). The queued Leave
        // above is pulled by the client on its next poll.
        crate::share::capture::force_release_all();
        crate::share::forward::release_clip();
        crate::share::capture::reset_motion();
    } else if let Ok(mut inner) = state.lock() {
        inner.force_reset_ownership();
    }
    build_status(&state)
}

/// Client-side release: a CONTROLLED client (mode Client + inbound hold)
/// dials `Leave` to its controller and clears local ownership, freeing
/// both sides. The server's `apply_remote_event` Leave clears its side;
/// no server change is needed. Esc / the release hotkey on the controlled
/// client calls this.
#[tauri::command]
pub async fn share_release_control(state: State<'_, ShareState>) -> Result<ShareStatusDto, StableError> {
    let (mode, controller) = state.lock().map(|inner| (inner.mode, inner.controlled_by.clone().or(inner.active_peer.clone())))?;
    if mode != ShareMode::Client {
        return Err(fail("share release: only a controlled client can release — this device is not controlled"));
    }
    let controller = controller.filter(|c| !c.trim().is_empty()).ok_or_else(|| fail("share release: nothing to release (no controller holds the cursor)"))?;
    // Local state clears FIRST: a hung Leave dial must never hold the
    // release (Esc out of a freeze has to free us even when the controller
    // is unreachable). The bounded best-effort dial below frees the peer.
    let target = find_peer_target(&state, &controller);
    if let Ok(mut inner) = state.lock() {
        // Shared Leave helper: holder slots clear, cooldown + antiflap arm.
        inner.note_ownership_leave(&controller, crate::share::net::now_ms());
    }
    // Lookup miss still frees us (dial skipped below): a Release that
    // errored on a stale/missing peer entry must never trap the cursor.
    // Three-part exit: swallow flags + anchor/motion reset + OS confine.
    crate::share::capture::force_release_all();
    crate::share::forward::release_clip();
    crate::share::capture::reset_motion();
    // Client-dialed Leave to the controller (client->server is the correct
    // direction: only clients dial; the server never dials out for input).
    if let Some((ip, port, fp)) = target {
        if !fp.is_empty() {
            let own_fp = tls::ensure_identity(&state)?.fingerprint.clone();
            let presence = net::FramePresence::from_state(&state, &own_fp);
            let _ = tokio::time::timeout(
                Duration::from_millis(net::LEAVE_DIAL_TIMEOUT_MS),
                net::send_input_event(&ip, port, &fp, &InputEvent::Leave { peer: controller.clone() }, &presence),
            )
            .await;
        }
    }
    build_status(&state)
}

/// Manual-control smoke test: queues `Enter`, one relative mouse move and
/// one `A` key tap for the target (or the active peer) to pull, then leaves
/// control in place. Proves the whole forward path without edge switching.
/// Controller-only: refuses unless local mode is Server. Client-dialed: the
/// server queues (request, not dial) — the client applies on its next poll.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_forward_test(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    peerId: Option<String>,
) -> Result<String, StableError> {
    if state.lock()?.mode != ShareMode::Server {
        return Err(fail("share test: not the controller — switch this device to Server mode"));
    }    let want = pick_str(peer_id, peerId).or_else(|| state.lock().ok().and_then(|i| i.active_peer.clone()))
        .ok_or_else(|| fail("share test: pass peerId or take control first"))?;
    let (_ip, _port, fingerprint) = find_peer_target(&state, &want)
        .ok_or_else(|| fail(format!("share test: unknown peer '{want}'")))?;
    if fingerprint.is_empty() {
        return Err(fail("share test: target peer is not paired"));
    }
    // Client-dialed: queue the test batch, claim the holder, no dial. The
    // client pulls on its next poll (~33 ms). Leave-old-first when switching
    // holders; manual intent bypasses cooldown/antiflap like Control.
    let current = state.lock().ok().and_then(|i| i.active_peer.clone());
    if let Some(old) = crate::share::state::leave_old_first(current.as_deref(), &want) {
        crate::share::reverse::publish(&state, &old, InputEvent::Leave { peer: old.clone() });
    }
    crate::share::reverse::publish(&state, &want, InputEvent::Enter { peer: want.clone() });
    crate::share::reverse::publish(&state, &want, InputEvent::MouseRel { dx: 40, dy: 0 });
    crate::share::reverse::publish(&state, &want, InputEvent::KeyDown { keycode: 65, text: String::new() });
    crate::share::reverse::publish(&state, &want, InputEvent::KeyUp { keycode: 65, text: String::new() });
    crate::share::reverse::request_control(&state, &want, crate::share::net::now_ms());
    if let Ok(mut inner) = state.lock() {
        inner.active_peer = Some(want.clone());
        inner.controlled_by = None;
        inner.control_cooldown = None;
    }
    crate::share::capture::set_away(true);
    Ok(format!("queued Enter + MouseRel(40,0) + A tap for {want} (client pulls on next poll)"))
}

/// Current fullscreen gate outcome. Refreshes the stored
/// `fullscreen_paused` flag and reports whether fullscreen currently
/// pauses forwarding.
#[tauri::command]
pub async fn share_get_fullscreen_state(
    state: State<'_, ShareState>,
) -> Result<bool, StableError> {
    let conds = state.lock()?.conditions.clone();
    let paused = crate::share::input::fullscreen_blocks(&conds);
    if let Ok(mut inner) = state.lock() {
        inner.fullscreen_paused = paused;
    }
    Ok(paused)
}

/// Pausing while a controller holds this client must free the cursor: a
/// controlled client runs no forward loop, so the `paused` gate alone
/// would leave it swallowed with no release path (cursor trap — the pause
/// hotkey is the user's panic button and must never be a no-op). The server
/// holder is freed immediately by `pause_release_server_holder` (same tick).
/// Best-effort Leave dial, then clear locally no matter what.
async fn pause_release_controlled_client(state: &ShareState) {
    let controller = state
        .lock()
        .ok()
        .and_then(|inner| {
            if inner.mode != ShareMode::Client {
                return None;
            }
            inner.controlled_by.clone().or(inner.active_peer.clone())
        })
        .filter(|c| !c.trim().is_empty());
    let Some(controller) = controller else { return };
    eprintln!("[share] pause while controlled: dialing Leave to {controller} reason=pause-release");
    // Pause is the panic button: local state clears FIRST so a hung dial
    // can never hold the swallow, then a bounded best-effort Leave frees
    // the controller. Shared Leave helper arms cooldown + antiflap.
    let target = find_peer_target(state, &controller);
    if let Ok(mut inner) = state.lock() {
        inner.note_ownership_leave(&controller, net::now_ms());
    }
    crate::share::capture::force_release_all();
    crate::share::forward::release_clip();
    crate::share::capture::reset_motion();
    if let Some((ip, port, fp)) = target {
        if !fp.is_empty() {
            let own_fp = tls::ensure_identity(state)
                .map(|i| i.fingerprint.clone())
                .unwrap_or_default();
            let presence = net::FramePresence::from_state(state, &own_fp);
            let _ = tokio::time::timeout(
                Duration::from_millis(net::LEAVE_DIAL_TIMEOUT_MS),
                net::send_input_event(
                    &ip,
                    port,
                    &fp,
                    &InputEvent::Leave { peer: controller.clone() },
                    &presence,
                ),
            )
            .await;
        }
    }
}

/// Set the manual pause flag (pause hotkey / Pause button). Pausing stops
/// forwarding like the fullscreen/blocked gates; the forward loop drops
/// control on its next tick, and a server holder is released immediately
/// here too (ownership force path: Leave queued + holder cleared + the
/// three-part exit) so pause never waits a tick to free the cursor.
/// Resuming does not re-enter by itself.
#[tauri::command]
pub async fn share_set_paused(
    state: State<'_, ShareState>,
    paused: bool,
) -> Result<ShareStatusDto, StableError> {
    state.lock()?.paused = paused;
    if paused {
        pause_release_controlled_client(&state).await;
        pause_release_server_holder(&state).await;
    }
    build_status(&state)
}

/// Flip the manual pause flag. The `share:pause-toggle` global hotkey and
/// the Pause/Resume button call this.
#[tauri::command]
pub async fn share_toggle_pause(state: State<'_, ShareState>) -> Result<ShareStatusDto, StableError> {
    let next = !state.lock()?.paused;
    state.lock()?.paused = next;
    if next {
        pause_release_controlled_client(&state).await;
        pause_release_server_holder(&state).await;
    }
    build_status(&state)
}

/// Pause while a server holds a peer: queue `Leave` for the client to pull
/// and free the holder immediately (same-tick, not next-tick). The forward
/// loop would drop it on its next gated tick anyway; this is the immediate
/// half so the panic button never waits. Manual pause is a force path: the
/// three-part exit (swallow flags + anchor/motion reset + OS confine).
async fn pause_release_server_holder(state: &ShareState) {
    let holder = state
        .lock()
        .ok()
        .and_then(|inner| {
            if inner.mode != ShareMode::Server {
                return None;
            }
            inner.active_peer.clone()
        })
        .filter(|h| !h.trim().is_empty());
    let Some(holder) = holder else { return };
    eprintln!("[share] pause while away: leaving {holder} reason=pause-release (queued, freed immediately)");
    crate::share::reverse::publish(state, &holder, InputEvent::Leave { peer: holder.clone() });
    if let Ok(mut inner) = state.lock() {
        inner.note_ownership_leave(&holder, crate::share::net::now_ms());
    }
    crate::share::capture::force_release_all();
    crate::share::forward::release_clip();
    crate::share::capture::reset_motion();
}

/// Read the local OS clipboard (text first, else image). Returns `None`
/// as JSON null when empty. The returned `seq` is the current outbound
/// counter (not bumped); `share_push_clipboard` bumps it on send.
#[tauri::command]
pub async fn share_get_clipboard(
    state: State<'_, ShareState>,
) -> Result<Option<ClipboardPayload>, StableError> {
    let mut payload = match crate::share::clipboard::read_local()? {
        Some(payload) => payload,
        None => return Ok(None),
    };
    let (seq, origin_id) = {
        let inner = state.lock()?;
        let fingerprint = inner.fingerprint.clone();
        (inner.clipboard_seq, fingerprint)
    };
    let origin_id = if origin_id.is_empty() {
        tls::ensure_identity(&state)
            .map(|identity| identity.fingerprint.clone())
            .unwrap_or_default()
    } else {
        origin_id
    };
    payload.seq = seq;
    payload.origin_id = origin_id;
    Ok(Some(payload))
}

/// Flip the clipboard-sync gate. Returns the updated conditions.
#[tauri::command]
pub async fn share_set_clipboard_enabled(
    state: State<'_, ShareState>,
    enabled: bool,
) -> Result<ShareConditions, StableError> {
    let mut inner = state.lock()?;
    inner.conditions.clipboard_enabled = enabled;
    Ok(inner.conditions.clone())
}

/// Push clipboard text to one peer. `peer_id`/`peerId` matches peer ip, id
/// or fingerprint (falls back to the entered peer); the target must be
/// paired (fingerprint-pinned). When `text` is provided it is sent as-is,
/// otherwise the OS clipboard is read. Bumps `clipboard_seq` and marks it
/// applied locally so an echo never loops back.
///
/// Clipboard is bidirectional by design (unlike input, which only the
/// controller sends): either side may push once paired + trusted.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_push_clipboard(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    peerId: Option<String>,
    text: Option<String>,
) -> Result<ClipboardPayload, StableError> {
    let enabled = state.lock()?.conditions.clipboard_enabled;
    if !enabled {
        return Err(StableError::new(
            codes::INTERNAL,
            "share clipboard: sync is disabled",
        ));
    }
    let want = pick_str(peer_id, peerId);
    let (ip, port, fingerprint) = resolve_clipboard_target(&state, want)?;
    let seq = crate::share::clipboard::next_seq(&state)?;
    let origin_id = tls::ensure_identity(&state)?.fingerprint.clone();
    let presence = net::FramePresence::from_state(&state, &origin_id);
    let mut payload = match text.filter(|t| !t.is_empty()) {
        Some(content) => ClipboardPayload::text(content, seq, origin_id.clone()),
        None => crate::share::clipboard::read_local()?.ok_or_else(|| {
            StableError::new(codes::INTERNAL, "share clipboard: local clipboard is empty")
        })?,
    };
    payload.seq = seq;
    payload.origin_id = origin_id.clone();
    net::send_clipboard(&ip, port, &fingerprint, &payload, &presence).await?;
    if let Ok(mut inner) = state.lock() {
        if seq > inner.last_applied_seq {
            inner.last_applied_seq = seq;
        }
    }
    Ok(payload)
}

fn resolve_clipboard_target(
    state: &State<'_, ShareState>,
    peer_id: Option<String>,
) -> Result<(String, u16, String), StableError> {
    let inner = state.lock()?;
    let wanted = peer_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| inner.active_peer.clone());
    let found = wanted.as_deref().and_then(|want| {
        inner
            .peers
            .iter()
            .find(|p| p.ip == want || p.id == want)
            .map(|p| (p.ip.clone(), p.port, p.fingerprint.clone()))
            .or_else(|| {
                inner
                    .trusted_peers
                    .iter()
                    .find(|p| p.ip == want || p.id == want || p.fingerprint == want)
                    .map(|p| (p.ip.clone(), p.port, p.fingerprint.clone()))
            })
    });
    match found {
        Some((ip, peer_port, fingerprint)) => {
            if fingerprint.is_empty() {
                return Err(StableError::new(
                    codes::INTERNAL,
                    "share clipboard: target peer is not paired",
                ));
            }
            // Dial the peer's advertised port, never our own live port.
            let port = if peer_port == 0 { DEFAULT_SHARE_PORT } else { peer_port };
            Ok((ip, port, fingerprint))
        }
        None => Err(StableError::new(
            codes::INTERNAL,
            "share clipboard: no target peer (pass peer_id or enter a peer first)",
        )),
    }
}

/// Current audio relay switches (Phase 1: muted by default).
#[tauri::command]
pub async fn share_get_audio_config(
    state: State<'_, ShareState>,
) -> Result<AudioConfig, StableError> {
    Ok(state.lock()?.audio_config.clone())
}

/// Replace the audio relay switches. Validates Opus ranges; enabling
/// requires at least one source (`shareSystem` or `shareMic`).
#[tauri::command]
pub async fn share_set_audio_config(
    state: State<'_, ShareState>,
    config: AudioConfig,
) -> Result<AudioConfig, StableError> {
    config.validate()?;
    state.lock()?.audio_config = config.clone();
    // Mirror into the lock-free cpal playout level (no-op stub when the
    // `share-audio` feature is off — fields still validate + round-trip).
    crate::share::audio::set_playback_level(config.output_volume, config.muted);
    Ok(config)
}

/// One audio device for frontend pickers.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceDto {
    pub id: String,
    pub name: String,
    pub kind: String,
}

/// Audio devices across cpal hosts as `{id, name, kind}`.
/// Never fails: without the `share-audio` feature (no native audio deps)
/// the list is empty and the frontend hides the picker.
#[tauri::command]
pub async fn share_list_audio_devices() -> Result<Vec<AudioDeviceDto>, StableError> {
    Ok(crate::share::audio::list_device_infos()
        .into_iter()
        .map(|d| AudioDeviceDto {
            id: d.id,
            name: d.name,
            kind: d.kind,
        })
        .collect())
}

/// Live audio streaming snapshot for the frontend indicator.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AudioStreamDto {
    pub streaming: bool,
    pub receiving: bool,
    pub queue_frames: usize,
    pub last_error: Option<String>,
    pub capture_source: String,
    /// Live server playback level for incoming client audio, 0-100.
    pub output_volume: u8,
    /// Live server playback mute for incoming client audio.
    pub muted: bool,
    /// Live client capture pre-gain, 0-100.
    pub input_gain: u8,
}

fn build_audio_state(state: &ShareState) -> Result<AudioStreamDto, StableError> {
    let inner = state.lock()?;
    let age_ms = crate::share::net::now_ms().saturating_sub(inner.audio_last_rx_ms);
    Ok(AudioStreamDto {
        streaming: inner.audio_streaming,
        receiving: inner.audio_last_rx_ms != 0 && age_ms < 3000,
        queue_frames: inner.audio_queue_depth,
        last_error: inner.audio_last_error.clone(),
        capture_source: crate::share::audio::capture_source_name().to_string(),
        output_volume: inner.audio_config.output_volume,
        muted: inner.audio_config.muted,
        input_gain: inner.audio_config.input_gain,
    })
}

/// Streaming snapshot: capture flag, recent-receive flag, jitter depth,
/// last capture/playout error and the platform capture source.
#[tauri::command]
pub async fn share_get_audio_state(
    state: State<'_, ShareState>,
) -> Result<AudioStreamDto, StableError> {
    build_audio_state(&state)
}

/// Resolve an audio dial target (peer id, ip or fingerprint; falls back to
/// the entered peer). Returns `(ip, port, fingerprint)`.
fn resolve_audio_target(
    state: &ShareState,
    want: Option<String>,
) -> Result<(String, u16, String), StableError> {
    let inner = state.lock()?;
    let wanted = want
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| inner.active_peer.clone());
    let found = wanted.as_deref().and_then(|w| find_peer_target(state, w));
    match found {
        Some((ip, peer_port, fingerprint)) => {
            if fingerprint.is_empty() {
                return Err(fail("share audio: target peer is not paired"));
            }
            let port = if peer_port == 0 { DEFAULT_SHARE_PORT } else { peer_port };
            Ok((ip, port, fingerprint))
        }
        None => Err(fail(
            "share audio: no target peer (pass peerId or take control first)",
        )),
    }
}

/// Push one pre-encoded Opus batch (base64 packets, 1-8) to a paired peer
/// over a single TLS connection. Test/smoke path for the batched frame;
/// the capture loop uses the same wire shape.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_push_audio_batch(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    peerId: Option<String>,
    packets: Vec<String>,
) -> Result<usize, StableError> {
    let (ip, port, fingerprint) = resolve_audio_target(&state, pick_str(peer_id, peerId))?;
    let raw = crate::share::audio::decode_batch_b64(&packets)?;
    let own_fp = tls::ensure_identity(&state)?.fingerprint.clone();
    crate::share::audio::send_audio_batch(&ip, port, &fingerprint, &own_fp, &raw).await?;
    Ok(raw.len())
}

/// Start the background capture loop (client side): loopback+mic at
/// 48 kHz mono, Opus 32 kbps, 5 frames (100 ms) per TLS send to the target
/// peer. Requires a valid audio config (enabled + a source); records the
/// failure in the stream state instead of only returning it.
#[allow(non_snake_case)]
#[tauri::command]
pub async fn share_start_audio_stream(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    peerId: Option<String>,
) -> Result<AudioStreamDto, StableError> {
    let (ip, port, fingerprint) = resolve_audio_target(&state, pick_str(peer_id, peerId))?;
    let own_fp = tls::ensure_identity(&state)?.fingerprint.clone();
    crate::share::audio::spawn_capture_loop((*state).clone(), ip, port, fingerprint, own_fp)?;
    build_audio_state(&state)
}

/// Stop the background capture loop. Idempotent.
#[tauri::command]
pub async fn share_stop_audio_stream(
    state: State<'_, ShareState>,
) -> Result<AudioStreamDto, StableError> {
    crate::share::audio::stop_capture_loop(&state)?;
    build_audio_state(&state)
}
