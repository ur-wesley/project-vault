//! Native input capture: Windows low-level mouse/keyboard hooks on a
//! dedicated thread with its own message loop. Events flow to the channel;
//! the consumer applies `input::should_forward`, edge switching and
//! `net::send_input_event`. Best-effort: install failures are logged,
//! never fatal. Capture is Windows-only; other targets poll from the
//! frontend until a native backend lands.

use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::StableError;
#[cfg(not(windows))]
use crate::error::codes;
use crate::share::input::{InputEvent, MouseButton};

/// Hook handles are stored as `usize`: `HHOOK` wraps a raw pointer and is
/// neither `Send` nor `Sync`, so it cannot live in a static directly.
#[cfg(windows)]
static HOOK_SINK: OnceLock<Mutex<Option<Sender<InputEvent>>>> = OnceLock::new();
#[cfg(windows)]
static MOUSE_HOOK: OnceLock<Mutex<usize>> = OnceLock::new();
#[cfg(windows)]
static KEY_HOOK: OnceLock<Mutex<usize>> = OnceLock::new();

/// Deskflow-style takeover: when the local device is CONTROLLED (client
/// mode + a controller holds the cursor), the low-level hooks swallow local
/// input so it never interleaves with the remote inject. Esc (always) and
/// the configured lock hotkey pass through so the user can release.
#[cfg(windows)]
static CONTROLLED: AtomicBool = AtomicBool::new(false);
/// Pinned-cursor anchor while a peer owns the cursor. Warp-back moves that
/// land exactly on the anchor are our own `SetCursorPos` repins, not user
/// motion: relative deltas ending here are suppressed so the remote cursor
/// does not jitter back (see `forward::repin_cursor`).
#[cfg(windows)]
static ANCHOR_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(windows)]
static ANCHOR_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(windows)]
static ANCHOR_SET: AtomicBool = AtomicBool::new(false);
/// Last hook cursor position for relative-delta synthesis.
#[cfg(windows)]
static LAST_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(windows)]
static LAST_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(windows)]
static HAVE_LAST: AtomicBool = AtomicBool::new(false);
/// Unclamped raw mouse deltas accumulated by the hook proc (px since the
/// last [`take_raw_deltas`]). Absolute hook positions are confined by the
/// screen edge exactly like `GetCursorPos`, so consecutive positions are
/// diffed here at hook rate and only the deltas cross to the forward loop.
/// Drained every forward-loop tick; unbounded growth is impossible while
/// the loop runs, and the values are px-scale (2B px would need decades).
#[cfg(windows)]
static RAW_DX: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(windows)]
static RAW_DY: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// Release requested by the local user on a controlled client (Esc or the
/// configured lock hotkey). Consumed by the release watcher; real (not
/// injected) key presses only, so remote-driven Esc never releases.
#[cfg(windows)]
static RELEASE_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Extra release hotkey as a virtual-key code (`0` = unset, Esc always
/// releases). Set from [`crate::share::commands::share_set_conditions`].
#[cfg(windows)]
static LOCK_VK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Server-side away flag: this device is a server and a peer owns the
/// cursor (Enter applied, `active_peer` set). While away the local cursor
/// is pinned (ClipCursor strip + anchor repin in `forward`) and the hooks
/// below still emit every event for forwarding but suppress local delivery,
/// so input never acts on both machines (single holder). Yank-out motion is
/// already in the raw accumulators before suppression, so this never traps.
#[cfg(windows)]
static AWAY: AtomicBool = AtomicBool::new(false);
/// Force-release requested by the local user on an away server
/// (Ctrl+Alt+P). Consumed by the forward loop, which dials Leave.
/// Real (not injected) presses only.
#[cfg(windows)]
static AWAY_RELEASE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Update the takeover flag. Called whenever `active_peer` or the share
/// mode changes (Enter/Leave apply, set_active_peer, set_mode, disable).
/// Logs transitions so a stuck-swallow is visible in the logs.
#[cfg(windows)]
pub fn set_controlled(controlled: bool) {
    let prev = CONTROLLED.swap(controlled, Ordering::SeqCst);
    if prev != controlled {
        eprintln!("[share] capture controlled={controlled} (local input {})", if controlled { "swallowed, Esc releases" } else { "live" });
    }
}

/// Full control exit: drop the takeover flag plus the pin anchor / motion
/// accumulators so no stale warp filter or swallow survives. Call on EVERY
/// control exit path (Leave apply, gated drop, disable, mode switch,
/// unpair, pause) — never trap the cursor.
#[cfg(windows)]
pub fn clear_control() {
    clear_anchor();
    reset_motion();
    set_controlled(false);
    set_away(false);
}

/// Force ownership exit for mode change / disable / unpair / pause: the
/// three-part exit the state machine requires — `clear_control` (swallow
/// flags + anchor + motion reset) — paired by the caller with
/// `forward::release_clip` (OS confine). Idempotent; call on every force
/// path even when already clear so a half-held session can never linger.
#[cfg(windows)]
pub fn force_release_all() {
    clear_control();
    reset_motion();
}

/// Update the away flag (server holds a peer: forward everything, act on
/// nothing locally). Logs transitions like [`set_controlled`].
#[cfg(windows)]
pub fn set_away(away: bool) {
    let prev = AWAY.swap(away, Ordering::SeqCst);
    if prev != away {
        eprintln!("[share] capture away={away} (local input {})", if away { "forwarded only, suppressed locally" } else { "live" });
    }
}

/// Current away state (for tests / forward-loop paths).
#[cfg(windows)]
pub fn is_away() -> bool {
    AWAY.load(Ordering::SeqCst)
}

/// True once when the local user pressed the force-release combo
/// (Ctrl+Alt+P) on an away server. Clears on read so each press releases
/// exactly once.
#[cfg(windows)]
pub fn take_away_release_request() -> bool {
    AWAY_RELEASE_REQUESTED.swap(false, Ordering::SeqCst)
}

/// What a controlled client does with one local key event. Every non-empty
/// variant swallows (returns 1 from the hook): KeyUp included — a KeyUp
/// leak would hand local apps half a keystroke while the remote gets the
/// other half. Pure so the no-leak invariant is unit-tested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyDisposition {
    /// Swallow, no release (ordinary key, either edge).
    Swallow,
    /// Swallow + mark the release watcher (Esc / lock key going down).
    SwallowRelease,
    /// Let through (only injected remote keys ever pass).
    Pass,
}

/// Disposition of one key event on a CONTROLLED client: injected (enigo)
/// keys always pass; every real local key swallows, and a real release-key
/// press also marks the release watcher. Key releases swallow silently so
/// one Esc press can never arm a second (stale) release.
pub fn client_key_disposition(injected: bool, down: bool, vk32: u32, lock_vk: u32) -> KeyDisposition {
    if injected {
        return KeyDisposition::Pass;
    }
    if is_release_vk(vk32, lock_vk) {
        if down {
            return KeyDisposition::SwallowRelease;
        }
        return KeyDisposition::Swallow;
    }
    KeyDisposition::Swallow
}

/// True for the away-server force-release combo: `P` with Ctrl+Alt held
/// (matches the default `share:pause-toggle` binding). Pure so the combo
/// is unit-tested; modifier state is read at the hook call site.
pub fn is_away_release_combo(vk32: u32, ctrl_down: bool, alt_down: bool) -> bool {
    vk32 == 0x50 && ctrl_down && alt_down
}

/// True for the virtual keys that release a controlled client: Esc ALWAYS
/// (even when no global shortcut is bound/registered or the app is
/// unfocused — the low-level hook sees it first), plus the configured
/// extra release key (`0` = unset). Pure so the invariant is unit-tested.
pub fn is_release_vk(vk32: u32, lock_vk: u32) -> bool {
    vk32 == 0x1B || (lock_vk != 0 && vk32 == lock_vk)
}

/// Raw `MSLLHOOKSTRUCT.flags` bits marking an event as injected (synthetic
/// `SendInput`, e.g. enigo playback). Values mirror the `windows`
/// `LLMHF_INJECTED` / `LLMHF_LOWER_IL_INJECTED` constants so the predicate
/// below stays unit-testable off Windows.
const MOUSE_INJECTED_MASK: u32 = 0x0000_0001 | 0x0000_0002;

/// True when a low-level mouse sample was injected (remote enigo playback
/// or local automation), not a real local press. Injected motion always
/// passes through to local delivery: swallowing it would eat the remote
/// cursor's own playback on a controlled client — the mouse twin of
/// [`key_injected`] (keyboard parity). Pure so the no-swallow invariant
/// is unit-tested.
pub fn mouse_injected(flags: u32) -> bool {
    flags & MOUSE_INJECTED_MASK != 0
}

/// Raw `KBDLLHOOKSTRUCT.flags` bits marking a key event as injected
/// (synthetic `SendInput`, e.g. enigo playback). Mirrors the `windows`
/// `LLKHF_INJECTED` / `LLKHF_LOWER_IL_INJECTED` constants so the predicate
/// stays unit-testable off Windows. Mouse parity ([`mouse_injected`]):
/// lower-integrity-level injects are still injects — honoring only the
/// first bit would mistake our own playback for local input on UAC-split
/// desks and swallow it under takeover. Pure so the no-swallow invariant
/// is unit-tested.
const KEY_INJECTED_MASK: u32 = 0x0000_0001 | 0x0000_0002;

/// True when a low-level key sample was injected (remote enigo playback or
/// local automation), not a real local press. Injected keys always pass
/// through to local delivery: swallowing them would eat the remote input's
/// own playback on a controlled client — the keyboard twin of
/// [`mouse_injected`]. Pure so the no-swallow invariant is unit-tested.
pub fn key_injected(flags: u32) -> bool {
    flags & KEY_INJECTED_MASK != 0
}

/// Which extra button a `WM_XBUTTONDOWN/UP` sample carries: the `mouseData`
/// hi-word names `XBUTTON1` (Back) / `XBUTTON2` (Forward). Anything else is
/// dropped (`None`) — including `WM_XBUTTONDBLCLK`, which the hook match
/// deliberately leaves unmapped (a double-click replays as down/up pairs
/// through the normal path, never as its own message). Pure so the
/// Back/Forward mapping is unit-tested.
pub fn xbutton_button(mouse_data_hi: u16) -> Option<MouseButton> {
    match mouse_data_hi {
        1 => Some(MouseButton::Back),
        2 => Some(MouseButton::Forward),
        _ => None,
    }
}

/// Current takeover state (for tests / status paths).
#[cfg(windows)]
pub fn is_controlled() -> bool {
    CONTROLLED.load(Ordering::SeqCst)
}

/// Record the pin anchor so warp-back hook events can be filtered.
/// Cleared on every control exit (never trap the cursor).
#[cfg(windows)]
pub fn set_anchor(x: i32, y: i32) {
    ANCHOR_X.store(x, Ordering::SeqCst);
    ANCHOR_Y.store(y, Ordering::SeqCst);
    ANCHOR_SET.store(true, Ordering::SeqCst);
}

/// Clear the pin anchor (control exit).
#[cfg(windows)]
pub fn clear_anchor() {
    ANCHOR_SET.store(false, Ordering::SeqCst);
}

/// Atomically take the raw deltas accumulated by the hook since the last
/// call, resetting the accumulators to zero. Used by the forward loop
/// instead of `GetCursorPos` diffs while pinned, so outward X motion past
/// the edge strip and fast flicks are forwarded, not clamped to zero.
#[cfg(windows)]
pub fn take_raw_deltas() -> (i32, i32) {
    (
        RAW_DX.swap(0, Ordering::SeqCst),
        RAW_DY.swap(0, Ordering::SeqCst),
    )
}

/// True once when the local user pressed the release key (Esc or the
/// configured lock hotkey) while controlled. Clears on read so each
/// press releases exactly once.
#[cfg(windows)]
pub fn take_release_request() -> bool {
    RELEASE_REQUESTED.swap(false, Ordering::SeqCst)
}

/// Set the extra release hotkey as a virtual-key code (`0` = unset, Esc
/// always releases). Parsed from [`crate::share::input::ShareConditions`]
/// `lock_hotkey` (e.g. `"Escape"`, `"F12"`, `"Ctrl+Alt+Q"` — last key wins).
#[cfg(windows)]
pub fn set_lock_vk(vk: u32) {
    LOCK_VK.store(vk & 0xFFFF, Ordering::SeqCst);
}

/// Current extra release hotkey (`0` = unset).
#[cfg(windows)]
pub fn lock_vk() -> u32 {
    LOCK_VK.load(Ordering::SeqCst)
}

/// Parse a human hotkey label into a Windows virtual-key code.
/// Accepts `Escape`/`Esc`, `F1`–`F24`, single letters/digits (A→0x41,
/// 0→0x30), and combos (`Ctrl+Alt+Q` — last key part wins). Unknown or
/// empty labels return `0` (unset).
pub fn parse_lock_vk(raw: &str) -> u32 {
    let label = raw.trim().to_lowercase();
    if label.is_empty() {
        return 0;
    }
    // Combos: the release key is the trailing part (`ctrl+alt+q` → `q`).
    let tail = label.rsplit(['+', '-', ' ']).next().unwrap_or("").trim();
    if tail.is_empty() {
        return 0;
    }
    if tail == "esc" || tail == "escape" {
        return 0x1B;
    }
    if tail == "tab" {
        return 0x09;
    }
    if tail == "space" || tail == "spacebar" {
        return 0x20;
    }
    if tail == "delete" || tail == "del" {
        return 0x2E;
    }
    if tail == "insert" || tail == "ins" {
        return 0x2D;
    }
    if tail == "home" {
        return 0x24;
    }
    if tail == "end" {
        return 0x23;
    }
    if tail == "pageup" || tail == "pgup" {
        return 0x21;
    }
    if tail == "pagedown" || tail == "pgdn" {
        return 0x22;
    }
    if let Some(n) = tail.strip_prefix('f') {
        if let Ok(f) = n.parse::<u32>() {
            if (1..=24).contains(&f) {
                return 0x6F + f;
            }
        }
    }
    let mut chars = tail.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphanumeric() {
            return u32::from(c.to_ascii_uppercase() as u8);
        }
    }
    0
}

#[cfg(not(windows))]
pub fn set_controlled(_controlled: bool) {}
#[cfg(not(windows))]
pub fn clear_control() {}
#[cfg(not(windows))]
pub fn force_release_all() {}
#[cfg(not(windows))]
pub fn set_away(_away: bool) {}
#[cfg(not(windows))]
pub fn is_away() -> bool {
    false
}
#[cfg(not(windows))]
pub fn take_away_release_request() -> bool {
    false
}
#[cfg(not(windows))]
pub fn is_controlled() -> bool {
    false
}
#[cfg(not(windows))]
pub fn set_anchor(_x: i32, _y: i32) {}
#[cfg(not(windows))]
pub fn clear_anchor() {}

#[cfg(windows)]
pub fn start_hook_capture(tx: Sender<InputEvent>) -> Result<(), StableError> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage, MSG, WH_KEYBOARD_LL,
        WH_MOUSE_LL,
    };
    use windows::core::PCWSTR;
    if let Ok(mut guard) = HOOK_SINK.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some(tx);
    }
    MOUSE_HOOK.get_or_init(|| Mutex::new(0));
    KEY_HOOK.get_or_init(|| Mutex::new(0));
    std::thread::spawn(|| unsafe {
        let module = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) {
            Ok(hook) => store_hook(&MOUSE_HOOK, hook),
            Err(e) => eprintln!("[share] mouse hook install failed: {e}"),
        }
        match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) {
            Ok(hook) => store_hook(&KEY_HOOK, hook),
            Err(e) => eprintln!("[share] keyboard hook install failed: {e}"),
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    Ok(())
}

#[cfg(not(windows))]
/// Capture is Windows-only for now; poll the cursor from the frontend.
pub fn start_hook_capture(_tx: Sender<InputEvent>) -> Result<(), StableError> {
    Err(StableError::new(
        codes::INTERNAL,
        "share capture: only supported on Windows",
    ))
}

#[cfg(windows)]
fn store_hook(
    slot: &OnceLock<Mutex<usize>>,
    hook: windows::Win32::UI::WindowsAndMessaging::HHOOK,
) {
    if let Some(mutex) = slot.get() {
        if let Ok(mut guard) = mutex.lock() {
            *guard = hook.0 as usize;
        }
    }
}

#[cfg(windows)]
fn emit(ev: InputEvent) {
    if let Some(mutex) = HOOK_SINK.get() {
        if let Ok(guard) = mutex.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(ev);
            }
        }
    }
}

/// Reset hook motion tracking (pin time): drops stale pre-pin positions
/// and any deltas accumulated while unpinned, so the first pinned tick
/// never forwards a jump.
#[cfg(windows)]
pub fn reset_motion() {
    HAVE_LAST.store(false, Ordering::SeqCst);
    RAW_DX.store(0, Ordering::SeqCst);
    RAW_DY.store(0, Ordering::SeqCst);
}

#[cfg(not(windows))]
pub fn take_raw_deltas() -> (i32, i32) {
    (0, 0)
}
#[cfg(not(windows))]
pub fn take_release_request() -> bool {
    false
}
#[cfg(not(windows))]
pub fn set_lock_vk(_vk: u32) {}
#[cfg(not(windows))]
pub fn lock_vk() -> u32 {
    0
}
#[cfg(not(windows))]
pub fn reset_motion() {}

/// Pure warp-back predicate for the pinned-cursor filter: a hook sample
/// landing exactly on the pin anchor is our own `SetCursorPos` repin, not
/// user motion (see `forward::repin_cursor`). `None` (anchor cleared on
/// control exit) never filters. Only the EXACT anchor pixel is dropped, so
/// real outward motion from the anchor always accumulates — a coarser filter
/// would eat the first pixel of every yank-out and trap the cursor.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_warp_sample(x: i32, y: i32, anchor: Option<(i32, i32)>) -> bool {
    matches!(anchor, Some((ax, ay)) if x == ax && y == ay)
}

/// Diff one hook cursor sample into the raw accumulators (live mode
/// only). Warp-back samples landing exactly on the pin anchor are our own
/// `SetCursorPos` repins, not user motion: positions update, deltas skip.
#[cfg(windows)]
fn track_raw(x: i32, y: i32) {
    if HAVE_LAST.swap(true, Ordering::SeqCst) {
        let dx = x.saturating_sub(LAST_X.load(Ordering::SeqCst));
        let dy = y.saturating_sub(LAST_Y.load(Ordering::SeqCst));
        let anchor = if ANCHOR_SET.load(Ordering::SeqCst) {
            Some((
                ANCHOR_X.load(Ordering::SeqCst),
                ANCHOR_Y.load(Ordering::SeqCst),
            ))
        } else {
            None
        };
        if !is_warp_sample(x, y, anchor) && (dx != 0 || dy != 0) {
            // Saturating like the forward-loop merge: a stalled drain must
            // never wrap the accumulators (a wrap would fling the remote
            // cursor across the screen on the next drain).
            let _ = RAW_DX.try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                Some(cur.saturating_add(dx))
            });
            let _ = RAW_DY.try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                Some(cur.saturating_add(dy))
            });
        }
    }
    LAST_X.store(x, Ordering::SeqCst);
    LAST_Y.store(y, Ordering::SeqCst);
}

#[cfg(windows)]
unsafe extern "system" fn mouse_proc(
    code: i32,
    w: windows::Win32::Foundation::WPARAM,
    l: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, HHOOK, MSLLHOOKSTRUCT, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
        WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
    };
    if code == HC_ACTION as i32 {
        let info = &*(l.0 as *const MSLLHOOKSTRUCT);
        // Injected (enigo playback) input is never swallowed — keyboard
        // parity (`keyboard_proc` passes `key_injected`): eating it would
        // swallow the remote cursor's own playback on a controlled client.
        let injected = mouse_injected(info.flags);
        // Controlled client: swallow local mouse entirely (Deskflow-style
        // takeover) so it never interleaves with the remote inject.
        // Escape cannot come from a mouse; no release path here.
        if CONTROLLED.load(Ordering::SeqCst) && !injected {
            return windows::Win32::Foundation::LRESULT(1);
        }
        track_raw(info.pt.x, info.pt.y);
        let click = |down: bool, button: MouseButton| {
            if down {
                InputEvent::MouseDown { button }
            } else {
                InputEvent::MouseUp { button }
            }
        };
        let wheel = |raw: usize| ((((raw >> 16) & 0xFFFF) as u16) as i16) as i32 / 120;
        let ev = match w.0 as u32 {
            WM_MOUSEMOVE => Some(InputEvent::MouseMove {
                x: info.pt.x,
                y: info.pt.y,
            }),
            WM_LBUTTONDOWN => Some(click(true, MouseButton::Left)),
            WM_LBUTTONUP => Some(click(false, MouseButton::Left)),
            WM_RBUTTONDOWN => Some(click(true, MouseButton::Right)),
            WM_RBUTTONUP => Some(click(false, MouseButton::Right)),
            WM_MBUTTONDOWN => Some(click(true, MouseButton::Middle)),
            WM_MBUTTONUP => Some(click(false, MouseButton::Middle)),
            WM_MOUSEWHEEL => Some(InputEvent::Wheel { dx: 0, dy: wheel(w.0) }),
            WM_MOUSEHWHEEL => Some(InputEvent::Wheel { dx: wheel(w.0), dy: 0 }),
            x if x == WM_XBUTTONDOWN || x == WM_XBUTTONUP => {
                // `mouseData` hi-word: XBUTTON1 = Back, XBUTTON2 = Forward.
                // Unknown ids (and WM_XBUTTONDBLCLK, unmapped — see
                // `xbutton_button`) drop with None, documented, never silent.
                xbutton_button(((info.mouseData >> 16) & 0xFFFF) as u16)
                    .map(|button| click(x == WM_XBUTTONDOWN, button))
            }
            _ => None,
        };
        if let Some(ev) = ev {
            emit(ev);
        }
        // Away server: everything above already forwarded to the peer —
        // now suppress local delivery so input never acts on both machines
        // (single holder). Yank-out motion is already in the raw
        // accumulators, so suppressing here never traps the cursor.
        // Injected playback passes through, like the controlled path above.
        if AWAY.load(Ordering::SeqCst) && !injected {
            return windows::Win32::Foundation::LRESULT(1);
        }
    }
    let raw = MOUSE_HOOK
        .get()
        .and_then(|m| m.lock().ok())
        .map(|g| *g)
        .unwrap_or(0);
    CallNextHookEx(HHOOK(raw as *mut _), code, w, l)
}

#[cfg(windows)]
unsafe extern "system" fn keyboard_proc(
    code: i32,
    w: windows::Win32::Foundation::WPARAM,
    l: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN,
        WM_SYSKEYUP,
    };
    if code == HC_ACTION as i32 {
        let info = &*(l.0 as *const KBDLLHOOKSTRUCT);
        let vk = info.vkCode as u16;
        // Injected (enigo playback, either integrity level — see
        // `key_injected`) input is never swallowed: keyboard twin of the
        // mouse `mouse_injected` pass. Eating it would swallow the remote
        // input's own playback on a controlled client.
        let injected = key_injected(info.flags.0);
        let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        // Controlled client: swallow ALL local keys (down AND up — a KeyUp
        // leak would hand local apps half a keystroke while the remote gets
        // the other half). The release path is Esc always, plus the
        // configured lock hotkey, and only a real press marks it. Injected
        // (enigo) keys always pass: the release watcher keys on REAL
        // presses, so remote-driven Esc never releases. Ctrl+Alt+Del is
        // intercepted by Windows itself and never reaches the hook.
        if CONTROLLED.load(Ordering::SeqCst) && !injected {
            match client_key_disposition(
                false,
                down,
                u32::from(vk),
                LOCK_VK.load(Ordering::SeqCst),
            ) {
                KeyDisposition::SwallowRelease => {
                    RELEASE_REQUESTED.store(true, Ordering::SeqCst);
                }
                KeyDisposition::Swallow | KeyDisposition::Pass => {}
            }
            return windows::Win32::Foundation::LRESULT(1);
        }
        // Away server: the force-release combo (Ctrl+Alt+P) marks the
        // forward-loop release and swallows WITHOUT forwarding, so no
        // stray `p` lands on the remote. Everything else forwards below
        // and is suppressed locally after emit (single holder).
        if AWAY.load(Ordering::SeqCst)
            && !injected
            && down
            && is_away_release_combo(u32::from(vk), ctrl_down(), alt_down())
        {
            AWAY_RELEASE_REQUESTED.store(true, Ordering::SeqCst);
            return windows::Win32::Foundation::LRESULT(1);
        }
        let ev = match w.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(InputEvent::KeyDown {
                keycode: vk,
                text: String::new(),
            }),
            WM_KEYUP | WM_SYSKEYUP => Some(InputEvent::KeyUp {
                keycode: vk,
                text: String::new(),
            }),
            _ => None,
        };
        if let Some(ev) = ev {
            emit(ev);
        }
        if AWAY.load(Ordering::SeqCst) && !injected {
            return windows::Win32::Foundation::LRESULT(1);
        }
    }
    let raw = KEY_HOOK
        .get()
        .and_then(|m| m.lock().ok())
        .map(|g| *g)
        .unwrap_or(0);
    CallNextHookEx(HHOOK(raw as *mut _), code, w, l)
}

/// True while either Ctrl key is physically held (for the away-server
/// force-release combo). Reads async key state: exact at hook time.
#[cfg(windows)]
fn ctrl_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_LCONTROL, VK_RCONTROL,
    };
    unsafe {
        GetAsyncKeyState(VK_CONTROL.0 as i32) < 0
            || GetAsyncKeyState(VK_LCONTROL.0 as i32) < 0
            || GetAsyncKeyState(VK_RCONTROL.0 as i32) < 0
    }
}

/// True while either Alt key is physically held (for the away-server
/// force-release combo).
#[cfg(windows)]
fn alt_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LMENU, VK_MENU, VK_RMENU};
    unsafe {
        GetAsyncKeyState(VK_MENU.0 as i32) < 0
            || GetAsyncKeyState(VK_LMENU.0 as i32) < 0
            || GetAsyncKeyState(VK_RMENU.0 as i32) < 0
    }
}

#[cfg(test)]
mod tests {
    use super::{
        client_key_disposition, is_away_release_combo, is_release_vk, is_warp_sample, key_injected,
        mouse_injected, parse_lock_vk, xbutton_button, KeyDisposition,
    };

    #[test]
    fn esc_always_releases_regardless_of_lock_key() {
        // Cursor-trap failsafe: Esc frees a controlled client even when no
        // global shortcut is bound/registered or the app is unfocused (the
        // low-level hook keys on this, not on shortcut registration).
        assert!(is_release_vk(0x1B, 0));
        assert!(is_release_vk(0x1B, 0x51));
        assert!(is_release_vk(0x51, 0x51));
        assert!(!is_release_vk(0x51, 0));
        assert!(!is_release_vk(0x41, 0x51));
        assert!(!is_release_vk(0x0D, 0));
    }

    #[test]
    fn lock_vk_parses_common_labels() {
        assert_eq!(parse_lock_vk(""), 0);
        assert_eq!(parse_lock_vk("Escape"), 0x1B);
        assert_eq!(parse_lock_vk("esc"), 0x1B);
        assert_eq!(parse_lock_vk("F12"), 0x6F + 12);
        assert_eq!(parse_lock_vk("f1"), 0x6F + 1);
        assert_eq!(parse_lock_vk("q"), u32::from(b'Q'));
        assert_eq!(parse_lock_vk("Ctrl+Alt+Q"), u32::from(b'Q'));
        assert_eq!(parse_lock_vk("shift f9"), 0x6F + 9);
        assert_eq!(parse_lock_vk("???"), 0);
    }

    #[test]
    fn warp_filter_drops_only_the_exact_anchor_pixel() {
        // Our own repin lands exactly on the anchor: filtered (no jitter).
        assert!(is_warp_sample(1, 500, Some((1, 500))));
        // Every neighboring pixel is real user motion and must survive, or
        // the first pixel of each yank-out is eaten and the cursor traps.
        assert!(!is_warp_sample(0, 500, Some((1, 500))));
        assert!(!is_warp_sample(2, 500, Some((1, 500))));
        assert!(!is_warp_sample(1, 499, Some((1, 500))));
        assert!(!is_warp_sample(1, 501, Some((1, 500))));
        // Anchor cleared on control exit: nothing filters (no stale eats).
        assert!(!is_warp_sample(1, 500, None));
    }

    #[test]
    fn controlled_client_swallows_every_local_key_edge() {
        // Single-holder: while controlled, remote inject is the ONLY thing
        // moving the cursor — no local KeyDown AND no local KeyUp may pass.
        // A KeyUp leak would split one keystroke across both machines.
        assert_eq!(client_key_disposition(false, true, 0x41, 0), KeyDisposition::Swallow);
        assert_eq!(client_key_disposition(false, false, 0x41, 0), KeyDisposition::Swallow);
        // Release path: Esc press marks the watcher, Esc release swallows
        // silently (one press must never arm a second, stale release).
        assert_eq!(client_key_disposition(false, true, 0x1B, 0), KeyDisposition::SwallowRelease);
        assert_eq!(client_key_disposition(false, false, 0x1B, 0), KeyDisposition::Swallow);
        assert_eq!(client_key_disposition(false, true, 0x51, 0x51), KeyDisposition::SwallowRelease);
        assert_eq!(client_key_disposition(false, false, 0x51, 0x51), KeyDisposition::Swallow);
        // Injected (enigo) keys always pass so remote input reaches apps —
        // and remote-driven Esc never trips the release watcher.
        assert_eq!(client_key_disposition(true, true, 0x41, 0), KeyDisposition::Pass);
        assert_eq!(client_key_disposition(true, false, 0x41, 0), KeyDisposition::Pass);
        assert_eq!(client_key_disposition(true, true, 0x1B, 0), KeyDisposition::Pass);
    }

    #[test]
    fn away_force_release_is_ctrl_alt_p_only() {
        assert!(is_away_release_combo(0x50, true, true));
        assert!(!is_away_release_combo(0x50, true, false));
        assert!(!is_away_release_combo(0x50, false, true));
        assert!(!is_away_release_combo(0x50, false, false));
        assert!(!is_away_release_combo(0x41, true, true));
        assert!(!is_away_release_combo(0x1B, true, true));
    }

    #[test]
    fn injected_mouse_never_swallows() {
        // Mouse twin of the keyboard `key_injected` pass: real input (flags
        // 0) swallows under takeover, but injected playback (either bit —
        // LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED) always passes so the
        // remote cursor's own playback is never eaten.
        assert!(!mouse_injected(0));
        assert!(mouse_injected(0x0000_0001));
        assert!(mouse_injected(0x0000_0002));
        assert!(mouse_injected(0x0000_0003));
        assert!(!mouse_injected(0x0000_0004));
    }

    #[test]
    fn injected_keys_honor_lower_il_too() {
        // Keyboard twin of the mouse mask: real input (flags 0) swallows
        // under takeover, but injected playback at EITHER integrity level
        // (LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED) always passes. Honoring
        // only the first bit would mistake lower-IL playback for local
        // input and swallow the remote session's own keys.
        assert!(!key_injected(0));
        assert!(key_injected(0x0000_0001));
        assert!(key_injected(0x0000_0002));
        assert!(key_injected(0x0000_0003));
        assert!(!key_injected(0x0000_0004));
    }

    #[test]
    fn xbutton_maps_back_and_forward() {
        // WM_XBUTTON hi-word: XBUTTON1 = Back, XBUTTON2 = Forward; anything
        // else (DBLCLK residue, garbage) drops instead of mis-clicking.
        assert_eq!(xbutton_button(1).map(|b| format!("{b:?}")), Some("Back".to_string()));
        assert_eq!(
            xbutton_button(2).map(|b| format!("{b:?}")),
            Some("Forward".to_string())
        );
        assert_eq!(xbutton_button(0), None);
        assert_eq!(xbutton_button(3), None);
        assert_eq!(xbutton_button(0xFFFF), None);
    }
}
