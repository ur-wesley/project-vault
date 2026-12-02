//! Platform geometry (multi-monitor outer desktop edge detection),
//! foreground application matching, and fullscreen detection.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::{FullscreenMode, PeerEdge, ShareConditions, EDGE_THRESHOLD_PX};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl MonitorRect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(1)
    }
    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(1)
    }
}

/// Multi-monitor outer-edge detection: returns `Some(PeerEdge)` ONLY if `(x, y)`
/// sits within `EDGE_THRESHOLD_PX` of its monitor's border AND no adjacent local
/// monitor touches that border segment (so moving between two local monitors
/// never triggers remote switching!).
pub fn outer_edge_at(x: i32, y: i32, monitors: &[MonitorRect]) -> Option<PeerEdge> {
    let cur = monitors.iter().find(|m| m.contains(x, y))?;
    let t = EDGE_THRESHOLD_PX;
    let has_neighbor_left = monitors
        .iter()
        .any(|m| m != cur && (m.right - cur.left).abs() <= 4 && y >= m.top && y < m.bottom);
    if !has_neighbor_left && x <= cur.left + t {
        return Some(PeerEdge::Left);
    }
    let has_neighbor_right = monitors
        .iter()
        .any(|m| m != cur && (m.left - cur.right).abs() <= 4 && y >= m.top && y < m.bottom);
    if !has_neighbor_right && x >= cur.right - 1 - t {
        return Some(PeerEdge::Right);
    }
    let has_neighbor_above = monitors
        .iter()
        .any(|m| m != cur && (m.bottom - cur.top).abs() <= 4 && x >= m.left && x < m.right);
    if !has_neighbor_above && y <= cur.top + t {
        return Some(PeerEdge::Above);
    }
    let has_neighbor_below = monitors
        .iter()
        .any(|m| m != cur && (m.top - cur.bottom).abs() <= 4 && x >= m.left && x < m.right);
    if !has_neighbor_below && y >= cur.bottom - 1 - t {
        return Some(PeerEdge::Below);
    }
    None
}

static MONITOR_CACHE: OnceLock<Mutex<(Instant, Vec<MonitorRect>)>> = OnceLock::new();

pub fn cached_monitors() -> Vec<MonitorRect> {
    const TTL: Duration = Duration::from_secs(2);
    let cache = MONITOR_CACHE.get_or_init(|| Mutex::new((Instant::now() - Duration::from_secs(10), Vec::new())));
    if let Ok(mut guard) = cache.lock() {
        if guard.0.elapsed() < TTL && !guard.1.is_empty() {
            return guard.1.clone();
        }
        let fresh = enumerate_monitors();
        *guard = (Instant::now(), fresh.clone());
        return fresh;
    }
    enumerate_monitors()
}

/// Enumerate all active OS monitors (cached 2s) and compute the outer-desktop edge at `(x, y)`.
pub fn desktop_outer_edge(x: i32, y: i32) -> Option<PeerEdge> {
    let mons = cached_monitors();
    if mons.is_empty() {
        return None;
    }
    outer_edge_at(x, y, &mons)
}

/// Outward push magnitude along `return_edge` (positive when pushing outward
/// past that monitor border; 0 when moving inward/orthogonal).
pub fn outward_push_on_edge(return_edge: PeerEdge, dx: i32, dy: i32) -> i32 {
    match return_edge {
        PeerEdge::Left => (-dx).max(0),
        PeerEdge::Right => dx.max(0),
        PeerEdge::Above => (-dy).max(0),
        PeerEdge::Below => dy.max(0),
    }
}

/// Compute entry coordinates inside the monitor bounds adjacent to the edge
/// opposite `entered_from_server` (e.g. entering a Right-placed Client places the
/// Client cursor 16 px inside its Left outer edge at mid-height).
pub fn entry_warp_point(entered_from_server: PeerEdge, monitors: &[MonitorRect]) -> Option<(i32, i32)> {
    let entry_edge = entered_from_server.opposite();
    let target_mon = match entry_edge {
        PeerEdge::Left => monitors.iter().min_by_key(|m| m.left),
        PeerEdge::Right => monitors.iter().max_by_key(|m| m.right),
        PeerEdge::Above => monitors.iter().min_by_key(|m| m.top),
        PeerEdge::Below => monitors.iter().max_by_key(|m| m.bottom),
    }?;
    let mid_x = target_mon.left + target_mon.width() / 2;
    let mid_y = target_mon.top + target_mon.height() / 2;
    let inset = 16;
    let pt = match entry_edge {
        PeerEdge::Left => ((target_mon.left + inset).min(target_mon.right - 1), mid_y),
        PeerEdge::Right => ((target_mon.right - 1 - inset).max(target_mon.left), mid_y),
        PeerEdge::Above => (mid_x, (target_mon.top + inset).min(target_mon.bottom - 1)),
        PeerEdge::Below => (mid_x, (target_mon.bottom - 1 - inset).max(target_mon.top)),
    };
    Some(pt)
}

#[cfg(windows)]
pub fn current_cursor_pos() -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt).is_ok() } {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
pub fn current_cursor_pos() -> Option<(i32, i32)> {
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
    unsafe {
        let ev = CGEventCreate(std::ptr::null_mut());
        if ev.is_null() {
            return None;
        }
        let p = CGEventGetLocation(ev);
        CFRelease(ev);
        Some((p.x.round() as i32, p.y.round() as i32))
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn current_cursor_pos() -> Option<(i32, i32)> {
    None
}

pub fn warp_cursor_to_entry_edge(entered_from_server: PeerEdge) {
    let mons = cached_monitors();
    let Some((x, y)) = entry_warp_point(entered_from_server, &mons) else {
        return;
    };
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetCursorPos(x, y);
    }
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct CGPoint {
            x: f64,
            y: f64,
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
        }
        unsafe {
            let _ = CGWarpMouseCursorPosition(CGPoint {
                x: f64::from(x),
                y: f64::from(y),
            });
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (x, y);
}

#[cfg(windows)]
pub fn enumerate_monitors() -> Vec<MonitorRect> {
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
    unsafe extern "system" fn cb(
        _mon: HMONITOR,
        _hdc: HDC,
        rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let out = &mut *(data.0 as *mut Vec<MonitorRect>);
        let r = *rect;
        out.push(MonitorRect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        });
        BOOL(1)
    }
    let mut out = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(cb),
            LPARAM(&mut out as *mut Vec<MonitorRect> as isize),
        );
    }
    out
}

#[cfg(target_os = "macos")]
pub fn enumerate_monitors() -> Vec<MonitorRect> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint { x: f64, y: f64 }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize { width: f64, height: f64 }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect { origin: CGPoint, size: CGSize }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGGetActiveDisplayList(max_displays: u32, active: *mut u32, count: *mut u32) -> i32;
        fn CGDisplayBounds(display: u32) -> CGRect;
    }
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    let mut out = Vec::new();
    unsafe {
        if CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count) == 0 {
            for &id in &ids[..count as usize] {
                let b = CGDisplayBounds(id);
                out.push(MonitorRect {
                    left: b.origin.x.round() as i32,
                    top: b.origin.y.round() as i32,
                    right: (b.origin.x + b.size.width).round() as i32,
                    bottom: (b.origin.y + b.size.height).round() as i32,
                });
            }
        }
    }
    out
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn enumerate_monitors() -> Vec<MonitorRect> {
    Vec::new()
}

pub fn fullscreen_blocks(conds: &ShareConditions) -> bool {
    if !conds.pause_on_fullscreen {
        return false;
    }
    match conds.fullscreen_mode {
        FullscreenMode::Any => is_fullscreen_active(),
        FullscreenMode::GamesOnly => is_fullscreen_active() && is_borderless_game_window(),
    }
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForegroundApp {
    pub title: String,
    pub exe_basename: String,
}

pub fn exe_basename(path: &str) -> &str {
    path.rsplit(&['/', '\\'][..]).next().unwrap_or(path)
}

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
fn is_shell_desktop_window(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let cls = String::from_utf16_lossy(&buf[..len as usize]);
    matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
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
        if hwnd.is_invalid() || is_shell_desktop_window(hwnd) {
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

/// Pure classifier for Windows window style bits: true ONLY for borderless
/// fullscreen / exclusive games (`WS_POPUP`, no `WS_CAPTION`, no `WS_THICKFRAME`),
/// never for ordinary maximized windows.
pub fn is_borderless_fullscreen_style(style: u32) -> bool {
    const WS_POPUP: u32 = 0x8000_0000;
    const WS_CAPTION: u32 = 0x00C0_0000;
    const WS_THICKFRAME: u32 = 0x0004_0000;
    style & WS_POPUP != 0 && style & WS_CAPTION == 0 && style & WS_THICKFRAME == 0
}

#[cfg(windows)]
fn is_borderless_game_window() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowLongW, GWL_STYLE};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() || is_shell_desktop_window(hwnd) {
            return false;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        is_borderless_fullscreen_style(style)
    }
}

#[cfg(not(windows))]
fn is_fullscreen_active() -> bool {
    false
}

#[cfg(not(windows))]
fn is_borderless_game_window() -> bool {
    false
}

#[cfg(windows)]
pub fn foreground_app() -> ForegroundApp {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, MAX_PATH};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
    };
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
        ForegroundApp {
            title,
            exe_basename: exe,
        }
    }
}

#[cfg(not(windows))]
pub fn foreground_app() -> ForegroundApp {
    ForegroundApp::default()
}
