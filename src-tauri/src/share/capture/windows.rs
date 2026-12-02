//! Windows native input capture:
//! - Raw Input (`WM_INPUT` with `RIDEV_INPUTSINK` on a hidden `HWND_MESSAGE` window)
//!   provides true unclamped relative hardware mouse deltas (`lLastX`/`lLastY`)
//!   while AWAY, completely avoiding ClipCursor/SetCursorPos clamping bugs.
//! - `WH_MOUSE_LL` & `WH_KEYBOARD_LL` on the SAME message-pump thread suppress local
//!   delivery when `AWAY` or `CONTROLLED`, capture wheel ticks cleanly from
//!   `info.mouseData >> 16` with fractional accumulation, capture scan codes +
//!   `LLKHF_EXTENDED` for HID mapping, and handle Esc/hotkey release.
//! - Cleanly unhooks and exits on `stop()` (`PostThreadMessageW(WM_QUIT)`).

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostThreadMessageW, RegisterClassW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    HC_ACTION, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSLLHOOKSTRUCT, MSG,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW,
};

use super::{
    client_key_disposition, is_away_release_combo, key_injected, mouse_injected, xbutton_button,
    KeyDisposition, AWAY, AWAY_RELEASE_REQUESTED, CONTROLLED, LOCK_VK, PTT_HELD, PTT_HID,
    RAW_DX, RAW_DY, RELEASE_REQUESTED,
};
use crate::error::{codes, StableError};
use crate::share::input::{InputEvent, MouseButton};

static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static WHEEL_REM_X: AtomicI32 = AtomicI32::new(0);
static WHEEL_REM_Y: AtomicI32 = AtomicI32::new(0);

// Store raw HHOOK pointer values cleanly on 64-bit too.
static MOUSE_HOOK_VAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static KEY_HOOK_VAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn is_active() -> bool {
    HOOK_ACTIVE.load(Ordering::SeqCst)
}

pub fn reset_wheel_accum() {
    WHEEL_REM_X.store(0, Ordering::SeqCst);
    WHEEL_REM_Y.store(0, Ordering::SeqCst);
}

pub fn ensure_started() -> Result<(), StableError> {
    if HOOK_ACTIVE.load(Ordering::SeqCst) {
        return Ok(());
    }
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    HOOK_ACTIVE.store(true, Ordering::SeqCst);
    std::thread::spawn(move || unsafe {
        run_hook_thread(ready_tx);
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
                "share capture: hook thread startup timed out",
            ))
        }
    }
}

pub fn stop() {
    HOOK_ACTIVE.store(false, Ordering::SeqCst);
    let tid = HOOK_THREAD_ID.swap(0, Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe fn run_hook_thread(ready_tx: std::sync::mpsc::Sender<Result<(), String>>) {
    let tid = windows::Win32::System::Threading::GetCurrentThreadId();
    HOOK_THREAD_ID.store(tid, Ordering::SeqCst);
    let module = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();

    let cls = WNDCLASSW {
        lpfnWndProc: Some(raw_wnd_proc),
        hInstance: module.into(),
        lpszClassName: w!("VaultShareRawInputWnd"),
        ..Default::default()
    };
    let _ = RegisterClassW(&cls);
    let hwnd = CreateWindowExW(
        Default::default(),
        w!("VaultShareRawInputWnd"),
        w!("VaultShareRawInput"),
        Default::default(),
        0,
        0,
        0,
        0,
        HWND_MESSAGE,
        None,
        module,
        None,
    )
    .unwrap_or_default();

    if !hwnd.is_invalid() {
        let rid = [RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        }];
        if let Err(e) = RegisterRawInputDevices(&rid, std::mem::size_of::<RAWINPUTDEVICE>() as u32) {
            eprintln!("[share] raw input register failed (falling back): {e}");
        }
    }

    let mouse_hook = match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) {
        Ok(h) => {
            MOUSE_HOOK_VAL.store(h.0 as usize, Ordering::SeqCst);
            h
        }
        Err(e) => {
            let _ = ready_tx.send(Err(format!("mouse hook install failed: {e}")));
            if !hwnd.is_invalid() {
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
    };
    let key_hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) {
        Ok(h) => {
            KEY_HOOK_VAL.store(h.0 as usize, Ordering::SeqCst);
            h
        }
        Err(e) => {
            let _ = UnhookWindowsHookEx(mouse_hook);
            MOUSE_HOOK_VAL.store(0, Ordering::SeqCst);
            let _ = ready_tx.send(Err(format!("keyboard hook install failed: {e}")));
            if !hwnd.is_invalid() {
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
    };

    let _ = ready_tx.send(Ok(()));

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
        if !HOOK_ACTIVE.load(Ordering::SeqCst) {
            break;
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    let _ = UnhookWindowsHookEx(mouse_hook);
    let _ = UnhookWindowsHookEx(key_hook);
    MOUSE_HOOK_VAL.store(0, Ordering::SeqCst);
    KEY_HOOK_VAL.store(0, Ordering::SeqCst);
    if !hwnd.is_invalid() {
        let _ = DestroyWindow(hwnd);
    }
    HOOK_THREAD_ID.store(0, Ordering::SeqCst);
}

unsafe extern "system" fn raw_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT && AWAY.load(Ordering::SeqCst) && !CONTROLLED.load(Ordering::SeqCst) {
        let mut size = 0u32;
        let hdr_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        if GetRawInputData(
            HRAWINPUT(l.0 as *mut _),
            RID_INPUT,
            None,
            &mut size,
            hdr_size,
        ) == 0
            && size > 0
            && size <= 1024
        {
            let mut buf = [0u8; 1024];
            if GetRawInputData(
                HRAWINPUT(l.0 as *mut _),
                RID_INPUT,
                Some(buf.as_mut_ptr() as *mut _),
                &mut size,
                hdr_size,
            ) != u32::MAX
            {
                let raw = &*(buf.as_ptr() as *const RAWINPUT);
                if raw.header.dwType == RIM_TYPEMOUSE.0 {
                    let mouse = &raw.data.mouse;
                    if (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0) == 0
                        && (mouse.lLastX != 0 || mouse.lLastY != 0)
                    {
                        let _ = RAW_DX.try_update(Ordering::SeqCst, Ordering::SeqCst, |c| {
                            Some(c.saturating_add(mouse.lLastX))
                        });
                        let _ = RAW_DY.try_update(Ordering::SeqCst, Ordering::SeqCst, |c| {
                            Some(c.saturating_add(mouse.lLastY))
                        });
                    }
                }
            }
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, w, l)
}

fn emit(ev: InputEvent) {
    super::push_captured_event(ev);
}

fn wheel_ticks(raw_delta: i32, accum: &AtomicI32) -> i32 {
    let total = accum.load(Ordering::SeqCst).saturating_add(raw_delta);
    let ticks = total / 120;
    accum.store(total % 120, Ordering::SeqCst);
    ticks
}

unsafe extern "system" fn mouse_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let away = AWAY.load(Ordering::SeqCst);
        // Only swallow & forward local mouse events while Server cursor is AWAY;
        // Client's own local mouse stays live while CONTROLLED.
        if !away {
            let raw = MOUSE_HOOK_VAL.load(Ordering::SeqCst);
            return CallNextHookEx(HHOOK(raw as *mut _), code, w, l);
        }
        let info = &*(l.0 as *const MSLLHOOKSTRUCT);
        let injected = mouse_injected(info.flags);
        if away && !injected {
            let click = |down: bool, button: MouseButton| {
                if down {
                    InputEvent::MouseDown { button }
                } else {
                    InputEvent::MouseUp { button }
                }
            };
            let raw_wheel = ((info.mouseData >> 16) as u16) as i16 as i32;
            let ev = match w.0 as u32 {
                WM_LBUTTONDOWN => Some(click(true, MouseButton::Left)),
                WM_LBUTTONUP => Some(click(false, MouseButton::Left)),
                WM_RBUTTONDOWN => Some(click(true, MouseButton::Right)),
                WM_RBUTTONUP => Some(click(false, MouseButton::Right)),
                WM_MBUTTONDOWN => Some(click(true, MouseButton::Middle)),
                WM_MBUTTONUP => Some(click(false, MouseButton::Middle)),
                WM_MOUSEWHEEL => {
                    let dy = wheel_ticks(raw_wheel, &WHEEL_REM_Y);
                    (dy != 0).then_some(InputEvent::Wheel { dx: 0, dy })
                }
                WM_MOUSEHWHEEL => {
                    let dx = wheel_ticks(raw_wheel, &WHEEL_REM_X);
                    (dx != 0).then_some(InputEvent::Wheel { dx, dy: 0 })
                }
                x if x == WM_XBUTTONDOWN || x == WM_XBUTTONUP => {
                    xbutton_button(((info.mouseData >> 16) & 0xFFFF) as u16)
                        .map(|button| click(x == WM_XBUTTONDOWN, button))
                }
                _ => None,
            };
            if let Some(ev) = ev {
                emit(ev);
            }
            return LRESULT(1);
        }
    }
    let raw = MOUSE_HOOK_VAL.load(Ordering::SeqCst);
    CallNextHookEx(HHOOK(raw as *mut _), code, w, l)
}

unsafe extern "system" fn keyboard_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = &*(l.0 as *const KBDLLHOOKSTRUCT);
        let vk = info.vkCode as u16;
        let scancode = info.scanCode as u16;
        let extended = (info.flags.0 & LLKHF_EXTENDED.0) != 0;
        let hid = crate::share::keys::hid_from_win(scancode, extended, vk);
        let injected = key_injected(info.flags.0);
        let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);

        // Track Push-To-Talk key state if configured.
        let ptt_hid = PTT_HID.load(Ordering::SeqCst);
        if ptt_hid != 0 && hid == ptt_hid && !injected {
            PTT_HELD.store(down, Ordering::SeqCst);
        }

        let controlled = CONTROLLED.load(Ordering::SeqCst);
        let away = AWAY.load(Ordering::SeqCst);
        if !controlled && !away {
            let raw = KEY_HOOK_VAL.load(Ordering::SeqCst);
            return CallNextHookEx(HHOOK(raw as *mut _), code, w, l);
        }

        if controlled && !injected {
            match client_key_disposition(false, down, u32::from(vk), LOCK_VK.load(Ordering::SeqCst)) {
                KeyDisposition::SwallowRelease => {
                    RELEASE_REQUESTED.store(true, Ordering::SeqCst);
                    return LRESULT(1);
                }
                KeyDisposition::Swallow => return LRESULT(1),
                KeyDisposition::Pass => {}
            }
        }
        if away && !injected {
            if down && is_away_release_combo(u32::from(vk), ctrl_down(), alt_down()) {
                AWAY_RELEASE_REQUESTED.store(true, Ordering::SeqCst);
                return LRESULT(1);
            }
            let ev = match w.0 as u32 {
                WM_KEYDOWN | WM_SYSKEYDOWN => Some(InputEvent::KeyDown {
                    keycode: vk,
                    text: String::new(),
                    hid,
                    scancode,
                    extended,
                }),
                WM_KEYUP | WM_SYSKEYUP => Some(InputEvent::KeyUp {
                    keycode: vk,
                    text: String::new(),
                    hid,
                    scancode,
                    extended,
                }),
                _ => None,
            };
            if let Some(ev) = ev {
                emit(ev);
            }
            return LRESULT(1);
        }
    }
    let raw = KEY_HOOK_VAL.load(Ordering::SeqCst);
    CallNextHookEx(HHOOK(raw as *mut _), code, w, l)
}

unsafe fn ctrl_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_LCONTROL, VK_RCONTROL,
    };
    GetAsyncKeyState(VK_CONTROL.0 as i32) < 0
        || GetAsyncKeyState(VK_LCONTROL.0 as i32) < 0
        || GetAsyncKeyState(VK_RCONTROL.0 as i32) < 0
}

unsafe fn alt_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LMENU, VK_MENU, VK_RMENU,
    };
    GetAsyncKeyState(VK_MENU.0 as i32) < 0
        || GetAsyncKeyState(VK_LMENU.0 as i32) < 0
        || GetAsyncKeyState(VK_RMENU.0 as i32) < 0
}
