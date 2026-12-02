//! Tauri commands for Vault Share, split cleanly by domain:
//! `session` (lifecycle, discovery, pairing, layout, permissions),
//! `control` (edge forwarding, conditions, pause, clipboard), and
//! `audio` (config, device listing, capture/playout control).

pub mod audio;
pub mod control;
pub mod session;

pub use audio::*;
pub use control::*;
pub use session::*;

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use serde::Serialize;

use crate::error::{codes, StableError};
use crate::share::capture;
use crate::share::clipboard;
use crate::share::discovery;
use crate::share::forward;
use crate::share::input;
use crate::share::net;
use crate::share::reverse;
use crate::share::state::{
    PairingSession, PeerInfo, ServerOwnership, ShareInner, ShareMode, ShareState, DEFAULT_SHARE_PORT,
};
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
    #[serde(default)]
    pub paused: bool,
    #[serde(default, alias = "controlled_by")]
    pub controlled_by: Option<String>,
    #[serde(default, alias = "controlled_peer_id")]
    pub controlled_peer_id: Option<String>,
    #[serde(default, alias = "controller_id")]
    pub controller_id: Option<String>,
    pub layout: HashMap<String, String>,
    #[serde(default)]
    pub holder: Option<String>,
    #[serde(default)]
    pub ownership: String,
    #[serde(default, alias = "last_poll_ms")]
    pub last_poll_ms: i64,
    #[serde(default, alias = "queue_depth")]
    pub queue_depth: usize,
    #[serde(default, alias = "fail_count")]
    pub fail_count: u32,
    #[serde(default, alias = "applied_enter")]
    pub applied_enter: bool,
    #[serde(default, alias = "uipi_blocked")]
    pub uipi_blocked: bool,
}

pub(crate) fn fail(what: impl Into<String>) -> StableError {
    StableError::new(codes::INTERNAL, what.into())
}

pub(crate) fn pick_str(v: Option<String>, fallback: Option<String>) -> String {
    v.or(fallback).unwrap_or_default().trim().to_string()
}

pub(crate) fn split_ip_port(raw: &str, fallback_port: u16) -> (String, u16) {
    let trimmed = raw.trim();
    if let Some((ip, p)) = trimmed.rsplit_once(':') {
        if !ip.contains(']') || ip.starts_with('[') {
            if let Ok(port) = p.parse::<u16>() {
                return (ip.trim_matches(['[', ']']).to_string(), port);
            }
        }
    }
    (trimmed.trim_matches(['[', ']']).to_string(), fallback_port)
}

/// Non-reentrant peer lookup while `ShareState` lock is ALREADY held.
pub(crate) fn find_peer_target_locked(
    inner: &ShareInner,
    want: &str,
) -> Option<(String, u16, String)> {
    let clean = want.trim();
    if let Some(t) = inner
        .trusted_peers
        .iter()
        .find(|p| p.id == clean || p.fingerprint == clean)
    {
        if !t.ip.is_empty() && !t.fingerprint.is_empty() {
            let live_port = inner
                .peers
                .iter()
                .find(|p| p.id == t.id || p.fingerprint == t.fingerprint)
                .map(|p| p.port)
                .filter(|p| *p != 0)
                .unwrap_or(if t.port == 0 { DEFAULT_SHARE_PORT } else { t.port });
            return Some((t.ip.clone(), live_port, t.fingerprint.clone()));
        }
    }
    inner
        .peers
        .iter()
        .find(|p| p.id == clean || p.fingerprint == clean)
        .filter(|p| !p.ip.is_empty() && !p.fingerprint.is_empty())
        .map(|p| {
            (
                p.ip.clone(),
                if p.port == 0 { DEFAULT_SHARE_PORT } else { p.port },
                p.fingerprint.clone(),
            )
        })
}

pub(crate) fn find_peer_target(
    state: &ShareState,
    want: &str,
) -> Result<(String, u16, String), StableError> {
    let inner = state.lock()?;
    find_peer_target_locked(&inner, want)
        .ok_or_else(|| fail(format!("share: unknown peer target '{want}'")))
}

/// Ordered candidate IPv4/IPv6 dial targets for `want` while `ShareState` lock
/// is held: current `peer.ip` first, then any remaining advertised `addresses`
/// sorted host-first, returning `(candidates, port, fingerprint)`.
pub(crate) fn peer_dial_candidates_locked(
    inner: &ShareInner,
    want: &str,
) -> Option<(Vec<String>, u16, String)> {
    let clean = want.trim();
    let trusted = inner
        .trusted_peers
        .iter()
        .find(|p| p.id == clean || p.fingerprint == clean);
    let live = inner.peers.iter().find(|p| {
        p.id == clean
            || p.fingerprint == clean
            || trusted.is_some_and(|t| {
                p.id == t.id
                    || p.fingerprint == t.fingerprint
                    || p.id == t.fingerprint
                    || p.fingerprint == t.id
            })
    });
    let fp = trusted
        .map(|p| p.fingerprint.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            live.map(|p| p.fingerprint.clone())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_default();
    if fp.is_empty() {
        return None;
    }
    let port = live
        .map(|p| p.port)
        .filter(|p| *p != 0)
        .or_else(|| trusted.map(|p| p.port).filter(|p| *p != 0))
        .unwrap_or(DEFAULT_SHARE_PORT);

    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |ip: &str| {
        let trimmed = ip.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    };
    if let Some(p) = live {
        push_unique(&p.ip);
        for a in &p.addresses {
            push_unique(a);
        }
    }
    if let Some(t) = trusted {
        push_unique(&t.ip);
        for a in &t.addresses {
            push_unique(a);
        }
    }
    if out.is_empty() {
        return None;
    }
    // Keep current primary IP first, sort remaining candidates by rank.
    if out.len() > 1 {
        let mut rest = out.split_off(1);
        rest.sort_by_key(|a| (discovery::rank_ip_str(a), a.clone()));
        out.extend(rest);
    }
    Some((out, if port == 0 { DEFAULT_SHARE_PORT } else { port }, fp))
}

/// Record the working dial IP on both `trusted_peers` and `peers` when a multi-IP
/// fallback dial succeeds on a secondary candidate.
pub(crate) fn remember_working_peer_ip(state: &ShareState, peer_id: &str, working_ip: &str) {
    let clean = peer_id.trim();
    let clean_ip = working_ip.trim();
    if clean.is_empty() || clean_ip.is_empty() {
        return;
    }
    let changed = if let Ok(mut inner) = state.lock() {
        let mut updated = false;
        for tp in &mut inner.trusted_peers {
            if (tp.id == clean || tp.fingerprint == clean) && tp.ip != clean_ip {
                tp.ip = clean_ip.to_string();
                updated = true;
            }
        }
        for p in &mut inner.peers {
            if (p.id == clean || p.fingerprint == clean) && p.ip != clean_ip {
                p.ip = clean_ip.to_string();
                updated = true;
            }
        }
        updated
    } else {
        false
    };
    if changed {
        crate::share::store::persist_state(state);
    }
}

pub(crate) fn latest_session(inner: &ShareInner) -> Option<PairingSession> {
    inner
        .pairing_sessions
        .values()
        .max_by_key(|s| s.created_ms)
        .cloned()
}

pub fn build_status(state: &ShareState) -> Result<ShareStatusDto, StableError> {
    let identity = tls::ensure_identity(state)?;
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
        uipi_flag,
        layout,
    ) = {
        let inner = state.lock()?;
        let active = inner.active_peer.clone();
        let (controlled_peer_id, controller_id) = match inner.mode {
            ShareMode::Server => (active.clone(), None),
            ShareMode::Client => (None, inner.controlled_by.clone().or(active.clone())),
            ShareMode::Off => (None, None),
        };
        let holder = active.clone().or(inner.controlled_by.clone());
        let holder_ref = holder.clone().unwrap_or_default();
        let last_poll_ms = if inner.mode == ShareMode::Client {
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
                            inner
                                .last_client_poll_ms
                                .get(&p.id)
                                .copied()
                                .or_else(|| inner.last_client_poll_ms.get(&p.fingerprint).copied())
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
            inner.uipi_blocked,
            inner
                .layout
                .iter()
                .map(|(id, edge)| (id.clone(), edge.as_str().to_string()))
                .collect::<HashMap<String, String>>(),
        )
    };
    let queue_depth = if holder_ref.is_empty() {
        0
    } else {
        reverse::queued_len(state, &holder_ref) + reverse::unacked_len(state, &holder_ref)
    };
    let fail_count = input::inject_fail_count().saturating_add(forward::motion_fail_count());
    let applied_enter = if holder_ref.is_empty() {
        false
    } else {
        reverse::enter_ack_confirmed(state, &holder_ref)
    };
    let ownership = if holder_ref.is_empty() {
        "local".to_string()
    } else {
        match forward::server_ownership(state, &holder_ref) {
            ServerOwnership::Local => "local",
            ServerOwnership::Entering { .. } => "entering",
            ServerOwnership::Away { .. } => "away",
            ServerOwnership::Leaving { .. } => "leaving",
        }
        .to_string()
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
        uipi_blocked: uipi_flag || input::is_uipi_blocked(),
    })
}

pub(crate) async fn start_runtime_loops(state: &ShareState) -> Result<(), StableError> {
    let _ = tls::ensure_identity(state)?;
    let (enabled, mode, port) = {
        let inner = state.lock()?;
        (inner.enabled, inner.mode, inner.port)
    };
    if !enabled || mode == ShareMode::Off {
        return Ok(());
    }
    net::start_server(state.clone(), port).await?;
    discovery::sync_advertise(state);
    if let Err(e) = capture::ensure_hooks_started() {
        eprintln!("[share] hooks start skipped: {e}");
    }
    forward::ensure_forward_loop(state.clone());
    forward::ensure_release_watcher(state.clone());
    reverse::ensure_client_poll_loop(state.clone());
    clipboard::ensure_clipboard_watcher(state.clone());
    Ok(())
}

pub(crate) fn stop_runtime_loops(state: &ShareState) {
    let _ = net::stop_server(state);
    discovery::stop_advertise();
    capture::stop_hooks();
    crate::share::audio::stop_all_audio(state);
    capture::force_release_all();
    forward::release_clip();
    capture::reset_motion();
}

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;
