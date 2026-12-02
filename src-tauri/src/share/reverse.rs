//! Client-dialed steady-state transport (Deskflow-like inversion).
//!
//! Direction rule: **only clients dial the server; the server never dials
//! clients for steady-state input.** The server LISTENS (plus mDNS
//! advertise); the client DIALS for presence/input/clipboard/audio and holds
//! the session. Pairing (`pair-ca`/`pair-pick`, TOFU + SAS) stays
//! dial-either-way so either side can start pairing.
//!
//! Mechanism: while a peer owns the cursor the server enqueues frames into
//! `ShareInner::outbox[client_id]` ([`publish`], canonicalized to the trusted
//! id so id- and fingerprint-keyed queue/drain always agree); the poll loop
//! ([`ensure_client_poll_loop`]) dials every pinned peer with a `poll` frame
//! at ~30 Hz and applies the returned `batch` locally via
//! `input::apply_remote_event` (trust-gated by the pinned fingerprint,
//! exactly like inbound frames). It runs in Client mode with trusted peers,
//! NOT gated on already being controlled — because
//! the queued `Enter` is what sets `CONTROLLED`: waiting for the hold before
//! the first poll deadlocks (server pinned + published, client never dialled).
//! The server answers polls in `handle_peer` and never opens an outbound
//! input connection.
//!
//! Manual Control/Test on the server queue a control-request instead of
//! dialing ([`request_control`]): the client picks it up on its next poll.
//! The Control button is therefore a *request*, not a dial — see the
//! frontend status text. `Leave` from the server (yank-out, gated, manual
//! release) is enqueued the same way; `Leave` from the client (Esc release)
//! still dials server->? No: client->server (client dials, correct
//! direction) via `send_input_event` and is unchanged.
//!
//! Migration notes (what breaks):
//! - Manual `ip:port` entry on the SERVER no longer dials input: the server
//!   queues and waits for the client to poll. Enter the peer on the CLIENT
//!   (client dials server ip:port) or wait for the client's poll loop.
//! - The `Test move` path no longer pushes motion directly: it queues a test
//!   batch the client pulls on its next poll (~30 Hz, so up to ~100 ms delay).
//! - Port-0/live-port handling is unchanged (the client dials the server's
//!   advertised live port from `note_peer`/mDNS); `peerMode` advertise is
//!   unchanged (poll + batch carry `mode` like every other frame).
//! - Trust gate stays on the accept side: the server only answers polls from
//!   fingerprint-pinned peers; the client only applies batches from its
//!   pinned controller.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use crate::share::frames::{CHANNEL_ACK_TIMEOUT_MS, CHANNEL_UPGRADE_RETRY_MS};
use crate::share::input::InputEvent;
use crate::share::state::{ChanPending, ShareMode, ShareState};

/// Per-peer outbox cap (frames). Trailing `MouseRel` coalesces instead of
/// growing; overflow drops oldest non-ownership frames first, `Enter`/`Leave`
/// are never dropped (ownership flips must survive a slow poller).
pub const OUTBOX_CAP: usize = 64;

/// Client poll interval (ms): legacy ~30 Hz one-shot pull for peers that
/// never answer channel frames, and the steady-state motion feel the
/// channel's immediate batch replies match. Fast enough that queued motion
/// feels live.
pub const CLIENT_POLL_INTERVAL_MS: u64 = 33;

/// True for events that must never be dropped from the outbox (ownership
/// flips): they define the session, motion does not.
pub fn is_ownership(ev: &InputEvent) -> bool {
    matches!(ev, InputEvent::Enter { .. } | InputEvent::Leave { .. })
}

/// Canonical outbox key for `peer` (id OR fingerprint in): the trusted id
/// when pinned, else the raw claim. Publish and drain must agree on one key
/// or the server queues under `fp` while the poll reply drains under `id`
/// (empty batch forever — the reverse-arch stall: server pinned + published,
/// client polled nothing). Pure lookup, unit-tested.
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

/// Throttled eprintln for the 30-60 Hz paths (2 s window: continuous
/// publish/poll-apply logs once, resumption re-logs, failures never spam).
fn log_throttled(slot: &std::sync::atomic::AtomicI64, msg: String) {
    use std::sync::atomic::Ordering;
    let now = crate::share::net::now_ms();
    if now.saturating_sub(slot.swap(now, Ordering::SeqCst)) > 2_000 {
        eprintln!("{msg}");
    }
}

static PUBLISH_LOG_AT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static POLL_APPLY_LOG_AT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static POLL_FAIL_LOG_AT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static CHANNEL_SERVE_LOG_AT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Enqueue one server-side frame for `peer` to pull. Trailing `MouseRel`
/// coalesces (saturating add, like the old motion worker); ownership flips
/// always push. Overflow drops oldest non-ownership frames first; when only
/// ownership frames remain the new non-ownership frame drops. Pure state op,
/// unit-tested.
pub fn publish(state: &ShareState, peer: &str, ev: InputEvent) {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return;
    }
    let ownership = is_ownership(&ev);
    let queued: usize = if let Ok(mut inner) = state.lock() {
        let q = inner.outbox.entry(key.clone()).or_default();
        if let InputEvent::MouseRel { dx, dy } = &ev {
            if let Some(InputEvent::MouseRel { dx: last_dx, dy: last_dy }) = q.back_mut() {
                *last_dx = last_dx.saturating_add(*dx);
                *last_dy = last_dy.saturating_add(*dy);
                return;
            }
        }
        if q.len() >= OUTBOX_CAP {
            if ownership {
                // Make room: drop oldest non-ownership frame.
                if let Some(pos) = q.iter().position(|e| !is_ownership(e)) {
                    q.remove(pos);
                } else {
                    // Only ownership flips queued: drop nothing, push anyway
                    // (session correctness beats the cap by a hair).
                }
            } else {
                // Drop oldest non-ownership to make room; if none, drop the
                // new motion (ownership history wins).
                if let Some(pos) = q.iter().position(|e| !is_ownership(e)) {
                    q.remove(pos);
                } else {
                    return;
                }
            }
        }
        q.push_back(ev);
        q.len()
    } else {
        return;
    };
    // Throttled: the 60 Hz motion path publishes constantly while away.
    // Ownership flips always log (session-defining, rare).
    if ownership {
        eprintln!("[share] publish ownership to {key} (queued={queued})");
    } else {
        log_throttled(
            &PUBLISH_LOG_AT_MS,
            format!("[share] publish motion to {key} (queued={queued})"),
        );
    }
}

/// Drain and return the queued batch for `peer` (server reply to a `poll`).
/// The lookup canonicalizes id/fingerprint like [`publish`] so a batch
/// queued under either form drains under either form. Empty when nothing is
/// queued. Unit-tested.
pub fn drain(state: &ShareState, peer: &str) -> Vec<InputEvent> {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return Vec::new();
    }
    // Fall back to the raw claim when the peer is (not yet) pinned: manual
    // peers publish under the raw fingerprint before pairing completes.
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

/// Queue length for `peer` (status/debounce, unit-tested).
pub fn queued_len(state: &ShareState, peer: &str) -> usize {
    let key = canonical_peer_key(state, peer);
    state
        .lock()
        .map(|inner| {
            inner.outbox.get(&key).map(|q| q.len()).unwrap_or(0).max(
                if key != peer {
                    inner.outbox.get(peer).map(|q| q.len()).unwrap_or(0)
                } else {
                    0
                },
            )
        })
        .unwrap_or(0)
}

/// Serve one channel batch for `peer` (server reply on the persistent
/// session): fresh outbox events take a seq and join the unacked queue, then
/// the WHOLE unacked queue returns (resend-until-applied-ack — a lost batch
/// recovers on the next serve, no new handshake). Trailing `MouseRel`
/// coalesces keeping its seq; ownership flips are never dropped or merged;
/// order is FIFO on this one channel (no cross-stream reorder for keys).
/// A fresh `Enter` resets the Away confirmation: the new claim needs its
/// own applied-ack. Pure state op, unit-tested.
pub fn drain_sequenced(state: &ShareState, peer: &str, now_ms: i64) -> Vec<ChanPending> {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return Vec::new();
    }
    let Ok(mut inner) = state.lock() else {
        return Vec::new();
    };
    // Reborrow through the guard so disjoint field borrows (outbox drain,
    // seq counter, unacked queue) split instead of conflicting.
    let inner = &mut *inner;
    // Same dual-key drain as `drain` (id- and fingerprint-keyed queue/drain
    // must agree or the batch is empty forever).
    let mut fresh: Vec<InputEvent> = Vec::new();
    if let Some(q) = inner.outbox.get_mut(&key) {
        fresh.extend(q.drain(..));
    }
    if key != peer {
        if let Some(q) = inner.outbox.get_mut(peer) {
            fresh.extend(q.drain(..));
        }
    }
    if fresh.iter().any(|e| matches!(e, InputEvent::Enter { .. })) {
        inner.chan_enter_acked.remove(&key);
    }
    let queue = inner.chan_unacked.entry(key.clone()).or_default();
    for ev in fresh {
        if let InputEvent::MouseRel { dx, dy } = &ev {
            if let Some(tail) = queue.back_mut() {
                if let InputEvent::MouseRel { dx: last_dx, dy: last_dy } = &mut tail.event {
                    *last_dx = last_dx.saturating_add(*dx);
                    *last_dy = last_dy.saturating_add(*dy);
                    continue;
                }
            }
        }
        // `0` is reserved for legacy unsequenced events: seqs start at 1.
        let seq = inner.chan_next_seq.get(&key).copied().unwrap_or(1).max(1);
        inner.chan_next_seq.insert(key.clone(), seq.wrapping_add(1).max(1));
        if queue.len() >= OUTBOX_CAP {
            // Same bound as `publish`: oldest non-ownership first, Enter/Leave
            // never dropped; when only ownership remains the new frame drops
            // unless it is ownership itself (motion FLOWS though here — the
            // outbox already coalesced it — so drop the fresh frame, keep
            // the resend queue intact for the ack).
            if is_ownership(&ev) {
                if let Some(pos) = queue.iter().position(|f| !is_ownership(&f.event)) {
                    queue.remove(pos);
                }
            } else if queue.iter().position(|f| !is_ownership(&f.event)).map(|pos| queue.remove(pos)).is_none() {
                continue;
            }
        }
        queue.push_back(ChanPending { seq, event: ev, first_sent_ms: now_ms });
    }
    queue.iter().cloned().collect()
}

/// Record the client's applied-ack (server side): trim the acked prefix of
/// the unacked queue; an acked `Enter` confirms the Away claim (never at
/// send time); an acked `Leave` ends the session confirmation. Unit-tested.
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
        // Reason-coded ack log (pairs with `reason=enter-claim` on publish
        // and `reason=ack-timeout` on rollback): Away confirms ONLY here,
        // never at send time. Logged on transition only, not per resend.
        if first_ack {
            eprintln!("[share] enter {key} applied-ack reason=enter-ack (Away confirmed, connected now)");
        }
    }
    if leave_acked {
        inner.chan_enter_acked.remove(&key);
        eprintln!("[share] leave {key} applied-ack reason=leave-ack (session confirmation ends)");
    }
}

/// Unacked channel queue depth for `peer` (server side): served but not yet
/// applied-acked frames. Surfaced in the status health block next to the
/// outbox depth so a stalled client is observable. Unit-tested via
/// `drain_sequenced` / `note_channel_ack` (no new state, read-only).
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

/// True once the server saw the applied-ack for `peer`'s Enter: the Away
/// claim is confirmed. Read by status and the ownership state machine.
pub fn enter_ack_confirmed(state: &ShareState, peer: &str) -> bool {
    let key = canonical_peer_key(state, peer);
    !key.is_empty()
        && state
            .lock()
            .map(|inner| inner.chan_enter_acked.contains_key(&key))
            .unwrap_or(false)
}

/// True when an `Enter` for `peer` sits unacked past the ack horizon: roll
/// the optimistic claim back (the forward loop frees it through the same
/// unpin path as every other Leave). Pure so the never-freeze invariant is
/// unit-tested. Motion-only queues are never overdue.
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

/// Client-side dedup: drop resent frames at or below the highest applied
/// seq (they still re-ack at the call site), keep legacy seq-`0` events
/// (always apply, never tracked). Advances the ack horizon. Unit-tested.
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

/// Highest contiguously applied channel seq for `peer` (client side): the
/// `ack` stamped on heartbeats and standalone ack frames.
pub fn channel_ack(state: &ShareState, peer: &str) -> u64 {
    let key = canonical_peer_key(state, peer);
    state
        .lock()
        .map(|inner| inner.chan_last_seen.get(&key).copied().unwrap_or(0))
        .unwrap_or(0)
}

/// Mark `peer` legacy (client side): it never answered channel frames, so
/// poll it one-shot style until the channel upgrade retry comes due.
pub fn note_channel_legacy(state: &ShareState, peer: &str, now_ms: i64) {
    let key = canonical_peer_key(state, peer);
    if key.is_empty() {
        return;
    }
    if let Ok(mut inner) = state.lock() {
        inner.chan_legacy_ms.insert(key, now_ms);
    }
}

/// Clear the legacy mark (channel answered again: upgrade back).
pub fn clear_channel_legacy(state: &ShareState, peer: &str) {
    let key = canonical_peer_key(state, peer);
    if let Ok(mut inner) = state.lock() {
        inner.chan_legacy_ms.remove(&key);
    }
}

/// True while `peer` stays on legacy polls (marked and retry not yet due).
pub fn channel_legacy_active(state: &ShareState, peer: &str, now_ms: i64) -> bool {
    let key = canonical_peer_key(state, peer);
    state
        .lock()
        .map(|inner| {
            inner
                .chan_legacy_ms
                .get(&key)
                .is_some_and(|stamp| now_ms.saturating_sub(*stamp) < CHANNEL_UPGRADE_RETRY_MS)
        })
        .unwrap_or(false)
}

/// Queue a manual control-request for `peer` (Control/Test buttons): records
/// intent ms and enqueues the `Enter` ownership flip for the client to pull.
/// Idempotent per peer (re-request refreshes the timestamp). Unit-tested.
pub fn request_control(state: &ShareState, peer: &str, now_ms: i64) {
    if let Ok(mut inner) = state.lock() {
        inner.control_requests.insert(peer.to_string(), now_ms);
    }
    publish(
        state,
        peer,
        InputEvent::Enter {
            peer: peer.to_string(),
        },
    );
}

/// Take (and clear) the control-request for `peer`, if any. Unit-tested.
pub fn take_control_request(state: &ShareState, peer: &str) -> Option<i64> {
    state
        .lock()
        .ok()
        .and_then(|mut inner| inner.control_requests.remove(peer))
}

/// Stamp a client poll arrival (server side, per poller id/fingerprint).
pub fn note_client_poll(state: &ShareState, poller: &str, now_ms: i64) {
    if let Ok(mut inner) = state.lock() {
        inner.last_client_poll_ms.insert(poller.to_string(), now_ms);
    }
}

/// True once the holder's client stopped polling past the trap failsafe
/// (same 3 s budget as the old motion watchdog): free the cursor rather than
/// trap it on a gone client. Pure so the watchdog invariant is unit-tested.
pub fn poll_stall_exceeded(last_poll_ms: i64, now_ms: i64) -> bool {
    const POLL_FAIL_RELEASE_AFTER_MS: i64 = 3_000;
    last_poll_ms != 0 && now_ms.saturating_sub(last_poll_ms) > POLL_FAIL_RELEASE_AFTER_MS
}

/// Write one server->client channel frame for `peer`: the sequenced batch
/// (capped) when anything is unacked, else an idle heartbeat. Returns false
/// when the session is dead (caller breaks the loop; unacked frames stay
/// queued for the reconnect resend).
async fn send_channel_batch(
    state: &ShareState,
    tls: &mut tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    peer_id: &str,
) -> bool {
    use serde_json::json;
    let batch = drain_sequenced(state, peer_id, crate::share::net::now_ms());
    let presence = crate::share::net::FramePresence::best_effort(state);
    let frame = if batch.is_empty() {
        json!({
            "kind": "channel-heartbeat",
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
            "port": presence.port,
        })
    } else {
        let frames: Vec<serde_json::Value> = batch
            .iter()
            .take(crate::share::frames::CHANNEL_MAX_BATCH)
            .map(|f| crate::share::frames::sequenced_frame(f.seq, &f.event))
            .collect();
        log_throttled(
            &CHANNEL_SERVE_LOG_AT_MS,
            format!("[share] channel serve {peer_id}: {} events", frames.len()),
        );
        json!({
            "kind": "channel-batch",
            "frames": frames,
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
        })
    };
    crate::share::frames::write_frame(tls, &frame).await.is_ok()
}

/// Serve one persistent client session (server side of the channel): after
/// `channel-hello` this task owns the TLS stream until idle-timeout or
/// error — one handshake per session, not ~30 per second. It multiplexes:
/// immediate + heartbeat-paced batches (server->client, seq'd,
/// resend-until-applied-ack) against client polls/heartbeats/acks. Every
/// client frame stamps the poll clock, so the forward-loop trap failsafe
/// treats a live channel exactly like 30 Hz polls. Trust gate matches the
/// legacy `poll` handler: unpinned hello gets presence only, no batch.
pub async fn serve_channel(
    state: ShareState,
    tls: &mut tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    addr: std::net::SocketAddr,
    claimed: String,
) {
    use crate::share::frames::{frame_ack, read_frame};
    use std::time::Duration;
    crate::share::reverse::note_client_poll(&state, &claimed, crate::share::net::now_ms());
    let Some(peer_id) = resolve_poll_peer(&state, &claimed) else {
        eprintln!("[share] drop channel from untrusted peer {}", addr.ip());
        return;
    };
    // The hello doubles as the first fetch: a queued Enter reaches the
    // client on session start, not on the next 1 s beat.
    if !send_channel_batch(&state, tls, &peer_id).await {
        return;
    }
    let mut beat = tokio::time::interval(Duration::from_millis(
        crate::share::frames::CHANNEL_HEARTBEAT_MS,
    ));
    let mut last_rx = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = beat.tick() => {
                if last_rx.elapsed() > Duration::from_millis(crate::share::frames::CHANNEL_IDLE_TIMEOUT_MS as u64) {
                    break;
                }
                // Heartbeat, piggybacking anything unacked (the 1 s
                // resend-until-applied-ack ride for Enter/Leave).
                if !send_channel_batch(&state, tls, &peer_id).await {
                    break;
                }
            }
            next = read_frame(tls) => {
                match next {
                    Ok(frame) => {
                        last_rx = tokio::time::Instant::now();
                        let now = crate::share::net::now_ms();
                        crate::share::net::note_peer(&state, addr, &frame);
                        note_client_poll(&state, &claimed, now);
                        let ack = frame_ack(&frame);
                        if ack > 0 {
                            note_channel_ack(&state, &peer_id, ack, now);
                        }
                        let kind = frame.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        if kind == "channel-poll" {
                            if !send_channel_batch(&state, tls, &peer_id).await {
                                break;
                            }
                        } else if kind == "channel-heartbeat" || kind == "channel-ack" {
                            // Ack noted above; push the backlog now instead
                            // of waiting for the beat (nothing is sent when
                            // the trim emptied the queue — pure acks are free).
                            let pending = drain_sequenced(&state, &peer_id, now);
                            if !pending.is_empty() && !send_channel_batch(&state, tls, &peer_id).await {
                                break;
                            }
                        }
                        // Unknown kinds: presence already ticked, no reply.
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

/// Resolve a poll dial target for `want` (peer id OR fingerprint in):
/// trusted first, then presence — matching id OR fingerprint in both lists
/// (`remember_peers`/`note_peer` merge by fingerprint and may keep a stale
/// id, so an id-only match misses a restarted peer). A live presence entry
/// overrides the stored ip/port (the server port is automatic and changes on
/// restart); port 0 falls back to [`crate::share::state::DEFAULT_SHARE_PORT`].
/// No `peer_mode` filter: manual peers advertise `""` until their first
/// calv, and the queued `Enter` is exactly what claims them. Pure lookup,
/// unit-tested.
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
    // The live entry may be keyed by the fingerprint while the caller passes
    // the trusted id (or vice versa after a fingerprint merge): match the
    // caller's claim plus the trusted entry's id/fingerprint.
    let live = inner.peers.iter().find(|p| {
        p.id == want
            || p.fingerprint == want
            || trusted.is_some_and(|t| p.id == t.id || p.fingerprint == t.fingerprint || p.id == t.fingerprint || p.fingerprint == t.id)
    });
    let fp = trusted
        .map(|p| p.fingerprint.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| live.map(|p| p.fingerprint.clone()).filter(|s| !s.trim().is_empty()))
        .unwrap_or_default();
    if fp.trim().is_empty() {
        return None;
    }
    // Live presence wins for reachability (ip + port); the stored trusted
    // entry is the fallback (pair-time values go stale after a restart).
    let ip = live
        .map(|p| p.ip.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| trusted.map(|p| p.ip.clone()).filter(|s| !s.trim().is_empty()))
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

/// Direction lock (share-input issue 5): only a Client dials the server.
/// The server LISTENS only and never opens outbound steady-state input
/// connections; pairing stays dial-either-way (exempt). Pure so the
/// never-dial invariant is unit-tested.
pub fn should_poll(mode: ShareMode, enabled: bool) -> bool {
    enabled && mode == ShareMode::Client
}

/// Spawn the client poll loop once (idempotent): while Share is enabled every
/// pinned peer gets one task holding one persistent TLS channel (1 s
/// heartbeat, seq per frame, resend-until-applied-ack) instead of a fresh
/// handshake per ~33 ms poll. Peers that never answer channel frames (older
/// server builds) are polled legacy-style by the same task until the upgrade
/// retry comes due. Batches apply locally via `input::apply_remote_event`
/// (trust-gated on the pinned fingerprint, exactly like inbound frames).
///
/// Runs in Client mode with trusted peers, not gated
/// on already being controlled. The old loop waited for `active_peer` before
/// its first poll, but `active_peer` is only set BY the polled `Enter`: the
/// server pinned + published while the client never dialled (reverse-arch
/// stall: server cursor stuck visible on the border, client saw nothing).
/// Polling the pinned set unconditionally breaks the deadlock: the queued
/// `Enter` claims `CONTROLLED` on the next tick even when it arrives before
/// any presence/calv, and motion batches apply as `MouseRel` while held.
/// Exits when Share is disabled.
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

/// Live per-peer channel tasks (peer claim -> task): one persistent TLS
/// session per peer, never two — two sessions would split the FIFO across
/// streams and reorder keys.
fn channel_tasks() -> &'static Mutex<HashSet<String>> {
    static TASKS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    TASKS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// How a channel session ends: `Closed` (transport dead: reconnect) vs
/// `Legacy` (connected but no channel frame: older server build, poll it
/// one-shot style until the upgrade retry comes due).
enum ChannelEnd {
    Closed,
    Legacy,
}

async fn client_poll_loop(state: ShareState) {
    // Channel-first supervisor at the heartbeat cadence: every pinned peer
    // gets ONE task holding ONE TLS session (no per-poll handshake, no
    // 30 Hz jitter); the task itself falls back to legacy one-shot polls
    // while its peer never answers channel frames (older server build).
    // Same unconditional pinned-set polling as before (the queued Enter is
    // what sets CONTROLLED, so waiting for it first deadlocks).
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(
        crate::share::frames::CHANNEL_HEARTBEAT_MS,
    ));
    loop {
        tick.tick().await;
        let (enabled, mode) = state
            .lock()
            .map(|inner| (inner.enabled, inner.mode))
            .unwrap_or((false, ShareMode::Off));
        if !enabled {
            return;
        }
        // Direction lock (issue 5): only a Client dials — a Server LISTENS
        // only. The loop stays alive across mode switches (no re-ensure
        // needed); it simply spawns nothing while not a client.
        if !should_poll(mode, enabled) {
            continue;
        }
        // Poll EVERY pinned peer (id OR fingerprint, any `peer_mode`
        // including `""` for manual peers): the queued `Enter` is what sets
        // `active_peer`, so waiting for it first deadlocks. Batches from
        // non-controllers apply harmlessly (`Enter` while held is ignored,
        // motion while uncontrolled injects at most a nudge).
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

/// One peer's channel task: hold a persistent TLS session with reconnect +
/// backoff, or legacy one-shot polls while the peer never answers channel
/// frames. Exits when Share is disabled, the peer is unpinned, or this
/// device leaves Client mode (direction lock: servers never dial). Exactly one
/// path is ever live per peer (channel XOR legacy), so keys stay FIFO on
/// one channel with no cross-stream reorder.
async fn run_peer_channel(state: ShareState, want: String) {
    let mut backoff_ms = 250u64;
    loop {
        let live = state.lock().map(|inner| {
            inner.enabled
                && inner.mode == ShareMode::Client
                && inner
                    .trusted_peers
                    .iter()
                    .any(|p| p.id == want || p.fingerprint == want)
        }).unwrap_or(false);
        if !live {
            return;
        }
        let now = crate::share::net::now_ms();
        if channel_legacy_active(&state, &want, now) {
            run_legacy_fallback(&state, &want).await;
            continue;
        }
        let Some((ip, port, fp)) = resolve_poll_target(&state, &want) else {
            tokio::time::sleep(std::time::Duration::from_millis(1_000)).await;
            continue;
        };
        let own_fp = crate::share::tls::ensure_identity(&state)
            .map(|i| i.fingerprint.clone())
            .unwrap_or_default();
        let presence = crate::share::net::FramePresence::from_state(&state, &own_fp);
        match crate::share::net::open_channel(&ip, port, &fp, &presence).await {
            Ok(mut tls) => {
                backoff_ms = 250;
                match run_channel_session(&state, &want, &fp, &presence, &mut tls).await {
                    ChannelEnd::Legacy => {
                        note_channel_legacy(&state, &want, crate::share::net::now_ms());
                    }
                    ChannelEnd::Closed => {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                }
            }
            Err(e) => {
                // Connect failures are routine (server between ticks, offline
                // peer): throttled, never spam — and never the legacy mark
                // (legacy means connected-but-silent, not unreachable).
                log_throttled(
                    &POLL_FAIL_LOG_AT_MS,
                    format!("[share] channel {ip}:{port} failed ({e}); retrying"),
                );
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(5_000);
            }
        }
    }
}

/// Speak the channel on one open session until it dies: immediate poll
/// (reconnect sync, carrying our applied ack so the server resends only
/// what we lack), 1 s heartbeats with ack, applied batches acked at once
/// (Enter/Leave confirm without waiting for the next beat). Returns
/// `Legacy` when the peer never speaks channel (older server: it calvs or
/// stays silent on our hello) — only channel frames prove the upgrade.
async fn run_channel_session(
    state: &ShareState,
    want: &str,
    fp: &str,
    presence: &crate::share::net::FramePresence,
    tls: &mut tokio_rustls::client::TlsStream<tokio::net::TcpStream>,
) -> ChannelEnd {
    use serde_json::json;
    use std::time::Duration;
    let end_if_silent = |spoke_channel: bool| {
        if spoke_channel {
            ChannelEnd::Closed
        } else {
            ChannelEnd::Legacy
        }
    };
    // Reconnect sync: fetch immediately (the hello may have raced the
    // server's first batch) and tell the server what we already applied.
    let poll = json!({
        "kind": "channel-poll",
        "ack": channel_ack(state, want),
        "fingerprint": presence.fingerprint,
        "mode": presence.mode,
        "device": presence.device,
        "port": presence.port,
    });
    if crate::share::frames::write_frame(tls, &poll).await.is_err() {
        return ChannelEnd::Closed;
    }
    let mut beat = tokio::time::interval(Duration::from_millis(crate::share::frames::CHANNEL_HEARTBEAT_MS));
    let mut last_rx = tokio::time::Instant::now();
    let mut spoke_channel = false;
    loop {
        tokio::select! {
            _ = beat.tick() => {
                if last_rx.elapsed() > Duration::from_millis(crate::share::frames::CHANNEL_IDLE_TIMEOUT_MS as u64) {
                    return end_if_silent(spoke_channel);
                }
                let heartbeat = json!({
                    "kind": "channel-heartbeat",
                    "ack": channel_ack(state, want),
                    "fingerprint": presence.fingerprint,
                    "mode": presence.mode,
                    "device": presence.device,
                    "port": presence.port,
                });
                if crate::share::frames::write_frame(tls, &heartbeat).await.is_err() {
                    return ChannelEnd::Closed;
                }
            }
            next = crate::share::frames::read_frame(tls) => {
                let frame = match next {
                    Ok(frame) => frame,
                    Err(_) => return end_if_silent(spoke_channel),
                };
                let kind = frame.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                if kind != "channel-batch" && kind != "channel-heartbeat" {
                    // Older server (calv / legacy batch) or noise: presence
                    // already ticked elsewhere, never proof of channel — and
                    // never liveness (a calv-ing old server must still trip
                    // the idle verdict into Legacy fallback).
                    continue;
                }
                spoke_channel = true;
                clear_channel_legacy(state, want);
                last_rx = tokio::time::Instant::now();
                if let Ok(mut inner) = state.lock() {
                    inner.last_poll_ms = crate::share::net::now_ms();
                }
                if kind == "channel-batch" {
                    let fresh = filter_new_frames(state, want, crate::share::frames::parse_channel_batch(&frame));
                    if fresh.is_empty() {
                        continue;
                    }
                    log_throttled(
                        &POLL_APPLY_LOG_AT_MS,
                        format!("[share] channel batch from {fp}: {} events (applying)", fresh.len()),
                    );
                    for (_, ev) in fresh {
                        // Trust-gated: only the pinned peer's batch applies
                        // (`open_channel` already pin-checks TLS; `Enter`
                        // claims CONTROLLED even when it arrives before
                        // presence/calv because `apply_remote_event`
                        // resolves the controller from the pinned
                        // fingerprint, not from presence).
                        let _ = crate::share::input::apply_remote_event(state, ev, fp);
                    }
                    // Applied-ack at once: the server confirms Away without
                    // waiting for the next 1 s heartbeat.
                    let ack = json!({
                        "kind": "channel-ack",
                        "ack": channel_ack(state, want),
                        "fingerprint": presence.fingerprint,
                        "mode": presence.mode,
                        "device": presence.device,
                        "port": presence.port,
                    });
                    if crate::share::frames::write_frame(tls, &ack).await.is_err() {
                        return ChannelEnd::Closed;
                    }
                }
            }
        }
    }
}

/// Legacy one-shot polls at ~30 Hz for a peer that never answered channel
/// frames (older server build): same body the poll loop always ran.
/// Returns when Share is disabled, this device leaves Client mode
/// (direction lock: servers never dial), the peer is unpinned, or the channel
/// upgrade retry comes due.
async fn run_legacy_fallback(state: &ShareState, want: &str) {
    let mut tick =
        tokio::time::interval(std::time::Duration::from_millis(CLIENT_POLL_INTERVAL_MS));
    loop {
        tick.tick().await;
        let live = state.lock().map(|inner| {
            inner.enabled
                && inner.mode == ShareMode::Client
                && inner
                    .trusted_peers
                    .iter()
                    .any(|p| p.id == *want || p.fingerprint == *want)
        }).unwrap_or(false);
        if !live {
            return;
        }
        if !channel_legacy_active(state, want, crate::share::net::now_ms()) {
            return;
        }
        let Some((ip, port, fp)) = resolve_poll_target(state, want) else {
            continue;
        };
        let own_fp = crate::share::tls::ensure_identity(state)
            .map(|i| i.fingerprint.clone())
            .unwrap_or_default();
        let presence = crate::share::net::FramePresence::from_state(state, &own_fp);
        // Bounded per peer: an offline server must not hold the loop for the
        // full connect/handshake/batch timeouts.
        let dial = crate::share::net::client_poll_once(&ip, port, &fp, &presence);
        let batch = match tokio::time::timeout(std::time::Duration::from_millis(3_500), dial).await
        {
            Ok(Ok(batch)) => batch,
            Ok(Err(e)) => {
                log_throttled(
                    &POLL_FAIL_LOG_AT_MS,
                    format!("[share] poll {ip}:{port} failed ({e}); retrying"),
                );
                continue;
            }
            Err(_) => {
                log_throttled(
                    &POLL_FAIL_LOG_AT_MS,
                    format!("[share] poll {ip}:{port} timed out; retrying"),
                );
                continue;
            }
        };
        if let Ok(mut inner) = state.lock() {
            inner.last_poll_ms = crate::share::net::now_ms();
        }
        if batch.is_empty() {
            continue;
        }
        log_throttled(
            &POLL_APPLY_LOG_AT_MS,
            format!("[share] poll batch from {fp}: {} events (applying)", batch.len()),
        );
        for ev in batch {
            let _ = crate::share::input::apply_remote_event(state, ev, &fp);
        }
    }
}

/// Resolve a poller claim (`fingerprint`/`fp` alias) to the canonical peer id
/// for outbox lookup: trusted id first, else the claim itself. Returns
/// `None` for untrusted pollers (server answers polls from pinned peers
/// only — trust gate on the accept side).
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
mod tests {
    use super::*;
    use crate::share::frames::CHANNEL_ACK_TIMEOUT_MS;
    use crate::share::state::ShareState;

    fn ev_rel(dx: i32, dy: i32) -> InputEvent {
        InputEvent::MouseRel { dx, dy }
    }

    #[test]
    fn poll_loop_dials_only_as_client() {
        // Direction lock (issue 5): only a Client dials; a Server LISTENS
        // only, Off dials nothing. The loop stays alive across switches —
        // it just spawns nothing while not a client.
        use crate::share::state::ShareMode;
        assert!(super::should_poll(ShareMode::Client, true));
        assert!(!super::should_poll(ShareMode::Server, true));
        assert!(!super::should_poll(ShareMode::Off, true));
        assert!(!super::should_poll(ShareMode::Client, false));
        assert!(!super::should_poll(ShareMode::Server, false));
    }

    #[test]
    fn unacked_depth_surfaces_for_health_block() {
        // Health block (issue 4): served-but-unacked frames are observable
        // until the applied-ack trims them.
        let state = ShareState::default();
        assert_eq!(super::unacked_len(&state, "client"), 0);
        publish(&state, "client", ev_rel(1, 0));
        drain_sequenced(&state, "client", 5_000);
        assert_eq!(super::unacked_len(&state, "client"), 1);
        assert_eq!(super::unacked_len(&state, "other"), 0);
        assert_eq!(super::unacked_len(&state, ""), 0);
    }

    #[test]
    fn sequenced_drain_resends_until_applied_ack() {
        // Lost batch recovers without a new handshake: every serve carries
        // the whole unacked queue until the client applied-acks it.
        let state = ShareState::default();
        publish(&state, "client", ev_rel(2, 0));
        publish(&state, "client", InputEvent::Enter { peer: "client".to_string() });
        let first = drain_sequenced(&state, "client", 10_000);
        assert_eq!(first.len(), 2);
        assert!(first[0].seq >= 1 && first[1].seq == first[0].seq + 1, "seq per frame: {first:?}");
        // No new events: the serve repeats the unacked queue (resend).
        let resend = drain_sequenced(&state, "client", 10_100);
        assert_eq!(resend, first, "unacked batch resends verbatim");
        // Partial ack trims the prefix only (keys FIFO: order kept).
        note_channel_ack(&state, "client", first[0].seq, 10_200);
        let rest = drain_sequenced(&state, "client", 10_200);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].seq, first[1].seq);
        assert!(!enter_ack_confirmed(&state, "client"), "motion ack never confirms Away");
        note_channel_ack(&state, "client", first[1].seq, 10_300);
        assert!(enter_ack_confirmed(&state, "client"), "Away confirms only on Enter applied-ack");
        assert!(drain_sequenced(&state, "client", 10_300).is_empty());
    }

    #[test]
    fn ownership_survives_overflow_and_motion_coalesces_on_resend() {
        let state = ShareState::default();
        publish(&state, "client", InputEvent::Enter { peer: "client".to_string() });
        for _ in 0..(OUTBOX_CAP + 10) {
            publish(&state, "client", ev_rel(1, 0));
        }
        let batch = drain_sequenced(&state, "client", 5_000);
        assert!(batch.iter().any(|f| matches!(f.event, InputEvent::Enter { .. })), "Enter resent until ack: {batch:?}");
        assert!(batch.len() <= OUTBOX_CAP + 1, "bounded: {}", batch.len());
        let motions: Vec<_> = batch.iter().filter(|f| matches!(f.event, InputEvent::MouseRel { .. })).collect();
        assert_eq!(motions.len(), 1, "motion coalesced with seq: {batch:?}");
        // Resend keeps the same seqs (client dedups, never double-applies).
        let again = drain_sequenced(&state, "client", 5_100);
        assert_eq!(again, batch);
    }

    #[test]
    fn keys_fifo_down_before_up_across_resend() {
        let state = ShareState::default();
        let down = InputEvent::KeyDown { keycode: 65, text: String::new() };
        let up = InputEvent::KeyUp { keycode: 65, text: String::new() };
        publish(&state, "client", down.clone());
        publish(&state, "client", ev_rel(3, 0));
        publish(&state, "client", up.clone());
        let batch = drain_sequenced(&state, "client", 7_000);
        let kinds: Vec<&str> = batch.iter().map(|f| match &f.event {
            InputEvent::KeyDown { .. } => "down",
            InputEvent::KeyUp { .. } => "up",
            _ => "motion",
        }).collect();
        assert_eq!(kinds, vec!["down", "motion", "up"], "one channel, no cross-stream reorder");
    }

    #[test]
    fn client_dedup_skips_resent_but_reacks() {
        let state = ShareState::default();
        let frames = vec![
            (1u64, ev_rel(1, 0)),
            (2u64, ev_rel(0, 1)),
            (0u64, ev_rel(9, 9)),
        ];
        assert_eq!(filter_new_frames(&state, "srv", frames.clone()).len(), 3, "legacy seq-0 always applies");
        assert_eq!(filter_new_frames(&state, "srv", frames.clone()).len(), 1, "resent seqs skip, legacy re-applies");
        assert_eq!(channel_ack(&state, "srv"), 2, "ack is the highest applied seq");
    }

    #[test]
    fn enter_overdue_only_past_ack_timeout_until_acked() {
        let state = ShareState::default();
        publish(&state, "client", InputEvent::Enter { peer: "client".to_string() });
        let batch = drain_sequenced(&state, "client", 20_000);
        assert!(!channel_enter_overdue(&state, "client", 20_000 + CHANNEL_ACK_TIMEOUT_MS));
        assert!(channel_enter_overdue(&state, "client", 20_000 + CHANNEL_ACK_TIMEOUT_MS + 1));
        note_channel_ack(&state, "client", batch[0].seq, 20_000 + CHANNEL_ACK_TIMEOUT_MS + 2);
        assert!(enter_ack_confirmed(&state, "client"), "Away confirms only on applied-ack");
        assert!(!channel_enter_overdue(&state, "client", 99_999), "acked Enter never overdue");
        // Motion-only queue is never Enter-overdue.
        let motion = ShareState::default();
        publish(&motion, "client", ev_rel(1, 0));
        drain_sequenced(&motion, "client", 1);
        assert!(!channel_enter_overdue(&motion, "client", 99_999));
    }

    #[test]
    fn trailing_motion_coalesces_in_outbox() {
        let state = ShareState::default();
        publish(&state, "client", ev_rel(3, -2));
        publish(&state, "client", ev_rel(1, 1));
        assert_eq!(queued_len(&state, "client"), 1);
        let batch = drain(&state, "client");
        assert_eq!(batch, vec![ev_rel(4, -1)]);
        assert_eq!(queued_len(&state, "client"), 0);
    }

    #[test]
    fn ownership_flips_never_drop_under_overflow() {
        let state = ShareState::default();
        publish(
            &state,
            "client",
            InputEvent::Enter {
                peer: "client".to_string(),
            },
        );
        for _ in 0..(OUTBOX_CAP + 10) {
            publish(&state, "client", ev_rel(1, 0));
        }
        // Drain: Enter survives, motion coalesced/capped.
        let batch = drain(&state, "client");
        assert!(
            batch.iter().any(|e| matches!(e, InputEvent::Enter { .. })),
            "Enter must survive overflow: {batch:?}"
        );
        assert!(
            batch.len() <= OUTBOX_CAP + 1,
            "outbox stays bounded: {}",
            batch.len()
        );
        // Leave is equally never dropped.
        publish(
            &state,
            "client",
            InputEvent::Leave {
                peer: "client".to_string(),
            },
        );
        for _ in 0..(OUTBOX_CAP + 10) {
            publish(&state, "client", ev_rel(1, 0));
        }
        let batch = drain(&state, "client");
        assert!(batch.iter().any(|e| matches!(e, InputEvent::Leave { .. })));
    }

    #[test]
    fn control_request_queues_enter_and_takes_once() {
        let state = ShareState::default();
        assert_eq!(take_control_request(&state, "client"), None);
        request_control(&state, "client", 1_000);
        assert_eq!(take_control_request(&state, "client"), Some(1_000));
        assert_eq!(take_control_request(&state, "client"), None);
        let batch = drain(&state, "client");
        assert!(batch.iter().any(|e| matches!(e, InputEvent::Enter { .. })));
    }

    #[test]
    fn poll_stall_frees_past_deadline() {
        assert!(!poll_stall_exceeded(0, 99_999));
        assert!(!poll_stall_exceeded(10_000, 13_000));
        assert!(poll_stall_exceeded(10_000, 13_001));
    }

    #[test]
    fn untrusted_poller_resolves_none() {
        let state = ShareState::default();
        assert_eq!(resolve_poll_peer(&state, ""), None);
        assert_eq!(resolve_poll_peer(&state, "stranger"), None);
    }

    #[test]
    fn per_peer_queues_are_isolated() {
        let state = ShareState::default();
        publish(&state, "a", ev_rel(1, 0));
        publish(&state, "b", ev_rel(0, 2));
        assert_eq!(queued_len(&state, "a"), 1);
        assert_eq!(queued_len(&state, "b"), 1);
        let ba = drain(&state, "a");
        assert_eq!(ba, vec![ev_rel(1, 0)]);
        assert_eq!(queued_len(&state, "b"), 1, "draining a must not touch b");
    }

    fn trusted_state(id: &str, fp: &str, ip: &str, port: u16, peer_mode: &str) -> ShareState {
        let state = ShareState::default();
        {
            let mut inner = state.lock().expect("lock");
            inner.trusted_peers.push(crate::share::state::TrustedPeer {
                id: id.to_string(),
                fingerprint: fp.to_string(),
                hostname: "peer-pc".to_string(),
                ip: ip.to_string(),
                first_seen: 0,
                port,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: Vec::new(),
                role_at_pair: String::new(),
                peer_mode: peer_mode.to_string(),
            });
        }
        state
    }

    #[test]
    fn outbox_key_agrees_on_id_and_fingerprint() {
        // Reverse-arch stall root cause: the server queued under `fp` while
        // the poll reply drained under `id` (or vice versa) — empty batch
        // forever while the server stayed pinned. Both forms must hit one queue.
        let state = trusted_state("client-pc", "fp-client", "192.168.1.20", 51234, "client");
        publish(&state, "fp-client", ev_rel(2, 0));
        assert_eq!(queued_len(&state, "client-pc"), 1, "id must see fp-queued frames");
        let batch = drain(&state, "client-pc");
        assert_eq!(batch, vec![ev_rel(2, 0)]);
        // And the reverse direction.
        publish(&state, "client-pc", ev_rel(0, 3));
        let batch = drain(&state, "fp-client");
        assert_eq!(batch, vec![ev_rel(0, 3)]);
        assert_eq!(canonical_peer_key(&state, "fp-client"), "client-pc");
    }

    #[test]
    fn poll_target_matches_id_or_fingerprint_with_live_port_fallback() {
        // Trusted entry holds a stale port-0; the live presence entry carries
        // the restarted server port — the dial must take the live one, and
        // port-0 alone must fall back to the default (never to 0).
        let state = trusted_state("server-pc", "fp-server", "192.168.1.10", 0, "");
        assert_eq!(
            resolve_poll_target(&state, "server-pc"),
            Some((
                "192.168.1.10".to_string(),
                crate::share::state::DEFAULT_SHARE_PORT,
                "fp-server".to_string()
            )),
            "port-0 falls back to default"
        );
        assert_eq!(
            resolve_poll_target(&state, "fp-server"),
            resolve_poll_target(&state, "server-pc"),
            "id and fingerprint resolve identically"
        );
        // Live presence overrides the stale stored port — even with peerMode
        // "" (manual peers): no mode filter on the dial.
        {
            let mut inner = state.lock().expect("lock");
            inner.peers.push(crate::share::state::PeerInfo {
                id: "fp-server".to_string(),
                hostname: "server-pc".to_string(),
                ip: "192.168.1.10".to_string(),
                fingerprint: "fp-server".to_string(),
                role: "manual".to_string(),
                peer_mode: String::new(),
                last_seen: 0,
                discovered_at: 0,
                port: 54321,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: vec!["192.168.1.10".to_string()],
            });
        }
        assert_eq!(
            resolve_poll_target(&state, "server-pc").map(|(_, port, _)| port),
            Some(54321),
            "live presence port wins over stale stored port"
        );
        assert!(resolve_poll_target(&state, "").is_none());
        assert!(resolve_poll_target(&ShareState::default(), "ghost").is_none());
    }
}
