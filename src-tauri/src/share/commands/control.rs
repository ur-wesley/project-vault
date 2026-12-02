//! Input control, condition gates, pause, and clipboard sync commands for Vault Share.

use std::time::Duration;

use tauri::State;

use crate::error::StableError;
use crate::share::capture;
use crate::share::clipboard::{self, ClipboardPayload};
use crate::share::discovery;
use crate::share::forward;
use crate::share::input::{self, InputEvent, ShareConditions};
use crate::share::net::{self, FramePresence};
use crate::share::reverse;
use crate::share::state::{ShareMode, ShareState};
use crate::share::store;
use crate::share::tls;

use super::{build_status, fail, find_peer_target, ShareStatusDto};

#[tauri::command]
pub async fn share_get_conditions(
    state: State<'_, ShareState>,
) -> Result<ShareConditions, StableError> {
    Ok(state.lock()?.conditions.clone())
}

#[tauri::command]
pub async fn share_set_conditions(
    state: State<'_, ShareState>,
    conditions: ShareConditions,
) -> Result<ShareConditions, StableError> {
    capture::set_lock_vk(capture::parse_lock_vk(&conditions.lock_hotkey));
    let (port_changed, running) = {
        let mut inner = state.lock()?;
        let new_port = if conditions.port == 0 {
            inner.port
        } else {
            conditions.port
        };
        let port_changed = new_port != inner.port;
        inner.port = new_port;
        inner.conditions = ShareConditions {
            port: new_port,
            ..conditions.clone()
        };
        (port_changed, inner.enabled && inner.mode != ShareMode::Off)
    };
    if port_changed && running {
        let port = state.lock()?.port;
        let _ = net::stop_server(&state);
        net::start_server(state.inner().clone(), port).await?;
        discovery::sync_advertise(&state);
    }
    store::persist_state(&state);
    Ok(state.lock()?.conditions.clone())
}

#[tauri::command]
pub async fn share_send_input(
    state: State<'_, ShareState>,
    event: InputEvent,
    peer_id: Option<String>,
    force: Option<bool>,
) -> Result<(), StableError> {
    let target_peer = match peer_id {
        Some(p) if !p.trim().is_empty() => p.trim().to_string(),
        _ => state
            .lock()?
            .active_peer
            .clone()
            .ok_or_else(|| fail("share: no active peer"))?,
    };
    let (enabled, mode, conds, fs_paused, paused) = {
        let inner = state.lock()?;
        (
            inner.enabled,
            inner.mode,
            inner.conditions.clone(),
            inner.fullscreen_paused,
            inner.paused,
        )
    };
    if !force.unwrap_or(false)
        && !input::should_forward(
            enabled,
            mode,
            fs_paused || paused || input::fullscreen_blocks(&conds),
            input::foreground_app_blocked(&conds.blocked_apps),
        )
    {
        return Err(fail("share: forwarding is currently paused or gated"));
    }
    let (ip, port, fp) = find_peer_target(&state, &target_peer)?;
    let own_id = tls::ensure_identity(&state)?;
    let presence = FramePresence::from_state(&state, &own_id.fingerprint);
    net::send_input_event(&ip, port, &fp, &event, &presence, Some(&own_id)).await
}

#[tauri::command]
pub async fn share_set_active_peer(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
) -> Result<ShareStatusDto, StableError> {
    let want = peer_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let now = net::now_ms();
    match want {
        None => {
            let prev = {
                let mut inner = state.lock()?;
                let prev = inner.active_peer.clone();
                if let Some(ref p) = prev {
                    inner.note_ownership_leave(p, now);
                } else {
                    inner.force_reset_ownership();
                }
                prev
            };
            if let Some(p) = prev {
                reverse::publish(&state, &p, InputEvent::Leave { peer: p.clone() });
            }
            capture::force_release_all();
            forward::release_clip();
            capture::reset_motion();
        }
        Some(next) => {
            let (enabled, mode) = {
                let inner = state.lock()?;
                (inner.enabled, inner.mode)
            };
            if !enabled || mode != ShareMode::Server {
                return Err(fail(
                    "share: switch to Server mode and enable Share to control a peer",
                ));
            }
            if let Some(reason) = forward::enter_block_reason(&state, &next) {
                return Err(fail(format!("share: cannot control peer ({reason})")));
            }
            let _ = find_peer_target(&state, &next)?;
            let prev = {
                let mut inner = state.lock()?;
                let prev = inner.active_peer.clone();
                inner.active_peer = Some(next.clone());
                inner.control_cooldown = None;
                inner.last_client_poll_ms.insert(next.clone(), now);
                prev
            };
            if let Some(old) = prev.filter(|p| p != &next) {
                reverse::publish(&state, &old, InputEvent::Leave { peer: old.clone() });
            }
            // Single Enter publish via request_control (never double-publish).
            reverse::request_control(&state, &next, now);
            clipboard::sync_on_enter(state.inner().clone(), next);
        }
    }
    build_status(&state)
}

#[tauri::command]
pub async fn share_release_control(
    state: State<'_, ShareState>,
) -> Result<ShareStatusDto, StableError> {
    let controller = state
        .lock()?
        .controlled_by
        .clone()
        .or_else(|| state.lock().ok().and_then(|i| i.active_peer.clone()));
    if let Some(ctrl) = controller {
        if let Ok((ip, port, fp)) = find_peer_target(&state, &ctrl) {
            let own_id = tls::ensure_identity(&state).ok();
            let own_fp = own_id
                .as_ref()
                .map(|i| i.fingerprint.clone())
                .unwrap_or_default();
            let presence = FramePresence::from_state(&state, &own_fp);
            let _ = tokio::time::timeout(
                Duration::from_millis(net::LEAVE_DIAL_TIMEOUT_MS),
                net::send_input_event(
                    &ip,
                    port,
                    &fp,
                    &InputEvent::Leave { peer: ctrl.clone() },
                    &presence,
                    own_id.as_deref(),
                ),
            )
            .await;
        }
        if let Ok(mut inner) = state.lock() {
            inner.note_ownership_leave(&ctrl, net::now_ms());
        }
    } else if let Ok(mut inner) = state.lock() {
        inner.force_reset_ownership();
    }
    capture::force_release_all();
    forward::release_clip();
    capture::reset_motion();
    build_status(&state)
}

#[tauri::command]
pub async fn share_forward_test(
    state: State<'_, ShareState>,
    peer_id: Option<String>,
) -> Result<String, StableError> {
    let target = match peer_id {
        Some(p) if !p.trim().is_empty() => p.trim().to_string(),
        _ => state
            .lock()?
            .trusted_peers
            .first()
            .map(|p| p.id.clone())
            .ok_or_else(|| fail("share test: no trusted peer available"))?,
    };
    let _ = find_peer_target(&state, &target)?;
    let now = net::now_ms();
    {
        let mut inner = state.lock()?;
        if inner.active_peer.is_none() {
            inner.active_peer = Some(target.clone());
        }
        inner.last_client_poll_ms.insert(target.clone(), now);
    }
    reverse::request_control(&state, &target, now);
    reverse::publish(&state, &target, InputEvent::MouseRel { dx: 18, dy: 0 });
    reverse::publish(
        &state,
        &target,
        InputEvent::KeyDown {
            keycode: 0x41,
            text: "a".to_string(),
            hid: 0x04,
            scancode: 0x1E,
            extended: false,
        },
    );
    reverse::publish(
        &state,
        &target,
        InputEvent::KeyUp {
            keycode: 0x41,
            text: String::new(),
            hid: 0x04,
            scancode: 0x1E,
            extended: false,
        },
    );
    Ok(format!("Queued forward test events for {target}"))
}

#[tauri::command]
pub async fn share_get_fullscreen_state(state: State<'_, ShareState>) -> Result<bool, StableError> {
    let conds = state.lock()?.conditions.clone();
    let fs = input::fullscreen_blocks(&conds);
    if let Ok(mut inner) = state.lock() {
        inner.fullscreen_paused = fs;
    }
    Ok(fs)
}

#[tauri::command]
pub async fn share_set_paused(
    state: State<'_, ShareState>,
    paused: bool,
) -> Result<ShareStatusDto, StableError> {
    {
        let mut inner = state.lock()?;
        inner.paused = paused;
        if paused {
            inner.force_reset_ownership();
        }
    }
    if paused {
        capture::force_release_all();
        forward::release_clip();
        capture::reset_motion();
    }
    build_status(&state)
}

#[tauri::command]
pub async fn share_toggle_pause(
    state: State<'_, ShareState>,
) -> Result<ShareStatusDto, StableError> {
    let paused = {
        let mut inner = state.lock()?;
        inner.paused = !inner.paused;
        if inner.paused {
            inner.force_reset_ownership();
        }
        inner.paused
    };
    if paused {
        capture::force_release_all();
        forward::release_clip();
        capture::reset_motion();
    }
    build_status(&state)
}

#[tauri::command]
pub async fn share_get_clipboard(
    _state: State<'_, ShareState>,
) -> Result<Option<ClipboardPayload>, StableError> {
    clipboard::read_local()
}

#[tauri::command]
pub async fn share_set_clipboard_enabled(
    state: State<'_, ShareState>,
    enabled: bool,
) -> Result<bool, StableError> {
    state.lock()?.conditions.clipboard_enabled = enabled;
    store::persist_state(&state);
    Ok(enabled)
}

#[tauri::command]
pub async fn share_push_clipboard(
    state: State<'_, ShareState>,
    text: Option<String>,
    peer_id: Option<String>,
) -> Result<ClipboardPayload, StableError> {
    let (enabled, clip_enabled, active, first_trusted) = {
        let inner = state.lock()?;
        (
            inner.enabled,
            inner.conditions.clipboard_enabled,
            inner.active_peer.clone(),
            inner.trusted_peers.first().map(|p| p.id.clone()),
        )
    };
    if !enabled || !clip_enabled {
        return Err(fail("share clipboard: sharing or clipboard sync is disabled"));
    }
    let own_id = tls::ensure_identity(&state)?;
    let seq = clipboard::next_seq(&state)?;
    let payload = match text {
        Some(t) => ClipboardPayload::text(t, seq, own_id.fingerprint.clone()),
        None => {
            let mut read = clipboard::read_local()?
                .ok_or_else(|| fail("share clipboard: local clipboard is empty"))?;
            read.seq = seq;
            read.origin_id = own_id.fingerprint.clone();
            read
        }
    };
    let target = peer_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(active)
        .or(first_trusted)
        .ok_or_else(|| fail("share clipboard: no peer target"))?;
    let (ip, port, fp) = find_peer_target(&state, &target)?;
    let presence = FramePresence::from_state(&state, &own_id.fingerprint);
    net::send_clipboard(&ip, port, &fp, &payload, &presence, Some(&own_id)).await?;
    Ok(payload)
}
