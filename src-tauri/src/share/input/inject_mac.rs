//! Persistent macOS CoreGraphics (`CGEventSource` + `CGEventPost`) injector.
//! Stamps `kCGEventSourceUserData = 0x5056_5348` so our capture tap never
//! re-captures or swallows our own injected events.

use std::ffi::c_void;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Mutex, OnceLock};

use super::{note_button_edge, note_key_edge, InputEvent, MouseButton};
use crate::error::{codes, StableError};

const INJECT_USER_DATA: i64 = 0x5056_5348;

const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
const K_CG_HID_EVENT_TAP: u32 = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;

const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
const K_CG_SCROLL_EVENT_UNIT_LINE: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

type CGEventSourceRef = *mut c_void;
type CGEventRef = *mut c_void;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
    ) -> CGEventRef;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGGetActiveDisplayList(max_displays: u32, active: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
}

struct InjectMsg {
    ev: InputEvent,
    swap_ctrl_cmd: bool,
}

static INJECTOR_TX: OnceLock<Mutex<Option<SyncSender<InjectMsg>>>> = OnceLock::new();

struct MacInjectState {
    source: CGEventSourceRef,
    left_down: bool,
    mod_flags: u64,
}

impl MacInjectState {
    fn new() -> Result<Self, String> {
        let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE) };
        if source.is_null() {
            return Err("CGEventSourceCreate failed".to_string());
        }
        Ok(Self {
            source,
            left_down: false,
            mod_flags: 0,
        })
    }

    fn current_cursor(&self) -> CGPoint {
        unsafe {
            let ev = CGEventCreate(self.source);
            if ev.is_null() {
                return CGPoint { x: 100.0, y: 100.0 };
            }
            let pt = CGEventGetLocation(ev);
            CFRelease(ev);
            pt
        }
    }

    fn clamp_to_displays(&self, pt: CGPoint) -> CGPoint {
        unsafe {
            let mut ids = [0u32; 16];
            let mut count = 0u32;
            if CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count) != 0 || count == 0 {
                return pt;
            }
            let mut best = pt;
            let mut best_dist = f64::MAX;
            for &id in &ids[..count as usize] {
                let b = CGDisplayBounds(id);
                let cx = pt.x.clamp(b.origin.x, b.origin.x + (b.size.width - 1.0).max(0.0));
                let cy = pt.y.clamp(b.origin.y, b.origin.y + (b.size.height - 1.0).max(0.0));
                let d = (pt.x - cx).powi(2) + (pt.y - cy).powi(2);
                if d < best_dist {
                    best_dist = d;
                    best = CGPoint { x: cx, y: cy };
                }
            }
            best
        }
    }

    fn post(&self, ev: CGEventRef) {
        if ev.is_null() {
            return;
        }
        unsafe {
            CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, INJECT_USER_DATA);
            CGEventPost(K_CG_HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
    }

    fn apply(&mut self, ev: &InputEvent, swap_ctrl_cmd: bool) -> Result<(), String> {
        match ev {
            InputEvent::MouseRel { dx, dy } => {
                let cur = self.current_cursor();
                let next = self.clamp_to_displays(CGPoint {
                    x: cur.x + (*dx as f64),
                    y: cur.y + (*dy as f64),
                });
                let kind = if self.left_down {
                    K_CG_EVENT_LEFT_MOUSE_DRAGGED
                } else {
                    K_CG_EVENT_MOUSE_MOVED
                };
                unsafe {
                    let cev = CGEventCreateMouseEvent(self.source, kind, next, 0);
                    if !cev.is_null() {
                        CGEventSetIntegerValueField(cev, K_CG_MOUSE_EVENT_DELTA_X, i64::from(*dx));
                        CGEventSetIntegerValueField(cev, K_CG_MOUSE_EVENT_DELTA_Y, i64::from(*dy));
                        self.post(cev);
                    }
                }
                Ok(())
            }
            InputEvent::MouseDown { button } | InputEvent::MouseUp { button } => {
                let down = matches!(ev, InputEvent::MouseDown { .. });
                if *button == MouseButton::Left {
                    self.left_down = down;
                }
                let cur = self.current_cursor();
                let (kind, btn_num) = match (button, down) {
                    (MouseButton::Left, true) => (K_CG_EVENT_LEFT_MOUSE_DOWN, 0),
                    (MouseButton::Left, false) => (K_CG_EVENT_LEFT_MOUSE_UP, 0),
                    (MouseButton::Right, true) => (K_CG_EVENT_RIGHT_MOUSE_DOWN, 1),
                    (MouseButton::Right, false) => (K_CG_EVENT_RIGHT_MOUSE_UP, 1),
                    (MouseButton::Middle, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 2),
                    (MouseButton::Middle, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 2),
                    (MouseButton::Back, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 3),
                    (MouseButton::Back, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 3),
                    (MouseButton::Forward, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 4),
                    (MouseButton::Forward, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 4),
                };
                let cev = unsafe { CGEventCreateMouseEvent(self.source, kind, cur, btn_num) };
                self.post(cev);
                note_button_edge(*button, down);
                Ok(())
            }
            InputEvent::Wheel { dx, dy } => {
                let cev = unsafe {
                    CGEventCreateScrollWheelEvent(
                        self.source,
                        K_CG_SCROLL_EVENT_UNIT_LINE,
                        2,
                        *dy,
                        *dx,
                    )
                };
                self.post(cev);
                Ok(())
            }
            InputEvent::KeyDown { keycode, hid, .. } | InputEvent::KeyUp { keycode, hid, .. } => {
                let down = matches!(ev, InputEvent::KeyDown { .. });
                let mapped_hid = if *hid != 0 {
                    crate::share::keys::map_hid_modifiers(*hid, swap_ctrl_cmd)
                } else {
                    0
                };
                let mac_code = if mapped_hid != 0 {
                    crate::share::keys::mac_from_hid(mapped_hid).unwrap_or(*keycode)
                } else {
                    *keycode
                };
                let bit = match mapped_hid {
                    0xE1 | 0xE5 => 1u64 << 17,
                    0xE0 | 0xE4 => 1u64 << 18,
                    0xE2 | 0xE6 => 1u64 << 19,
                    0xE3 | 0xE7 => 1u64 << 20,
                    _ => 0,
                };
                if bit != 0 {
                    if down {
                        self.mod_flags |= bit;
                    } else {
                        self.mod_flags &= !bit;
                    }
                }
                unsafe {
                    let cev = CGEventCreateKeyboardEvent(self.source, mac_code, down);
                    if !cev.is_null() {
                        CGEventSetFlags(cev, self.mod_flags);
                        self.post(cev);
                    }
                }
                note_key_edge(*keycode, mapped_hid, down);
                Ok(())
            }
            InputEvent::MouseMove { .. } | InputEvent::Enter { .. } | InputEvent::Leave { .. } => {
                Ok(())
            }
        }
    }
}

fn ensure_injector_tx() -> Result<SyncSender<InjectMsg>, StableError> {
    let slot = INJECTOR_TX.get_or_init(|| Mutex::new(None));
    let mut guard = slot
        .lock()
        .map_err(|_| StableError::new(codes::INTERNAL, "mac injector lock poisoned"))?;
    if let Some(tx) = guard.as_ref() {
        return Ok(tx.clone());
    }
    let (tx, rx) = sync_channel::<InjectMsg>(512);
    std::thread::Builder::new()
        .name("vault-share-mac-inject".into())
        .spawn(move || {
            let mut st = match MacInjectState::new() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[share] {e}");
                    return;
                }
            };
            let mut batch: Vec<InjectMsg> = Vec::with_capacity(32);
            while let Ok(first) = rx.recv() {
                batch.clear();
                batch.push(first);
                while batch.len() < 32 {
                    match rx.try_recv() {
                        Ok(next) => batch.push(next),
                        Err(_) => break,
                    }
                }
                let mut i = 0;
                while i < batch.len() {
                    if let InputEvent::MouseRel { dx, dy } = batch[i].ev {
                        let mut sum_dx = dx;
                        let mut sum_dy = dy;
                        let swap = batch[i].swap_ctrl_cmd;
                        i += 1;
                        while i < batch.len() {
                            if let InputEvent::MouseRel { dx: ndx, dy: ndy } = batch[i].ev {
                                sum_dx = sum_dx.saturating_add(ndx);
                                sum_dy = sum_dy.saturating_add(ndy);
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        if sum_dx != 0 || sum_dy != 0 {
                            let _ = st.apply(
                                &InputEvent::MouseRel {
                                    dx: sum_dx,
                                    dy: sum_dy,
                                },
                                swap,
                            );
                        }
                    } else {
                        let msg = &batch[i];
                        let _ = st.apply(&msg.ev, msg.swap_ctrl_cmd);
                        i += 1;
                    }
                }
            }
        })
        .map_err(|e| StableError::new(codes::INTERNAL, format!("mac injector thread: {e}")))?;
    *guard = Some(tx.clone());
    Ok(tx)
}

pub fn inject(ev: &InputEvent, swap_ctrl_cmd: bool) -> Result<(), StableError> {
    let tx = ensure_injector_tx()?;
    if tx
        .try_send(InjectMsg {
            ev: ev.clone(),
            swap_ctrl_cmd,
        })
        .is_err()
        && !matches!(ev, InputEvent::MouseRel { .. })
    {
        return Err(StableError::new(codes::INTERNAL, "share inject queue full"));
    }
    Ok(())
}
