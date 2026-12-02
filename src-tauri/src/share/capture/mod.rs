//! Cross-platform native input capture facade (`windows.rs` + `macos.rs`).
//! Hooks start cleanly when Share is enabled (in BOTH Server and Client modes)
//! and tear down completely when Share is disabled.

#[cfg(windows)]
mod windows;
#[cfg(target_os = "macos")]
mod macos;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::error::StableError;
use crate::share::input::{InputEvent, MouseButton};

const MAX_CAPTURED_EVENTS: usize = 2048;
static EVENT_QUEUE: OnceLock<Mutex<VecDeque<InputEvent>>> = OnceLock::new();

pub(crate) fn push_captured_event(ev: InputEvent) {
    if let Ok(mut q) = EVENT_QUEUE
        .get_or_init(|| Mutex::new(VecDeque::with_capacity(128)))
        .try_lock()
    {
        if q.len() >= MAX_CAPTURED_EVENTS {
            q.pop_front();
        }
        q.push_back(ev);
    }
}

pub fn drain_captured_events() -> Vec<InputEvent> {
    EVENT_QUEUE
        .get_or_init(|| Mutex::new(VecDeque::with_capacity(128)))
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default()
}

pub fn clear_captured_events() {
    if let Ok(mut q) = EVENT_QUEUE
        .get_or_init(|| Mutex::new(VecDeque::with_capacity(128)))
        .lock()
    {
        q.clear();
    }
}

pub fn is_hooks_active() -> bool {
    #[cfg(windows)]
    {
        windows::is_active()
    }
    #[cfg(target_os = "macos")]
    {
        macos::is_active()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

pub static CONTROLLED: AtomicBool = AtomicBool::new(false);
pub static AWAY: AtomicBool = AtomicBool::new(false);
pub static ANCHOR_X: AtomicI32 = AtomicI32::new(0);
pub static ANCHOR_Y: AtomicI32 = AtomicI32::new(0);
pub static ANCHOR_SET: AtomicBool = AtomicBool::new(false);
pub static RAW_DX: AtomicI32 = AtomicI32::new(0);
pub static RAW_DY: AtomicI32 = AtomicI32::new(0);
pub static RELEASE_REQUESTED: AtomicBool = AtomicBool::new(false);
pub static AWAY_RELEASE_REQUESTED: AtomicBool = AtomicBool::new(false);
pub static LOCK_VK: AtomicU32 = AtomicU32::new(0);
pub static PTT_HELD: AtomicBool = AtomicBool::new(false);
pub static PTT_HID: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyDisposition {
    Swallow,
    SwallowRelease,
    Pass,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharePermissions {
    pub accessibility_granted: bool,
    pub screen_recording_granted: bool,
    pub uipi_blocked: bool,
    pub platform: &'static str,
}

pub fn check_permissions(uipi_blocked: bool) -> SharePermissions {
    #[cfg(target_os = "macos")]
    {
        macos::check_permissions(uipi_blocked)
    }
    #[cfg(windows)]
    {
        SharePermissions {
            accessibility_granted: true,
            screen_recording_granted: true,
            uipi_blocked,
            platform: "windows",
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        SharePermissions {
            accessibility_granted: true,
            screen_recording_granted: true,
            uipi_blocked,
            platform: "other",
        }
    }
}

pub fn set_controlled(controlled: bool) {
    let prev = CONTROLLED.swap(controlled, Ordering::SeqCst);
    if prev != controlled {
        eprintln!(
            "[share] capture controlled={controlled} ({})",
            if controlled { "remote active, local input stays live" } else { "idle" }
        );
    }
}

pub fn set_away(away: bool) {
    let prev = AWAY.swap(away, Ordering::SeqCst);
    if prev != away {
        #[cfg(target_os = "macos")]
        macos::set_cursor_dissociated(away);
        eprintln!(
            "[share] capture away={away} (local input {})",
            if away { "forwarded only, suppressed locally" } else { "live" }
        );
    }
}

pub fn is_away() -> bool {
    AWAY.load(Ordering::SeqCst)
}

pub fn is_controlled() -> bool {
    CONTROLLED.load(Ordering::SeqCst)
}

pub fn clear_control() {
    clear_anchor();
    reset_motion();
    set_controlled(false);
    set_away(false);
}

pub fn force_release_all() {
    clear_control();
    reset_motion();
}

pub fn set_anchor(x: i32, y: i32) {
    ANCHOR_X.store(x, Ordering::SeqCst);
    ANCHOR_Y.store(y, Ordering::SeqCst);
    ANCHOR_SET.store(true, Ordering::SeqCst);
}

pub fn clear_anchor() {
    ANCHOR_SET.store(false, Ordering::SeqCst);
}

pub fn take_raw_deltas() -> (i32, i32) {
    (
        RAW_DX.swap(0, Ordering::SeqCst),
        RAW_DY.swap(0, Ordering::SeqCst),
    )
}

pub fn reset_motion() {
    RAW_DX.store(0, Ordering::SeqCst);
    RAW_DY.store(0, Ordering::SeqCst);
    #[cfg(windows)]
    windows::reset_wheel_accum();
}

pub fn take_release_request() -> bool {
    RELEASE_REQUESTED.swap(false, Ordering::SeqCst)
}

pub fn take_away_release_request() -> bool {
    AWAY_RELEASE_REQUESTED.swap(false, Ordering::SeqCst)
}

pub fn is_ptt_held() -> bool {
    PTT_HELD.load(Ordering::SeqCst)
}

pub fn set_lock_vk(vk: u32) {
    LOCK_VK.store(vk & 0xFFFF, Ordering::SeqCst);
}

pub fn lock_vk() -> u32 {
    LOCK_VK.load(Ordering::SeqCst)
}

/// Start native input hooks (Server and Client alike). Idempotent and leaves
/// events flowing into the shared persistent [`drain_captured_events`] queue.
pub fn ensure_hooks_started() -> Result<(), StableError> {
    #[cfg(windows)]
    {
        windows::ensure_started()
    }
    #[cfg(target_os = "macos")]
    {
        macos::ensure_started()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Ok(())
    }
}

/// Tear down native input hooks cleanly when Share disables.
pub fn stop_hooks() {
    force_release_all();
    clear_captured_events();
    #[cfg(windows)]
    windows::stop();
    #[cfg(target_os = "macos")]
    macos::stop();
}

pub fn client_key_disposition(injected: bool, down: bool, vk32: u32, lock_vk: u32) -> KeyDisposition {
    if injected {
        return KeyDisposition::Pass;
    }
    if lock_vk != 0 && vk32 == lock_vk {
        if down {
            return KeyDisposition::SwallowRelease;
        }
        return KeyDisposition::Swallow;
    }
    KeyDisposition::Pass
}

pub fn is_away_release_combo(vk32: u32, ctrl_down: bool, alt_down: bool) -> bool {
    vk32 == 0x50 && ctrl_down && alt_down
}

pub fn is_release_vk(vk32: u32, lock_vk: u32) -> bool {
    vk32 == 0x1B || (lock_vk != 0 && vk32 == lock_vk)
}

const MOUSE_INJECTED_MASK: u32 = 0x0000_0001 | 0x0000_0002;
const KEY_INJECTED_MASK: u32 = 0x0000_0010 | 0x0000_0002;

pub fn mouse_injected(flags: u32) -> bool {
    flags & MOUSE_INJECTED_MASK != 0
}

pub fn key_injected(flags: u32) -> bool {
    flags & KEY_INJECTED_MASK != 0
}

pub fn xbutton_button(mouse_data_hi: u16) -> Option<MouseButton> {
    match mouse_data_hi {
        1 => Some(MouseButton::Back),
        2 => Some(MouseButton::Forward),
        _ => None,
    }
}

#[allow(dead_code)]
pub(crate) fn is_warp_sample(x: i32, y: i32, anchor: Option<(i32, i32)>) -> bool {
    matches!(anchor, Some((ax, ay)) if x == ax && y == ay)
}

pub fn parse_lock_vk(raw: &str) -> u32 {
    let label = raw.trim().to_lowercase();
    if label.is_empty() {
        return 0;
    }
    let tail = label.rsplit(['+', '-', ' ']).next().unwrap_or("").trim();
    if tail.is_empty() {
        return 0;
    }
    match tail {
        "esc" | "escape" => return 0x1B,
        "tab" => return 0x09,
        "space" | "spacebar" => return 0x20,
        "delete" | "del" => return 0x2E,
        "insert" | "ins" => return 0x2D,
        "home" => return 0x24,
        "end" => return 0x23,
        "pageup" | "pgup" => return 0x21,
        "pagedown" | "pgdn" => return 0x22,
        _ => {}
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

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
