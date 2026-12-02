//! macOS native input capture via CoreGraphics `CGEventTapCreate` on a
//! dedicated `CFRunLoop` thread, with `AXIsProcessTrusted` permission reporting,
//! `CGAssociateMouseAndMouseCursorPosition(false)` + `CGDisplayHideCursor` while
//! AWAY, `kCGEventFlagsChanged` modifier edge diffing, and `0x5056_5348`
//! injected-event passthrough.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{
    SharePermissions, AWAY, AWAY_RELEASE_REQUESTED, CONTROLLED, LOCK_VK, PTT_HELD, PTT_HID,
    RAW_DX, RAW_DY, RELEASE_REQUESTED,
};
use crate::error::{codes, StableError};
use crate::share::input::{InputEvent, MouseButton};

pub const INJECT_USER_DATA: i64 = 0x5056_5348;

static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
static RUNLOOP_PTR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static TAP_PTR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static PREV_FLAGS: AtomicU64 = AtomicU64::new(0);

pub fn is_active() -> bool {
    HOOK_ACTIVE.load(Ordering::SeqCst)
}

type CGEventRef = *mut c_void;
type CGEventTapProxy = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;
type CFAllocatorRef = *const c_void;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const K_CG_SCROLL_WHEEL_DELTA_AXIS1: u32 = 11;
const K_CG_SCROLL_WHEEL_DELTA_AXIS2: u32 = 12;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(CGEventTapProxy, u32, CGEventRef, *mut c_void) -> CGEventRef,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGMainDisplayID() -> u32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: CFAllocatorRef,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRelease(cf: *const c_void);
}

pub fn check_permissions(uipi_blocked: bool) -> SharePermissions {
    let ax = unsafe { AXIsProcessTrusted() };
    let sr = unsafe { CGPreflightScreenCaptureAccess() };
    SharePermissions {
        accessibility_granted: ax,
        screen_recording_granted: sr,
        uipi_blocked,
        platform: "macos",
    }
}

pub fn set_cursor_dissociated(away: bool) {
    unsafe {
        let _ = CGAssociateMouseAndMouseCursorPosition(!away);
        let disp = CGMainDisplayID();
        if away {
            let _ = CGDisplayHideCursor(disp);
        } else {
            let _ = CGDisplayShowCursor(disp);
        }
    }
}

pub fn ensure_started() -> Result<(), StableError> {
    if HOOK_ACTIVE.load(Ordering::SeqCst) {
        return Ok(());
    }
    if !unsafe { AXIsProcessTrusted() } {
        return Err(StableError::new(
            codes::INTERNAL,
            "share capture: macOS Accessibility permission required (System Settings -> Privacy & Security -> Accessibility)",
        ));
    }
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    HOOK_ACTIVE.store(true, Ordering::SeqCst);
    std::thread::spawn(move || unsafe {
        let mask: u64 = (1 << K_CG_EVENT_LEFT_MOUSE_DOWN)
            | (1 << K_CG_EVENT_LEFT_MOUSE_UP)
            | (1 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
            | (1 << K_CG_EVENT_RIGHT_MOUSE_UP)
            | (1 << K_CG_EVENT_MOUSE_MOVED)
            | (1 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
            | (1 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
            | (1 << K_CG_EVENT_KEY_DOWN)
            | (1 << K_CG_EVENT_KEY_UP)
            | (1 << K_CG_EVENT_FLAGS_CHANGED)
            | (1 << K_CG_EVENT_SCROLL_WHEEL)
            | (1 << K_CG_EVENT_OTHER_MOUSE_DOWN)
            | (1 << K_CG_EVENT_OTHER_MOUSE_UP)
            | (1 << K_CG_EVENT_OTHER_MOUSE_DRAGGED);
        let tap = CGEventTapCreate(
            K_CG_SESSION_EVENT_TAP,
            K_CG_HEAD_INSERT_EVENT_TAP,
            K_CG_EVENT_TAP_OPTION_DEFAULT,
            mask,
            event_tap_cb,
            std::ptr::null_mut(),
        );
        if tap.is_null() {
            let _ = ready_tx.send(Err("share capture: CGEventTapCreate failed".to_string()));
            return;
        }
        let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
        if source.is_null() {
            CFMachPortInvalidate(tap);
            CFRelease(tap);
            let _ = ready_tx.send(Err("share capture: CFMachPortCreateRunLoopSource failed".to_string()));
            return;
        }
        let rl = CFRunLoopGetCurrent();
        RUNLOOP_PTR.store(rl as usize, Ordering::SeqCst);
        TAP_PTR.store(tap as usize, Ordering::SeqCst);
        CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
        CGEventTapEnable(tap, true);
        let _ = ready_tx.send(Ok(()));
        CFRunLoopRun();
        CFMachPortInvalidate(tap);
        CFRelease(source);
        CFRelease(tap);
        RUNLOOP_PTR.store(0, Ordering::SeqCst);
        TAP_PTR.store(0, Ordering::SeqCst);
    });
    match ready_rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(msg)) => {
            HOOK_ACTIVE.store(false, Ordering::SeqCst);
            Err(StableError::new(codes::INTERNAL, msg))
        }
        Err(_) => {
            HOOK_ACTIVE.store(false, Ordering::SeqCst);
            Err(StableError::new(
                codes::INTERNAL,
                "share capture: macOS event tap startup timed out",
            ))
        }
    }
}

pub fn stop() {
    HOOK_ACTIVE.store(false, Ordering::SeqCst);
    set_cursor_dissociated(false);
    let rl = RUNLOOP_PTR.swap(0, Ordering::SeqCst);
    if rl != 0 {
        unsafe { CFRunLoopStop(rl as CFRunLoopRef) };
    }
}

fn emit(ev: InputEvent) {
    super::push_captured_event(ev);
}

extern "C" fn event_tap_cb(
    _proxy: CGEventTapProxy,
    kind: u32,
    event: CGEventRef,
    _user: *mut c_void,
) -> CGEventRef {
    unsafe {
        if kind == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT || kind == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT {
            let tap = TAP_PTR.load(Ordering::SeqCst);
            if tap != 0 && HOOK_ACTIVE.load(Ordering::SeqCst) {
                CGEventTapEnable(tap as CFMachPortRef, true);
            }
            return event;
        }
        if CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA) == INJECT_USER_DATA {
            return event;
        }
        let controlled = CONTROLLED.load(Ordering::SeqCst);
        let away = AWAY.load(Ordering::SeqCst);
        if !controlled && !away {
            return event;
        }
        if controlled {
            if kind == K_CG_EVENT_KEY_DOWN {
                let cg_code = CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
                let hid = crate::share::keys::hid_from_mac(cg_code);
                let lock = LOCK_VK.load(Ordering::SeqCst);
                if lock != 0 && u32::from(hid) == lock {
                    RELEASE_REQUESTED.store(true, Ordering::SeqCst);
                    return std::ptr::null_mut();
                }
            }
            return event;
        }
        // AWAY: forward everything and swallow local delivery.
        match kind {
            K_CG_EVENT_MOUSE_MOVED
            | K_CG_EVENT_LEFT_MOUSE_DRAGGED
            | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
            | K_CG_EVENT_OTHER_MOUSE_DRAGGED => {
                let dx = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) as i32;
                let dy = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) as i32;
                if dx != 0 {
                    RAW_DX.fetch_add(dx, Ordering::SeqCst);
                }
                if dy != 0 {
                    RAW_DY.fetch_add(dy, Ordering::SeqCst);
                }
            }
            K_CG_EVENT_LEFT_MOUSE_DOWN => emit(InputEvent::MouseDown { button: MouseButton::Left }),
            K_CG_EVENT_LEFT_MOUSE_UP => emit(InputEvent::MouseUp { button: MouseButton::Left }),
            K_CG_EVENT_RIGHT_MOUSE_DOWN => emit(InputEvent::MouseDown { button: MouseButton::Right }),
            K_CG_EVENT_RIGHT_MOUSE_UP => emit(InputEvent::MouseUp { button: MouseButton::Right }),
            K_CG_EVENT_OTHER_MOUSE_DOWN | K_CG_EVENT_OTHER_MOUSE_UP => {
                let btn_num = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER);
                let button = match btn_num {
                    2 => Some(MouseButton::Middle),
                    3 => Some(MouseButton::Back),
                    4 => Some(MouseButton::Forward),
                    _ => None,
                };
                if let Some(button) = button {
                    let ev = if kind == K_CG_EVENT_OTHER_MOUSE_DOWN {
                        InputEvent::MouseDown { button }
                    } else {
                        InputEvent::MouseUp { button }
                    };
                    emit(ev);
                }
            }
            K_CG_EVENT_SCROLL_WHEEL => {
                let dy = CGEventGetIntegerValueField(event, K_CG_SCROLL_WHEEL_DELTA_AXIS1) as i32;
                let dx = CGEventGetIntegerValueField(event, K_CG_SCROLL_WHEEL_DELTA_AXIS2) as i32;
                if dx != 0 || dy != 0 {
                    emit(InputEvent::Wheel { dx, dy });
                }
            }
            K_CG_EVENT_KEY_DOWN | K_CG_EVENT_KEY_UP => {
                let cg_code = CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
                let hid = crate::share::keys::hid_from_mac(cg_code);
                let down = kind == K_CG_EVENT_KEY_DOWN;
                let flags = CGEventGetFlags(event);
                let ctrl = (flags & (1 << 18)) != 0;
                let alt = (flags & (1 << 19)) != 0;
                let cmd = (flags & (1 << 20)) != 0;
                if down && hid == 0x13 && ((ctrl && alt) || (cmd && alt)) {
                    AWAY_RELEASE_REQUESTED.store(true, Ordering::SeqCst);
                    return std::ptr::null_mut();
                }
                let ptt_hid = PTT_HID.load(Ordering::SeqCst);
                if ptt_hid != 0 && hid == ptt_hid {
                    PTT_HELD.store(down, Ordering::SeqCst);
                }
                let ev = if down {
                    InputEvent::KeyDown { keycode: cg_code, text: String::new(), hid, scancode: cg_code, extended: false }
                } else {
                    InputEvent::KeyUp { keycode: cg_code, text: String::new(), hid, scancode: cg_code, extended: false }
                };
                emit(ev);
            }
            K_CG_EVENT_FLAGS_CHANGED => {
                let flags = CGEventGetFlags(event);
                let prev = PREV_FLAGS.swap(flags, Ordering::SeqCst);
                let cg_code = CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
                let hid = crate::share::keys::hid_from_mac(cg_code);
                let bit = match hid {
                    0xE1 | 0xE5 => 1u64 << 17, // Shift
                    0xE0 | 0xE4 => 1u64 << 18, // Control
                    0xE2 | 0xE6 => 1u64 << 19, // Option/Alt
                    0xE3 | 0xE7 => 1u64 << 20, // Command
                    0x39 => 1u64 << 16,        // CapsLock
                    _ => 0,
                };
                if bit != 0 && ((flags ^ prev) & bit) != 0 {
                    let down = (flags & bit) != 0;
                    let ev = if down {
                        InputEvent::KeyDown { keycode: cg_code, text: String::new(), hid, scancode: cg_code, extended: false }
                    } else {
                        InputEvent::KeyUp { keycode: cg_code, text: String::new(), hid, scancode: cg_code, extended: false }
                    };
                    emit(ev);
                }
            }
            _ => {}
        }
        std::ptr::null_mut()
    }
}
