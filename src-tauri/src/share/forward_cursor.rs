//! Cursor confinement, edge anchor geometry, and OS cursor pinning for
//! server-side edge forwarding (`forward.rs`).

use crate::share::input::PeerEdge;

pub const PULL_BACK_MARGIN_PX: i32 = 80;
pub const LEAVE_ACCUM_PX: i32 = 60;
pub const ANCHOR_INSET_PX: i32 = 4;
pub const CLIP_STRIP_PX: i32 = 8;

#[allow(dead_code)]
pub(crate) fn opposite(edge: PeerEdge) -> PeerEdge {
    edge.opposite()
}

#[allow(dead_code)]
pub(crate) fn pulled_back(edge: PeerEdge, x: i32, y: i32, w: i32, h: i32) -> bool {
    match edge {
        PeerEdge::Left => x > PULL_BACK_MARGIN_PX,
        PeerEdge::Right => x < w - PULL_BACK_MARGIN_PX,
        PeerEdge::Above => y > PULL_BACK_MARGIN_PX,
        PeerEdge::Below => y < h - PULL_BACK_MARGIN_PX,
    }
}

#[allow(dead_code)]
pub(crate) fn yanked_back(edge: PeerEdge, accum: (i32, i32)) -> bool {
    match edge {
        PeerEdge::Left => accum.0 >= LEAVE_ACCUM_PX,
        PeerEdge::Right => accum.0 <= -LEAVE_ACCUM_PX,
        PeerEdge::Above => accum.1 >= LEAVE_ACCUM_PX,
        PeerEdge::Below => accum.1 <= -LEAVE_ACCUM_PX,
    }
}

#[allow(dead_code)]
pub(crate) fn yank_home(edge: PeerEdge, x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    const HOME: i32 = 100;
    match edge {
        PeerEdge::Left => (HOME.min(w.max(1) - 1), y.clamp(0, h.max(1) - 1)),
        PeerEdge::Right => ((w - HOME).max(0), y.clamp(0, h.max(1) - 1)),
        PeerEdge::Above => (x.clamp(0, w.max(1) - 1), HOME.min(h.max(1) - 1)),
        PeerEdge::Below => (x.clamp(0, w.max(1) - 1), (h - HOME).max(0)),
    }
}

/// Center anchor inside the active monitor (away from corners / Snap edges)
/// used to pin the Server's local cursor while AWAY.
pub(crate) fn away_center_anchor(w: i32, h: i32) -> (i32, i32) {
    ((w.max(2) / 2), (h.max(2) / 2))
}

/// 16x16 clip box around the center anchor so Raw Input stays unrestricted
/// without ever hitting Windows hot corners or Snap strips.
#[cfg(windows)]
pub(crate) fn pin_center_cursor(center_abs: (i32, i32)) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{ClipCursor, SetCursorPos};
    let rect = RECT {
        left: center_abs.0 - 8,
        top: center_abs.1 - 8,
        right: center_abs.0 + 8,
        bottom: center_abs.1 + 8,
    };
    unsafe {
        let _ = ClipCursor(Some(&rect as *const RECT));
        let _ = SetCursorPos(center_abs.0, center_abs.1);
    }
}

#[cfg(not(windows))]
pub(crate) fn pin_center_cursor(_center_abs: (i32, i32)) {}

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

#[allow(dead_code)]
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

#[allow(dead_code)]
pub(crate) fn entry_anchor(edge: PeerEdge, x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    let inset = ANCHOR_INSET_PX;
    match edge {
        PeerEdge::Left => (inset.min(w.max(1) - 1), y.clamp(0, h.max(1) - 1)),
        PeerEdge::Right => ((w - 1 - inset).max(0), y.clamp(0, h.max(1) - 1)),
        PeerEdge::Above => (x.clamp(0, w.max(1) - 1), inset.min(h.max(1) - 1)),
        PeerEdge::Below => (x.clamp(0, w.max(1) - 1), (h - 1 - inset).max(0)),
    }
}

#[allow(dead_code)]
#[cfg(windows)]
pub(crate) fn pin_cursor(
    edge: PeerEdge,
    anchor_abs: (i32, i32),
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{ClipCursor, SetCursorPos};
    let (l, t, r, b) = clip_rect_for_edge(edge, ox, oy, w, h);
    let rect = RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    };
    unsafe {
        let _ = ClipCursor(Some(&rect as *const RECT));
        let _ = SetCursorPos(anchor_abs.0, anchor_abs.1);
    }
}

#[cfg(windows)]
pub(crate) fn repin_cursor(anchor: (i32, i32)) {
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;
    unsafe {
        let _ = SetCursorPos(anchor.0, anchor.1);
    }
}

#[cfg(windows)]
pub(crate) fn unpin_cursor() {
    use windows::Win32::UI::WindowsAndMessaging::ClipCursor;
    unsafe {
        let _ = ClipCursor(None);
    }
}

#[allow(dead_code)]
#[cfg(not(windows))]
pub(crate) fn pin_cursor(
    _edge: PeerEdge,
    _anchor_abs: (i32, i32),
    _ox: i32,
    _oy: i32,
    _w: i32,
    _h: i32,
) {
}

#[cfg(not(windows))]
pub(crate) fn repin_cursor(_anchor: (i32, i32)) {}

#[cfg(not(windows))]
pub(crate) fn unpin_cursor() {}

#[cfg(windows)]
pub(crate) fn cursor_geometry() -> (i32, i32, i32, i32, i32, i32) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
    };
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return (0, 0, 0, 0, 0, 0);
        }
        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (ox, oy, mw, mh) = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            (
                info.rcMonitor.left,
                info.rcMonitor.top,
                info.rcMonitor.right - info.rcMonitor.left,
                info.rcMonitor.bottom - info.rcMonitor.top,
            )
        } else {
            (0, 0, w, h)
        };
        (pt.x, pt.y, ox, oy, mw.max(1), mh.max(1))
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn cursor_geometry() -> (i32, i32, i32, i32, i32, i32) {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventCreate(source: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn CGEventGetLocation(event: *mut std::ffi::c_void) -> CGPoint;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const std::ffi::c_void);
    }
    let pt = unsafe {
        let ev = CGEventCreate(std::ptr::null_mut());
        if ev.is_null() {
            return (0, 0, 0, 0, 0, 0);
        }
        let p = CGEventGetLocation(ev);
        CFRelease(ev);
        (p.x.round() as i32, p.y.round() as i32)
    };
    let mons = crate::share::input::platform::enumerate_monitors();
    if let Some(m) = mons
        .iter()
        .find(|m| m.contains(pt.0, pt.1))
        .or_else(|| mons.first())
    {
        (pt.0, pt.1, m.left, m.top, m.width(), m.height())
    } else {
        (pt.0, pt.1, 0, 0, 1920, 1080)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn cursor_geometry() -> (i32, i32, i32, i32, i32, i32) {
    (0, 0, 0, 0, 0, 0)
}

pub(crate) fn release_clip() {
    unpin_cursor();
}
