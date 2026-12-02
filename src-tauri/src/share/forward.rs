//! Server-side live edge-forward loop & client-side release watcher.
//! Uses Raw Input unclamped hardware deltas + virtual-desktop outer-edge detection.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use crate::share::input::{self, InputEvent, PeerEdge, SwitchMode};
use crate::share::net;
use crate::share::state::{ShareMode, ShareState};

static RUNNING: AtomicBool = AtomicBool::new(false);
static RELEASE_RUNNING: AtomicBool = AtomicBool::new(false);

static ENTER_FAIL_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
static ENTER_GUARD_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
static HOOK_RETRY_AT_MS: AtomicI64 = AtomicI64::new(0);
static GATED_MOUSE_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
static GATED_KEY_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);

#[cfg(test)]
pub(crate) use crate::share::forward_cursor::{clip_rect_for_edge, escaped_clip, yanked_back};
#[allow(unused_imports)]
pub use crate::share::forward_cursor::{
    ANCHOR_INSET_PX, CLIP_STRIP_PX, LEAVE_ACCUM_PX, PULL_BACK_MARGIN_PX,
};
#[allow(unused_imports)]
pub(crate) use crate::share::forward_cursor::{
    away_center_anchor, cursor_geometry, entry_anchor, pin_center_cursor, release_clip,
    repin_cursor, unpin_cursor,
};

pub fn motion_fail_count() -> u32 {
    0
}

pub fn ensure_forward_loop(state: ShareState) {
    if RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        forward_loop(state).await;
        RUNNING.store(false, Ordering::SeqCst);
    });
}

pub fn ensure_release_watcher(state: ShareState) {
    if RELEASE_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        release_watch_loop(state).await;
        RELEASE_RUNNING.store(false, Ordering::SeqCst);
    });
}

async fn release_watch_loop(state: ShareState) {
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    loop {
        tick.tick().await;
        let (enabled, mode, controlled) = state
            .lock()
            .map(|inner| {
                (
                    inner.enabled,
                    inner.mode,
                    inner.controlled_by.clone().or(inner.active_peer.clone()),
                )
            })
            .unwrap_or((false, ShareMode::Off, None));
        if !enabled {
            return;
        }
        let is_controlled_client = mode == ShareMode::Client
            && controlled.as_deref().is_some_and(|c| !c.trim().is_empty());
        if !is_controlled_client {
            crate::share::capture::take_release_request();
            if mode != ShareMode::Client {
                return;
            }
            continue;
        }
        if crate::share::capture::take_release_request() {
            eprintln!("[share] local release key: dialing Leave to controller");
            if let Some(controller) = controlled {
                client_release(&state, &controller).await;
            }
        }
    }
}

async fn client_release(state: &ShareState, controller: &str) {
    let target = state.lock().ok().and_then(|inner| {
        inner
            .trusted_peers
            .iter()
            .find(|p| p.id == controller || p.fingerprint == controller)
            .map(|p| (p.ip.clone(), p.port, p.fingerprint.clone()))
            .or_else(|| {
                inner
                    .peers
                    .iter()
                    .find(|p| p.id == controller || p.fingerprint == controller)
                    .map(|p| (p.ip.clone(), p.port, p.fingerprint.clone()))
            })
    });
    if let Some((ip, port, fp)) = target {
        if !fp.is_empty() {
            let own_id = crate::share::tls::ensure_identity(state).ok();
            let own_fp = own_id
                .as_ref()
                .map(|i| i.fingerprint.clone())
                .unwrap_or_default();
            let presence = net::FramePresence::from_state(state, &own_fp);
            let _ = tokio::time::timeout(
                Duration::from_millis(net::LEAVE_DIAL_TIMEOUT_MS),
                net::send_input_event(
                    &ip,
                    if port == 0 {
                        crate::share::state::DEFAULT_SHARE_PORT
                    } else {
                        port
                    },
                    &fp,
                    &InputEvent::Leave {
                        peer: controller.to_string(),
                    },
                    &presence,
                    own_id.as_deref(),
                ),
            )
            .await;
        }
    }
    if let Ok(mut inner) = state.lock() {
        inner.note_ownership_leave(controller, net::now_ms());
    }
    crate::share::capture::force_release_all();
    release_clip();
    crate::share::capture::reset_motion();
}


pub(crate) fn enter_block_reason(state: &ShareState, peer: &str) -> Option<&'static str> {
    let inner = state.lock().ok()?;
    let trusted = inner
        .trusted_peers
        .iter()
        .find(|p| p.id == peer || p.fingerprint == peer);
    let (mode, mouse, keyboard) = match trusted {
        Some(t) => {
            let live = if t.peer_mode.is_empty() {
                inner
                    .peers
                    .iter()
                    .find(|p| p.fingerprint == t.fingerprint || p.id == t.id)
                    .map(|p| p.peer_mode.clone())
                    .unwrap_or_default()
            } else {
                t.peer_mode.clone()
            };
            (live, t.mouse_enabled, t.keyboard_enabled)
        }
        None => {
            let live = inner
                .peers
                .iter()
                .find(|p| p.id == peer)
                .map(|p| p.peer_mode.clone())
                .unwrap_or_default();
            (live, true, true)
        }
    };
    if !input::can_enter_peer(&mode, mouse, keyboard) {
        if ShareMode::parse(&mode) == Some(ShareMode::Server) {
            return Some("peer is server");
        }
        return Some("mouse and keyboard flags off");
    }
    None
}

fn log_throttled(slot: &AtomicI64, msg: String) {
    let now = net::now_ms();
    if now.saturating_sub(slot.swap(now, Ordering::SeqCst)) > 2_000 {
        eprintln!("{msg}");
    }
}

fn queue_motion(state: &ShareState, peer: &str, dx: i32, dy: i32) {
    if dx == 0 && dy == 0 {
        return;
    }
    let still_held = state
        .lock()
        .map(|inner| inner.active_peer.as_deref() == Some(peer))
        .unwrap_or(false);
    if !still_held {
        return;
    }
    crate::share::reverse::publish(state, peer, InputEvent::MouseRel { dx, dy });
}

fn queue_key_input(state: &ShareState, peer: &str, ev: InputEvent) {
    let still_held = state
        .lock()
        .map(|inner| inner.active_peer.as_deref() == Some(peer))
        .unwrap_or(false);
    if !still_held {
        return;
    }
    crate::share::reverse::publish(state, peer, ev);
}

async fn forward_loop(state: ShareState) {
    if let Err(e) = crate::share::capture::ensure_hooks_started() {
        eprintln!("[share] forward loop: capture hook unavailable ({e})");
    }
    let mut entered_edge: Option<PeerEdge> = None;
    let mut anchor: Option<(i32, i32)> = None;
    let mut enter_arm: Option<(PeerEdge, u8)> = None;

    let release_local = |entered: &mut Option<PeerEdge>,
                         anchor: &mut Option<(i32, i32)>,
                         enter_arm: &mut Option<(PeerEdge, u8)>| {
        unpin_cursor();
        crate::share::capture::force_release_all();
        crate::share::capture::reset_motion();
        *entered = None;
        *anchor = None;
        *enter_arm = None;
    };

    loop {
        let away_now = state
            .lock()
            .map(|i| i.active_peer.is_some())
            .unwrap_or(false);
        let delay_ms = if away_now { 4 } else { 16 };
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;

        let snap = snapshot(&state);
        if !snap.enabled || snap.mode != ShareMode::Server {
            unpin_cursor();
            crate::share::capture::force_release_all();
            crate::share::capture::reset_motion();
            break;
        }
        let mut hook_alive = crate::share::capture::is_hooks_active();
        if !hook_alive {
            let now = net::now_ms();
            let prev = HOOK_RETRY_AT_MS.load(Ordering::Relaxed);
            if now.saturating_sub(prev) >= 2_000 {
                HOOK_RETRY_AT_MS.store(now, Ordering::Relaxed);
                if let Err(e) = crate::share::capture::ensure_hooks_started() {
                    log_throttled(
                        &ENTER_GUARD_LOG_AT_MS,
                        format!("[share] hook auto-recovery failed: {e}"),
                    );
                } else {
                    hook_alive = crate::share::capture::is_hooks_active();
                }
            }
        }
        let paused_live = input::fullscreen_blocks(&snap.conds);
        if let Ok(mut inner) = state.lock() {
            inner.fullscreen_paused = paused_live;
        }
        let paused = paused_live || snap.fullscreen_paused || snap.paused;
        let blocked = input::foreground_app_blocked(&snap.conds.blocked_apps);
        let gated = !input::should_forward(snap.enabled, snap.mode, paused, blocked);

        let (xa, ya, ox, oy, w, h) = cursor_geometry();
        if w <= 0 || h <= 0 {
            continue;
        }
        drain_capture(&state, snap.active.clone());

        if let Some(active) = snap.active.clone() {
            crate::share::capture::set_away(true);
            let now = net::now_ms();
            let last_poll = state
                .lock()
                .ok()
                .and_then(|inner| {
                    inner.last_client_poll_ms.get(&active).copied().or_else(|| {
                        inner
                            .trusted_peers
                            .iter()
                            .find(|p| p.id == active || p.fingerprint == active)
                            .and_then(|t| {
                                inner
                                    .last_client_poll_ms
                                    .get(&t.fingerprint)
                                    .copied()
                                    .or_else(|| inner.last_client_poll_ms.get(&t.id).copied())
                            })
                    })
                })
                .unwrap_or(0);
            if crate::share::reverse::poll_stall_exceeded(last_poll, now) {
                leave_peer(&state, &active, "poll-stall").await;
                release_local(&mut entered_edge, &mut anchor, &mut enter_arm);
                continue;
            }
            if should_rollback_enter(&state, &active, now) {
                leave_peer(&state, &active, "ack-timeout").await;
                release_local(&mut entered_edge, &mut anchor, &mut enter_arm);
                continue;
            }
            if !mouse_allowed(&state, &active) && !key_allowed(&state, &active) {
                leave_peer(&state, &active, "flags-off").await;
                release_local(&mut entered_edge, &mut anchor, &mut enter_arm);
                continue;
            }
            if gated {
                leave_peer(&state, &active, "gated").await;
                release_local(&mut entered_edge, &mut anchor, &mut enter_arm);
                continue;
            }
            if crate::share::capture::take_away_release_request() {
                leave_peer(&state, &active, "force-release").await;
                release_local(&mut entered_edge, &mut anchor, &mut enter_arm);
                continue;
            }
            if anchor.is_none() && hook_alive {
                let edge = state
                    .lock()
                    .ok()
                    .and_then(|inner| inner.layout.get(&active).copied());
                let a = away_center_anchor(w, h);
                let abs_a = (a.0 + ox, a.1 + oy);
                pin_center_cursor(abs_a);
                crate::share::capture::set_anchor(abs_a.0, abs_a.1);
                crate::share::capture::reset_motion();
                entered_edge = edge;
                anchor = Some(a);
            }
            let held = state
                .lock()
                .map(|inner| inner.active_peer.as_deref() == Some(active.as_str()))
                .unwrap_or(true);
            if !held {
                release_local(&mut entered_edge, &mut anchor, &mut enter_arm);
                continue;
            }
            let (rdx, rdy) = crate::share::capture::take_raw_deltas();
            if rdx != 0 || rdy != 0 {
                if mouse_allowed(&state, &active) {
                    queue_motion(&state, &active, rdx, rdy);
                } else {
                    log_throttled(
                        &GATED_MOUSE_LOG_AT_MS,
                        format!("[share] motion dropped: mouse flag off for peer={active}"),
                    );
                }
            }
            if let Some(a) = anchor {
                let abs_a = (a.0 + ox, a.1 + oy);
                if (xa - abs_a.0).abs() > 8 || (ya - abs_a.1).abs() > 8 {
                    repin_cursor(abs_a);
                }
            }
            continue;
        }

        if anchor.is_some() || entered_edge.is_some() {
            release_local(&mut entered_edge, &mut anchor, &mut enter_arm);
        }

        if gated || snap.conds.switch_mode == SwitchMode::Hotkey {
            enter_arm = None;
            continue;
        }
        // Multi-monitor outer-edge check: internal shared bezels return None!
        let Some(edge) = input::desktop_outer_edge(xa, ya) else {
            enter_arm = None;
            continue;
        };
        let Some(peer) = input::peer_at_edge(&snap.layout, edge) else {
            enter_arm = None;
            continue;
        };
        let now_ms = net::now_ms();
        let held = state
            .lock()
            .map(|inner| {
                inner.active_peer.is_some()
                    || crate::share::state::cooldown_blocks(&inner.control_cooldown, &peer, now_ms)
                    || crate::share::state::antiflap_blocks(
                        inner.ownership_last_leave_ms.get(&peer).copied(),
                        now_ms,
                    )
            })
            .unwrap_or(true);
        if held {
            enter_arm = None;
            continue;
        }
        if !hook_alive {
            log_throttled(
                &ENTER_GUARD_LOG_AT_MS,
                format!("[share] not entering peer={peer}: capture hook dead"),
            );
            enter_arm = None;
            continue;
        }
        if let Some(reason) = enter_block_reason(&state, &peer) {
            log_throttled(
                &ENTER_GUARD_LOG_AT_MS,
                format!("[share] not entering peer={peer}: {reason}"),
            );
            enter_arm = None;
            continue;
        }
        let (arm, armed) = input::debounce_edge(enter_arm, edge);
        enter_arm = arm;
        if !armed {
            continue;
        }
        enter_arm = None;
        let claimed = state
            .lock()
            .map(|mut inner| {
                if inner.active_peer.is_none() {
                    inner.active_peer = Some(peer.clone());
                    inner.last_client_poll_ms.insert(peer.clone(), net::now_ms());
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if !claimed {
            leave_peer(&state, &peer, "enter-race").await;
            continue;
        }
        // Single Enter publish via request_control (never double-publish).
        let has_target = has_known_target(&state, &peer);
        if !has_target {
            if let Ok(mut inner) = state.lock() {
                if inner.active_peer.as_deref() == Some(peer.as_str()) {
                    inner.active_peer = None;
                }
                inner.last_client_poll_ms.remove(&peer);
            }
            log_throttled(
                &ENTER_FAIL_LOG_AT_MS,
                format!("[share] enter peer={peer} unknown target"),
            );
            continue;
        }
        crate::share::reverse::request_control_with_edge(&state, &peer, net::now_ms(), Some(edge));
        crate::share::clipboard::sync_on_enter(state.clone(), peer.clone());
        eprintln!("[share] entered peer={peer} edge={edge:?} reason=enter-claim");
        let a = away_center_anchor(w, h);
        let abs_a = (a.0 + ox, a.1 + oy);
        pin_center_cursor(abs_a);
        crate::share::capture::set_anchor(abs_a.0, abs_a.1);
        crate::share::capture::reset_motion();
        entered_edge = Some(edge);
        anchor = Some(a);
    }
}

fn has_known_target(state: &ShareState, peer: &str) -> bool {
    state
        .lock()
        .ok()
        .is_some_and(|inner| {
            inner
                .trusted_peers
                .iter()
                .any(|p| (p.id == *peer || p.fingerprint == *peer) && !p.fingerprint.is_empty())
                || inner
                    .peers
                    .iter()
                    .any(|p| (p.id == *peer || p.fingerprint == *peer) && !p.fingerprint.is_empty())
        })
}

struct Snap {
    enabled: bool,
    mode: ShareMode,
    conds: input::ShareConditions,
    layout: std::collections::HashMap<String, PeerEdge>,
    active: Option<String>,
    fullscreen_paused: bool,
    paused: bool,
}

fn snapshot(state: &ShareState) -> Snap {
    let inner = state.lock().expect("share state lock poisoned");
    Snap {
        enabled: inner.enabled,
        mode: inner.mode,
        conds: inner.conditions.clone(),
        layout: inner.layout.clone(),
        active: inner.active_peer.clone(),
        fullscreen_paused: inner.fullscreen_paused,
        paused: inner.paused,
    }
}

fn mouse_allowed(state: &ShareState, peer: &str) -> bool {
    state
        .lock()
        .map(|inner| {
            inner
                .trusted_peers
                .iter()
                .find(|p| p.id == *peer || p.fingerprint == *peer)
                .map(|p| p.mouse_enabled)
                .unwrap_or(true)
        })
        .unwrap_or(true)
}

fn key_allowed(state: &ShareState, peer: &str) -> bool {
    state
        .lock()
        .map(|inner| {
            inner
                .trusted_peers
                .iter()
                .find(|p| p.id == *peer || p.fingerprint == *peer)
                .map(|p| p.keyboard_enabled)
                .unwrap_or(true)
        })
        .unwrap_or(true)
}

pub fn server_ownership(state: &ShareState, peer: &str) -> crate::share::state::ServerOwnership {
    let key = crate::share::reverse::canonical_peer_key(state, peer);
    let (active, acked, leave_pending) = state
        .lock()
        .map(|inner| {
            let active = inner.active_peer.clone();
            let acked = !key.is_empty() && inner.chan_enter_acked.contains_key(&key);
            let leave_pending = [key.as_str(), peer].iter().any(|k| {
                !k.is_empty()
                    && inner
                        .chan_unacked
                        .get(*k)
                        .is_some_and(|q| q.iter().any(|f| matches!(f.event, InputEvent::Leave { .. })))
            });
            (active, acked, leave_pending)
        })
        .unwrap_or((None, false, false));
    let mine = active.as_deref().filter(|a| *a == peer || *a == key);
    crate::share::state::server_phase_for(mine, acked, leave_pending)
}

pub fn should_rollback_enter(state: &ShareState, peer: &str, now_ms: i64) -> bool {
    crate::share::reverse::channel_enter_overdue(state, peer, now_ms)
}

async fn leave_peer(state: &ShareState, peer: &str, reason: &str) {
    if state
        .lock()
        .map(|i| i.mode == ShareMode::Server)
        .unwrap_or(false)
        && has_known_target(state, peer)
    {
        crate::share::reverse::publish(
            state,
            peer,
            InputEvent::Leave {
                peer: peer.to_string(),
            },
        );
    }
    eprintln!("[share] leave peer={peer} reason={reason}");
    if let Ok(mut inner) = state.lock() {
        inner.note_ownership_leave(peer, net::now_ms());
    }
}

fn drain_capture(state: &ShareState, active: Option<String>) {
    let events = crate::share::capture::drain_captured_events();
    if events.is_empty() {
        return;
    }
    let Some(peer) = active else {
        return;
    };
    let mouse_ok = mouse_allowed(state, &peer);
    let key_ok = key_allowed(state, &peer);
    for ev in events {
        let forward = matches!(
            ev,
            InputEvent::MouseDown { .. }
                | InputEvent::MouseUp { .. }
                | InputEvent::Wheel { .. }
                | InputEvent::KeyDown { .. }
                | InputEvent::KeyUp { .. }
        );
        if !forward {
            continue;
        }
        let is_key = matches!(ev, InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. });
        let allowed = if is_key { key_ok } else { mouse_ok };
        if !allowed {
            log_throttled(
                if is_key {
                    &GATED_KEY_LOG_AT_MS
                } else {
                    &GATED_MOUSE_LOG_AT_MS
                },
                format!(
                    "[share] {} dropped: flag off for peer={peer}",
                    if is_key { "key" } else { "button/wheel" }
                ),
            );
            continue;
        }
        queue_key_input(state, &peer, ev);
    }
}

#[cfg(test)]
#[path = "forward_tests.rs"]
mod tests;
