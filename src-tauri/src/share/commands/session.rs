//! Session lifecycle, discovery, manual peer, pairing, layout, peer flags,
//! port, and OS permission commands for Vault Share.

use std::collections::HashMap;

use serde::Serialize;
use tauri::State;

use crate::error::StableError;
use crate::share::capture::{self, SharePermissions};
use crate::share::discovery;
use crate::share::input::PeerEdge;
use crate::share::net;
use crate::share::pairing;
use crate::share::state::{PeerInfo, ShareMode, ShareState, TrustedPeer, DEFAULT_SHARE_PORT};
use crate::share::store;
use crate::share::tls;

use super::{
    build_status, fail, latest_session, peer_dial_candidates_locked, pick_str, split_ip_port,
    start_runtime_loops, stop_runtime_loops, ShareStatusDto,
};

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PairingStartDto {
    pub session_id: String,
    pub codes: Vec<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PairingStatusDto {
    pub phase: String,
    pub message: String,
    pub session_id: Option<String>,
    pub codes: Vec<String>,
    pub role: String,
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
    {
        let mut inner = state.lock()?;
        if enabled && inner.mode == ShareMode::Off {
            inner.mode = ShareMode::Server;
        }
        inner.enabled = enabled;
        if !enabled {
            inner.force_reset_ownership();
            inner.audio_streaming = false;
        }
    }
    if enabled {
        start_runtime_loops(&state).await?;
    } else {
        stop_runtime_loops(&state);
    }
    store::persist_state(&state);
    build_status(&state)
}

#[tauri::command]
pub async fn share_set_mode(
    state: State<'_, ShareState>,
    mode: String,
) -> Result<ShareStatusDto, StableError> {
    let parsed =
        ShareMode::parse(&mode).ok_or_else(|| fail(format!("share: invalid mode '{mode}'")))?;
    let active_after = {
        let mut inner = state.lock()?;
        let prev = inner.mode;
        if prev != parsed {
            inner.force_reset_ownership();
            inner.audio_streaming = false;
        }
        inner.mode = parsed;
        inner.enabled = parsed != ShareMode::Off;
        inner.enabled
    };
    if parsed == ShareMode::Off || !active_after {
        stop_runtime_loops(&state);
    } else {
        let _ = net::stop_server(&state);
        start_runtime_loops(&state).await?;
    }
    store::persist_state(&state);
    build_status(&state)
}

#[tauri::command]
pub async fn share_set_device_name(
    state: State<'_, ShareState>,
    device_name: String,
) -> Result<ShareStatusDto, StableError> {
    let clean = device_name.trim().to_string();
    if clean.is_empty() {
        return Err(fail("share: device name cannot be empty"));
    }
    state.set_device_name(clean);
    discovery::sync_advertise(&state);
    store::persist_state(&state);
    build_status(&state)
}

#[tauri::command]
pub async fn share_set_port(
    state: State<'_, ShareState>,
    port: u16,
) -> Result<ShareStatusDto, StableError> {
    if port == 0 {
        return Err(fail("share: port must be between 1 and 65535"));
    }
    let was_enabled = {
        let mut inner = state.lock()?;
        inner.port = port;
        inner.conditions.port = port;
        inner.enabled && inner.mode != ShareMode::Off
    };
    if was_enabled {
        let _ = net::stop_server(&state);
        net::start_server(state.inner().clone(), port).await?;
        discovery::sync_advertise(&state);
    }
    store::persist_state(&state);
    build_status(&state)
}

#[tauri::command]
pub async fn share_get_fingerprint(state: State<'_, ShareState>) -> Result<String, StableError> {
    let identity = tls::ensure_identity(&state)?;
    Ok(identity.fingerprint.clone())
}

#[tauri::command]
pub async fn share_discover_peers(
    state: State<'_, ShareState>,
    timeout_secs: Option<u64>,
) -> Result<Vec<PeerInfo>, StableError> {
    let _ = discovery::browse_peers(&state, timeout_secs).await?;
    Ok(state.lock()?.peers.clone())
}

#[tauri::command]
pub async fn share_add_manual_peer(
    state: State<'_, ShareState>,
    address: String,
    port: Option<u16>,
) -> Result<PeerInfo, StableError> {
    let (enabled, mode) = {
        let inner = state.lock()?;
        (inner.enabled, inner.mode)
    };
    if !enabled {
        return Err(fail("share: enable Vault Share before adding a peer"));
    }
    if let Some(reason) = ShareMode::client_dial_block_reason(mode) {
        return Err(fail(format!("share add peer: {reason}")));
    }
    let (ip, parsed_port) = split_ip_port(&address, port.unwrap_or(DEFAULT_SHARE_PORT));
    let target_port = port.unwrap_or(parsed_port);
    if target_port == 0 {
        return Err(fail("share: port must be 1-65535"));
    }
    let fp = net::fetch_peer_fingerprint(&ip, target_port).await?;
    Ok(net::note_manual_peer(&state, &ip, target_port, &fp))
}

#[tauri::command]
pub async fn share_pairing_start(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
    ip: Option<String>,
    port: Option<u16>,
) -> Result<PairingStartDto, StableError> {
    let pid = pick_str(peer_id, None);
    let (candidates, target_port) = if !pid.is_empty() {
        let inner = state.lock()?;
        if let Some((cands, tport, _)) = peer_dial_candidates_locked(&inner, &pid) {
            (cands, tport)
        } else {
            return Err(fail(format!("share pairing: unknown peer '{pid}'")));
        }
    } else {
        let raw_ip = pick_str(ip, None);
        if raw_ip.is_empty() {
            return Err(fail("share pairing: peerId or ip is required"));
        }
        let (tip, tport) = split_ip_port(&raw_ip, port.unwrap_or(DEFAULT_SHARE_PORT));
        (vec![tip], tport)
    };
    let effective_port = port.unwrap_or(target_port);
    let (sid, codes) =
        pairing::run_initiator_candidates(&state, &candidates, effective_port).await?;
    Ok(PairingStartDto {
        session_id: sid,
        codes: codes.to_vec(),
    })
}

#[tauri::command]
pub async fn share_pairing_codes(
    state: State<'_, ShareState>,
    session_id: Option<String>,
) -> Result<Vec<String>, StableError> {
    pairing::sweep_pairing_sessions(&state);
    let inner = state.lock()?;
    let sid = pick_str(session_id, None);
    let sess = if sid.is_empty() {
        latest_session(&inner)
    } else {
        inner.pairing_sessions.get(&sid).cloned()
    };
    Ok(sess.map(|s| s.codes.to_vec()).unwrap_or_default())
}

#[tauri::command]
pub async fn share_pairing_status(
    state: State<'_, ShareState>,
    session_id: Option<String>,
) -> Result<PairingStatusDto, StableError> {
    pairing::sweep_pairing_sessions(&state);
    let inner = state.lock()?;
    let sid = pick_str(session_id, None);
    let session = if sid.is_empty() {
        latest_session(&inner)
    } else {
        inner.pairing_sessions.get(&sid).cloned()
    };
    match session {
        None => Ok(PairingStatusDto {
            phase: "idle".to_string(),
            message: "No pairing in progress.".to_string(),
            session_id: None,
            codes: Vec::new(),
            role: String::new(),
        }),
        Some(s) => {
            let peer = if s.peer_hostname.is_empty() {
                s.peer_ip.clone()
            } else {
                s.peer_hostname.clone()
            };
            let (phase, message, codes) = if s.local_pick.is_some() {
                (
                    "verifying",
                    format!("Code sent. Waiting for {peer}..."),
                    s.codes.to_vec(),
                )
            } else if s.role == "responder" {
                (
                    "show_single",
                    format!(
                        "Show this code to {peer}. Waiting for them to pick it - no tap needed here."
                    ),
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

#[tauri::command]
pub async fn share_pairing_pick(
    state: State<'_, ShareState>,
    session_id: Option<String>,
    code: String,
) -> Result<bool, StableError> {
    let sid = {
        let inner = state.lock()?;
        let want = pick_str(session_id, None);
        if want.is_empty() {
            latest_session(&inner)
                .map(|s| s.id)
                .ok_or_else(|| fail("share pairing: no active session"))?
        } else {
            want
        }
    };
    pairing::run_pick(&state, &sid, &code).await
}

#[tauri::command]
pub async fn share_pairing_cancel(
    state: State<'_, ShareState>,
    session_id: Option<String>,
) -> Result<(), StableError> {
    let mut inner = state.lock()?;
    let sid = pick_str(session_id, None);
    if sid.is_empty() {
        inner.pairing_sessions.clear();
    } else {
        inner.pairing_sessions.remove(&sid);
    }
    Ok(())
}

#[tauri::command]
pub async fn share_list_trusted(
    state: State<'_, ShareState>,
) -> Result<Vec<TrustedPeer>, StableError> {
    Ok(state.lock()?.trusted_peers.clone())
}

#[tauri::command]
pub async fn share_unpair(
    state: State<'_, ShareState>,
    peer_id: String,
) -> Result<Vec<TrustedPeer>, StableError> {
    let clean = peer_id.trim();
    let list = {
        let mut inner = state.lock()?;
        inner
            .trusted_peers
            .retain(|p| p.id != clean && p.fingerprint != clean);
        inner.layout.remove(clean);
        if inner.active_peer.as_deref() == Some(clean) {
            inner.force_reset_ownership();
        }
        inner.trusted_peers.clone()
    };
    store::persist_state(&state);
    Ok(list)
}

#[tauri::command]
pub async fn share_set_layout(
    state: State<'_, ShareState>,
    peer_id: String,
    position: String,
) -> Result<HashMap<String, String>, StableError> {
    let clean_peer = peer_id.trim().to_string();
    let clean_pos = position.trim().to_lowercase();
    let out = {
        let mut inner = state.lock()?;
        if clean_pos.is_empty() || clean_pos == "none" {
            inner.layout.remove(&clean_peer);
            for tp in &mut inner.trusted_peers {
                if tp.id == clean_peer || tp.fingerprint == clean_peer {
                    tp.layout_position = None;
                }
            }
            for p in &mut inner.peers {
                if p.id == clean_peer || p.fingerprint == clean_peer {
                    p.layout_position = None;
                }
            }
        } else {
            let edge = PeerEdge::parse(&clean_pos)
                .ok_or_else(|| fail(format!("share: invalid layout position '{position}'")))?;
            inner.layout.insert(clean_peer.clone(), edge);
            for tp in &mut inner.trusted_peers {
                if tp.id == clean_peer || tp.fingerprint == clean_peer {
                    tp.layout_position = Some(edge.as_str().to_string());
                }
            }
            for p in &mut inner.peers {
                if p.id == clean_peer || p.fingerprint == clean_peer {
                    p.layout_position = Some(edge.as_str().to_string());
                }
            }
        }
        inner
            .layout
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().to_string()))
            .collect::<HashMap<String, String>>()
    };
    store::persist_state(&state);
    Ok(out)
}

#[tauri::command]
pub async fn share_set_peer_flags(
    state: State<'_, ShareState>,
    peer_id: String,
    flags: serde_json::Value,
) -> Result<TrustedPeer, StableError> {
    let clean = peer_id.trim();
    let mouse = flags
        .get("mouseEnabled")
        .or_else(|| flags.get("mouse_enabled"))
        .and_then(|v| v.as_bool());
    let keyboard = flags
        .get("keyboardEnabled")
        .or_else(|| flags.get("keyboard_enabled"))
        .and_then(|v| v.as_bool());
    let clipboard = flags
        .get("clipboardEnabled")
        .or_else(|| flags.get("clipboard_enabled"))
        .and_then(|v| v.as_bool());
    let audio = flags
        .get("audioEnabled")
        .or_else(|| flags.get("audio_enabled"))
        .and_then(|v| v.as_bool());

    let updated = {
        let mut inner = state.lock()?;
        if let Some(p) = inner
            .peers
            .iter_mut()
            .find(|p| p.id == clean || p.fingerprint == clean)
        {
            if let Some(v) = mouse { p.mouse_enabled = v; }
            if let Some(v) = keyboard { p.keyboard_enabled = v; }
            if let Some(v) = clipboard { p.clipboard_enabled = v; }
            if let Some(v) = audio { p.audio_enabled = v; }
        }
        let tp = inner
            .trusted_peers
            .iter_mut()
            .find(|p| p.id == clean || p.fingerprint == clean)
            .ok_or_else(|| fail(format!("share: trusted peer '{clean}' not found")))?;
        if let Some(v) = mouse { tp.mouse_enabled = v; }
        if let Some(v) = keyboard { tp.keyboard_enabled = v; }
        if let Some(v) = clipboard { tp.clipboard_enabled = v; }
        if let Some(v) = audio { tp.audio_enabled = v; }
        tp.clone()
    };
    store::persist_state(&state);
    Ok(updated)
}

#[tauri::command]
pub async fn share_set_peer_address(
    state: State<'_, ShareState>,
    peer_id: String,
    ip: String,
) -> Result<ShareStatusDto, StableError> {
    let clean_peer = peer_id.trim();
    let clean_ip = ip.trim().to_string();
    if clean_ip.is_empty() {
        return Err(fail("share: address cannot be empty"));
    }
    {
        let mut inner = state.lock()?;
        for p in &mut inner.peers {
            if p.id == clean_peer || p.fingerprint == clean_peer {
                p.ip = clean_ip.clone();
            }
        }
        for tp in &mut inner.trusted_peers {
            if tp.id == clean_peer || tp.fingerprint == clean_peer {
                tp.ip = clean_ip.clone();
            }
        }
    }
    store::persist_state(&state);
    build_status(&state)
}

#[tauri::command]
pub async fn share_get_permissions(
    state: State<'_, ShareState>,
) -> Result<SharePermissions, StableError> {
    let uipi = state.lock().map(|i| i.uipi_blocked).unwrap_or(false)
        || crate::share::input::is_uipi_blocked();
    Ok(capture::check_permissions(uipi))
}
