//! Input events, persistent native injection, multi-monitor outer-edge switching,
//! and share conditions.

#[cfg(target_os = "macos")]
pub mod inject_mac;
#[cfg(windows)]
pub mod inject_win;
pub mod platform;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU8, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::StableError;
use crate::share::state::{ShareMode, ShareState, DEFAULT_SHARE_PORT};

pub use platform::{
    cached_monitors, desktop_outer_edge, exe_basename, foreground_app, foreground_app_blocked,
    fullscreen_blocks, outer_edge_at, BlockedMatcher, ForegroundApp, MonitorRect,
};

pub const EDGE_THRESHOLD_PX: i32 = 2;
pub const ENTER_DEBOUNCE_TICKS: u8 = 3;
pub const RETURN_EDGE_PUSH_PX: i32 = 24;
pub const INJECT_FAIL_RELEASE_AT: u32 = 60;

static INJECT_FAILS: AtomicU32 = AtomicU32::new(0);
static UIPI_BLOCKED: AtomicBool = AtomicBool::new(false);
static ENTERED_EDGE: AtomicU8 = AtomicU8::new(0);
static RETURN_PUSH_ACCUM: AtomicI32 = AtomicI32::new(0);
static CLIENT_EDGE_LEAVE_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn is_uipi_blocked() -> bool {
    UIPI_BLOCKED.load(Ordering::SeqCst)
}

pub fn set_uipi_blocked(blocked: bool) {
    UIPI_BLOCKED.store(blocked, Ordering::SeqCst);
}

pub fn debounce_edge(
    prev: Option<(PeerEdge, u8)>,
    edge: PeerEdge,
) -> (Option<(PeerEdge, u8)>, bool) {
    let count = prev
        .filter(|(prev_edge, _)| *prev_edge == edge)
        .map(|(_, n)| n.saturating_add(1))
        .unwrap_or(1);
    (Some((edge, count)), count >= ENTER_DEBOUNCE_TICKS)
}

pub fn client_injects(ev: &InputEvent) -> bool {
    !matches!(ev, InputEvent::MouseMove { .. })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum InputEvent {
    MouseMove { x: i32, y: i32 },
    MouseRel { dx: i32, dy: i32 },
    MouseDown { button: MouseButton },
    MouseUp { button: MouseButton },
    Wheel { dx: i32, dy: i32 },
    KeyDown {
        keycode: u16,
        text: String,
        #[serde(default)]
        hid: u16,
        #[serde(default)]
        scancode: u16,
        #[serde(default)]
        extended: bool,
    },
    KeyUp {
        keycode: u16,
        text: String,
        #[serde(default)]
        hid: u16,
        #[serde(default)]
        scancode: u16,
        #[serde(default)]
        extended: bool,
    },
    Enter {
        peer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edge: Option<PeerEdge>,
    },
    Leave { peer: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FullscreenMode {
    #[default]
    GamesOnly,
    Any,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SwitchMode {
    #[default]
    Edge,
    Hotkey,
    Both,
}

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

    pub fn opposite(self) -> PeerEdge {
        match self {
            PeerEdge::Left => PeerEdge::Right,
            PeerEdge::Right => PeerEdge::Left,
            PeerEdge::Above => PeerEdge::Below,
            PeerEdge::Below => PeerEdge::Above,
        }
    }

    fn code(self) -> u8 {
        match self {
            PeerEdge::Left => 1,
            PeerEdge::Right => 2,
            PeerEdge::Above => 3,
            PeerEdge::Below => 4,
        }
    }

    fn from_code(v: u8) -> Option<PeerEdge> {
        match v {
            1 => Some(PeerEdge::Left),
            2 => Some(PeerEdge::Right),
            3 => Some(PeerEdge::Above),
            4 => Some(PeerEdge::Below),
            _ => None,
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

pub fn set_entered_edge(edge: Option<PeerEdge>) {
    ENTERED_EDGE.store(edge.map(PeerEdge::code).unwrap_or(0), Ordering::SeqCst);
    RETURN_PUSH_ACCUM.store(0, Ordering::SeqCst);
    CLIENT_EDGE_LEAVE_REQUESTED.store(false, Ordering::SeqCst);
}

pub fn take_client_edge_leave_request() -> bool {
    CLIENT_EDGE_LEAVE_REQUESTED.swap(false, Ordering::SeqCst)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareConditions {
    pub pause_on_fullscreen: bool,
    pub fullscreen_mode: FullscreenMode,
    pub blocked_apps: Vec<String>,
    pub switch_mode: SwitchMode,
    pub lock_hotkey: String,
    #[serde(default = "default_clipboard_enabled")]
    pub clipboard_enabled: bool,
    /// Swap Ctrl <-> Win/Cmd for Windows <-> macOS ergonomics.
    #[serde(default)]
    pub swap_ctrl_cmd: bool,
    /// Stable listening port (default 24800).
    #[serde(default = "default_cond_port")]
    pub port: u16,
    /// Client permission: allow controller to move/click/scroll mouse.
    #[serde(default = "default_true_flag")]
    pub allow_mouse: bool,
    /// Client permission: allow controller to send keyboard input.
    #[serde(default = "default_true_flag")]
    pub allow_keyboard: bool,
}

fn default_clipboard_enabled() -> bool {
    true
}

fn default_true_flag() -> bool {
    true
}

fn default_cond_port() -> u16 {
    DEFAULT_SHARE_PORT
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
            swap_ctrl_cmd: false,
            port: DEFAULT_SHARE_PORT,
            allow_mouse: true,
            allow_keyboard: true,
        }
    }
}

pub fn note_inject_result(ok: bool) -> bool {
    if ok {
        INJECT_FAILS.store(0, Ordering::SeqCst);
        return false;
    }
    let fails = INJECT_FAILS.fetch_add(1, Ordering::SeqCst) + 1;
    fails >= INJECT_FAIL_RELEASE_AT
}

pub fn inject_fail_count() -> u32 {
    INJECT_FAILS.load(Ordering::SeqCst)
}

#[cfg(test)]
pub fn reset_inject_fails() {
    INJECT_FAILS.store(0, Ordering::SeqCst);
}

pub fn should_forward(
    enabled: bool,
    mode: ShareMode,
    fullscreen_paused: bool,
    foreground_blocked: bool,
) -> bool {
    enabled && mode == ShareMode::Server && !fullscreen_paused && !foreground_blocked
}

pub fn can_enter_peer(peer_mode: &str, mouse_enabled: bool, keyboard_enabled: bool) -> bool {
    if ShareMode::parse(peer_mode) == Some(ShareMode::Server) {
        return false;
    }
    mouse_enabled || keyboard_enabled
}

pub fn client_ownership(
    state: &ShareState,
    enter_fresh: bool,
    leave_pending: bool,
) -> crate::share::state::ClientOwnership {
    let held = state
        .lock()
        .ok()
        .and_then(|inner| inner.active_peer.clone().or_else(|| inner.controlled_by.clone()));
    crate::share::state::client_phase_for(held.as_deref(), enter_fresh, leave_pending)
}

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

pub fn peer_at_edge(layout: &HashMap<String, PeerEdge>, edge: PeerEdge) -> Option<String> {
    layout
        .iter()
        .find_map(|(id, pos)| (*pos == edge).then(|| id.clone()))
}

pub fn inject_event_with_opts(ev: &InputEvent, swap_ctrl_cmd: bool) -> Result<(), StableError> {
    #[cfg(windows)]
    {
        inject_win::inject(ev, swap_ctrl_cmd)
    }
    #[cfg(target_os = "macos")]
    {
        inject_mac::inject(ev, swap_ctrl_cmd)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (ev, swap_ctrl_cmd);
        Ok(())
    }
}

pub fn inject_event(ev: &InputEvent) -> Result<(), StableError> {
    inject_event_with_opts(ev, false)
}

pub fn is_modifier_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0 | 0xA1 | 0xA2 | 0xA3 | 0xA4 | 0xA5
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HeldInputs {
    modifiers: Vec<u16>,
    hids: Vec<u16>,
    buttons: Vec<MouseButton>,
}

impl HeldInputs {
    fn note_key(&mut self, vk: u16, hid: u16, down: bool) {
        if hid != 0 && crate::share::keys::is_hid_modifier(hid) {
            if down {
                if !self.hids.contains(&hid) {
                    self.hids.push(hid);
                }
            } else {
                self.hids.retain(|h| *h != hid);
            }
            return;
        }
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

    fn drain(&mut self) -> (Vec<u16>, Vec<u16>, Vec<MouseButton>) {
        (
            std::mem::take(&mut self.modifiers),
            std::mem::take(&mut self.hids),
            std::mem::take(&mut self.buttons),
        )
    }
}

static HELD_INPUTS: std::sync::Mutex<HeldInputs> = std::sync::Mutex::new(HeldInputs {
    modifiers: Vec::new(),
    hids: Vec::new(),
    buttons: Vec::new(),
});

pub(crate) fn note_key_edge(vk: u16, hid: u16, down: bool) {
    if let Ok(mut held) = HELD_INPUTS.lock() {
        held.note_key(vk, hid, down);
    }
}

pub(crate) fn note_button_edge(button: MouseButton, down: bool) {
    if let Ok(mut held) = HELD_INPUTS.lock() {
        held.note_button(button, down);
    }
}

pub fn release_stuck_inputs() -> usize {
    let (modifiers, hids, buttons) = HELD_INPUTS
        .lock()
        .map(|mut held| held.drain())
        .unwrap_or_default();
    let total = modifiers.len() + hids.len() + buttons.len();
    if total == 0 {
        return 0;
    }
    for hid in hids {
        let _ = inject_event(&InputEvent::KeyUp {
            keycode: 0,
            text: String::new(),
            hid,
            scancode: 0,
            extended: false,
        });
    }
    for vk in modifiers {
        let _ = inject_event(&InputEvent::KeyUp {
            keycode: vk,
            text: String::new(),
            hid: 0,
            scancode: 0,
            extended: false,
        });
    }
    for button in buttons {
        let _ = inject_event(&InputEvent::MouseUp { button });
    }
    eprintln!("[share] released {total} stuck injected inputs at session exit");
    total
}

pub fn apply_remote_event(
    state: &ShareState,
    ev: InputEvent,
    claimed_fp: &str,
) -> Result<(), StableError> {
    if matches!(ev, InputEvent::Leave { .. }) {
        let leaving = state
            .lock()
            .ok()
            .and_then(|inner| {
                inner
                    .trusted_peers
                    .iter()
                    .find(|p| p.fingerprint == claimed_fp || p.id == claimed_fp)
                    .map(|p| p.id.clone())
            })
            .unwrap_or_else(|| claimed_fp.to_string());
        let now = crate::share::net::now_ms();
        if let Ok(mut inner) = state.lock() {
            inner.note_ownership_leave(&leaving, now);
            inner.uipi_blocked = false;
        }
        set_uipi_blocked(false);
        set_entered_edge(None);
        eprintln!("[share] leave controller={leaving} reason=leave-apply");
        crate::share::capture::force_release_all();
        crate::share::forward::release_clip();
        crate::share::capture::reset_motion();
        release_stuck_inputs();
        return Ok(());
    }
    let (client, swap_ctrl_cmd, allow_mouse, allow_keyboard) = state
        .lock()
        .map(|inner| {
            (
                inner.mode == ShareMode::Client,
                inner.conditions.swap_ctrl_cmd,
                inner.conditions.allow_mouse,
                inner.conditions.allow_keyboard,
            )
        })
        .unwrap_or((false, false, true, true));
    if !client {
        return Ok(());
    }
    match ev {
        InputEvent::Enter { peer, edge } => {
            if !allow_mouse && !allow_keyboard {
                eprintln!("[share] ignore Enter from {peer}: client disallows mouse and keyboard");
                return Ok(());
            }
            if let Ok(mut inner) = state.lock() {
                let controller = inner
                    .trusted_peers
                    .iter()
                    .find(|p| p.fingerprint == claimed_fp || p.id == claimed_fp)
                    .map(|p| p.id.clone())
                    .unwrap_or_else(|| claimed_fp.to_string());
                let current = inner
                    .active_peer
                    .clone()
                    .or_else(|| inner.controlled_by.clone());
                if !crate::share::state::accept_inbound_enter(current.as_deref(), &controller) {
                    eprintln!("[share] ignore Enter from {peer}: cursor already held");
                } else {
                    inner.active_peer = Some(controller.clone());
                    inner.controlled_by = Some(controller.clone());
                    inner.uipi_blocked = false;
                    set_uipi_blocked(false);
                    set_entered_edge(edge);
                    if let Some(e) = edge {
                        platform::warp_cursor_to_entry_edge(e);
                    }
                    crate::share::capture::set_controlled(true);
                    eprintln!("[share] connected now controller={controller} edge={edge:?} reason=enter-apply");
                }
            }
            Ok(())
        }
        _ => {
            if !client_injects(&ev) {
                return Ok(());
            }
            let is_mouse = matches!(
                ev,
                InputEvent::MouseRel { .. }
                    | InputEvent::MouseDown { .. }
                    | InputEvent::MouseUp { .. }
                    | InputEvent::Wheel { .. }
            );
            let is_key = matches!(ev, InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. });
            if (is_mouse && !allow_mouse) || (is_key && !allow_keyboard) {
                return Ok(());
            }
            let rel_delta = match &ev {
                InputEvent::MouseRel { dx, dy } => Some((*dx, *dy)),
                _ => None,
            };
            match inject_event_with_opts(&ev, swap_ctrl_cmd) {
                Ok(()) => {
                    note_inject_result(true);
                    if let Ok(mut inner) = state.lock() {
                        inner.uipi_blocked = is_uipi_blocked();
                    }
                    if let Some((dx, dy)) = rel_delta {
                        check_client_return_edge(state, dx, dy);
                    }
                    Ok(())
                }
                Err(e) => {
                    eprintln!("[share] inject failed ({e})");
                    let uipi = is_uipi_blocked();
                    if let Ok(mut inner) = state.lock() {
                        inner.uipi_blocked = uipi;
                    }
                    // Don't drop control immediately on UIPI (just surface warning);
                    // drop only on persistent device/channel inject failures.
                    if !uipi && note_inject_result(false) {
                        eprintln!("[share] inject failing repeatedly: auto-releasing control");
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
                        release_stuck_inputs();
                    }
                    Ok(())
                }
            }
        }
    }
}

fn check_client_return_edge(state: &ShareState, dx: i32, dy: i32) {
    let Some(entered) = PeerEdge::from_code(ENTERED_EDGE.load(Ordering::Relaxed)) else {
        return;
    };
    let return_edge = entered.opposite();
    let push = platform::outward_push_on_edge(return_edge, dx, dy);
    if push == 0 {
        return;
    }
    let Some((cx, cy)) = platform::current_cursor_pos() else {
        return;
    };
    let mons = platform::cached_monitors();
    if platform::outer_edge_at(cx, cy, &mons) == Some(return_edge) {
        let acc = RETURN_PUSH_ACCUM.fetch_add(push, Ordering::SeqCst) + push;
        if acc >= RETURN_EDGE_PUSH_PX {
            set_entered_edge(None);
            CLIENT_EDGE_LEAVE_REQUESTED.store(true, Ordering::SeqCst);
            if let Ok(mut inner) = state.lock() {
                let held = inner
                    .active_peer
                    .clone()
                    .or_else(|| inner.controlled_by.clone())
                    .unwrap_or_default();
                if held.is_empty() {
                    inner.force_reset_ownership();
                } else {
                    inner.note_ownership_leave(&held, crate::share::net::now_ms());
                }
            }
            crate::share::capture::force_release_all();
            crate::share::forward::release_clip();
            crate::share::capture::reset_motion();
            release_stuck_inputs();
            eprintln!("[share] client return edge {return_edge:?} triggered Leave");
        }
    } else {
        RETURN_PUSH_ACCUM.store(0, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextKeyOp {
    PressChar(char),
    ReleaseChar(char),
    TypeText,
    MissingKey,
    OrphanRelease,
}

#[allow(dead_code)]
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

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
