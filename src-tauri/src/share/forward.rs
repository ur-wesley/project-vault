//! Server-side live edge-forward loop: polls the local cursor, enters the
//! peer at the screen edge, and forwards relative moves plus captured
//! buttons/keys while the cursor is away. Stops when Share is disabled or
//! the mode leaves `server`. Gated by [`ShareConditions`] (fullscreen
//! pause, blocked apps) and the per-peer mouse/keyboard flags.
//!
//! Budget note: this module is intentionally over the 400-line warn budget
//! (one 60 Hz takeover loop: edge enter, motion worker, key FIFO, watchdogs
//! and pin/clip helpers share tick-local state). Splitting it would scatter
//! the single-holder invariant across modules; the split-off `input` module
//! already covers events/injection/conditions.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::share::input::{self, InputEvent, PeerEdge, SwitchMode};
use crate::share::net;
use crate::share::state::{ShareMode, ShareState};

static RUNNING: AtomicBool = AtomicBool::new(false);
static RELEASE_RUNNING: AtomicBool = AtomicBool::new(false);
static HOOK_STARTED: AtomicBool = AtomicBool::new(false);

/// Motion-send coalescing (legacy counters): the client-dialed loop never
/// awaits the network — it publishes into the peer outbox for the client to
/// pull, so no handshake ever stalls the tick. `PENDING_*` stay zero-healthy
/// (the outbox coalesces instead); the failure/wedge watchdogs below are
/// kept for their unit-tested invariants while the live failsafe is the
/// client-poll stall check in the loop.
static MOTION_BUSY: AtomicBool = AtomicBool::new(false);
static PENDING_DX: AtomicI32 = AtomicI32::new(0);
static PENDING_DY: AtomicI32 = AtomicI32::new(0);
/// First consecutive motion-send failure (`now_ms`, `0` = healthy). The loop
/// watches this and frees the cursor when the link stays dead (see
/// [`MOTION_FAIL_RELEASE_AFTER_MS`]) — a failed dial must never trap it.
static MOTION_FAIL_SINCE_MS: AtomicI64 = AtomicI64::new(0);
/// When the motion worker last took a batch (`now_ms`, `0` = no worker).
/// Seeded on acquire, refreshed per drained batch: the loop frees a holder
/// whose worker wedged with motion still pending (the failure-streak
/// watchdog only sees sends the worker ATTEMPTS — a wedged worker attempts
/// none, so without this the cursor traps silently).
static MOTION_BUSY_SINCE_MS: AtomicI64 = AtomicI64::new(0);
/// Failing-send streak may hold the cursor at most this long before the loop
/// unpins + Leaves (cursor-trap failsafe).
const MOTION_FAIL_RELEASE_AFTER_MS: i64 = 3_000;
/// One motion send gets this long before it counts as failed (connect timeout
/// alone is 5 s — far too long to hold one coalesced batch).
const MOTION_SEND_TIMEOUT_MS: u64 = 1_500;
/// Throttled-log timestamps (2 s windows, swap-to-now pattern: continuous
/// stalls log once, resumptions re-log).
static ENTER_FAIL_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
static ENTER_GUARD_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
static GATED_MOUSE_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
static GATED_KEY_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
static ABS_DROP_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
static KEY_FAIL_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
static KEY_CAP_LOG_AT_MS: AtomicI64 = AtomicI64::new(0);
/// Enter/Leave dial bounds live in [`net`] (`ENTER_DIAL_TIMEOUT_MS` /
/// `LEAVE_DIAL_TIMEOUT_MS`): rare dials stay awaited but an offline peer
/// must not freeze the loop on the 5 s connect timeout, let alone on an
/// unbounded TLS handshake.
/// Motion-send failure log counter (throttles the per-batch eprintln).
static MOTION_FAILS: AtomicU32 = AtomicU32::new(0);

/// Current consecutive motion-send failure streak, surfaced for the status
/// health block so a dying link is observable before the trap failsafe
/// trips (see [`fail_stall_exceeded`]). Mirrors
/// [`crate::share::input::inject_fail_count`] on the client side.
pub fn motion_fail_count() -> u32 {
    MOTION_FAILS.load(Ordering::SeqCst)
}

/// Spawn the forward loop once; no-op when already running. Call after
/// enabling Share as server (and on mode switch to server). The loop exits
/// itself when Share is disabled or leaves server mode, so `RUNNING` can be
/// reused for the next enable.
///
/// Also spawns the controlled-client release watcher (idempotent): it
/// listens for the local Esc / lock-hotkey release while a controller
/// holds the cursor and dials `Leave` back, freeing both sides.
pub fn ensure_forward_loop(state: ShareState) {
    if RUNNING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    tokio::spawn(async move {
        forward_loop(state).await;
        RUNNING.store(false, Ordering::SeqCst);
    });
}

/// Spawn the client release watcher once. Separate from the forward loop
/// because a controlled client never runs the server forward path.
/// Idempotent; each waiter exits when Share is disabled or a release fires.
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

/// Controlled-client release watcher: a client never runs the server
/// forward loop, so its Esc / lock-hotkey release needs its own waiter.
/// While this device is controlled (mode Client + controller hold), a
/// local release press dials `Leave` to the controller and clears local
/// ownership; the server side clears via `apply_remote_event`, so no
/// desync. No-op on servers (their hook never swallows). The swallow flag
/// is updated alongside ownership in `input::apply_remote_event` and the
/// `share_set_*` commands.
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
        // Only a controlled client watches: servers keep their own input
        // live and release via edge yank-out / manual Release.
        let is_controlled_client =
            mode == ShareMode::Client && controlled.as_deref().is_some_and(|c| !c.trim().is_empty());
        if !is_controlled_client {
            // Not controlled: drain stale presses so an old Esc cannot
            // release a LATER session instantly.
            crate::share::capture::take_release_request();
            // Idle clients exit when nothing holds them (re-spawned on the
            // next Enter); checked-in servers never run this waiter.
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

/// Dial `Leave` to our controller and clear local ownership. The dial is
/// best-effort: local ownership + the swallow flag clear even when the
/// network send fails (a failed dial must never trap the cursor).
async fn client_release(state: &ShareState, controller: &str) {
    // Scope the lock: the guard must drop before the `await` (the future
    // crosses threads via `tokio::spawn`, so no `MutexGuard` may be held).
    // Trusted first, then presence: `remember_peers`/`note_peer` merge by
    // fingerprint and may keep a stale id, so match id OR fingerprint in
    // both lists or the Leave dial misses a restarted (new-port) peer.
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
            let own = crate::share::tls::ensure_identity(state)
                .map(|i| i.fingerprint.clone())
                .unwrap_or_default();
            let presence = net::FramePresence::from_state(state, &own);
            // Bounded: a hung dial must never hold the release — local
            // ownership + the swallow flag clear below no matter what.
            match tokio::time::timeout(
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
                ),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    // Local state still clears below: the controller frees its
                    // side on timeout/cooldown, but WE must be free now.
                    eprintln!("[share] client Leave dial failed ({e}); freeing local control anyway");
                }
                Err(_) => {
                    eprintln!("[share] client Leave dial timed out; freeing local control anyway");
                }
            }
        }
    } else {
        eprintln!("[share] client release: unknown controller '{controller}'; freeing local control anyway");
    }
    if let Ok(mut inner) = state.lock() {
        // Ownership transition Leaving -> Live: shared Leave helper arms
        // cooldown + antiflap (parity with inbound/server Leaves). The dial
        // above is best-effort — local state + unpin apply even when the
        // peer is unreachable (never trap the cursor).
        inner.note_ownership_leave(controller, net::now_ms());
    }
    // Three-part exit: swallow flags + anchor/motion reset + OS confine.
    crate::share::capture::force_release_all();
    release_clip();
    crate::share::capture::reset_motion();
}

fn opposite(edge: PeerEdge) -> PeerEdge {
    match edge {
        PeerEdge::Left => PeerEdge::Right,
        PeerEdge::Right => PeerEdge::Left,
        PeerEdge::Above => PeerEdge::Below,
        PeerEdge::Below => PeerEdge::Above,
    }
}

/// Merge one tick's delta into a pending coalesced batch (saturating: px
/// values can never wrap under a stalled link). Pure so the coalesce
/// invariant is unit-tested.
pub(crate) fn merge_delta(pending: (i32, i32), dx: i32, dy: i32) -> (i32, i32) {
    (pending.0.saturating_add(dx), pending.1.saturating_add(dy))
}

/// Saturating atomic add for the shared pending-motion accumulators
/// (single source: [`merge_delta`], so the tested invariant holds live).
/// Legacy path (the live motion path publishes straight into the outbox);
/// kept so the coalesce invariant stays exercised by its test.
#[allow(dead_code)]
fn accum_pending(slot: &AtomicI32, v: i32) {
    let _ = slot.try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
        Some(merge_delta((cur, 0), v, 0).0)
    });
}

/// True once a failing-send streak has held the cursor past the trap
/// failsafe: unpin + Leave. Pure so the watchdog invariant is unit-tested.
pub(crate) fn fail_stall_exceeded(since_ms: i64, now_ms: i64) -> bool {
    since_ms != 0 && now_ms.saturating_sub(since_ms) > MOTION_FAIL_RELEASE_AFTER_MS
}

/// True once the motion worker wedged with motion still pending: it owns the
/// batch but has drained nothing for longer than the trap failsafe, so the
/// failure-streak watchdog (which only sees attempted sends) can never fire.
/// Pure so the wedge backstop is unit-tested.
pub(crate) fn worker_wedged(busy: bool, busy_since_ms: i64, pending: bool, now_ms: i64) -> bool {
    busy
        && pending
        && busy_since_ms != 0
        && now_ms.saturating_sub(busy_since_ms) > MOTION_FAIL_RELEASE_AFTER_MS
}

/// Why an Enter claim for `peer` must be refused (`None` = dial away).
/// Claiming a peer that cannot receive traps BOTH cursors (the server holds
/// AWAY + the pin while the client drops every frame — TCP succeeds so no
/// watchdog fires — and the client still swallows while CONTROLLED), so the
/// cursor stays live instead. Reads the trusted flags plus the live
/// advertised mode (see [`input::can_enter_peer`]); unknown peers pass (a
/// failed dial rolls back with no claim, never suppressing).
pub(crate) fn enter_block_reason(state: &ShareState, peer: &str) -> Option<&'static str> {
    let inner = state.lock().ok()?;
    let trusted = inner
        .trusted_peers
        .iter()
        .find(|p| p.id == peer || p.fingerprint == peer);
    let (mode, mouse, keyboard) = match trusted {
        Some(t) => {
            // The trusted entry's live mode refreshes on every inbound frame
            // (`note_peer`); fall back to the presence entry when it is still
            // unknown (older peer that omits its mode).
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

/// Throttled eprintln: logs at most once per 2 s window per `slot`.
/// Continuous stalls log once; a resumption after a quiet gap re-logs.
fn log_throttled(slot: &AtomicI64, msg: String) {
    let now = crate::share::net::now_ms();
    if now.saturating_sub(slot.swap(now, Ordering::SeqCst)) > 2_000 {
        eprintln!("{msg}");
    }
}

/// Queue one tick's relative motion without blocking the loop.
/// Client-dialed: publishes into the peer outbox for the client to pull —
/// no TLS handshake here, no worker, no tick stall. Trailing `MouseRel`
/// coalesces inside [`crate::share::reverse::publish`]; holder-checked by
/// the caller (peer switch / Leave never drives the wrong peer because the
/// loop drops the holder before queuing again).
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
    // Legacy coalesce counters kept for the unit-tested invariant (the
    // outbox is the live path now; these just stay zero-healthy so the old
    // motion-fail watchdog never false-fires on a publish path).
    PENDING_DX.store(0, Ordering::SeqCst);
    PENDING_DY.store(0, Ordering::SeqCst);
    MOTION_FAIL_SINCE_MS.store(0, Ordering::SeqCst);
    MOTION_FAILS.store(0, Ordering::SeqCst);
    // The old handshake worker is gone (server never dials): keep the
    // statics referenced so the tested helpers stay live, but idle.
    let _ = MOTION_BUSY.load(Ordering::SeqCst);
    let _ = MOTION_BUSY_SINCE_MS.load(Ordering::SeqCst);
    let _ = MOTION_SEND_TIMEOUT_MS;
    return;
    // NOTE: old worker body removed — see git history. Publish is infallible.
    #[allow(unreachable_code)]
    {
        let _state = state.clone();
        let _peer = peer.to_string();
    }
}

/// Ordered key/button path: one `tokio::spawn` per captured event reorders
/// Down/Up pairs across handshakes (a released-before-pressed pair sticks
/// the key on the client), so non-motion events queue FIFO behind a single
/// worker instead. Send failures feed the same motion-fail watchdog
/// (`MOTION_FAIL_SINCE_MS`) — a dead link frees the cursor even when only
/// keys are in flight. Bounded at [`KEY_QUEUE_CAP`]: typing can never
/// outrun a handshake that deep, so past the cap the push drops with a log
/// (never grow unbounded).
const KEY_QUEUE_CAP: usize = 512;
static KEY_BUSY: AtomicBool = AtomicBool::new(false);
static KEY_QUEUE: OnceLock<Mutex<VecDeque<(String, InputEvent)>>> = OnceLock::new();

/// Push one non-motion event FIFO; `false` when dropped at the cap. Pure
/// queue half so the order + cap invariants are unit-tested.
pub(crate) fn key_queue_push(
    queue: &mut VecDeque<(String, InputEvent)>,
    peer: &str,
    ev: InputEvent,
) -> bool {
    if queue.len() >= KEY_QUEUE_CAP {
        return false;
    }
    queue.push_back((peer.to_string(), ev));
    true
}

/// Queue one captured button/wheel/key event without blocking the loop.
/// Client-dialed: publishes straight into the peer outbox in capture order
/// (Down before Up, always same side) — no per-event handshake, no reorder.
/// Holder-checked like motion (peer switch / Leave never drives the wrong
/// peer). The `KEY_QUEUE`/`KEY_BUSY` worker below is retired; the pure
/// `key_queue_push` helper stays for its order+cap regression test.
fn queue_key_input(state: &ShareState, peer: &str, ev: InputEvent) {
    let still_held = state
        .lock()
        .map(|inner| inner.active_peer.as_deref() == Some(peer))
        .unwrap_or(false);
    if !still_held {
        return;
    }
    crate::share::reverse::publish(state, peer, ev);
    let _ = KEY_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()));
    let _ = KEY_BUSY.load(Ordering::SeqCst);
}

#[allow(dead_code)]
fn queue_key_input_retired_worker(state: &ShareState, peer: &str, ev: InputEvent) {
    let pushed = KEY_QUEUE
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .map(|mut q| key_queue_push(&mut q, peer, ev))
        .unwrap_or(false);
    if !pushed {
        log_throttled(
            &KEY_CAP_LOG_AT_MS,
            format!("[share] key queue to {peer} over cap ({KEY_QUEUE_CAP}): dropping oldest-fastest input, link is wedged"),
        );
        return;
    }
    if KEY_BUSY
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return; // worker running: this event waits its FIFO turn.
    }
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            let job = KEY_QUEUE
                .get()
                .and_then(|q| q.lock().ok().and_then(|mut guard| guard.pop_front()));
            let Some((job_peer, job_ev)) = job else {
                KEY_BUSY.store(false, Ordering::SeqCst);
                // Steal check, same as the motion worker: an event may have
                // queued between our last pop and clearing BUSY (its CAS
                // failed, so no worker owns it). Re-acquire, never drop.
                let pending = KEY_QUEUE
                    .get()
                    .and_then(|q| q.lock().ok().map(|guard| !guard.is_empty()))
                    .unwrap_or(false);
                if pending
                    && KEY_BUSY
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    continue;
                }
                break;
            };
            // Holder changed mid-flight (peer switch / Leave / unpair):
            // drop the event, never drive the wrong peer.
            let still_held = state
                .lock()
                .map(|inner| inner.active_peer.as_deref() == Some(job_peer.as_str()))
                .unwrap_or(false);
            if !still_held {
                continue;
            }
            let sent = tokio::time::timeout(
                Duration::from_millis(MOTION_SEND_TIMEOUT_MS),
                send_to(&state, &job_peer, job_ev),
            )
            .await
            .unwrap_or(false);
            if sent {
                MOTION_FAIL_SINCE_MS.store(0, Ordering::SeqCst);
                MOTION_FAILS.store(0, Ordering::SeqCst);
            } else {
                MOTION_FAIL_SINCE_MS
                    .compare_exchange(
                        0,
                        crate::share::net::now_ms(),
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .ok();
                let fails = MOTION_FAILS.fetch_add(1, Ordering::SeqCst) + 1;
                if fails == 1 || fails.is_multiple_of(10) {
                    log_throttled(
                        &KEY_FAIL_LOG_AT_MS,
                        format!(
                            "[share] key/button send to {job_peer} failed ({fails} events); queued in order, cursor frees if the link stays dead"
                        ),
                    );
                }
            }
        }
    });
}
/// Far enough back from the entry edge to count as "pulled back": leave and
/// give the local cursor back. Fires when the pin failed (the normal exit
/// while pinned is the accumulated yank below). Kept inside 60–80 px with
/// [`LEAVE_ACCUM_PX`] so small drifts never release and real pull-backs
/// always do — see the hysteresis test.
const PULL_BACK_MARGIN_PX: i32 = 80;

/// Cumulative pull-back (px, away from the entry edge) that releases control
/// while the cursor is pinned. The pin keeps `GetCursorPos` near the anchor,
/// so absolute `pulled_back` never fires on its own: the user pushing back
/// into the screen accumulates here instead (Deskflow-style yank-out).
const LEAVE_ACCUM_PX: i32 = 60;

fn pulled_back(edge: PeerEdge, x: i32, y: i32, w: i32, h: i32) -> bool {
    match edge {
        PeerEdge::Left => x > PULL_BACK_MARGIN_PX,
        PeerEdge::Right => x < w - PULL_BACK_MARGIN_PX,
        PeerEdge::Above => y > PULL_BACK_MARGIN_PX,
        PeerEdge::Below => y < h - PULL_BACK_MARGIN_PX,
    }
}

/// True once the accumulated motion since Enter pushes back away from the
/// entry edge far enough to hand the cursor back.
fn yanked_back(edge: PeerEdge, accum: (i32, i32)) -> bool {
    match edge {
        PeerEdge::Left => accum.0 >= LEAVE_ACCUM_PX,
        PeerEdge::Right => accum.0 <= -LEAVE_ACCUM_PX,
        PeerEdge::Above => accum.1 >= LEAVE_ACCUM_PX,
        PeerEdge::Below => accum.1 <= -LEAVE_ACCUM_PX,
    }
}

/// Post-Leave landing spot: far enough inside that `edge_at` no longer
/// fires, so a yank-out does not instantly re-enter the peer just left.
fn yank_home(edge: PeerEdge, x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    const HOME: i32 = 100;
    match edge {
        PeerEdge::Left => (HOME.min(w.max(1) - 1), y.clamp(0, h.max(1) - 1)),
        PeerEdge::Right => ((w - HOME).max(0), y.clamp(0, h.max(1) - 1)),
        PeerEdge::Above => (x.clamp(0, w.max(1) - 1), HOME.min(h.max(1) - 1)),
        PeerEdge::Below => (x.clamp(0, w.max(1) - 1), (h - HOME).max(0)),
    }
}

/// Anchor inset (px) inside the entry edge. The old 1-2 px anchor sat
/// exactly on the clamped edge: pushing further outward produced no
/// measurable per-tick delta on that axis, so only one axis visibly moved
/// and the repin pump fought outward motion (the wiggle). 12 px leaves room
/// for measurable outward deltas on both axes while `edge_at` (2 px) no
/// longer fires once pinned — the session is full remote control until
/// yank-out/Leave, not a 3 px strip fight.
pub(crate) const ANCHOR_INSET_PX: i32 = 12;
/// Clip strip thickness (px) along the entry edge. The confine is a thin
/// strip, not a point: the cursor roams the strip without repins while
/// every relative delta still drives the remote full-screen.
pub(crate) const CLIP_STRIP_PX: i32 = 8;

/// Per-monitor clip rectangle `(left, top, right, bottom)` in absolute
/// screen coords for `edge`. `ox`/`oy` is the cursor monitor origin
/// (multi-monitor: the strip must sit on the cursor monitor, not at
/// `(0,0)` — the old code confined the primary screen while the cursor
/// lived elsewhere). Pure so the origin invariant is unit-tested.
pub(crate) fn clip_rect_for_edge(
    edge: PeerEdge,
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
) -> (i32, i32, i32, i32) {
    let w = w.max(1);
    let h = h.max(1);
    let s = CLIP_STRIP_PX;
    match edge {
        PeerEdge::Left => (ox, oy, ox + s, oy + h),
        PeerEdge::Right => (ox + (w - s).max(0), oy, ox + w, oy + h),
        PeerEdge::Above => (ox, oy, ox + w, oy + s),
        PeerEdge::Below => (ox, oy + (h - s).max(0), ox + w, oy + h),
    }
}

/// True once the absolute cursor `(x, y)` left the confine strip for
/// `edge` (1 px tolerance for rounding). The forward loop repins ONLY on
/// this — never every tick when merely drifted — so the repin pump stops
/// fighting outward motion (the wiggle). Pure so the no-spam invariant is
/// unit-tested.
pub(crate) fn escaped_clip(
    x: i32,
    y: i32,
    edge: PeerEdge,
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
) -> bool {
    let (l, t, r, b) = clip_rect_for_edge(edge, ox, oy, w, h);
    x < l - 1 || x > r + 1 || y < t - 1 || y > b + 1
}

/// Pinned-cursor anchor, `ANCHOR_INSET_PX` inside the entry edge (local
/// monitor coords: add the monitor origin for the OS call). Far enough
/// inside that pushing further outward still yields measurable per-tick
/// deltas on both axes (the 1-2 px anchor ate one axis at the clamp), far
/// enough outside `edge_at` (2 px) that the pinned cursor stops reporting
/// the edge — once entered, ALL relative motion drives the remote
/// full-screen until yank-out/Leave (hysteresis, not a strip fight).
fn entry_anchor(edge: PeerEdge, x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    let inset = ANCHOR_INSET_PX;
    match edge {
        PeerEdge::Left => (inset.min(w.max(1) - 1), y.clamp(0, h.max(1) - 1)),
        PeerEdge::Right => ((w - 1 - inset).max(0), y.clamp(0, h.max(1) - 1)),
        PeerEdge::Above => (x.clamp(0, w.max(1) - 1), inset.min(h.max(1) - 1)),
        PeerEdge::Below => (x.clamp(0, w.max(1) - 1), (h - 1 - inset).max(0)),
    }
}

async fn forward_loop(state: ShareState) {
    let rx: Option<Receiver<InputEvent>> = install_hook_once();
    // Hook-dead degrade: with no capture channel no buttons/keys can ever
    // forward, so edge claims must never pin — a pinned cursor with no key
    // path is a one-way trap. Loud at startup plus throttled per refused
    // enter: the failure changes behavior (cursor stays local), never just
    // logs while pinning as if fine.
    let hook_dead = rx.is_none();
    if hook_dead {
        eprintln!("[share] forward loop: capture hook unavailable — edge enter disabled, cursor stays local until hooks run");
    }
    let mut tick = tokio::time::interval(Duration::from_millis(16));
    let mut last: Option<(i32, i32)> = None;
    let mut entered_edge: Option<PeerEdge> = None;
    // Pinned cursor anchor while a peer owns the cursor, plus the motion
    // accumulated since Enter (drives yank-out Leave while pinned), plus
    // the Enter debounce dwell (edge, consecutive ticks — reset on any
    // miss so flicks never arm the dial).
    let mut anchor: Option<(i32, i32)> = None;
    let mut accum: (i32, i32) = (0, 0);
    let mut enter_arm: Option<(PeerEdge, u8)> = None;
    // Release the clip without touching the network: every early `continue`
    // below that drops control must call this first (via `release_local`).
    // Also clears the hook anchor/warp filter and the away/client swallow
    // flags so no stale warp filter eats the next session's motion and no
    // stale swallow traps input — the swallow flags are no-ops here when
    // already clear (server side never sets CONTROLLED). Resets the Enter
    // dwell too so a release never leaves a half-armed edge behind.
    let release_local = |entered: &mut Option<PeerEdge>,
                         anchor: &mut Option<(i32, i32)>,
                         accum: &mut (i32, i32),
                         enter_arm: &mut Option<(PeerEdge, u8)>| {
        unpin_cursor();
        // Three-part ownership exit: swallow flags + anchor/motion reset +
        // OS confine above. One path for every Leave/timeout so dual-suppress
        // never outlives this tick.
        crate::share::capture::force_release_all();
        crate::share::capture::reset_motion();
        // Drop unsent coalesced motion with the session: the worker exits
        // on its next (empty) batch and its holder check would drop the
        // batch anyway — this just frees it one handshake sooner.
        PENDING_DX.store(0, Ordering::SeqCst);
        PENDING_DY.store(0, Ordering::SeqCst);
        MOTION_FAIL_SINCE_MS.store(0, Ordering::SeqCst);
        MOTION_FAILS.store(0, Ordering::SeqCst);
        MOTION_BUSY_SINCE_MS.store(0, Ordering::SeqCst);
        *entered = None;
        *anchor = None;
        *accum = (0, 0);
        *enter_arm = None;
    };
    loop {
        tick.tick().await;
        let snap = snapshot(&state);
        if !snap.enabled || snap.mode != ShareMode::Server {
            // Loop is done (disabled / left server mode): full exit — unpin
            // plus the whole takeover (anchor, motion, away/client swallow),
            // never just the clip. A dead loop must never keep suppressing
            // local input or filtering the next session's motion, even
            // though no Leave is sent. Stale coalesced motion dies here too
            // so it can never jump the next session's cursor.
            unpin_cursor();
            crate::share::capture::force_release_all();
            crate::share::capture::reset_motion();
            PENDING_DX.store(0, Ordering::SeqCst);
            PENDING_DY.store(0, Ordering::SeqCst);
            MOTION_FAIL_SINCE_MS.store(0, Ordering::SeqCst);
            MOTION_FAILS.store(0, Ordering::SeqCst);
            MOTION_BUSY_SINCE_MS.store(0, Ordering::SeqCst);
            break;
        }
        // Keep the stored fullscreen flag fresh for status gates.
        let paused_live = input::fullscreen_blocks(&snap.conds);
        if let Ok(mut inner) = state.lock() {
            inner.fullscreen_paused = paused_live;
        }
        // Manual pause (pause hotkey) gates exactly like the
        // fullscreen/blocked gates but is user-driven, not window-driven.
        let paused = paused_live || snap.fullscreen_paused || snap.paused;
        let blocked = input::foreground_app_blocked(&snap.conds.blocked_apps);
        let gated = !input::should_forward(snap.enabled, snap.mode, paused, blocked);

        let (xa, ya, ox, oy, w, h) = cursor_geometry();
        if w <= 0 || h <= 0 {
            continue;
        }
        // Local monitor coords for all edge logic (edge_at, anchors,
        // pull-back): absolute minus the cursor monitor origin so
        // multi-monitor edges measure on the right screen. OS calls
        // (ClipCursor/SetCursorPos/hook anchor) take absolute coords.
        let (x, y) = (xa - ox, ya - oy);
        if let Some(rx) = rx.as_ref() {
            drain_capture(&state, rx, snap.active.clone());
        }

        if let Some(active) = snap.active.clone() {
            // Away invariant, re-asserted every tick: while a peer owns the
            // cursor the hooks forward everything and suppress locally, no
            // matter which path claimed the holder (edge enter, manual
            // Control, forward test). Idempotent (logs on transition only).
            crate::share::capture::set_away(true);
            // Motion-send watchdog: sends are fire-and-forget (see
            // `queue_motion`), so a dead link surfaces HERE — unpin + Leave
            // instead of trapping the cursor on a silent stall.
            {
                let since = MOTION_FAIL_SINCE_MS.load(Ordering::SeqCst);
                if fail_stall_exceeded(since, crate::share::net::now_ms()) {
                    eprintln!(
                        "[share] motion send to {active} failing >{}ms: leaving peer (cursor trap failsafe)",
                        MOTION_FAIL_RELEASE_AFTER_MS
                    );
                    leave_peer(&state, &active, "motion-fails").await;
                    release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                    last = Some((x, y));
                    continue;
                }
            }
            // Worker-wedge backstop: the streak watchdog only sees sends the
            // worker ATTEMPTS — a wedged worker attempts none, so free the
            // holder here (and drop its batch ownership) instead of trapping
            // the cursor on a silent stall.
            {
                let busy = MOTION_BUSY.load(Ordering::SeqCst);
                let since = MOTION_BUSY_SINCE_MS.load(Ordering::SeqCst);
                let pending = PENDING_DX.load(Ordering::SeqCst) != 0
                    || PENDING_DY.load(Ordering::SeqCst) != 0;
                if worker_wedged(busy, since, pending, crate::share::net::now_ms()) {
                    eprintln!(
                        "[share] motion worker to {active} wedged >{}ms with motion pending: leaving peer (cursor trap failsafe)",
                        MOTION_FAIL_RELEASE_AFTER_MS
                    );
                    leave_peer(&state, &active, "motion-wedge").await;
                    MOTION_BUSY.store(false, Ordering::SeqCst);
                    release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                    last = Some((x, y));
                    continue;
                }
            }
            // Client-pull stall: the server publishes into the outbox and the
            // client drains it on `poll`. A holder whose client stopped
            // polling (gone, crashed, firewall) would otherwise hold AWAY +
            // the pin forever with no failing send to trip the old watchdog
            // (publish is infallible). Free it like a dead link.
            {
                let last_poll = state
                    .lock()
                    .ok()
                    .and_then(|inner| {
                        inner.last_client_poll_ms.get(&active).copied().or_else(|| {
                            inner
                                .trusted_peers
                                .iter()
                                .find(|p| p.id == active)
                                .and_then(|t| inner.last_client_poll_ms.get(&t.fingerprint).copied())
                        })
                    })
                    .unwrap_or(0);
                // Only enforce once the client was expected to poll: right
                // after Enter the first poll may still be in flight, so grace
                // one failsafe window from the claim (tracked via cooldown
                // slot reuse is wrong — use outbox age instead is overkill;
                // the holder claim below stamps a poll grace in
                // last_client_poll_ms when missing).
                // Channel peers trip the same watchdog two ways: a dead
                // channel stops stamping the poll clock (heartbeats stamp
                // it, so a live channel never fires here), or its Enter
                // sits unacked past the ack horizon (lost batch on a live
                // channel: roll the optimistic claim back through the same
                // unpin path — never freeze on a missing applied-ack).
                let now = crate::share::net::now_ms();
                // Ownership watchdogs with reason codes: a dead channel stops
                // stamping the poll clock (heartbeats stamp it, so a live
                // channel never fires here); a live channel with a lost batch
                // trips the ack horizon instead — the optimistic Entering
                // claim rolls back through the same unpin path (reason
                // ack-timeout), never freezing on a missing applied-ack.
                if crate::share::reverse::poll_stall_exceeded(last_poll, now) {
                    eprintln!(
                        "[share] client {active} lost (no poll): leaving peer reason=poll-stall (client-dialed failsafe)"
                    );
                    leave_peer(&state, &active, "poll-stall").await;
                    release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                    last = Some((x, y));
                    continue;
                }
                if should_rollback_enter(&state, &active, now) {
                    eprintln!(
                        "[share] enter {active} unacked past horizon: rolling back optimistic claim reason=ack-timeout (unpin, never freeze)"
                    );
                    leave_peer(&state, &active, "ack-timeout").await;
                    release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                    last = Some((x, y));
                    continue;
                }
            }
            // Flags-off stall: with mouse AND keyboard both off zero frames
            // ever forward, so no send ever fails and no watchdog fires —
            // holding AWAY + CONTROLLED for that session is a pure freeze.
            // Leave instead of trapping both cursors.
            if !mouse_allowed(&state, &active) && !key_allowed(&state, &active) {
                leave_peer(&state, &active, "flags-off").await;
                release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                last = Some((x, y));
                continue;
            }
            if gated {
                leave_peer(&state, &active, "gated").await;
                release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                last = Some((x, y));
                continue;
            }
            // Local Ctrl+Alt+P on an away server (hook force-release):
            // Leave first, then drop the pin, and arm the cooldown so the
            // edge — where the cursor still sits — does not instantly
            // re-enter. Never traps: local state clears even if the dial
            // fails (see `leave_peer`).
            if crate::share::capture::take_away_release_request() {
                // `leave_peer` already arms cooldown + antiflap via the
                // shared ownership helper: no second arm needed here.
                leave_peer(&state, &active, "force-release").await;
                release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                last = Some((x, y));
                continue;
            }
            // Manual claims (Control button, forward test) set the holder
            // without an entry edge: lazily pin to the peer's layout edge
            // so the local cursor still stays put while the peer owns it
            // (the same takeover as an edge enter). Skipped when the hook is
            // dead: pinning without a capture path traps motion with no key
            // release (see `hook_dead` above).
            if anchor.is_none() && !hook_dead {
                let edge = state
                    .lock()
                    .ok()
                    .and_then(|inner| inner.layout.get(&active).copied());
                if let Some(edge) = edge {
                    let a = entry_anchor(edge, x, y, w, h);
                    let abs_a = (a.0 + ox, a.1 + oy);
                    pin_cursor(edge, abs_a, ox, oy, w, h);
                    crate::share::capture::set_anchor(abs_a.0, abs_a.1);
                    crate::share::capture::reset_motion();
                    entered_edge = Some(edge);
                    anchor = Some(a);
                    accum = (0, 0);
                }
            }
            // Hitting a *different* edge switches peers: leave first, the
            // next tick enters the peer on the new edge.
            if let Some(edge_now) = input::edge_at(x, y, w, h) {
                if Some(edge_now) == entered_edge.map(opposite) {
                    leave_peer(&state, &active, "edge-switch").await;
                    release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                    last = Some((x, y));
                    continue;
                }
                if entered_edge.is_some_and(|e| e != edge_now)
                    && input::peer_at_edge(&snap.layout, edge_now).is_some()
                {
                    leave_peer(&state, &active, "edge-switch").await;
                    release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                    last = Some((x, y));
                    continue;
                }
            }
            if let Some(entered) = entered_edge {
                // Pinned cursor: absolute `pulled_back` only fires when the
                // pin failed; the normal exit is accumulated yank-back.
                // Inbound Leave from the peer (client-side Esc release, gate
                // drop on the client, unpair) clears `snap.active` on the
                // next tick via `leave_peer`; when the holder slot is gone
                // locally we release the clip without re-sending Leave.
                let held = state
                    .lock()
                    .map(|inner| inner.active_peer.as_deref() == Some(active.as_str()))
                    .unwrap_or(true);
                if !held {
                    release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                    last = Some((x, y));
                    continue;
                }
                if yanked_back(entered, accum) || pulled_back(entered, x, y, w, h) {
                    leave_peer(&state, &active, "yank-out").await;
                    release_local(&mut entered_edge, &mut anchor, &mut accum, &mut enter_arm);
                    // Warp inward past the re-enter zone: without this the
                    // cursor sits on the edge and the next tick instantly
                    // re-enters the peer we just left.
                    let back = yank_home(entered, x, y, w, h);
                    repin_cursor((back.0 + ox, back.1 + oy));
                    last = Some(back);
                    continue;
                }
            }
            // Forward relative motion while away, then re-pin the local
            // cursor to the entry anchor so it stops sliding along the
            // edge (only the remote cursor should visibly move).
            //
            // While pinned the motion comes from RAW hook deltas, not
            // `GetCursorPos` diffs: the edge strip and cursor confinement
            // clamp outward X to zero, which used to forward only dy (one
            // axis visibly moving). Hook deltas are measured before the
            // clamp, so both axes forward. Unpinned edge-enter ticks keep
            // the poll diff (no active peer yet).
            let (mut rdx, mut rdy) = crate::share::capture::take_raw_deltas();
            if entered_edge.is_some() && rdx == 0 && rdy == 0 {
                // Yank-out failsafe: raw hook deltas read 0 when the hook is
                // dead or every sample clamps at the pin strip, which would
                // trap the cursor (accum never reaches LEAVE_ACCUM_PX). Fall
                // back to the poll diff so a real pull-back still frees it.
                if let Some((lx, ly)) = last {
                    rdx = x - lx;
                    rdy = y - ly;
                }
            }
            if entered_edge.is_some() {
                if rdx != 0 || rdy != 0 {
                    accum.0 = accum.0.saturating_add(rdx);
                    accum.1 = accum.1.saturating_add(rdy);
                    if mouse_allowed(&state, &active) {
                        // Never `.await` here: the tick must stay 16 ms even
                        // when a handshake takes 50-100 ms (see queue_motion).
                        queue_motion(&state, &active, rdx, rdy);
                    } else {
                        log_throttled(
                            &GATED_MOUSE_LOG_AT_MS,
                            format!(
                                "[share] motion dropped: mouse flag off for peer={active}"
                            ),
                        );
                    }
                }
            } else if let Some((lx, ly)) = last {
                let dx = x - lx;
                let dy = y - ly;
                if dx != 0 || dy != 0 {
                    accum.0 = accum.0.saturating_add(dx);
                    accum.1 = accum.1.saturating_add(dy);
                    if mouse_allowed(&state, &active) {
                        queue_motion(&state, &active, dx, dy);
                    } else {
                        log_throttled(
                            &GATED_MOUSE_LOG_AT_MS,
                            format!(
                                "[share] motion dropped: mouse flag off for peer={active}"
                            ),
                        );
                    }
                }
            }
            if let Some(a) = anchor {
                // Repin ONLY when the cursor escaped the confine strip: an
                // every-tick SetCursorPos fights outward motion inside the
                // strip (the wiggle) and spams the hook with warp samples.
                // The clip still confines; roaming the strip needs no pump,
                // and outward pushes keep producing raw deltas at the edge.
                // A failed warp just means one tick of local slide.
                if let Some(edge) = entered_edge {
                    if escaped_clip(xa, ya, edge, ox, oy, w, h) {
                        repin_cursor((a.0 + ox, a.1 + oy));
                    }
                } else if (x, y) != a {
                    repin_cursor((a.0 + ox, a.1 + oy));
                }
                last = Some(a);
            } else {
                last = Some((x, y));
            }
            continue;
        }

        // No active peer: edge enter, debounced (see `input::debounce_edge`):
        // the cursor must sit on a laid-out edge for ENTER_DEBOUNCE_TICKS
        // consecutive ticks before the Enter dial, so flicks/circles
        // brushing the edge never flap Enter/Leave. Any miss resets.
        last = Some((x, y));
        if gated {
            enter_arm = None;
            continue;
        }
        if snap.conds.switch_mode == SwitchMode::Hotkey {
            enter_arm = None;
            continue;
        }
        let Some(edge) = input::edge_at(x, y, w, h) else {
            enter_arm = None;
            continue;
        };
        let Some(peer) = input::peer_at_edge(&snap.layout, edge) else {
            enter_arm = None;
            continue;
        };
        // Re-check live: an inbound Enter may have handed control to the
        // peer since the tick snapshot (only one holder at a time).
        // Explicit releases (manual Release, client Esc) arm a short
        // cooldown so the cursor — still sitting on the edge — does not
        // instantly re-enter; the antiflap stamp guards Enter/Leave flap
        // while a Leave ack is still in flight. Manual Control bypasses both.
        let now_ms = crate::share::net::now_ms();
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
        // Futile-claim guard: entering a peer that cannot receive (live
        // server mode, or both input flags off) traps BOTH cursors — the
        // dial would even SUCCEED at TCP level while every frame drops, so
        // no watchdog could save us. Stay live instead (a miss resets the
        // dwell, so a dead peer never holds suppress). A dead capture hook
        // refuses the same way: pinning with no key path is a one-way trap.
        if hook_dead {
            log_throttled(
                &ENTER_GUARD_LOG_AT_MS,
                format!("[share] not entering peer={peer}: capture hook dead (cursor stays local)"),
            );
            enter_arm = None;
            continue;
        }
        if let Some(reason) = enter_block_reason(&state, &peer) {
            log_throttled(
                &ENTER_GUARD_LOG_AT_MS,
                format!("[share] not entering peer={peer}: {reason} (cursor stays local)"),
            );
            enter_arm = None;
            continue;
        }
        // Dwell first, publish once: a half-armed edge keeps arming, a miss
        // above already reset. Client-dialed Enter: the server claims the
        // holder slot and enqueues `Enter` for the client to pull — no
        // outbound dial, never stalls the tick. The client applies `Enter`
        // on its next poll (~33 ms); if it never polls, the poll-stall
        // watchdog above frees the holder.
        let (arm, armed) = input::debounce_edge(enter_arm, edge);
        enter_arm = arm;
        if !armed {
            continue;
        }
        enter_arm = None;
        {
            // Claim the holder slot; if the peer won the race while we
            // armed, enqueue a Leave-undo (client pulls it) so the peer is
            // not stuck thinking we hold control.
            let claimed = state
                .lock()
                .map(|mut inner| {
                    if inner.active_peer.is_none() {
                        inner.active_peer = Some(peer.clone());
                        // Grace window for the first client poll: stamp now so
                        // the poll-stall watchdog does not free a just-claimed
                        // holder before the client's next ~33 ms tick.
                        inner.last_client_poll_ms.insert(peer.clone(), crate::share::net::now_ms());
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
            let queued = send_to(&state, &peer, InputEvent::Enter { peer: peer.clone() }).await;
            if !queued {
                // No known target (peer vanished mid-dwell): roll back the
                // claim, cursor stays live — never suppress without a peer.
                if let Ok(mut inner) = state.lock() {
                    if inner.active_peer.as_deref() == Some(peer.as_str()) {
                        inner.active_peer = None;
                    }
                    inner.last_client_poll_ms.remove(&peer);
                }
                log_throttled(
                    &ENTER_FAIL_LOG_AT_MS,
                    format!("[share] enter peer={peer} unknown target; cursor stays local"),
                );
                continue;
            }
            crate::share::reverse::request_control(&state, &peer, crate::share::net::now_ms());
            // Ownership transition Local -> Entering: optimistic claim, Away
            // confirms only on the client's applied-ack (reason=enter-ack);
            // ack-timeout rolls back via unpin above (reason=ack-timeout).
            eprintln!("[share] entered peer={peer} edge={edge:?} reason=enter-claim (queued, client pulls; Away on ack)");
            let a = entry_anchor(edge, x, y, w, h);
            let abs_a = (a.0 + ox, a.1 + oy);
            pin_cursor(edge, abs_a, ox, oy, w, h);
            crate::share::capture::set_anchor(abs_a.0, abs_a.1);
            crate::share::capture::reset_motion();
            entered_edge = Some(edge);
            anchor = Some(a);
            accum = (0, 0);
            last = Some(a);
        }
    }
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
            // Trusted first, then presence — and id OR fingerprint in both:
            // `remember_peers`/`note_peer` merge by fingerprint and may keep
            // a stale id, so an id-only match would gate a live peer wrong
            // (parity with `send_to` / `enter_block_reason`).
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
            // Same id-OR-fingerprint match as `mouse_allowed` above.
            inner
                .trusted_peers
                .iter()
                .find(|p| p.id == *peer || p.fingerprint == *peer)
                .map(|p| p.keyboard_enabled)
                .unwrap_or(true)
        })
        .unwrap_or(true)
}

/// Client-dialed publish: enqueue one frame for `peer` to pull on its next
/// `poll` (server never dials out for steady-state input — Deskflow-like
/// inversion). Returns false when there is no known peer target or the mode
/// gate fails; otherwise queues (infallible) and returns true. Pairing stays
/// dial-either-way; client `Leave` dials via `net::send_input_event` directly
/// (client->server is the correct direction) and never calls this.
async fn send_to(state: &ShareState, peer: &str, ev: InputEvent) -> bool {
    // Single-controller: the forward loop only runs in server mode, but
    // belt-and-braces here so a stale loop tick can never drive a client.
    if state.lock().map(|inner| inner.mode != ShareMode::Server).unwrap_or(true) {
        return false;
    }
    let known = state.lock().ok().and_then(|inner| {
        inner
            .trusted_peers
            .iter()
            .find(|p| p.id == *peer || p.fingerprint == *peer)
            .map(|p| p.fingerprint.clone())
            .or_else(|| {
                inner
                    .peers
                    .iter()
                    .find(|p| p.id == *peer || p.fingerprint == *peer)
                    .map(|p| p.fingerprint.clone())
            })
    });
    let Some(fp) = known else { return false };
    if fp.is_empty() {
        return false;
    }
    crate::share::reverse::publish(state, peer, ev);
    true
}

/// Explicit server ownership for `peer`: `Local` with no holder,
/// `Entering` while the optimistic claim waits for the client's applied-ack,
/// `Away` once `chan_enter_acked` confirms it (never on send), `Leaving`
/// while a `Leave` sits unacked. Transitions only on ack / ack-timeout /
/// Leave — read by the forward-loop watchdog and status paths.
pub fn server_ownership(state: &ShareState, peer: &str) -> crate::share::state::ServerOwnership {
    // Canonical key first (own lock, released before the read below — the
    // state Mutex is not reentrant, so no nested lock here).
    let key = crate::share::reverse::canonical_peer_key(state, peer);
    let (active, acked, leave_pending) = state
        .lock()
        .map(|inner| {
            let active = inner.active_peer.clone();
            let acked = !key.is_empty() && inner.chan_enter_acked.contains_key(&key);
            let leave_pending = [key.as_str(), peer].iter().any(|k| {
                !k.is_empty()
                    && inner.chan_unacked.get(*k).is_some_and(|q| {
                        q.iter().any(|f| matches!(f.event, InputEvent::Leave { .. }))
                    })
            });
            (active, acked, leave_pending)
        })
        .unwrap_or((None, false, false));
    // Scope the phase to `peer`: another peer's hold is Local for us.
    // The canonical id and the raw claim are the same peer (id/fingerprint
    // merge), so match either form here.
    let mine = active.as_deref().filter(|a| *a == peer || *a == key);
    crate::share::state::server_phase_for(mine, acked, leave_pending)
}

/// True once the optimistic `Enter` claim for `peer` must roll back: the
/// served `Enter` sits unacked past the ack horizon. The forward loop frees
/// it through the same unpin path as every other Leave (never freeze on a
/// missing applied-ack). Thin wrapper over the channel horizon so the
/// ownership machine owns the reason code.
pub fn should_rollback_enter(state: &ShareState, peer: &str, now_ms: i64) -> bool {
    crate::share::reverse::channel_enter_overdue(state, peer, now_ms)
}

async fn leave_peer(state: &ShareState, peer: &str, reason: &str) {
    // Client-dialed Leave: enqueue for the client to pull on its next poll —
    // no outbound dial, never stalls the tick. Local state clears below
    // regardless (the way out of a session must be instant).
    let queued = send_to(state, peer, InputEvent::Leave { peer: peer.to_string() }).await;
    eprintln!("[share] leave peer={peer} reason={reason} queued={queued} (client pulls)");
    if let Ok(mut inner) = state.lock() {
        // Ownership transition Leaving -> Local: clear the holder slots and
        // arm cooldown + antiflap via the shared helper (parity with
        // inbound, manual, and client-release Leaves).
        inner.note_ownership_leave(peer, crate::share::net::now_ms());
    }
}

/// Forward captured buttons/wheel/keys while a peer owns the cursor.
/// Mouse moves come from the 60 Hz poll (relative deltas), so absolute
/// hook moves are dropped here to avoid double-send — loudly (throttled),
/// never silently, so the relative-only link stays observable.
///
/// Every send queues FIFO behind a single worker (see `queue_key_input`):
/// one spawn per event reorders Down/Up pairs across handshakes and hides
/// failures from the watchdog. Ordering + failure accounting are the whole
/// point — never `.await` here, never spawn per event.
fn drain_capture(state: &ShareState, rx: &Receiver<InputEvent>, active: Option<String>) {
    let Some(peer) = active else {
        // No owner: drain without forwarding so the queue never grows.
        while !matches!(rx.try_recv(), Err(TryRecvError::Empty | TryRecvError::Disconnected)) {}
        return;
    };
    let mouse_ok = mouse_allowed(state, &peer);
    let key_ok = key_allowed(state, &peer);
    while let Ok(ev) = rx.try_recv() {
        let forward = matches!(
            ev,
            InputEvent::MouseDown { .. }
            | InputEvent::MouseUp { .. }
            | InputEvent::Wheel { .. }
            | InputEvent::KeyDown { .. }
            | InputEvent::KeyUp { .. }
        );
        if !forward {
            // Relative-only link: absolute hook moves never cross (motion
            // arrives as coalesced `MouseRel`). Logged, never silent.
            if matches!(ev, InputEvent::MouseMove { .. }) {
                log_throttled(
                    &ABS_DROP_LOG_AT_MS,
                    "[share] absolute MouseMove dropped (relative-only link)".to_string(),
                );
            }
            continue;
        }
        let allowed = match ev {
            InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. } => key_ok,
            _ => mouse_ok,
        };
        if !allowed {
            let is_key = matches!(
                ev,
                InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. }
            );
            log_throttled(
                if is_key {
                    &GATED_KEY_LOG_AT_MS
                } else {
                    &GATED_MOUSE_LOG_AT_MS
                },
                format!(
                    "[share] {} dropped: {} flag off for peer={peer}",
                    if is_key { "key" } else { "button/wheel" },
                    if is_key { "keyboard" } else { "mouse" },
                ),
            );
            continue;
        }
        // Ordered + accounted FIFO (Down before Up, failures feed the
        // cursor-trap watchdog) — never one spawn per event.
        queue_key_input(state, &peer, ev);
    }
}

fn install_hook_once() -> Option<Receiver<InputEvent>> {
    #[cfg(windows)]
    {
        use std::sync::mpsc::channel;
        if HOOK_STARTED.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return None;
        }
        let (tx, rx) = channel();
        if crate::share::capture::start_hook_capture(tx).is_err() {
            HOOK_STARTED.store(false, Ordering::SeqCst);
            return None;
        }
        Some(rx)
    }
    #[cfg(not(windows))]
    {
        eprintln!("[share] forward loop: cursor poll is Windows-only");
        None
    }
}

/// Confine the local cursor to a thin strip along the entry edge and warp
/// it onto the anchor, so the local cursor stops sliding while the peer
/// owns it (Deskflow-style takeover: only the remote cursor visibly moves).
/// Best-effort: failures are logged and the loop keeps forwarding.
///
/// `anchor_abs` is absolute screen coords; the strip is per-monitor via
/// [`clip_rect_for_edge`] (cursor monitor origin `ox`/`oy`, never assumed
/// `(0,0)` — multi-monitor fix).
#[cfg(windows)]
fn pin_cursor(edge: PeerEdge, anchor_abs: (i32, i32), ox: i32, oy: i32, w: i32, h: i32) {    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{ClipCursor, SetCursorPos};
    let (l, t, r, b) = clip_rect_for_edge(edge, ox, oy, w, h);
    let rect = RECT { left: l, top: t, right: r, bottom: b };
    unsafe {
        if ClipCursor(Some(&rect as *const RECT)).is_err() {
            eprintln!("[share] pin cursor: ClipCursor failed, local cursor may slide");
        }
        if SetCursorPos(anchor_abs.0, anchor_abs.1).is_err() {
            eprintln!("[share] pin cursor: SetCursorPos failed");
        }
    }
}

/// Re-warp the local cursor onto the entry anchor after forwarding one
/// tick's delta. Failures are silent here (called at 60 Hz); the clip
/// from [`pin_cursor`] still confines the cursor.
#[cfg(windows)]
fn repin_cursor(anchor: (i32, i32)) {
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;
    unsafe {
        let _ = SetCursorPos(anchor.0, anchor.1);
    }
}

/// Release the confine from [`pin_cursor`]. Called on every control exit
/// (Leave, gate, peer switch, yank-out, loop end) so the cursor is never
/// trapped in a stale strip.
#[cfg(windows)]
fn unpin_cursor() {
    use windows::Win32::UI::WindowsAndMessaging::ClipCursor;
    unsafe {
        let _ = ClipCursor(None);
    }
}

#[cfg(not(windows))]
fn pin_cursor(_edge: PeerEdge, _anchor_abs: (i32, i32), _ox: i32, _oy: i32, _w: i32, _h: i32) {}

#[cfg(not(windows))]
fn repin_cursor(_anchor: (i32, i32)) {}

#[cfg(not(windows))]
fn unpin_cursor() {}

#[cfg(windows)]
fn cursor_geometry() -> (i32, i32, i32, i32, i32, i32) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return (0, 0, 0, 0, 0, 0);
        }
        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        // Per-monitor origin + size when the cursor is off the primary screen.
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let (ox, oy, mw, mh) = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            (info.rcMonitor.left, info.rcMonitor.top, info.rcMonitor.right - info.rcMonitor.left, info.rcMonitor.bottom - info.rcMonitor.top)
        } else {
            (0, 0, w, h)
        };
        (pt.x, pt.y, ox, oy, mw.max(1), mh.max(1))
    }
}

/// Release the OS cursor confine without touching the network or state.
/// Control exit paths outside the forward loop (disable, mode switch,
/// unpair, manual release, pause) call this so a stale clip never traps
/// the cursor when the loop already exited or has not ticked yet.
#[cfg(windows)]
pub(crate) fn release_clip() {
    unpin_cursor();
}

#[cfg(not(windows))]
pub(crate) fn release_clip() {}

#[cfg(not(windows))]
fn cursor_geometry() -> (i32, i32, i32, i32, i32, i32) {
    (0, 0, 0, 0, 0, 0)
}

#[cfg(test)]
mod tests {
    use super::{
        ANCHOR_INSET_PX, CLIP_STRIP_PX, clip_rect_for_edge, entry_anchor, escaped_clip,
        key_queue_push, merge_delta, opposite, pulled_back, yank_home, yanked_back,
        PeerEdge, KEY_QUEUE_CAP, LEAVE_ACCUM_PX, PULL_BACK_MARGIN_PX,
    };

    #[test]
    fn only_an_enabled_server_forwards() {
        use crate::share::input::should_forward;
        use crate::share::state::ShareMode;
        // Client-no-forward: a controlled client never drives the forward
        // path (only its release watcher runs) — no forward loop means no
        // forward loopback onto the controller.
        assert!(should_forward(true, ShareMode::Server, false, false));
        assert!(!should_forward(true, ShareMode::Client, false, false));
        assert!(!should_forward(true, ShareMode::Off, false, false));
        assert!(!should_forward(false, ShareMode::Server, false, false));
        assert!(!should_forward(true, ShareMode::Server, true, false));
        assert!(!should_forward(true, ShareMode::Server, false, true));
    }

    #[test]
    fn yank_threshold_frees_each_edge() {
        assert!(yanked_back(PeerEdge::Left, (LEAVE_ACCUM_PX, 0)));
        assert!(!yanked_back(PeerEdge::Left, (LEAVE_ACCUM_PX - 1, 0)));
        assert!(yanked_back(PeerEdge::Right, (-LEAVE_ACCUM_PX, 0)));
        assert!(!yanked_back(PeerEdge::Right, (-LEAVE_ACCUM_PX + 1, 0)));
        assert!(yanked_back(PeerEdge::Above, (0, LEAVE_ACCUM_PX)));
        assert!(!yanked_back(PeerEdge::Above, (0, LEAVE_ACCUM_PX - 1)));
        assert!(yanked_back(PeerEdge::Below, (0, -LEAVE_ACCUM_PX)));
        assert!(!yanked_back(PeerEdge::Below, (0, -LEAVE_ACCUM_PX + 1)));
        // Wrong-axis motion never yanks (no diagonal escape).
        assert!(!yanked_back(PeerEdge::Left, (0, 500)));
    }

    #[test]
    fn leave_hysteresis_stays_in_sixty_to_eighty_px() {
        // Small drifts must never release (no flicker at the edge), real
        // pull-backs always must (no trap): both thresholds live in 60–80
        // px, and the yank-home landing clears the edge zone on top.
        assert!((60..=80).contains(&LEAVE_ACCUM_PX), "accumulated yank-out hysteresis");
        assert!((60..=80).contains(&PULL_BACK_MARGIN_PX), "absolute pull-back hysteresis");
        const { assert!(PULL_BACK_MARGIN_PX > super::super::input::EDGE_THRESHOLD_PX) };
    }

    #[test]
    fn pullback_and_home_stay_out_of_reenter_zone() {
        let (w, h) = (1920, 1080);
        assert!(pulled_back(PeerEdge::Left, 81, 500, w, h));
        assert!(!pulled_back(PeerEdge::Left, 10, 500, w, h));
        assert!(pulled_back(PeerEdge::Right, w - 81, 500, w, h));
        // Landing spots sit past the edge threshold so a yank-out does not
        // instantly re-enter the peer just left.
        let (hx, _) = yank_home(PeerEdge::Left, 0, 500, w, h);
        assert!(hx > super::super::input::EDGE_THRESHOLD_PX);
        let (hx, _) = yank_home(PeerEdge::Right, w - 1, 500, w, h);
        assert!(hx < w - super::super::input::EDGE_THRESHOLD_PX);
        // Anchors sit ANCHOR_INSET_PX inside (not on the clamped edge) so
        // both axes keep measurable outward deltas, and sit outside the
        // edge_at zone so the pinned session is full remote control until
        // yank-out/Leave (hysteresis, not a strip fight).
        let (ax, _) = entry_anchor(PeerEdge::Left, 0, 500, w, h);
        assert_eq!(ax, ANCHOR_INSET_PX);
        assert!(ax > super::super::input::EDGE_THRESHOLD_PX);
        let (ax, _) = entry_anchor(PeerEdge::Right, w - 1, 500, w, h);
        assert_eq!(ax, w - 1 - ANCHOR_INSET_PX);
        assert!(ax < w - super::super::input::EDGE_THRESHOLD_PX);
        let (_, ay) = entry_anchor(PeerEdge::Above, 500, 0, w, h);
        assert_eq!(ay, ANCHOR_INSET_PX);
        assert_eq!(opposite(PeerEdge::Left), PeerEdge::Right);
        assert_eq!(opposite(opposite(PeerEdge::Above)), PeerEdge::Above);
    }

    #[test]
    fn clip_rect_uses_monitor_origin_not_zero_zero() {
        // Multi-monitor: a cursor monitor at (1920,0) must confine there,
        // not on the primary screen at (0,0).
        let (w, h) = (1920, 1080);
        let (l, t, r, b) = clip_rect_for_edge(PeerEdge::Left, 1920, 0, w, h);
        assert_eq!((l, t, r, b), (1920, 0, 1920 + CLIP_STRIP_PX, 1080));
        let (l, t, r, b) = clip_rect_for_edge(PeerEdge::Right, 1920, 0, w, h);
        assert_eq!((l, t, r, b), (1920 + w - CLIP_STRIP_PX, 0, 1920 + w, 1080));
        let (l, t, r, b) = clip_rect_for_edge(PeerEdge::Above, -1920, 100, w, h);
        assert_eq!((l, t, r, b), (-1920, 100, -1920 + w, 100 + CLIP_STRIP_PX));
        // Primary origin still works.
        let (l, t, r, b) = clip_rect_for_edge(PeerEdge::Left, 0, 0, w, h);
        assert_eq!((l, t, r, b), (0, 0, CLIP_STRIP_PX, 1080));
    }

    #[test]
    fn repin_only_when_escaped_from_strip() {
        let (w, h) = (1920, 1080);
        // Roaming inside the strip never repins (no wiggle fight).
        assert!(!escaped_clip(1920 + 4, 500, PeerEdge::Left, 1920, 0, w, h));
        assert!(!escaped_clip(4, 500, PeerEdge::Left, 0, 0, w, h));
        assert!(!escaped_clip(500, 4, PeerEdge::Above, 0, 0, w, h));
        // Leaving the strip repins (failed clip / yanked cursor).
        assert!(escaped_clip(1920 + 100, 500, PeerEdge::Left, 1920, 0, w, h));
        assert!(escaped_clip(100, 500, PeerEdge::Left, 0, 0, w, h));
        assert!(escaped_clip(500, 500, PeerEdge::Above, 0, 0, w, h));
    }

    #[test]
    fn motion_batches_coalesce_keep_latest() {
        // The 16 ms loop merges into one pending batch instead of queueing:
        // ticks behind a slow handshake accumulate, never backlog.
        assert_eq!(merge_delta((0, 0), 3, -2), (3, -2));
        assert_eq!(merge_delta((3, -2), 1, 1), (4, -1));
        assert_eq!(merge_delta((-5, 7), 5, -7), (0, 0));
        // A stalled link must saturate, never wrap (wrapping would fling
        // the remote cursor across the screen on reconnect).
        assert_eq!(merge_delta((i32::MAX, 0), 1, 0), (i32::MAX, 0));
        assert_eq!(merge_delta((0, i32::MIN), 0, -1), (0, i32::MIN));
        assert_eq!(
            merge_delta((i32::MAX - 1, i32::MIN + 1), 500, -500),
            (i32::MAX, i32::MIN)
        );
    }

    #[test]
    fn motion_fail_count_surfaces_zero_healthy() {
        // Health block (issue 4): the streak surfaces for status before the
        // trap failsafe trips; the live publish path resets it.
        assert_eq!(super::motion_fail_count(), 0);
    }

    #[test]
    fn motion_stall_watchdog_frees_past_deadline() {        use super::{fail_stall_exceeded, MOTION_FAIL_RELEASE_AFTER_MS};
        assert!(!fail_stall_exceeded(0, 10_000), "healthy link never trips");
        assert!(
            !fail_stall_exceeded(10_000, 10_000 + MOTION_FAIL_RELEASE_AFTER_MS),
            "deadline itself still holds"
        );
        assert!(
            fail_stall_exceeded(10_000, 10_000 + MOTION_FAIL_RELEASE_AFTER_MS + 1),
            "stale streak frees both flags"
        );
    }

    #[test]
    fn wedged_worker_with_pending_motion_frees() {
        use super::{worker_wedged, MOTION_FAIL_RELEASE_AFTER_MS};
        assert!(
            !worker_wedged(false, 1_000, true, 1_000 + MOTION_FAIL_RELEASE_AFTER_MS + 1),
            "no worker, no wedge"
        );
        assert!(
            !worker_wedged(true, 1_000, false, 1_000 + MOTION_FAIL_RELEASE_AFTER_MS + 1),
            "idle worker drains nothing: no wedge"
        );
        assert!(!worker_wedged(true, 0, true, 99_999), "unseeded tracker never trips");
        assert!(
            !worker_wedged(true, 1_000, true, 1_000 + MOTION_FAIL_RELEASE_AFTER_MS),
            "deadline itself still holds"
        );
        assert!(
            worker_wedged(true, 1_000, true, 1_000 + MOTION_FAIL_RELEASE_AFTER_MS + 1),
            "wedged batch frees both flags"
        );
    }

    #[test]
    fn enter_guard_blocks_futile_claims_allows_live() {
        use super::enter_block_reason;
        use crate::share::state::{ShareState, TrustedPeer};
        fn trusted(id: &str, mode: &str, mouse: bool, keyboard: bool) -> TrustedPeer {
            TrustedPeer {
                id: id.to_string(),
                fingerprint: "fp-peer".to_string(),
                hostname: "peer-pc".to_string(),
                ip: "192.168.1.20".to_string(),
                first_seen: 0,
                port: crate::share::state::DEFAULT_SHARE_PORT,
                mouse_enabled: mouse,
                keyboard_enabled: keyboard,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: Vec::new(),
                role_at_pair: String::new(),
                peer_mode: mode.to_string(),
            }
        }
        // A peer live in server mode drops Enter: claiming it traps both
        // cursors (TCP dial succeeds, every frame drops, no watchdog fires).
        let state = ShareState::default();
        state.lock().expect("lock").trusted_peers.push(trusted("peer", "server", true, true));
        assert_eq!(enter_block_reason(&state, "peer"), Some("peer is server"));
        // Both input flags off: zero frames would ever inject — pure freeze.
        let state = ShareState::default();
        state.lock().expect("lock").trusted_peers.push(trusted("peer", "client", false, false));
        assert_eq!(enter_block_reason(&state, "peer"), Some("mouse and keyboard flags off"));
        // Complementary mode + a live direction: dial away.
        for (mode, mouse, keyboard) in [
            ("client", true, true),
            ("client", true, false),
            ("client", false, true),
            ("", true, true),
        ] {
            let state = ShareState::default();
            state.lock().expect("lock").trusted_peers.push(trusted("peer", mode, mouse, keyboard));
            assert_eq!(enter_block_reason(&state, "peer"), None, "mode={mode}");
        }
        // Unknown peer: allow (a failed dial rolls back with no claim, never
        // suppressing — blocking here would break first-contact entry).
        let state = ShareState::default();
        assert_eq!(enter_block_reason(&state, "stranger"), None);
    }

    #[test]
    fn peer_flags_match_id_or_fingerprint() {
        use super::{key_allowed, mouse_allowed};
        use crate::share::state::{ShareState, TrustedPeer};
        fn trusted() -> TrustedPeer {
            TrustedPeer {
                id: "peer-pc".to_string(),
                fingerprint: "fp-peer".to_string(),
                hostname: "peer-pc".to_string(),
                ip: "192.168.1.20".to_string(),
                first_seen: 0,
                port: crate::share::state::DEFAULT_SHARE_PORT,
                mouse_enabled: false,
                keyboard_enabled: false,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: Vec::new(),
                role_at_pair: String::new(),
                peer_mode: String::new(),
            }
        }
        // Flags off under the id must also read off under the fingerprint:
        // the holder is recorded under either form after fingerprint merges,
        // and an id-only match would forward to a peer the user muted.
        let state = ShareState::default();
        state.lock().expect("lock").trusted_peers.push(trusted());
        assert!(!mouse_allowed(&state, "peer-pc"));
        assert!(!mouse_allowed(&state, "fp-peer"));
        assert!(!key_allowed(&state, "peer-pc"));
        assert!(!key_allowed(&state, "fp-peer"));
        // Unknown peers default open (fail-open matches send_to/enter_block).
        assert!(mouse_allowed(&state, "stranger"));
        assert!(key_allowed(&state, "stranger"));
    }

    #[test]
    fn key_queue_keeps_down_before_up_and_caps() {
        use super::InputEvent;
        use std::collections::VecDeque;
        // FIFO: a Down queued before its Up drains in that order — a
        // released-before-pressed pair would stick the key on the client.
        let mut q = VecDeque::new();
        assert!(key_queue_push(
            &mut q,
            "peer",
            InputEvent::KeyDown { keycode: 65, text: String::new() }
        ));
        assert!(key_queue_push(
            &mut q,
            "peer",
            InputEvent::KeyUp { keycode: 65, text: String::new() }
        ));
        let first = q.pop_front().expect("down first");
        let second = q.pop_front().expect("up second");
        assert!(matches!(first.1, InputEvent::KeyDown { .. }));
        assert!(matches!(second.1, InputEvent::KeyUp { .. }));
        // Cap: bounded, never unbounded growth under a wedged link.
        let mut q = VecDeque::new();
        for _ in 0..KEY_QUEUE_CAP {
            assert!(key_queue_push(
                &mut q,
                "peer",
                InputEvent::KeyDown { keycode: 65, text: String::new() }
            ));
        }
        assert_eq!(q.len(), KEY_QUEUE_CAP);
        assert!(
            !key_queue_push(
                &mut q,
                "peer",
                InputEvent::KeyUp { keycode: 65, text: String::new() }
            ),
            "past the cap the push drops"
        );
    }

    #[test]
    fn leave_peer_clears_holder_and_arms_cooldown() {
        use crate::share::state::ShareState;
        // `leave_peer` dials nothing without a target (returns fast), so a
        // current-thread runtime drives the full parity path: holder slot +
        // controller name clear, re-enter cooldown arms.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let state = ShareState::default();
            {
                let mut inner = state.lock().expect("lock");
                inner.active_peer = Some("peer".to_string());
                inner.controlled_by = Some("peer".to_string());
            }
            super::leave_peer(&state, "peer", "test").await;
            let inner = state.lock().expect("lock");
            assert!(inner.active_peer.is_none(), "holder must clear");
            assert!(inner.controlled_by.is_none(), "controller must clear");
            let (id, _) = inner.control_cooldown.clone().expect("leave arms cooldown");
            assert_eq!(id, "peer");
            // Antiflap stamps alongside the cooldown (Enter/Leave flap guard).
            assert!(inner.ownership_last_leave_ms.contains_key("peer"));
        });
    }

    #[test]
    fn server_ownership_needs_ack_for_away_and_rolls_back_on_timeout() {
        use crate::share::frames::CHANNEL_ACK_TIMEOUT_MS;
        use crate::share::state::{ServerOwnership, ShareState};
        // Optimistic claim: Entering until the applied-ack lands.
        let state = ShareState::default();
        {
            let mut inner = state.lock().expect("lock");
            inner.active_peer = Some("peer".to_string());
        }
        assert_eq!(
            super::server_ownership(&state, "peer"),
            ServerOwnership::Entering { peer: "peer".to_string() },
            "Away confirms only on applied-ack, never on claim"
        );
        assert!(!super::should_rollback_enter(&state, "peer", 1_000));
        // Serve the Enter so the ack horizon starts, then run past it with
        // no ack: the optimistic claim must roll back (never freeze).
        crate::share::reverse::publish(
            &state,
            "peer",
            crate::share::input::InputEvent::Enter { peer: "peer".to_string() },
        );
        let batch = crate::share::reverse::drain_sequenced(&state, "peer", 5_000);
        assert!(batch.iter().any(|f| matches!(f.event, crate::share::input::InputEvent::Enter { .. })));
        assert!(!super::should_rollback_enter(&state, "peer", 5_000 + CHANNEL_ACK_TIMEOUT_MS));
        assert!(
            super::should_rollback_enter(&state, "peer", 5_000 + CHANNEL_ACK_TIMEOUT_MS + 1),
            "unacked Enter past the horizon rolls back via unpin"
        );
        // Applied-ack confirms Away and clears the rollback.
        crate::share::reverse::note_channel_ack(&state, "peer", batch[0].seq, 6_000);
        assert_eq!(
            super::server_ownership(&state, "peer"),
            ServerOwnership::Away { peer: "peer".to_string() }
        );
        assert!(!super::should_rollback_enter(&state, "peer", 99_999));
        // Another peer's hold is Local for us (single-holder, no bleed).
        assert_eq!(super::server_ownership(&state, "other"), ServerOwnership::Local);
    }
}
