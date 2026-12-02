//! Client-dialed push-driven steady-state transport (Deskflow-like inversion).
//!
//! Direction rule: only clients dial the server; the server listens only and
//! pushes queued input/ownership/clipboard frames immediately over the open
//! persistent mTLS channel via `tokio::sync::Notify` (<1 ms wake latency).

pub mod channel;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use tokio::sync::Notify;

use crate::share::frames::CHANNEL_ACK_TIMEOUT_MS;
use crate::share::input::{InputEvent, PeerEdge};
use crate::share::state::{ChanPending, ShareMode, ShareState};

pub use channel::{ensure_client_poll_loop, serve_channel};

pub const OUTBOX_CAP: usize = 64;
pub const CLIENT_POLL_INTERVAL_MS: u64 = 33;

pub fn is_ownership(ev: &InputEvent) -> bool {
    matches!(ev, InputEvent::Enter { .. } | InputEvent::Leave { .. })
}

pub fn canonical_peer_key(state: &ShareState, peer: &str) -> String {
    let want = peer.trim();
    if want.is_empty() {
        return String::new();
    }
    state
        .lock()
        .ok()
        .and_then(|inner| {
            inner
                .trusted_peers
                .iter()
                .find(|p| p.id == want || p.fingerprint == want)
                .map(|p| p.id.clone())
        })
        .unwrap_or_else(|| want.to_string())
}

pub(crate) fn log_throttled(slot: &std::sync::atomic::AtomicI64, msg: String) {
    use std::sync::atomic::Ordering;
    let now = crate::share::net::now_ms();
    if now.saturating_sub(slot.swap(now, Ordering::SeqCst)) > 2_000 {
        eprintln!("{msg}");
    }
}

static PUBLISH_LOG_AT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Get or create the per-peer `Notify` handle used by `serve_channel` for
/// immediate wakeups when `publish` enqueues new frames.
pub fn peer_notify(state: &ShareState, peer: &str) -> Option<Arc<Notify>> {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return None;
    }
    let mut inner = state.lock().ok()?;
    Some(
        inner
            .chan_notify
            .entry(key)
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone(),
    )
}

/// Wake `serve_channel` for `peer` immediately after outbox mutation.
pub fn wake_peer(state: &ShareState, peer: &str) {
    if let Some(n) = peer_notify(state, peer) {
        n.notify_one();
    }
}

/// Enqueue one server-side frame for `peer` to pull/receive. Trailing `MouseRel`
/// coalesces inside the *unassigned* `outbox` only (never mutating already-assigned
/// sequences in `chan_unacked`!). Wakes any active `serve_channel` immediately.
pub fn publish(state: &ShareState, peer: &str, ev: InputEvent) {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return;
    }
    let ownership = is_ownership(&ev);
    let (queued, notify): (usize, Option<Arc<Notify>>) = if let Ok(mut inner) = state.lock() {
        let notify = inner.chan_notify.get(&key).cloned();
        let q = inner.outbox.entry(key.clone()).or_default();
        if let InputEvent::MouseRel { dx, dy } = &ev {
            if let Some(InputEvent::MouseRel {
                dx: last_dx,
                dy: last_dy,
            }) = q.back_mut()
            {
                *last_dx = last_dx.saturating_add(*dx);
                *last_dy = last_dy.saturating_add(*dy);
                if let Some(n) = notify {
                    n.notify_one();
                }
                return;
            }
        }
        if q.len() >= OUTBOX_CAP {
            if let Some(pos) = q.iter().position(|e| !is_ownership(e)) {
                q.remove(pos);
            } else if !ownership {
                return;
            }
        }
        q.push_back(ev);
        (q.len(), notify)
    } else {
        return;
    };
    if let Some(n) = notify {
        n.notify_one();
    }
    if ownership {
        eprintln!("[share] publish ownership to {key} (queued={queued})");
    } else {
        log_throttled(
            &PUBLISH_LOG_AT_MS,
            format!("[share] publish motion to {key} (queued={queued})"),
        );
    }
}

pub fn drain(state: &ShareState, peer: &str) -> Vec<InputEvent> {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return Vec::new();
    }
    if let Ok(mut inner) = state.lock() {
        if let Some(q) = inner.outbox.get_mut(&key) {
            if !q.is_empty() {
                return q.drain(..).collect();
            }
        }
        if key != peer {
            if let Some(q) = inner.outbox.get_mut(peer) {
                return q.drain(..).collect();
            }
        }
    }
    Vec::new()
}

pub fn queued_len(state: &ShareState, peer: &str) -> usize {
    let key = canonical_peer_key(state, peer);
    state
        .lock()
        .map(|inner| {
            inner
                .outbox
                .get(&key)
                .map(|q| q.len())
                .unwrap_or(0)
                .max(if key != peer {
                    inner.outbox.get(peer).map(|q| q.len()).unwrap_or(0)
                } else {
                    0
                })
        })
        .unwrap_or(0)
}

fn drain_outbox_coalesced(inner: &mut crate::share::state::ShareInner, key: &str, raw_peer: &str) -> Vec<InputEvent> {
    let mut raw: Vec<InputEvent> = Vec::new();
    if let Some(q) = inner.outbox.get_mut(key) {
        raw.extend(q.drain(..));
    }
    if key != raw_peer {
        if let Some(q) = inner.outbox.get_mut(raw_peer) {
            raw.extend(q.drain(..));
        }
    }
    let mut coalesced: Vec<InputEvent> = Vec::with_capacity(raw.len());
    for ev in raw {
        if let InputEvent::MouseRel { dx, dy } = ev {
            if let Some(InputEvent::MouseRel { dx: pdx, dy: pdy }) = coalesced.last_mut() {
                *pdx = pdx.saturating_add(dx);
                *pdy = pdy.saturating_add(dy);
                continue;
            }
            if dx == 0 && dy == 0 {
                continue;
            }
        }
        coalesced.push(ev);
    }
    coalesced
}

fn push_sequenced_batch(
    inner: &mut crate::share::state::ShareInner,
    key: &str,
    fresh: Vec<InputEvent>,
    now_ms: i64,
) -> Vec<ChanPending> {
    if fresh.iter().any(|e| matches!(e, InputEvent::Enter { .. })) {
        inner.chan_enter_acked.remove(key);
    }
    let queue = inner.chan_unacked.entry(key.to_string()).or_default();
    let mut added = Vec::with_capacity(fresh.len());
    for ev in fresh {
        let seq = inner.chan_next_seq.get(key).copied().unwrap_or(1).max(1);
        inner
            .chan_next_seq
            .insert(key.to_string(), seq.wrapping_add(1).max(1));
        if queue.len() >= OUTBOX_CAP {
            if is_ownership(&ev) {
                if let Some(pos) = queue.iter().position(|f| !is_ownership(&f.event)) {
                    queue.remove(pos);
                }
            } else if queue
                .iter()
                .position(|f| !is_ownership(&f.event))
                .map(|pos| queue.remove(pos))
                .is_none()
            {
                continue;
            }
        }
        let item = ChanPending {
            seq,
            event: ev,
            first_sent_ms: now_ms,
        };
        queue.push_back(item.clone());
        added.push(item);
    }
    added
}

/// Drain ONLY newly queued outbox events, coalesce adjacent `MouseRel`, assign
/// monotonic seqs, append to `chan_unacked`, and return ONLY those newly drained
/// frames (zero O(N^2) resend amplification while streaming mouse motion!).
pub fn drain_fresh_sequenced(state: &ShareState, peer: &str, now_ms: i64) -> Vec<ChanPending> {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return Vec::new();
    }
    let Ok(mut inner) = state.lock() else {
        return Vec::new();
    };
    let fresh = drain_outbox_coalesced(&mut inner, &key, peer);
    if fresh.is_empty() {
        return Vec::new();
    }
    push_sequenced_batch(&mut inner, &key, fresh, now_ms)
}

/// Snapshot unacked frames awaiting client ACK (for initial connect / timeout resend).
pub fn pending_unacked(state: &ShareState, peer: &str) -> Vec<ChanPending> {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return Vec::new();
    }
    state
        .lock()
        .ok()
        .and_then(|inner| inner.chan_unacked.get(&key).map(|q| q.iter().cloned().collect()))
        .unwrap_or_default()
}

/// Serve one channel batch for `peer`: drains fresh `outbox` events, assigns
/// fresh `seq` numbers, appends to `chan_unacked`, and returns the whole unacked
/// queue. Crucially, `MouseRel` is NEVER coalesced into an already-sequenced
/// entry in `chan_unacked` (so acking a prior `seq` can never drop new motion).
pub fn drain_sequenced(state: &ShareState, peer: &str, now_ms: i64) -> Vec<ChanPending> {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return Vec::new();
    }
    let Ok(mut inner) = state.lock() else {
        return Vec::new();
    };
    let fresh = drain_outbox_coalesced(&mut inner, &key, peer);
    let _ = push_sequenced_batch(&mut inner, &key, fresh, now_ms);
    inner
        .chan_unacked
        .get(&key)
        .map(|q| q.iter().cloned().collect())
        .unwrap_or_default()
}

pub fn note_channel_ack(state: &ShareState, peer: &str, ack_seq: u64, now_ms: i64) {
    if ack_seq == 0 {
        return;
    }
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return;
    }
    let Ok(mut inner) = state.lock() else {
        return;
    };
    if ack_seq <= inner.chan_acked.get(&key).copied().unwrap_or(0) {
        return;
    }
    inner.chan_acked.insert(key.clone(), ack_seq);
    let mut enter_acked = false;
    let mut leave_acked = false;
    if let Some(queue) = inner.chan_unacked.get_mut(&key) {
        queue.retain(|f| {
            if f.seq > ack_seq {
                return true;
            }
            match &f.event {
                InputEvent::Enter { .. } => enter_acked = true,
                InputEvent::Leave { .. } => leave_acked = true,
                _ => {}
            }
            false
        });
    }
    if enter_acked {
        let first_ack = !inner.chan_enter_acked.contains_key(&key);
        inner.chan_enter_acked.insert(key.clone(), now_ms);
        if first_ack {
            eprintln!("[share] enter {key} applied-ack reason=enter-ack (Away confirmed)");
        }
    }
    if leave_acked {
        inner.chan_enter_acked.remove(&key);
        eprintln!("[share] leave {key} applied-ack reason=leave-ack");
    }
}

pub fn unacked_len(state: &ShareState, peer: &str) -> usize {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return 0;
    }
    state
        .lock()
        .map(|inner| inner.chan_unacked.get(&key).map(|q| q.len()).unwrap_or(0))
        .unwrap_or(0)
}

pub fn enter_ack_confirmed(state: &ShareState, peer: &str) -> bool {
    let key = canonical_peer_key(state, peer);
    !key.is_empty()
        && state
            .lock()
            .map(|inner| inner.chan_enter_acked.contains_key(&key))
            .unwrap_or(false)
}

pub fn channel_enter_overdue(state: &ShareState, peer: &str, now_ms: i64) -> bool {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return false;
    }
    state
        .lock()
        .map(|inner| {
            if inner.chan_enter_acked.contains_key(&key) {
                return false;
            }
            inner
                .chan_unacked
                .get(&key)
                .map(|queue| {
                    queue
                        .iter()
                        .filter(|f| matches!(f.event, InputEvent::Enter { .. }))
                        .any(|f| now_ms.saturating_sub(f.first_sent_ms) > CHANNEL_ACK_TIMEOUT_MS)
                })
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// Client-side epoch tracking: when the server's `epoch` changes (restart),
/// reset `chan_last_seen` for that controller so sequence numbers starting at
/// 1 are accepted immediately instead of being dropped as stale!
static CLIENT_EPOCHS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();

fn epochs_map() -> &'static Mutex<HashMap<String, u64>> {
    CLIENT_EPOCHS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn sync_server_epoch(state: &ShareState, peer: &str, epoch: u64) {
    if epoch == 0 {
        return;
    }
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return;
    }
    let changed = if let Ok(mut map) = epochs_map().lock() {
        let prev = map.get(&key).copied();
        if prev != Some(epoch) {
            map.insert(key.clone(), epoch);
            prev.is_some()
        } else {
            false
        }
    } else {
        false
    };
    if changed {
        if let Ok(mut inner) = state.lock() {
            inner.chan_last_seen.remove(&key);
        }
        eprintln!("[share] server {key} restarted (epoch={epoch}); reset client seq tracker");
    }
}

pub fn filter_new_frames(
    state: &ShareState,
    peer: &str,
    frames: Vec<(u64, InputEvent)>,
) -> Vec<(u64, InputEvent)> {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return Vec::new();
    }
    let Ok(mut inner) = state.lock() else {
        return Vec::new();
    };
    let seen = inner.chan_last_seen.get(&key).copied().unwrap_or(0);
    let mut max = seen;
    let fresh: Vec<(u64, InputEvent)> = frames
        .into_iter()
        .filter(|(seq, _)| {
            if *seq == 0 {
                return true;
            }
            if *seq > seen {
                max = max.max(*seq);
                true
            } else {
                false
            }
        })
        .collect();
    if max > seen {
        inner.chan_last_seen.insert(key, max);
    }
    fresh
}

pub fn channel_ack(state: &ShareState, peer: &str) -> u64 {
    let key = canonical_peer_key(state, peer);
    state
        .lock()
        .map(|inner| inner.chan_last_seen.get(&key).copied().unwrap_or(0))
        .unwrap_or(0)
}

pub fn note_channel_legacy(state: &ShareState, peer: &str, now_ms: i64) {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return;
    }
    if let Ok(mut inner) = state.lock() {
        inner.chan_legacy_ms.insert(key, now_ms);
    }
}

pub fn clear_channel_legacy(state: &ShareState, peer: &str) {
    let key = canonical_peer_key(state, peer);
    if let Ok(mut inner) = state.lock() {
        inner.chan_legacy_ms.remove(&key);
    }
}

/// Queue a manual/edge control request once: records `control_requests`
/// timestamp and enqueues a single `Enter` event for `peer` (plus optional layout edge).
pub fn request_control_with_edge(
    state: &ShareState,
    peer: &str,
    now_ms: i64,
    edge: Option<PeerEdge>,
) {
    let resolved_edge = edge.or_else(|| {
        state
            .lock()
            .ok()
            .and_then(|inner| inner.layout.get(peer).copied())
    });
    if let Ok(mut inner) = state.lock() {
        inner.control_requests.insert(peer.to_string(), now_ms);
    }
    publish(
        state,
        peer,
        InputEvent::Enter {
            peer: peer.to_string(),
            edge: resolved_edge,
        },
    );
}

pub fn request_control(state: &ShareState, peer: &str, now_ms: i64) {
    request_control_with_edge(state, peer, now_ms, None);
}

pub fn take_control_request(state: &ShareState, peer: &str) -> Option<i64> {
    state
        .lock()
        .ok()
        .and_then(|mut inner| inner.control_requests.remove(peer))
}

pub fn note_client_poll(state: &ShareState, poller: &str, now_ms: i64) {
    if let Ok(mut inner) = state.lock() {
        inner.last_client_poll_ms.insert(poller.to_string(), now_ms);
    }
}

pub fn poll_stall_exceeded(last_poll_ms: i64, now_ms: i64) -> bool {
    const POLL_FAIL_RELEASE_AFTER_MS: i64 = 3_000;
    last_poll_ms != 0 && now_ms.saturating_sub(last_poll_ms) > POLL_FAIL_RELEASE_AFTER_MS
}

pub fn resolve_poll_target(state: &ShareState, want: &str) -> Option<(String, u16, String)> {
    let want = want.trim();
    if want.is_empty() {
        return None;
    }
    let inner = state.lock().ok()?;
    let trusted = inner
        .trusted_peers
        .iter()
        .find(|p| p.id == want || p.fingerprint == want);
    let live = inner.peers.iter().find(|p| {
        p.id == want
            || p.fingerprint == want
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
    if fp.trim().is_empty() {
        return None;
    }
    let ip = live
        .map(|p| p.ip.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            trusted
                .map(|p| p.ip.clone())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_default();
    if ip.trim().is_empty() {
        return None;
    }
    let raw_port = live
        .map(|p| p.port)
        .filter(|port| *port != 0)
        .or_else(|| trusted.map(|p| p.port).filter(|port| *port != 0))
        .unwrap_or(crate::share::state::DEFAULT_SHARE_PORT);
    let port = if raw_port == 0 {
        crate::share::state::DEFAULT_SHARE_PORT
    } else {
        raw_port
    };
    Some((ip, port, fp))
}

pub fn should_poll(mode: ShareMode, enabled: bool) -> bool {
    enabled && mode == ShareMode::Client
}

pub fn resolve_poll_peer(state: &ShareState, claimed_fp: &str) -> Option<String> {
    let fp = claimed_fp.trim();
    if fp.is_empty() {
        return None;
    }
    state.lock().ok().and_then(|inner| {
        inner
            .trusted_peers
            .iter()
            .find(|p| p.fingerprint == fp || p.id == fp)
            .map(|p| p.id.clone())
            .filter(|_| inner.is_trusted(fp))
    })
}

#[cfg(test)]
#[path = "reverse_tests.rs"]
mod tests;
