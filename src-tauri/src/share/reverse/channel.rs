//! Push-driven persistent mTLS channel session (`serve_channel` +
//! `run_channel_session` with fast reconnect and multi-IP candidate fallback).

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use serde_json::json;

use super::{
    channel_ack, drain_fresh_sequenced, filter_new_frames, log_throttled, note_channel_ack,
    note_client_poll, peer_notify, pending_unacked, resolve_poll_peer, should_poll,
    sync_server_epoch,
};
use crate::share::frames::{
    frame_ack, parse_channel_batch, read_frame, sequenced_frame, write_frame, CHANNEL_HEARTBEAT_MS,
    CHANNEL_IDLE_TIMEOUT_MS, CHANNEL_MAX_BATCH,
};
use crate::share::state::{ChanPending, ShareMode, ShareState};

static POLL_APPLY_LOG_AT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static POLL_FAIL_LOG_AT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static CHANNEL_SERVE_LOG_AT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

async fn write_channel_frames(
    state: &ShareState,
    tls: &mut tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    peer_id: &str,
    batch: &[ChanPending],
    force_heartbeat: bool,
) -> bool {
    let epoch = state.lock().map(|i| i.session_epoch).unwrap_or(1);
    let presence = crate::share::net::FramePresence::best_effort(state);
    if batch.is_empty() {
        if !force_heartbeat {
            return true;
        }
        let frame = json!({
            "kind": "channel-heartbeat",
            "epoch": epoch,
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
            "port": presence.port,
        });
        return write_frame(tls, &frame).await.is_ok();
    }
    for chunk in batch.chunks(CHANNEL_MAX_BATCH) {
        let frames: Vec<serde_json::Value> = chunk
            .iter()
            .map(|f| sequenced_frame(f.seq, &f.event))
            .collect();
        log_throttled(
            &CHANNEL_SERVE_LOG_AT_MS,
            format!("[share] channel serve {peer_id}: {} events", frames.len()),
        );
        let frame = json!({
            "kind": "channel-batch",
            "epoch": epoch,
            "frames": frames,
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
        });
        if write_frame(tls, &frame).await.is_err() {
            return false;
        }
    }
    true
}

/// Serve one persistent mTLS client session: pushes outbox updates immediately
/// via `peer_notify`, resends unacked frames on initial connect or timeout, and
/// processes acks + reverse-direction client frames (`channel-leave`, `input`, `clipboard`).
pub async fn serve_channel(
    state: ShareState,
    tls: &mut tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    addr: std::net::SocketAddr,
    authed_fp: String,
) {
    use std::time::Duration;
    note_client_poll(&state, &authed_fp, crate::share::net::now_ms());
    let Some(peer_id) = resolve_poll_peer(&state, &authed_fp) else {
        eprintln!("[share] drop channel from untrusted peer {}", addr.ip());
        return;
    };
    let Some(notify) = peer_notify(&state, &peer_id) else {
        return;
    };
    let mut initial = pending_unacked(&state, &peer_id);
    initial.extend(drain_fresh_sequenced(&state, &peer_id, crate::share::net::now_ms()));
    if !write_channel_frames(&state, tls, &peer_id, &initial, true).await {
        return;
    }
    let mut last_send = tokio::time::Instant::now();
    let mut beat = tokio::time::interval(Duration::from_millis(CHANNEL_HEARTBEAT_MS));
    let mut last_rx = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = notify.notified() => {
                let fresh = drain_fresh_sequenced(&state, &peer_id, crate::share::net::now_ms());
                if !fresh.is_empty() {
                    if !write_channel_frames(&state, tls, &peer_id, &fresh, false).await {
                        break;
                    }
                    last_send = tokio::time::Instant::now();
                }
            }
            _ = beat.tick() => {
                if last_rx.elapsed() > Duration::from_millis(CHANNEL_IDLE_TIMEOUT_MS as u64) {
                    break;
                }
                let fresh = drain_fresh_sequenced(&state, &peer_id, crate::share::net::now_ms());
                if !fresh.is_empty() {
                    if !write_channel_frames(&state, tls, &peer_id, &fresh, false).await {
                        break;
                    }
                    last_send = tokio::time::Instant::now();
                } else {
                    let unacked = if last_send.elapsed() >= Duration::from_millis(1_500) {
                        pending_unacked(&state, &peer_id)
                    } else {
                        Vec::new()
                    };
                    if !write_channel_frames(&state, tls, &peer_id, &unacked, true).await {
                        break;
                    }
                    last_send = tokio::time::Instant::now();
                }
            }
            next = read_frame(tls) => {
                match next {
                    Ok(frame) => {
                        last_rx = tokio::time::Instant::now();
                        let now = crate::share::net::now_ms();
                        crate::share::net::note_peer(&state, addr, &frame, Some(&authed_fp));
                        note_client_poll(&state, &authed_fp, now);
                        let ack = frame_ack(&frame);
                        if ack > 0 {
                            note_channel_ack(&state, &peer_id, ack, now);
                        }
                        let kind = frame.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        if kind == "channel-poll" {
                            let mut all = pending_unacked(&state, &peer_id);
                            all.extend(drain_fresh_sequenced(&state, &peer_id, now));
                            if !write_channel_frames(&state, tls, &peer_id, &all, true).await {
                                break;
                            }
                            last_send = tokio::time::Instant::now();
                        } else if kind == "channel-leave" {
                            eprintln!("[share] channel-leave from {peer_id}: releasing server control");
                            if let Ok(mut inner) = state.lock() {
                                inner.note_ownership_leave(&peer_id, now);
                            }
                            crate::share::capture::force_release_all();
                            crate::share::forward::release_clip();
                            crate::share::capture::reset_motion();
                        } else if kind == "input" || kind == "clipboard" {
                            crate::share::net::handlers::apply_inbound_frame(
                                &state,
                                &frame,
                                addr,
                                Some(&authed_fp),
                            );
                        } else if kind == "channel-heartbeat" || kind == "channel-ack" {
                            let fresh = drain_fresh_sequenced(&state, &peer_id, now);
                            if !fresh.is_empty() {
                                if !write_channel_frames(&state, tls, &peer_id, &fresh, false).await {
                                    break;
                                }
                                last_send = tokio::time::Instant::now();
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

pub fn ensure_client_poll_loop(state: ShareState) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static POLL_RUNNING: AtomicBool = AtomicBool::new(false);
    if POLL_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        client_poll_loop(state).await;
        POLL_RUNNING.store(false, Ordering::SeqCst);
    });
}

fn channel_tasks() -> &'static Mutex<HashSet<String>> {
    static TASKS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    TASKS.get_or_init(|| Mutex::new(HashSet::new()))
}

async fn client_poll_loop(state: ShareState) {
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(CHANNEL_HEARTBEAT_MS));
    loop {
        tick.tick().await;
        let (enabled, mode) = state
            .lock()
            .map(|inner| (inner.enabled, inner.mode))
            .unwrap_or((false, ShareMode::Off));
        if !enabled {
            return;
        }
        if !should_poll(mode, enabled) {
            continue;
        }
        let wants: Vec<String> = state
            .lock()
            .map(|inner| {
                inner
                    .trusted_peers
                    .iter()
                    .filter(|p| !p.fingerprint.trim().is_empty() || !p.id.trim().is_empty())
                    .map(|p| {
                        if !p.fingerprint.trim().is_empty() {
                            p.fingerprint.clone()
                        } else {
                            p.id.clone()
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        for want in wants {
            let fresh = channel_tasks()
                .lock()
                .map(|mut tasks| tasks.insert(want.clone()))
                .unwrap_or(false);
            if !fresh {
                continue;
            }
            let task_state = state.clone();
            let task_want = want.clone();
            tokio::spawn(async move {
                run_peer_channel(task_state, task_want.clone()).await;
                if let Ok(mut tasks) = channel_tasks().lock() {
                    tasks.remove(&task_want);
                }
            });
        }
    }
}

async fn run_peer_channel(state: ShareState, want: String) {
    let mut backoff_ms = 150u64;
    let mut cand_idx: usize = 0;
    loop {
        let live = state
            .lock()
            .map(|inner| {
                inner.enabled
                    && inner.mode == ShareMode::Client
                    && inner
                        .trusted_peers
                        .iter()
                        .any(|p| p.id == want || p.fingerprint == want)
            })
            .unwrap_or(false);
        if !live {
            return;
        }
        let target = state
            .lock()
            .ok()
            .and_then(|inner| crate::share::commands::peer_dial_candidates_locked(&inner, &want));
        let Some((candidates, port, fp)) = target else {
            tokio::time::sleep(std::time::Duration::from_millis(1_000)).await;
            continue;
        };
        let ip = candidates[cand_idx % candidates.len()].clone();
        let own_id = crate::share::tls::ensure_identity(&state).ok();
        let own_fp = own_id
            .as_ref()
            .map(|i| i.fingerprint.clone())
            .unwrap_or_default();
        let presence = crate::share::net::FramePresence::from_state(&state, &own_fp);
        let dial_fut = crate::share::net::open_channel(&ip, port, &fp, &presence, own_id.as_deref());
        let timeout_ms = if candidates.len() > 1 { 2_000 } else { 4_000 };
        match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), dial_fut).await {
            Ok(Ok(mut tls)) => {
                backoff_ms = 150;
                cand_idx = 0;
                crate::share::commands::remember_working_peer_ip(&state, &want, &ip);
                crate::share::audio::maybe_autostart_client_audio(
                    &state,
                    &ip,
                    port,
                    &fp,
                    &own_fp,
                );
                let _spoke = run_channel_session(&state, &want, &fp, &presence, &mut tls).await;
                if _spoke {
                    backoff_ms = 150;
                }
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(2_000);
            }
            Ok(Err(e)) => {
                cand_idx = cand_idx.wrapping_add(1);
                log_throttled(
                    &POLL_FAIL_LOG_AT_MS,
                    format!("[share] channel {ip}:{port} failed ({e}); retrying"),
                );
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(2_000);
            }
            Err(_) => {
                cand_idx = cand_idx.wrapping_add(1);
                log_throttled(
                    &POLL_FAIL_LOG_AT_MS,
                    format!("[share] channel {ip}:{port} timed out; trying next candidate"),
                );
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        }
    }
}

async fn send_channel_leave(
    tls: &mut tokio_rustls::client::TlsStream<tokio::net::TcpStream>,
    presence: &crate::share::net::FramePresence,
) -> bool {
    let frame = json!({
        "kind": "channel-leave",
        "fingerprint": presence.fingerprint,
        "mode": presence.mode,
        "device": presence.device,
        "port": presence.port,
    });
    write_frame(tls, &frame).await.is_ok()
}

async fn run_channel_session(
    state: &ShareState,
    want: &str,
    fp: &str,
    presence: &crate::share::net::FramePresence,
    tls: &mut tokio_rustls::client::TlsStream<tokio::net::TcpStream>,
) -> bool {
    use std::time::Duration;
    let poll = json!({
        "kind": "channel-poll",
        "ack": channel_ack(state, want),
        "fingerprint": presence.fingerprint,
        "mode": presence.mode,
        "device": presence.device,
        "port": presence.port,
    });
    if write_frame(tls, &poll).await.is_err() {
        return false;
    }
    let mut beat = tokio::time::interval(Duration::from_millis(CHANNEL_HEARTBEAT_MS));
    let mut leave_watch = tokio::time::interval(Duration::from_millis(25));
    let mut last_rx = tokio::time::Instant::now();
    let mut spoke_channel = false;
    loop {
        tokio::select! {
            _ = leave_watch.tick() => {
                if crate::share::input::take_client_edge_leave_request()
                    || crate::share::capture::take_release_request()
                {
                    if let Ok(mut inner) = state.lock() {
                        inner.note_ownership_leave(want, crate::share::net::now_ms());
                    }
                    crate::share::capture::force_release_all();
                    crate::share::forward::release_clip();
                    crate::share::capture::reset_motion();
                    crate::share::input::release_stuck_inputs();
                    if !send_channel_leave(tls, presence).await {
                        return spoke_channel;
                    }
                }
            }
            _ = beat.tick() => {
                if last_rx.elapsed() > Duration::from_millis(CHANNEL_IDLE_TIMEOUT_MS as u64) {
                    return spoke_channel;
                }
                let heartbeat = json!({
                    "kind": "channel-heartbeat",
                    "ack": channel_ack(state, want),
                    "fingerprint": presence.fingerprint,
                    "mode": presence.mode,
                    "device": presence.device,
                    "port": presence.port,
                });
                if write_frame(tls, &heartbeat).await.is_err() {
                    return spoke_channel;
                }
            }
            next = read_frame(tls) => {
                let frame = match next {
                    Ok(frame) => frame,
                    Err(_) => return spoke_channel,
                };
                let kind = frame.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                if kind != "channel-batch" && kind != "channel-heartbeat" {
                    continue;
                }
                spoke_channel = true;
                last_rx = tokio::time::Instant::now();
                if let Some(epoch) = frame.get("epoch").and_then(|v| v.as_u64()) {
                    sync_server_epoch(state, want, epoch);
                }
                if let Ok(mut inner) = state.lock() {
                    inner.last_poll_ms = crate::share::net::now_ms();
                }
                if kind == "channel-batch" {
                    let fresh = filter_new_frames(state, want, parse_channel_batch(&frame));
                    if fresh.is_empty() {
                        continue;
                    }
                    log_throttled(
                        &POLL_APPLY_LOG_AT_MS,
                        format!("[share] channel batch from {fp}: {} events (applying)", fresh.len()),
                    );
                    for (_, ev) in fresh {
                        let _ = crate::share::input::apply_remote_event(state, ev, fp);
                    }
                    let ack = json!({
                        "kind": "channel-ack",
                        "ack": channel_ack(state, want),
                        "fingerprint": presence.fingerprint,
                        "mode": presence.mode,
                        "device": presence.device,
                        "port": presence.port,
                    });
                    if write_frame(tls, &ack).await.is_err() {
                        return spoke_channel;
                    }
                    if crate::share::input::take_client_edge_leave_request()
                        || crate::share::capture::take_release_request()
                    {
                        if !send_channel_leave(tls, presence).await {
                            return spoke_channel;
                        }
                    }
                }
            }
        }
    }
}
