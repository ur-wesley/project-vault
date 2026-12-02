//! Input events, injection, edge switching and share conditions.
//!
//! The server captures local mouse/keyboard with Windows low-level hooks
//! (see [`crate::share::capture`]), gates forwarding through
//! [`ShareConditions`] and replays events on the client with enigo.
//! `Enter`/`Leave` flip cursor ownership; they never touch enigo.
//! Blocked apps match the foreground window title, app name or exe
//! basename (case-insensitive substring); see [`BlockedMatcher`].

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::{codes, StableError};
use crate::share::state::{ShareMode, ShareState};

/// Cursor distance (px) from a screen edge that counts as "on the edge".
pub const EDGE_THRESHOLD_PX: i32 = 2;

/// Ticks of stable edge presence before an Enter dial. At the 16 ms
/// forward tick this is ~80 ms of dwell: flicks/circles brushing the edge
/// must not flap Enter/Leave (the wiggle), while deliberate crosses still
/// feel instant. Any miss (gate, hotkey mode, off-edge, unlaid edge, held
/// holder) resets the dwell — see `forward`'s `enter_arm`.
pub const ENTER_DEBOUNCE_TICKS: u8 = 5;

/// Fold one tick's edge sample into the Enter debounce state. Returns the
/// new state plus whether the dwell is satisfied (dial Enter once, then
/// reset to `None`). Same-edge ticks count up (saturating); any other edge
/// restarts at 1 — the caller passes `None` on a miss. Pure so the
/// no-flap invariant is unit-tested.
pub fn debounce_edge(prev: Option<(PeerEdge, u8)>, edge: PeerEdge) -> (Option<(PeerEdge, u8)>, bool) {
    let count = prev
        .filter(|(prev_edge, _)| *prev_edge == edge)
        .map(|(_, n)| n.saturating_add(1))
        .unwrap_or(1);
    (Some((edge, count)), count >= ENTER_DEBOUNCE_TICKS)
}

/// True for events a controlled client injects locally. The link is
/// relative-only (the server forwards coalesced `MouseRel` deltas — see
/// `forward::queue_motion`): a stale absolute `MouseMove` would
/// warp-jitter the client cursor, so it never reaches enigo. Pure so the
/// relative-only invariant is unit-tested.
pub fn client_injects(ev: &InputEvent) -> bool {
    !matches!(ev, InputEvent::MouseMove { .. })
}

/// Mouse buttons we forward; maps 1:1 to `enigo::Button`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// One event crossing the share link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum InputEvent {
    MouseMove { x: i32, y: i32 },
    MouseRel { dx: i32, dy: i32 },
    MouseDown { button: MouseButton },
    MouseUp { button: MouseButton },
    Wheel { dx: i32, dy: i32 },
    KeyDown { keycode: u16, text: String },
    KeyUp { keycode: u16, text: String },
    Enter { peer: String },
    Leave { peer: String },
}

/// Which fullscreen windows pause forwarding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FullscreenMode {
    #[default]
    GamesOnly,
    Any,
}

/// How the cursor leaves this screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SwitchMode {
    #[default]
    Edge,
    Hotkey,
    Both,
}

/// Where a peer sits relative to this screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerEdge {
    Left,
    Right,
    Above,
    Below,
}

impl PeerEdge {
    pub fn as_str(self) -> &'static str {
        match self {
            PeerEdge::Left => "left",
            PeerEdge::Right => "right",
            PeerEdge::Above => "above",
            PeerEdge::Below => "below",
        }
    }

    pub fn parse(raw: &str) -> Option<PeerEdge> {
        match raw.trim().to_lowercase().as_str() {
            "left" => Some(PeerEdge::Left),
            "right" => Some(PeerEdge::Right),
            "above" | "top" => Some(PeerEdge::Above),
            "below" | "bottom" => Some(PeerEdge::Below),
            _ => None,
        }
    }
}

/// Gates for forwarding local input to a peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareConditions {
    pub pause_on_fullscreen: bool,
    pub fullscreen_mode: FullscreenMode,
    pub blocked_apps: Vec<String>,
    pub switch_mode: SwitchMode,
    pub lock_hotkey: String,
    /// Clipboard sync gate; defaults to on. Deserializes missing as true
    /// so older frontends keep working.
    #[serde(default = "default_clipboard_enabled")]
    pub clipboard_enabled: bool,
}

fn default_clipboard_enabled() -> bool {
    true
}

impl Default for ShareConditions {
    fn default() -> Self {
        Self {
            pause_on_fullscreen: true,
            fullscreen_mode: FullscreenMode::GamesOnly,
            blocked_apps: Vec::new(),
            switch_mode: SwitchMode::Edge,
            lock_hotkey: String::new(),
            clipboard_enabled: true,
        }
    }
}

/// Consecutive remote-inject failures after which a controlled client
/// frees itself. Failsafe against a permanent swallow with a dead remote:
/// if enigo cannot move the local cursor, holding the swallow forever only
/// traps the user. ~1 s of failures at a 60 Hz event rate.
pub const INJECT_FAIL_RELEASE_AT: u32 = 60;

static INJECT_FAILS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Record one inject outcome. Returns true once the failure streak trips
/// the auto-release (caller must clear control). Success resets the streak.
pub fn note_inject_result(ok: bool) -> bool {
    if ok {
        INJECT_FAILS.store(0, std::sync::atomic::Ordering::SeqCst);
        return false;
    }
    let fails = INJECT_FAILS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    fails >= INJECT_FAIL_RELEASE_AT
}

/// Current consecutive remote-inject failure streak, surfaced for status
/// paths so a dying remote is observable before the auto-release trips
/// (see [`note_inject_result`]).
pub fn inject_fail_count() -> u32 {
    INJECT_FAILS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
pub fn reset_inject_fails() {
    INJECT_FAILS.store(0, std::sync::atomic::Ordering::SeqCst);
}

/// Forwarding policy: only a server forwards, never while a fullscreen
/// app or a blocked app owns the foreground.
pub fn should_forward(
    enabled: bool,
    mode: ShareMode,
    fullscreen_paused: bool,
    foreground_blocked: bool,
) -> bool {
    enabled && mode == ShareMode::Server && !fullscreen_paused && !foreground_blocked
}

/// Pre-dial guard for an Enter claim: entering a peer that cannot receive
/// is a guaranteed both-machines freeze (the server holds AWAY + the pin
/// while the client drops every frame — TCP succeeds so no motion watchdog
/// ever fires — and the client still swallows local input while CONTROLLED).
/// Refuse the claim instead: the cursor stays live. Pure so the no-freeze
/// invariant is unit-tested.
///
/// - `peer_mode` is the peer's last advertised live mode (`""` = unknown,
///   older peer: allowed — a failed dial still rolls back with no claim). A
///   peer live in `server` mode drops our Enter (single-controller), so
///   claiming it only traps both cursors.
/// - Both input flags off means zero frames would ever inject (motion AND
///   keys dropped sender-side): holding suppress for that session only
///   freezes.
pub fn can_enter_peer(peer_mode: &str, mouse_enabled: bool, keyboard_enabled: bool) -> bool {
    if ShareMode::parse(peer_mode) == Some(ShareMode::Server) {
        return false;
    }
    mouse_enabled || keyboard_enabled
}

/// Explicit client ownership for `state`: `Live` when no controller holds
/// the cursor, `Controlled` while held, `Entering` on the tick `Enter`
/// applied (`enter_fresh`), `Leaving` while a `Leave` ack is in flight.
/// Derived from the holder slots — transitions happen only in
/// [`apply_remote_event`] (Enter/Leave apply) or the inject-timeout
/// auto-release above, never on send.
pub fn client_ownership(
    state: &ShareState,
    enter_fresh: bool,
    leave_pending: bool,
) -> crate::share::state::ClientOwnership {
    let held = state
        .lock()
        .ok()
        .and_then(|inner| {
            inner.active_peer.clone().or_else(|| inner.controlled_by.clone())
        });
    crate::share::state::client_phase_for(held.as_deref(), enter_fresh, leave_pending)
}

/// Live-hook forward decision for one captured cursor sample.
///
/// Returns the peer id to forward to, or `None` when forwarding is gated
/// off ([`should_forward`]) or the cursor is not on a laid-out edge. The
/// capture channel consumer stub should call this per mouse-move sample
/// and send the event only on `Some`.
///
/// TODO(live-hook): wire the capture thread channel to call this per
/// sample and forward via `net::send_input_event` on `Some(peer_id)`.
pub fn check_and_forward(state: &ShareState, x: i32, y: i32, w: i32, h: i32) -> Option<String> {
    let inner = state.lock().ok()?;
    let blocked = foreground_app_blocked(&inner.conditions.blocked_apps);
    let paused = inner.paused || inner.fullscreen_paused || fullscreen_blocks(&inner.conditions);
    if !should_forward(inner.enabled, inner.mode, paused, blocked) {
        return None;
    }
    let edge = edge_at(x, y, w, h)?;
    peer_at_edge(&inner.layout, edge)
}
/// Which screen edge the cursor sits on (`None` when safely inside).
pub fn edge_at(x: i32, y: i32, w: i32, h: i32) -> Option<PeerEdge> {
    if x <= EDGE_THRESHOLD_PX {
        Some(PeerEdge::Left)
    } else if x >= w - 1 - EDGE_THRESHOLD_PX {
        Some(PeerEdge::Right)
    } else if y <= EDGE_THRESHOLD_PX {
        Some(PeerEdge::Above)
    } else if y >= h - 1 - EDGE_THRESHOLD_PX {
        Some(PeerEdge::Below)
    } else {
        None
    }
}

/// First peer laid out on `edge`, if any.
pub fn peer_at_edge(layout: &HashMap<String, PeerEdge>, edge: PeerEdge) -> Option<String> {
    layout
        .iter()
        .find_map(|(id, pos)| (*pos == edge).then(|| id.clone()))
}

/// Replay one event locally with enigo. `Enter`/`Leave` are ownership
/// flips and return `Ok` without touching the OS input queue.
pub fn inject_event(ev: &InputEvent) -> Result<(), StableError> {
    use enigo::{Axis, Coordinate, Direction, Enigo, Mouse, Settings};
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let mut enigo =
        Enigo::new(&Settings::default()).map_err(|e| fail(format!("share inject: enigo: {e}")))?;
    match ev {
        InputEvent::MouseMove { x, y } => enigo
            .move_mouse(*x, *y, Coordinate::Abs)
            .map_err(|e| fail(format!("share inject: move: {e}")))?,
        InputEvent::MouseRel { dx, dy } => enigo
            .move_mouse(*dx, *dy, Coordinate::Rel)
            .map_err(|e| fail(format!("share inject: move rel: {e}")))?,
        InputEvent::MouseDown { button } => {
            enigo
                .button(enigo_button(*button), Direction::Press)
                .map_err(|e| fail(format!("share inject: button: {e}")))?;
            note_button_edge(*button, true);
        }
        InputEvent::MouseUp { button } => {
            enigo
                .button(enigo_button(*button), Direction::Release)
                .map_err(|e| fail(format!("share inject: button: {e}")))?;
            note_button_edge(*button, false);
        }
        InputEvent::Wheel { dx, dy } => {
            if *dx != 0 {
                enigo
                    .scroll(*dx, Axis::Horizontal)
                    .map_err(|e| fail(format!("share inject: wheel: {e}")))?;
            }
            if *dy != 0 {
                enigo
                    .scroll(*dy, Axis::Vertical)
                    .map_err(|e| fail(format!("share inject: wheel: {e}")))?;
            }
        }
        InputEvent::KeyDown { keycode, text } => press_key(&mut enigo, *keycode, text, true)?,
        InputEvent::KeyUp { keycode, text } => press_key(&mut enigo, *keycode, text, false)?,
        InputEvent::Enter { .. } | InputEvent::Leave { .. } => {}
    }
    Ok(())
}

fn enigo_button(button: MouseButton) -> enigo::Button {
    match button {
        MouseButton::Left => enigo::Button::Left,
        MouseButton::Right => enigo::Button::Right,
        MouseButton::Middle => enigo::Button::Middle,
        MouseButton::Back => enigo::Button::Back,
        MouseButton::Forward => enigo::Button::Forward,
    }
}

fn press_key(
    enigo: &mut enigo::Enigo,
    keycode: u16,
    text: &str,
    down: bool,
) -> Result<(), StableError> {
    use enigo::{Direction, Key, Keyboard};
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    // `Key::Other` maps straight to a Windows virtual key on this target,
    // so captured vkCodes round-trip without a translation table. The edge
    // ledgers on success only (see `note_key_edge`): a failed Up keeps the
    // entry held so the session-exit sweep frees it.
    if keycode != 0 {
        let dir = if down { Direction::Press } else { Direction::Release };
        enigo
            .key(Key::Other(u32::from(keycode)), dir)
            .map_err(|e| fail(format!("share inject: key {keycode}: {e}")))?;
        note_key_edge(keycode, down);
        return Ok(());
    }
    // Keycode-less (text-carrying) path: Down and Up must pair on the same
    // side in order (Deskflow mirror) — a silent `Ok` on an unmatched KeyUp
    // would hide a stuck or phantom key, so every arm resolves or errors.
    match text_key_op(text, down) {
        TextKeyOp::PressChar(c) => enigo
            .key(Key::Unicode(c), Direction::Press)
            .map_err(|e| fail(format!("share inject: char press: {e}"))),
        TextKeyOp::ReleaseChar(c) => enigo
            .key(Key::Unicode(c), Direction::Release)
            .map_err(|e| fail(format!("share inject: char release: {e}"))),
        TextKeyOp::TypeText => enigo
            .text(text)
            .map_err(|e| fail(format!("share inject: text: {e}"))),
        TextKeyOp::MissingKey => Err(fail(
            "share inject: key with neither keycode nor text".to_string(),
        )),
        TextKeyOp::OrphanRelease => Err(fail(
            "share inject: text KeyUp without a matching press (KeyDown types the whole string)"
                .to_string(),
        )),
    }
}

/// What a keycode-less (text-carrying) key event does. Pure so the
/// KeyDown/KeyUp symmetry is unit-tested: single chars press/release
/// symmetrically (paired, same side, in order), a multi-char string types
/// whole on Down (no matching release exists), and anything else errors
/// instead of silently succeeding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextKeyOp {
    PressChar(char),
    ReleaseChar(char),
    TypeText,
    MissingKey,
    OrphanRelease,
}

pub(crate) fn text_key_op(text: &str, down: bool) -> TextKeyOp {
    if text.is_empty() {
        return TextKeyOp::MissingKey;
    }
    if text.chars().count() == 1 {
        let c = text.chars().next().unwrap_or('\0');
        return if down {
            TextKeyOp::PressChar(c)
        } else {
            TextKeyOp::ReleaseChar(c)
        };
    }
    if down {
        TextKeyOp::TypeText
    } else {
        TextKeyOp::OrphanRelease
    }
}

/// True for modifier virtual keys (generic + left/right variants): Shift,
/// Ctrl, Alt and Win. A lost KeyUp for one of these sticks the modifier on
/// the client across rapid typing, so they are the only keycodes the inject
/// ledger tracks (see [`HeldInputs`]). Pure so the coverage is unit-tested.
pub fn is_modifier_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0 | 0xA1 | 0xA2 | 0xA3 | 0xA4 | 0xA5
    )
}

/// Pressed-state ledger for injected Down/Up pairs: every successful keycode
/// inject records its edge, so a KeyUp lost on the wire (or dropped with a
/// failed inject) still shows as held at session exit and the exit sweep
/// ([`release_stuck_inputs`]) frees it instead of sticking a modifier or a
/// button on the client. Text-path keys are self-contained (single chars
/// press/release symmetrically, multi-char strings hold nothing), so only
/// the keycode path and the buttons ledger here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HeldInputs {
    modifiers: Vec<u16>,
    buttons: Vec<MouseButton>,
}

impl HeldInputs {
    fn note_key(&mut self, vk: u16, down: bool) {
        if !is_modifier_vk(vk) {
            return;
        }
        if down {
            if !self.modifiers.contains(&vk) {
                self.modifiers.push(vk);
            }
        } else {
            self.modifiers.retain(|held| *held != vk);
        }
    }

    fn note_button(&mut self, button: MouseButton, down: bool) {
        if down {
            if !self.buttons.contains(&button) {
                self.buttons.push(button);
            }
        } else {
            self.buttons.retain(|held| *held != button);
        }
    }

    fn drain(&mut self) -> (Vec<u16>, Vec<MouseButton>) {
        (
            std::mem::take(&mut self.modifiers),
            std::mem::take(&mut self.buttons),
        )
    }
}

static HELD_INPUTS: std::sync::Mutex<HeldInputs> = std::sync::Mutex::new(HeldInputs {
    modifiers: Vec::new(),
    buttons: Vec::new(),
});

/// Record one successful keycode inject edge in the ledger. Call ONLY on
/// success: a failed Down never pressed remotely (nothing to track), while
/// a failed Up leaves the entry held so the session-exit sweep frees it.
fn note_key_edge(vk: u16, down: bool) {
    if let Ok(mut held) = HELD_INPUTS.lock() {
        held.note_key(vk, down);
    }
}

/// Record one successful button inject edge in the ledger (same success-only
/// rule as [`note_key_edge`]).
fn note_button_edge(button: MouseButton, down: bool) {
    if let Ok(mut held) = HELD_INPUTS.lock() {
        held.note_button(button, down);
    }
}

/// Release every still-pressed injected modifier/button left over from lost
/// or failed KeyUp/MouseUp frames. Called on session exit (Leave apply) and
/// on the inject-streak auto-release, so rapid typing can never stick a
/// modifier on the client. Best-effort enigo: failures are logged, the
/// ledger clears regardless (a poisoned or dead inject path has nothing
/// better to offer), and the count is returned for the exit log. No-op when
/// nothing is held (notably on server-side Leaves that never injected).
pub fn release_stuck_inputs() -> usize {
    let (modifiers, buttons) = HELD_INPUTS
        .lock()
        .map(|mut held| held.drain())
        .unwrap_or_default();
    let total = modifiers.len() + buttons.len();
    if total == 0 {
        return 0;
    }
    use enigo::{Direction, Key, Keyboard, Mouse};
    match enigo::Enigo::new(&enigo::Settings::default()) {
        Ok(mut enigo) => {
            for vk in &modifiers {
                let _ = enigo.key(Key::Other(u32::from(*vk)), Direction::Release);
            }
            for button in &buttons {
                let _ = enigo.button(enigo_button(*button), Direction::Release);
            }
        }
        Err(e) => {
            eprintln!(
                "[share] stuck-input release: enigo unavailable ({e}); dropped {total} ledger entries"
            );
            return total;
        }
    }
    eprintln!(
        "[share] released {total} stuck injected inputs (Down without Up at session exit) reason=down-up-pair"
    );
    total
}

/// Apply an event received over the link. Only clients inject; anything
/// else is dropped so a peer can never drive a server's input queue.
/// Single-controller: a server ignores even `Enter` (never records
/// control), so two servers can never tug the cursor.
///
/// The sender id is the claimed inbound TLS fingerprint (gated on
/// [`ShareState::is_trusted`] by the caller in `net`). `Enter.peer` is the
/// *target* id (this device's own id on the client), so it must never be
/// stored as the controller: the controller is resolved from the claimed
/// fingerprint against `trusted_peers` instead.
pub fn apply_remote_event(
    state: &ShareState,
    ev: InputEvent,
    claimed_fp: &str,
) -> Result<(), StableError> {
    // Leave always clears, on both sides: the controlled client dials it
    // on Esc-release, which must free the SERVER side too (servers never
    // inject, so this arm must sit above the client gate). Trust-gated by
    // the caller in `net`. Ownership transition Leave -> Live/Local only:
    // clear the holder slots, arm the re-enter cooldown AND the antiflap
    // stamp so the edge — where the cursor still sits — neither instantly
    // re-enters nor flaps.
    if matches!(ev, InputEvent::Leave { .. }) {
        let leaving = state.lock().ok().and_then(|inner| {
            inner
                .trusted_peers
                .iter()
                .find(|p| p.fingerprint == claimed_fp || p.id == claimed_fp)
                .map(|p| p.id.clone())
        });
        // Always arm the guards, even when the leaver is not in
        // trusted_peers (fingerprint/port change after a restart):
        // fall back to the claimed id.
        let leaving = leaving.unwrap_or_else(|| claimed_fp.to_string());
        let now = crate::share::net::now_ms();
        if let Ok(mut inner) = state.lock() {
            inner.note_ownership_leave(&leaving, now);
        }
        eprintln!("[share] leave controller={leaving} reason=leave-apply (client freed, cooldown armed)");
        // Full exit: dropping the swallow/anchor matters as much as the
        // ownership flip — a Leave that only cleared state would leave the
        // local cursor swallowing input forever (cursor trap). The pin is
        // released too: an inbound Leave on the server must free the
        // ClipCursor strip, or the server cursor stays confined forever.
        // Three-part exit: swallow flags + anchor/motion reset + OS confine.
        crate::share::capture::force_release_all();
        crate::share::forward::release_clip();
        crate::share::capture::reset_motion();
        // Down/Up parity: free any injected modifier/button whose Up never
        // arrived, so rapid typing can never stick a key on the client.
        release_stuck_inputs();
        return Ok(());
    }
    let client = state
        .lock()
        .map(|inner| inner.mode == ShareMode::Client)
        .unwrap_or(false);
    if !client {
        let label = match &ev {
            InputEvent::Enter { peer } => format!("Enter from {peer}"),
            InputEvent::Leave { peer } => format!("Leave from {peer}"),
            InputEvent::MouseMove { .. } => "MouseMove".to_string(),
            InputEvent::MouseRel { .. } => "MouseRel".to_string(),
            InputEvent::MouseDown { .. } => "MouseDown".to_string(),
            InputEvent::MouseUp { .. } => "MouseUp".to_string(),
            InputEvent::Wheel { .. } => "Wheel".to_string(),
            InputEvent::KeyDown { .. } => "KeyDown".to_string(),
            InputEvent::KeyUp { .. } => "KeyUp".to_string(),
        };
        eprintln!("[share] drop inbound {label}: local mode is not client (single-controller: servers never inject)");
        return Ok(());
    }
    match ev {
        InputEvent::Enter { peer } => {
            if let Ok(mut inner) = state.lock() {
                // The Enter payload names the TARGET (our own id), not
                // the controller. Resolve the controller from the
                // claimed sender fingerprint (trust-gated by the caller)
                // so `active_peer`/`controlled_by` hold the controller
                // id for symmetric status display.
                let controller = inner
                    .trusted_peers
                    .iter()
                    .find(|p| p.fingerprint == claimed_fp || p.id == claimed_fp)
                    .map(|p| p.id.clone())
                    .unwrap_or_else(|| claimed_fp.to_string());
                // Explicit single-holder resolve: a second Enter while held
                // is ignored (first holder wins), never steals. Ignored
                // WITHOUT touching the swallow flag (re-asserting it here
                // would revive a swallow a concurrent Leave just cleared).
                let current = inner
                    .active_peer
                    .clone()
                    .or_else(|| inner.controlled_by.clone());
                if !crate::share::state::accept_inbound_enter(
                    current.as_deref(),
                    &controller,
                ) {
                    eprintln!(
                        "[share] ignore Enter from {peer}: cursor already held reason=single-holder"
                    );
                } else {
                    inner.active_peer = Some(controller.clone());
                    inner.controlled_by = Some(controller.clone());
                    crate::share::capture::set_controlled(true);
                    eprintln!("[share] connected now controller={controller} reason=enter-apply (client controlled)");
                }
            }
            Ok(())
        }
        _ if client => {
            // Relative-only link: stale absolute moves never reach enigo
            // (warp-jitter), motion arrives as coalesced `MouseRel`. The
            // drop is logged (throttled), never silent, so a legacy peer
            // spamming absolutes is visible instead of vanishing.
            if !client_injects(&ev) {
                log_absolute_drop();
                return Ok(());
            }
            // Never leave the local cursor hidden/frozen on inject failure:
            // log, keep the last known position (no warp), and free a
            // controlled client once the streak proves the remote is dead
            // instead of swallowing local input forever.
            match inject_event(&ev) {
                Ok(()) => {
                    note_inject_result(true);
                    Ok(())
                }
                Err(e) => {
                    eprintln!("[share] inject failed ({e}); keeping last cursor position");
                    if note_inject_result(false) {
                        eprintln!("[share] inject failing repeatedly: auto-releasing control (cursor trap failsafe) reason=inject-timeout");
                        if let Ok(mut inner) = state.lock() {
                            let held = inner
                                .active_peer
                                .clone()
                                .or_else(|| inner.controlled_by.clone())
                                .unwrap_or_default();
                            if held.trim().is_empty() {
                                inner.active_peer = None;
                                inner.controlled_by = None;
                            } else {
                                inner.note_ownership_leave(&held, crate::share::net::now_ms());
                            }
                        }
                        crate::share::capture::force_release_all();
                        // The inject path is dead, so this sweep is
                        // best-effort — but the ledger must clear regardless
                        // so a later session never inherits a stuck modifier.
                        release_stuck_inputs();
                    }
                    Ok(())
                }
            }
        }
        _ => Ok(()),
    }
}

/// Throttled drop log for stale absolute `MouseMove`s on the relative-only
/// link (2 s window: a legacy peer spamming absolutes logs once, then
/// resumption re-logs). The drop itself stays `Ok` (see `client_injects`).
fn log_absolute_drop() {
    static ABS_DROP_LOG_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    let now = crate::share::net::now_ms();
    if now.saturating_sub(ABS_DROP_LOG_MS.swap(now, std::sync::atomic::Ordering::SeqCst)) > 2_000 {
        eprintln!("[share] absolute MouseMove dropped (relative-only link: motion arrives as MouseRel)");
    }
}

/// True when forwarding is currently paused by a fullscreen window.
pub fn fullscreen_blocks(conds: &ShareConditions) -> bool {
    if !conds.pause_on_fullscreen {
        return false;
    }
    match conds.fullscreen_mode {
        FullscreenMode::Any => is_fullscreen_active(),
        FullscreenMode::GamesOnly => is_fullscreen_active() && is_borderless_game_window(),
    }
}

/// Pre-lowered blocked-app entries: build once per check so the 60 Hz
/// forward tick only runs substring scans over short strings.
#[derive(Clone, Debug, Default)]
pub struct BlockedMatcher {
    lowered: Vec<String>,
}

impl BlockedMatcher {
    pub fn new(blocked: &[String]) -> Self {
        let lowered = blocked
            .iter()
            .map(|entry| entry.trim().to_lowercase())
            .filter(|entry| !entry.is_empty())
            .collect();
        Self { lowered }
    }

    pub fn is_empty(&self) -> bool {
        self.lowered.is_empty()
    }

    /// True when any entry is a case-insensitive substring of the window
    /// title, the app name or the exe basename.
    pub fn matches(&self, title: &str, app_name: &str, exe_name: &str) -> bool {
        if self.lowered.is_empty() {
            return false;
        }
        let title = title.to_lowercase();
        let app = app_name.to_lowercase();
        let exe = exe_name.to_lowercase();
        self.lowered.iter().any(|want| {
            (!title.is_empty() && title.contains(want))
                || (!app.is_empty() && app.contains(want))
                || (!exe.is_empty() && exe.contains(want))
        })
    }
}

/// Foreground window identity for blocked-app matching.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForegroundApp {
    pub title: String,
    pub exe_basename: String,
}

/// Basename of a process image path (`C:\Games\game.exe` -> `game.exe`).
pub fn exe_basename(path: &str) -> &str {
    path.rsplit(&['/', '\\'][..]).next().unwrap_or(path)
}

/// True when the foreground window matches `blocked` (case-insensitive
/// substring against title + app name + exe basename). Cheap per call: one
/// lowered scan plus single-HWND title/exe reads on Windows. The live path
/// has no xcap app name without a full window enumeration, so the exe
/// basename doubles as the app haystack (`Code` still hits `code.exe`).
pub fn foreground_app_blocked(blocked: &[String]) -> bool {
    let matcher = BlockedMatcher::new(blocked);
    if matcher.is_empty() {
        return false;
    }
    let fg = foreground_app();
    if fg.title.is_empty() && fg.exe_basename.is_empty() {
        return false;
    }
    matcher.matches(&fg.title, &fg.exe_basename, &fg.exe_basename)
}

#[cfg(windows)]
fn is_fullscreen_active() -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return false;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        let area = info.rcMonitor;
        let tol = 2;
        rect.left <= area.left + tol
            && rect.top <= area.top + tol
            && rect.right >= area.right - tol
            && rect.bottom >= area.bottom - tol
    }
}

#[cfg(not(windows))]
fn is_fullscreen_active() -> bool {
    false
}

#[cfg(windows)]
fn is_borderless_game_window() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowLongW, IsZoomed, GWL_STYLE, WS_CAPTION, WS_POPUP,
        WS_THICKFRAME,
    };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return false;
        }
        if IsZoomed(hwnd).as_bool() {
            return true;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        style & WS_POPUP.0 != 0 && style & WS_CAPTION.0 == 0 && style & WS_THICKFRAME.0 == 0
    }
}

#[cfg(not(windows))]
fn is_borderless_game_window() -> bool {
    false
}

#[cfg(windows)]
fn foreground_app() -> ForegroundApp {
    use windows::Win32::Foundation::{CloseHandle, MAX_PATH};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
    };
    use windows::core::PWSTR;
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return ForegroundApp::default();
        }
        let mut title_buf = vec![0u16; 512];
        let len = GetWindowTextW(hwnd, &mut title_buf);
        let title = if len > 0 {
            String::from_utf16_lossy(&title_buf[..len as usize])
        } else {
            String::new()
        };
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut exe = String::new();
        if pid != 0 {
            if let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                if !handle.is_invalid() {
                    let mut path_buf = vec![0u16; MAX_PATH as usize];
                    let mut size = path_buf.len() as u32;
                    if QueryFullProcessImageNameW(
                        handle,
                        PROCESS_NAME_WIN32,
                        PWSTR(path_buf.as_mut_ptr()),
                        &mut size,
                    )
                    .is_ok()
                    {
                        let path = String::from_utf16_lossy(&path_buf[..size as usize]);
                        exe = exe_basename(&path).to_string();
                    }
                    let _ = CloseHandle(handle);
                }
            }
        }
        ForegroundApp { title, exe_basename: exe }
    }
}

#[cfg(not(windows))]
fn foreground_app() -> ForegroundApp {
    ForegroundApp::default()
}

#[cfg(test)]
mod tests {
    use super::{
        client_injects, debounce_edge, enigo_button, exe_basename, inject_fail_count,
        is_modifier_vk, text_key_op, BlockedMatcher, HeldInputs, InputEvent, PeerEdge, ShareMode,
        reset_inject_fails, note_inject_result, INJECT_FAIL_RELEASE_AT, ENTER_DEBOUNCE_TICKS,
        TextKeyOp,
    };
    use crate::share::state::{ShareState, TrustedPeer};

    fn controlled_client(server_fp: &str) -> ShareState {
        let state = ShareState::default();
        {
            let mut inner = state.lock().expect("lock");
            inner.mode = ShareMode::Client;
            inner.trusted_peers.push(TrustedPeer {
                id: "server-pc".to_string(),
                fingerprint: server_fp.to_string(),
                hostname: "server-pc".to_string(),
                ip: "192.168.1.10".to_string(),
                first_seen: 0,
                port: crate::share::state::DEFAULT_SHARE_PORT,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: Vec::new(),
                role_at_pair: String::new(),
                peer_mode: String::new(),
            });
        }
        state
    }

    #[test]
    fn enter_records_controller_and_leave_clears_everything() {
        // Regression: Enter -> CONTROLLED -> Esc(Leave) -> unpinned must
        // never leave a ghost holder or a missed cooldown.
        let state = controlled_client("fp-server");
        super::apply_remote_event(
            &state,
            InputEvent::Enter { peer: "client-pc".to_string() },
            "fp-server",
        )
        .expect("enter applies");
        {
            let inner = state.lock().expect("lock");
            assert_eq!(inner.active_peer.as_deref(), Some("server-pc"));
            assert_eq!(inner.controlled_by.as_deref(), Some("server-pc"));
        }
        super::apply_remote_event(
            &state,
            InputEvent::Leave { peer: "server-pc".to_string() },
            "fp-server",
        )
        .expect("leave applies");
        {
            let inner = state.lock().expect("lock");
            assert!(inner.active_peer.is_none(), "holder must clear");
            assert!(inner.controlled_by.is_none(), "controller must clear");
            let (id, _) = inner.control_cooldown.clone().expect("leave arms re-enter cooldown");
            assert_eq!(id, "server-pc");
        }
    }

    #[test]
    fn leave_resolves_controller_by_fingerprint_or_id() {
        // Fingerprint merge (remember_peers/note_peer) may leave the holder
        // under either form: Leave must clear regardless of which arrives.
        for (held, claimed) in [("server-pc", "fp-server"), ("fp-server", "fp-server")] {
            let state = controlled_client("fp-server");
            {
                let mut inner = state.lock().expect("lock");
                inner.mode = ShareMode::Client;
                inner.active_peer = Some(held.to_string());
                inner.controlled_by = Some(held.to_string());
            }
            super::apply_remote_event(
                &state,
                InputEvent::Leave { peer: held.to_string() },
                claimed,
            )
            .expect("leave applies");
            let inner = state.lock().expect("lock");
            assert!(inner.active_peer.is_none(), "holder must clear for {held}");
            assert!(inner.controlled_by.is_none(), "controller must clear for {held}");
        }
    }

    #[test]
    fn enter_guard_refuses_futile_claims() {
        use super::can_enter_peer;
        // A peer live in server mode drops Enter (single-controller):
        // claiming it traps both cursors, so refuse before the dial.
        assert!(!can_enter_peer("server", true, true));
        assert!(!can_enter_peer(" Server ", true, true));
        // Complementary or unknown modes may receive: allow.
        assert!(can_enter_peer("client", true, true));
        assert!(can_enter_peer("", true, true));
        assert!(can_enter_peer("off", true, true));
        // Both flags off: zero frames would ever inject — holding AWAY +
        // CONTROLLED for that session is a pure freeze.
        assert!(!can_enter_peer("client", false, false));
        assert!(!can_enter_peer("", false, false));
        // Either direction alone still drives the peer.
        assert!(can_enter_peer("client", true, false));
        assert!(can_enter_peer("client", false, true));
    }

    #[test]
    fn second_enter_while_held_is_ignored_single_holder() {
        // Takeover race: a second controller's Enter while held must not
        // steal the cursor — exactly one holder at a time.
        let state = controlled_client("fp-server");
        {
            let mut inner = state.lock().expect("lock");
            inner.trusted_peers.push(TrustedPeer {
                id: "other-pc".to_string(),
                fingerprint: "fp-other".to_string(),
                hostname: "other-pc".to_string(),
                ip: "192.168.1.11".to_string(),
                first_seen: 0,
                port: crate::share::state::DEFAULT_SHARE_PORT,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: Vec::new(),
                role_at_pair: String::new(),
                peer_mode: String::new(),
            });
        }
        super::apply_remote_event(
            &state,
            InputEvent::Enter { peer: "client-pc".to_string() },
            "fp-server",
        )
        .expect("first enter applies");
        super::apply_remote_event(
            &state,
            InputEvent::Enter { peer: "client-pc".to_string() },
            "fp-other",
        )
        .expect("second enter is ignored, not an error");
        let inner = state.lock().expect("lock");
        assert_eq!(inner.active_peer.as_deref(), Some("server-pc"), "first holder wins");
        assert_eq!(inner.controlled_by.as_deref(), Some("server-pc"));
        // The ignored Enter must not revive anything: no holder swap, no
        // cooldown arm (an ignored Enter that re-armed the swallow or nudged
        // a cooldown could un-freeze then re-freeze the session).
        assert!(inner.control_cooldown.is_none(), "ignored enter arms no cooldown");
    }

    #[test]
    fn servers_never_inject_single_controller() {
        // A server must never act on inbound input: motion, buttons, wheel,
        // keys and even Enter are dropped, so two servers can never tug one
        // cursor and a peer can never drive a server's input queue.
        let state = ShareState::default();
        {
            let mut inner = state.lock().expect("lock");
            inner.mode = ShareMode::Server;
        }
        for ev in [
            InputEvent::MouseMove { x: 10, y: 10 },
            InputEvent::MouseRel { dx: 5, dy: 0 },
            InputEvent::MouseDown { button: super::MouseButton::Left },
            InputEvent::Wheel { dx: 0, dy: 1 },
            InputEvent::KeyDown { keycode: 65, text: String::new() },
            InputEvent::Enter { peer: "other-pc".to_string() },
        ] {
            super::apply_remote_event(&state, ev, "fp-other").expect("drops are Ok, never errors");
        }
        let inner = state.lock().expect("lock");
        assert!(inner.active_peer.is_none(), "server records no holder");
        assert!(inner.controlled_by.is_none(), "server records no controller");
        assert!(inner.control_cooldown.is_none(), "drops arm no cooldown");
    }

    #[test]
    fn leave_arms_cooldown_even_for_unknown_leaver() {
        // Fingerprint/port change after a restart: the leaver is gone from
        // trusted_peers, but state must still clear AND the cooldown must
        // still arm (claimed id fallback) or the edge instantly re-enters.
        let state = controlled_client("fp-server");
        {
            let mut inner = state.lock().expect("lock");
            inner.active_peer = Some("server-pc".to_string());
            inner.controlled_by = Some("server-pc".to_string());
        }
        super::apply_remote_event(
            &state,
            InputEvent::Leave { peer: "server-pc".to_string() },
            "ghost-fp",
        )
        .expect("leave applies");
        let inner = state.lock().expect("lock");
        assert!(inner.active_peer.is_none(), "holder must clear");
        assert!(inner.controlled_by.is_none(), "controller must clear");
        let (id, _) = inner.control_cooldown.clone().expect("leave always arms cooldown");
        assert_eq!(id, "ghost-fp");
    }

    #[test]
    fn inject_streak_trips_auto_release_once() {
        reset_inject_fails();
        for _ in 0..INJECT_FAIL_RELEASE_AT - 1 {
            assert!(!note_inject_result(false));
        }
        assert!(note_inject_result(false), "streak must trip the failsafe");
        // Success resets the streak.
        assert!(!note_inject_result(true));
        assert!(!note_inject_result(false));
        reset_inject_fails();
    }

    #[test]
    fn enter_debounce_needs_a_stable_edge() {
        // Dwell: ENTER_DEBOUNCE_TICKS consecutive same-edge ticks arm the
        // Enter dial, so short flicks/circles never flap Enter/Leave.
        let (arm, armed) = debounce_edge(None, PeerEdge::Left);
        assert!(!armed, "first edge tick must not arm");
        assert_eq!(ENTER_DEBOUNCE_TICKS, 5, "dwell is ~80 ms at the 16 ms tick");
        let (arm, armed) = debounce_edge(arm, PeerEdge::Left);
        assert!(!armed, "second tick must not arm yet");
        let (mut arm, mut armed) = (arm, armed);
        for _ in 2..ENTER_DEBOUNCE_TICKS {
            let next = debounce_edge(arm, PeerEdge::Left);
            arm = next.0;
            armed = next.1;
        }
        assert!(armed, "dwell consecutive ticks arm the dial");
        // Edge flip restarts the dwell (a flick across edges never arms).
        let (arm, armed) = debounce_edge(arm, PeerEdge::Right);
        assert!(!armed);
        assert_eq!(arm, Some((PeerEdge::Right, 1)));
        // The counter saturates instead of wrapping (a wrap would disarm).
        let (arm, armed) = debounce_edge(Some((PeerEdge::Left, u8::MAX)), PeerEdge::Left);
        assert!(armed);
        assert_eq!(arm, Some((PeerEdge::Left, u8::MAX)));
    }

    #[test]
    fn client_link_is_relative_only() {
        // Stale absolute moves never reach enigo (warp-jitter); every other
        // live event still injects. Enter/Leave never reach this predicate
        // (ownership flips handled above it) but must stay injectable.
        assert!(!client_injects(&InputEvent::MouseMove { x: 10, y: 10 }));
        assert!(client_injects(&InputEvent::MouseRel { dx: 5, dy: 0 }));
        assert!(client_injects(&InputEvent::MouseDown { button: super::MouseButton::Left }));
        assert!(client_injects(&InputEvent::MouseUp { button: super::MouseButton::Left }));
        assert!(client_injects(&InputEvent::Wheel { dx: 0, dy: 1 }));
        assert!(client_injects(&InputEvent::KeyDown { keycode: 65, text: String::new() }));
        assert!(client_injects(&InputEvent::KeyUp { keycode: 65, text: String::new() }));
        assert!(client_injects(&InputEvent::Enter { peer: "p".to_string() }));
        assert!(client_injects(&InputEvent::Leave { peer: "p".to_string() }));
    }

    #[test]
    fn client_drops_absolute_move_without_touching_state() {
        // The drop sits below the client gate: no inject runs, no holder or
        // cooldown is touched, and the result is still Ok (never an error).
        let state = controlled_client("fp-server");
        super::apply_remote_event(&state, InputEvent::MouseMove { x: 900, y: 500 }, "fp-server")
            .expect("drops are Ok, never errors");
        let inner = state.lock().expect("lock");
        assert!(inner.active_peer.is_none(), "a dropped move claims no holder");
        assert!(inner.controlled_by.is_none(), "a dropped move names no controller");
        assert!(inner.control_cooldown.is_none(), "drops arm no cooldown");
    }

    fn blocked(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn blocked_matcher_hits_title_case_insensitively() {
        let matcher = BlockedMatcher::new(&blocked(&["visual studio code"]));
        assert!(matcher.matches("main.rs - Visual Studio Code", "", "code.exe"));
        assert!(!matcher.matches("README - Notepad", "", "notepad.exe"));
    }

    #[test]
    fn blocked_matcher_hits_app_name_and_exe_basename() {
        let matcher = BlockedMatcher::new(&blocked(&["OBS"]));
        assert!(matcher.matches("", "OBS Studio", ""));
        assert!(!matcher.matches("", "Spotify", "spotify.exe"));
        let exe = BlockedMatcher::new(&blocked(&["game.exe"]));
        assert!(exe.matches("", "", "GAME.EXE"));
        assert!(!exe.matches("", "", "launcher.exe"));
    }

    #[test]
    fn blocked_matcher_exe_stem_hits_basename_either_way() {
        // Picking a live window stores its app name; the live tick only has
        // the exe basename — substring matching covers both directions.
        let matcher = BlockedMatcher::new(&blocked(&["Code"]));
        assert!(matcher.matches("", "", "code.exe"));
        let matcher = BlockedMatcher::new(&blocked(&["code.exe"]));
        assert!(matcher.matches("main.rs - Visual Studio Code", "", "code.exe"));
    }

    #[test]
    fn blocked_matcher_ignores_blank_entries_and_empty_haystacks() {
        let matcher = BlockedMatcher::new(&blocked(&["  ", ""]));
        assert!(matcher.is_empty());
        assert!(!matcher.matches("Some Game", "Some Game", "game.exe"));
        let matcher = BlockedMatcher::new(&blocked(&["game"]));
        assert!(!matcher.matches("", "", ""));
    }

    #[test]
    fn blocked_matcher_empty_list_never_blocks() {
        let matcher = BlockedMatcher::new(&[]);
        assert!(matcher.is_empty());
        assert!(!matcher.matches("Some Game", "Some Game", "game.exe"));
    }

    #[test]
    fn exe_basename_strips_directories() {
        assert_eq!(exe_basename("C:\\Games\\ELDEN RING\\eldenring.exe"), "eldenring.exe");
        assert_eq!(exe_basename("/usr/bin/obs"), "obs");
        assert_eq!(exe_basename("game.exe"), "game.exe");
        assert_eq!(exe_basename(""), "");
    }

    #[test]
    fn text_key_path_pairs_down_and_up_or_errors() {
        // Single chars press/release symmetrically (Down+Up paired, same
        // side, in order) — never a Click-then-silent-Ok asymmetry.
        assert_eq!(text_key_op("a", true), TextKeyOp::PressChar('a'));
        assert_eq!(text_key_op("a", false), TextKeyOp::ReleaseChar('a'));
        // Multi-char strings type whole on Down; an Up with no matching
        // press errors instead of silently succeeding.
        assert_eq!(text_key_op("hi", true), TextKeyOp::TypeText);
        assert_eq!(text_key_op("hi", false), TextKeyOp::OrphanRelease);
        // Neither keycode nor text is a bug at the sender: error, not Ok.
        assert_eq!(text_key_op("", true), TextKeyOp::MissingKey);
        assert_eq!(text_key_op("", false), TextKeyOp::MissingKey);
    }

    #[test]
    fn leave_stamps_antiflap_and_client_phase_tracks_holder() {
        use crate::share::state::ClientOwnership;
        // Leave arms BOTH the cooldown and the antiflap stamp via the shared
        // ownership helper (Enter/Leave flap guard).
        let state = controlled_client("fp-server");
        super::apply_remote_event(
            &state,
            InputEvent::Enter { peer: "client-pc".to_string() },
            "fp-server",
        )
        .expect("enter applies");
        assert_eq!(
            super::client_ownership(&state, false, false),
            ClientOwnership::Controlled { controller: "server-pc".to_string() }
        );
        assert_eq!(
            super::client_ownership(&state, true, false),
            ClientOwnership::Entering { controller: "server-pc".to_string() }
        );
        super::apply_remote_event(
            &state,
            InputEvent::Leave { peer: "server-pc".to_string() },
            "fp-server",
        )
        .expect("leave applies");
        {
            let inner = state.lock().expect("lock");
            assert!(inner.ownership_last_leave_ms.contains_key("server-pc"), "leave stamps antiflap");
            assert!(crate::share::state::antiflap_blocks(
                inner.ownership_last_leave_ms.get("server-pc").copied(),
                crate::share::net::now_ms(),
            ));
        }
        assert_eq!(super::client_ownership(&state, false, false), ClientOwnership::Live);
    }

    #[test]
    fn modifier_vks_cover_generic_and_sided_variants() {
        // Generic Shift/Ctrl/Alt/Win plus every left/right variant: a lost
        // KeyUp for any of these sticks the modifier, so all must ledger.
        for vk in [0x10, 0x11, 0x12, 0x5B, 0x5C, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5] {
            assert!(is_modifier_vk(vk), "modifier {vk:#X} must track");
        }
        // Ordinary keys never ledger (no per-keystroke growth).
        for vk in [0x41, 0x0D, 0x1B, 0x20, 0x70, 0x00] {
            assert!(!is_modifier_vk(vk), "ordinary key {vk:#X} must not track");
        }
    }

    #[test]
    fn held_inputs_pair_down_up_and_drain_leftovers() {
        // Down then Up clears: the paired fast path leaves nothing for the
        // session-exit sweep.
        let mut held = HeldInputs::default();
        held.note_key(0xA0, true);
        held.note_key(0xA0, true);
        assert_eq!(held.drain().0, vec![0xA0], "repeat Down dedups, never stacks");
        let mut held = HeldInputs::default();
        held.note_key(0xA2, true);
        held.note_key(0xA2, false);
        held.note_button(super::MouseButton::Left, true);
        held.note_button(super::MouseButton::Left, false);
        assert_eq!(held.drain(), (Vec::new(), Vec::new()), "paired edges leave nothing held");
        // A lost Up (Down with no matching release) survives until drained:
        // the exit sweep frees exactly these leftovers.
        let mut held = HeldInputs::default();
        held.note_key(0x41, true);
        held.note_key(0xA3, true);
        held.note_button(super::MouseButton::Back, true);
        held.note_button(super::MouseButton::Back, false);
        let (modifiers, buttons) = held.drain();
        assert_eq!(modifiers, vec![0xA3], "ordinary keys never ledger; lost modifier stays");
        assert_eq!(buttons, Vec::<super::MouseButton>::new(), "paired button drains");
        assert_eq!(held.drain(), (Vec::new(), Vec::new()), "drain clears the ledger");
    }

    #[test]
    fn enigo_buttons_keep_back_and_forward() {
        // XBUTTON parity: Back/Forward captured by the hook must survive the
        // inject map 1:1 — a dropped side button would silently eat Back nav.
        for (button, label) in [
            (super::MouseButton::Left, "Left"),
            (super::MouseButton::Right, "Right"),
            (super::MouseButton::Middle, "Middle"),
            (super::MouseButton::Back, "Back"),
            (super::MouseButton::Forward, "Forward"),
        ] {
            assert_eq!(format!("{:?}", enigo_button(button)), label, "button {label} must map");
        }
    }

    #[test]
    fn inject_streak_count_is_surfaced() {
        reset_inject_fails();
        assert_eq!(inject_fail_count(), 0);
        assert!(!note_inject_result(false));
        assert!(!note_inject_result(false));
        assert_eq!(inject_fail_count(), 2, "streak surfaces before the trip");
        assert!(!note_inject_result(true));
        assert_eq!(inject_fail_count(), 0, "success resets the surfaced streak");
        reset_inject_fails();
    }
}
