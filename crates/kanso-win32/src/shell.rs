//! Zero-registry Windows native taskbar visibility and desktop work-area control.
//!
//! Uses purely in-memory Win32 calls:
//! - `ShowWindow(Shell_TrayWnd, SW_HIDE / SW_SHOW)`
//! - `SystemParametersInfoW(SPI_SETWORKAREA, ..., SPIF_SENDCHANGE)` (never `SPIF_UPDATEINIFILE`)
//! - `SetConsoleCtrlHandler` + panic hook so the native taskbar always comes back cleanly.

/// Physical and logical geometry of the primary monitor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorGeometry {
    pub left_px: i32,
    pub top_px: i32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub scale: f32,
    pub width_px: i32,
    pub height_px: i32,
}

impl Default for MonitorGeometry {
    fn default() -> Self {
        Self {
            left_px: 0,
            top_px: 0,
            width_pt: 1920.0,
            height_pt: 1080.0,
            scale: 1.0,
            width_px: 1920,
            height_px: 1080,
        }
    }
}

/// Computes a screen work-area `[left, top, right, bottom]` inside `monitor` `[l, t, r, b]`
/// reserving `reserve_px` on either the bottom or top edge.
#[must_use]
pub fn compute_reserved_work_area(
    monitor: [i32; 4],
    bottom_edge: bool,
    reserve_px: i32,
) -> [i32; 4] {
    let [l, t, r, b] = monitor;
    let total_h = (b - t).max(1);
    let clamped = reserve_px.clamp(0, total_h / 3);
    if bottom_edge {
        [l, t, r, b - clamped]
    } else {
        [l, t + clamped, r, b]
    }
}

/// Returns primary monitor dimensions in logical points and physical pixels.
#[must_use]
pub fn primary_monitor_geometry() -> MonitorGeometry {
    #[cfg(target_os = "windows")]
    {
        win_imp::primary_monitor_geometry()
    }
    #[cfg(not(target_os = "windows"))]
    {
        MonitorGeometry::default()
    }
}

/// Hides the native Windows taskbar (`Shell_TrayWnd`, and optionally `Shell_SecondaryTrayWnd`).
/// Returns the number of windows hidden.
pub fn hide_native_taskbar(include_secondary: bool) -> usize {
    #[cfg(target_os = "windows")]
    {
        win_imp::hide_native_taskbar(include_secondary)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = include_secondary;
        0
    }
}

/// Ensures the native Windows taskbar stays hidden if Explorer re-shows it.
pub fn keep_native_taskbar_hidden(include_secondary: bool) {
    #[cfg(target_os = "windows")]
    {
        win_imp::keep_native_taskbar_hidden(include_secondary);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = include_secondary;
    }
}

/// Reserves `reserve_pt` along the primary monitor's bottom or top edge via in-memory `SPI_SETWORKAREA`.
pub fn reserve_work_area(bottom_edge: bool, reserve_pt: f32) -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::reserve_work_area(bottom_edge, reserve_pt)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (bottom_edge, reserve_pt);
        false
    }
}

/// Expands the desktop work area to the full primary monitor bounds (`rcMonitor`) while
/// preserving the original work area for clean restoration on exit.
///
/// Used when the native Windows taskbar is hidden and Kanso is in auto-hide (or non-reserving)
/// mode so maximized windows reach the screen edge instead of stopping above the invisible
/// native taskbar's old slot.
pub fn expand_work_area_to_full_monitor() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::expand_work_area_to_full_monitor()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Clears the cached last-applied work-area rect so the next work-area call always re-applies
/// (used after `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, or `TaskbarCreated`).
pub fn invalidate_work_area_cache() {
    #[cfg(target_os = "windows")]
    {
        win_imp::invalidate_work_area_cache();
    }
}

/// Restores the original screen work area captured before [`reserve_work_area`].
pub fn restore_work_area() {
    #[cfg(target_os = "windows")]
    {
        win_imp::restore_work_area();
    }
}

/// Shows the native Windows taskbar and restores the desktop work area cleanly.
pub fn restore_native_taskbar_now() {
    #[cfg(target_os = "windows")]
    {
        win_imp::restore_native_taskbar_now();
    }
}

/// Enables Per-Monitor V2 DPI awareness so Win32 monitor rectangles and `GetCursorPos` share true physical pixels.
pub fn init_dpi_awareness() {
    #[cfg(target_os = "windows")]
    {
        win_imp::init_dpi_awareness();
    }
}

/// Returns `true` when `stem` (case-insensitive) belongs to a Windows 11 Start / Search / Shell flyout host.
#[must_use]
pub fn is_shell_flyout_exe_stem(stem: &str) -> bool {
    let trimmed = stem.trim();
    trimmed.eq_ignore_ascii_case("startmenuexperiencehost")
        || trimmed.eq_ignore_ascii_case("searchhost")
        || trimmed.eq_ignore_ascii_case("searchapp")
        || trimmed.eq_ignore_ascii_case("shellexperiencehost")
}

/// Returns `true` while the Windows Start Menu, Search, Quick Settings, or Notification flyout
/// is currently open and uncloaked in the foreground.
#[must_use]
pub fn is_windows_shell_flyout_open() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::is_windows_shell_flyout_open()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Returns `true` when the active foreground window covers the entire **primary** monitor
/// (e.g., borderless fullscreen game or fullscreen video player), excluding the Windows desktop
/// (`Progman` / `WorkerW`) and normal captioned maximized windows (`WS_CAPTION`).
#[must_use]
pub fn is_fullscreen_app_active() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::is_fullscreen_app_active()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Returns the current foreground `HWND` identifier (`0` if unavailable), used to wake glass
/// capture immediately on Alt-Tab and window switches.
#[must_use]
pub fn foreground_window_id() -> isize {
    #[cfg(target_os = "windows")]
    {
        win_imp::foreground_window_id()
    }
    #[cfg(not(target_os = "windows"))]
    {
        0
    }
}

/// Returns the current global cursor position in physical screen pixels (`GetCursorPos`).
#[must_use]
pub fn cursor_position_px() -> Option<(i32, i32)> {
    #[cfg(target_os = "windows")]
    {
        win_imp::cursor_position_px()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Installs Ctrl+C / Console close and panic hooks that automatically call [`restore_native_taskbar_now`].
pub fn install_emergency_restore_hooks() {
    #[cfg(target_os = "windows")]
    {
        win_imp::install_emergency_restore_hooks();
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::*;
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::mem::{MaybeUninit, size_of};
    use std::path::Path;
    use std::ptr::null_mut;
    use std::sync::{Mutex, Once};
    use windows_sys::Win32::Foundation::{BOOL, CloseHandle, HWND, POINT, RECT};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow,
    };
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, FindWindowW, GWL_STYLE, GetClassNameW, GetCursorPos, GetForegroundWindow,
        GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, SPI_SETWORKAREA,
        SPIF_SENDCHANGE, SW_HIDE, SW_SHOWNOACTIVATE, ShowWindow, SystemParametersInfoW, WS_CAPTION,
    };

    const SHELL_TRAY_WND: &[u16] = &[
        b'S' as u16, b'h' as u16, b'e' as u16, b'l' as u16, b'l' as u16, b'_' as u16,
        b'T' as u16, b'r' as u16, b'a' as u16, b'y' as u16, b'W' as u16, b'n' as u16,
        b'd' as u16, 0,
    ];

    const SHELL_SECONDARY_TRAY_WND: &[u16] = &[
        b'S' as u16, b'h' as u16, b'e' as u16, b'l' as u16, b'l' as u16, b'_' as u16,
        b'S' as u16, b'e' as u16, b'c' as u16, b'o' as u16, b'n' as u16, b'd' as u16,
        b'a' as u16, b'r' as u16, b'y' as u16, b'T' as u16, b'r' as u16, b'a' as u16,
        b'y' as u16, b'W' as u16, b'n' as u16, b'd' as u16, 0,
    ];

    #[derive(Default)]
    struct SavedShellState {
        original_work_area: Option<[i32; 4]>,
        last_applied_work_area: Option<[i32; 4]>,
        native_hidden: bool,
        work_area_modified: bool,
    }

    static SAVED: Mutex<SavedShellState> = Mutex::new(SavedShellState {
        original_work_area: None,
        last_applied_work_area: None,
        native_hidden: false,
        work_area_modified: false,
    });

    fn discover_taskbars(include_secondary: bool) -> Vec<HWND> {
        let mut hwnds = Vec::new();
        // SAFETY: Null-terminated UTF-16 class name.
        let primary = unsafe { FindWindowW(SHELL_TRAY_WND.as_ptr(), null_mut()) };
        if !primary.is_null() {
            hwnds.push(primary);
        }
        if include_secondary {
            let mut cur: HWND = null_mut();
            loop {
                // SAFETY: Enumerating top-level windows matching secondary tray class.
                let next = unsafe {
                    FindWindowExW(
                        null_mut(),
                        cur,
                        SHELL_SECONDARY_TRAY_WND.as_ptr(),
                        null_mut(),
                    )
                };
                if next.is_null() {
                    break;
                }
                hwnds.push(next);
                cur = next;
            }
        }
        hwnds
    }

    fn query_primary_monitor_info() -> Option<(MONITORINFO, f32)> {
        // SAFETY: Standard Win32 `MonitorFromPoint` + `GetMonitorInfoW` query.
        unsafe {
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            if hmon.is_null() {
                return None;
            }
            let mut info: MONITORINFO = MaybeUninit::zeroed().assume_init();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &raw mut info) == 0 {
                return None;
            }
            let dpi = GetDpiForSystem();
            let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
            Some((info, scale))
        }
    }

    pub fn init_dpi_awareness() {
        // SAFETY: Opts this process into Per-Monitor V2 DPI awareness cleanly before window/cursor queries.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    pub fn is_windows_shell_flyout_open() -> bool {
        thread_local! {
            static LAST_FG: Cell<(isize, bool)> = const { Cell::new((0, false)) };
        }

        // SAFETY: Querying foreground handle, visibility, and DWM cloaking flag on a live HWND.
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_null() || unsafe { IsWindowVisible(fg) } == 0 {
            return false;
        }

        let mut cloaked: u32 = 0;
        // SAFETY: `DWMWA_CLOAKED` writes one `u32` into `cloaked`.
        let hr = unsafe {
            DwmGetWindowAttribute(
                fg,
                DWMWA_CLOAKED as u32,
                (&raw mut cloaked).cast::<c_void>(),
                size_of::<u32>() as u32,
            )
        };
        if hr >= 0 && cloaked != 0 {
            return false;
        }

        let fg_key = fg as isize;
        if let Some(cached) = LAST_FG.with(|cell| {
            let (last_hwnd, is_flyout) = cell.get();
            (last_hwnd == fg_key).then_some(is_flyout)
        }) {
            return cached;
        }

        let mut pid: u32 = 0;
        // SAFETY: `fg` is a valid foreground window handle.
        unsafe {
            GetWindowThreadProcessId(fg, &raw mut pid);
        }

        let mut is_flyout = false;
        if pid != 0 {
            // SAFETY: Requesting limited info strictly to read the executable image path.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if !handle.is_null() {
                let mut buf = [0u16; 512];
                let mut len = buf.len() as u32;
                // SAFETY: `buf` is a writable UTF-16 buffer of length `len`.
                let ok = unsafe {
                    QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &raw mut len)
                };
                // SAFETY: Valid process handle opened above.
                unsafe {
                    CloseHandle(handle);
                }
                if ok != 0 && len > 0 {
                    let path_str = String::from_utf16_lossy(&buf[..len as usize]);
                    if let Some(stem) = Path::new(&path_str).file_stem().and_then(|s| s.to_str()) {
                        is_flyout = is_shell_flyout_exe_stem(stem);
                    }
                }
            }
        }

        LAST_FG.with(|cell| cell.set((fg_key, is_flyout)));
        is_flyout
    }

    pub fn is_fullscreen_app_active() -> bool {
        // SAFETY: Querying foreground HWND class name, style, window rect, and primary monitor bounds.
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null() || IsWindowVisible(fg) == 0 {
                return false;
            }
            let mut cls = [0u16; 64];
            let len = GetClassNameW(fg, cls.as_mut_ptr(), cls.len() as i32);
            if len > 0 {
                let name = String::from_utf16_lossy(&cls[..len as usize]);
                if name == "Progman"
                    || name == "WorkerW"
                    || name == "Shell_TrayWnd"
                    || name == "Shell_SecondaryTrayWnd"
                    || name == "KansoOverlayWindowClass"
                {
                    return false;
                }
            }
            // Normal maximized desktop windows (Chrome, VS Code, Explorer) still have WS_CAPTION;
            // only borderless/captionless windows covering the primary monitor count as fullscreen.
            let style = GetWindowLongW(fg, GWL_STYLE) as u32;
            if (style & WS_CAPTION) == WS_CAPTION {
                return false;
            }
            let primary_hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let fg_hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
            if primary_hmon.is_null() || fg_hmon != primary_hmon {
                return false;
            }
            let mut wr = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(fg, &raw mut wr) == 0 {
                return false;
            }
            let mut info: MONITORINFO = MaybeUninit::zeroed().assume_init();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(primary_hmon, &raw mut info) == 0 {
                return false;
            }
            wr.left <= info.rcMonitor.left
                && wr.top <= info.rcMonitor.top
                && wr.right >= info.rcMonitor.right
                && wr.bottom >= info.rcMonitor.bottom
        }
    }

    pub fn foreground_window_id() -> isize {
        // SAFETY: Querying current foreground HWND integer handle has no pointer dereferences.
        unsafe { GetForegroundWindow() as isize }
    }

    pub fn cursor_position_px() -> Option<(i32, i32)> {
        let mut pt = POINT { x: 0, y: 0 };
        // SAFETY: `pt` is a stack-allocated valid `POINT` struct filled by `GetCursorPos`.
        if unsafe { GetCursorPos(&raw mut pt) } != 0 {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }

    pub fn primary_monitor_geometry() -> MonitorGeometry {
        let Some((info, scale)) = query_primary_monitor_info() else {
            return MonitorGeometry::default();
        };
        let width_px = (info.rcMonitor.right - info.rcMonitor.left).max(1);
        let height_px = (info.rcMonitor.bottom - info.rcMonitor.top).max(1);
        MonitorGeometry {
            left_px: info.rcMonitor.left,
            top_px: info.rcMonitor.top,
            width_pt: width_px as f32 / scale,
            height_pt: height_px as f32 / scale,
            scale,
            width_px,
            height_px,
        }
    }

    pub fn hide_native_taskbar(include_secondary: bool) -> usize {
        let hwnds = discover_taskbars(include_secondary);
        let mut count = 0usize;
        for hwnd in hwnds {
            // SAFETY: Valid `Shell_TrayWnd` / `Shell_SecondaryTrayWnd` handle.
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
            count += 1;
        }
        if count > 0
            && let Ok(mut guard) = SAVED.lock()
        {
            guard.native_hidden = true;
        }
        count
    }

    pub fn keep_native_taskbar_hidden(include_secondary: bool) {
        let hwnds = discover_taskbars(include_secondary);
        for hwnd in hwnds {
            // SAFETY: Valid HWND. Only re-hide if Explorer made it visible again.
            unsafe {
                if IsWindowVisible(hwnd) != 0 {
                    ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
    }

    pub fn invalidate_work_area_cache() {
        if let Ok(mut guard) = SAVED.lock() {
            guard.last_applied_work_area = None;
        }
    }

    fn set_work_area(bounds: [i32; 4], force: bool) -> bool {
        if !force
            && let Ok(guard) = SAVED.lock()
            && !should_apply_work_area(guard.last_applied_work_area, bounds)
        {
            return true;
        }
        let mut rect = RECT {
            left: bounds[0],
            top: bounds[1],
            right: bounds[2],
            bottom: bounds[3],
        };
        // CRITICAL: Only `SPIF_SENDCHANGE`, never `SPIF_UPDATEINIFILE` (never writes to registry).
        // SAFETY: `rect` points to a valid `RECT` for `SPI_SETWORKAREA`.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_SETWORKAREA,
                0,
                (&raw mut rect).cast::<c_void>(),
                SPIF_SENDCHANGE,
            ) != 0
        };
        if ok && let Ok(mut guard) = SAVED.lock() {
            guard.last_applied_work_area = Some(bounds);
        }
        ok
    }

    fn capture_original_work_area_if_needed(info: &MONITORINFO) {
        if let Ok(mut guard) = SAVED.lock()
            && guard.original_work_area.is_none()
        {
            guard.original_work_area = Some([
                info.rcWork.left,
                info.rcWork.top,
                info.rcWork.right,
                info.rcWork.bottom,
            ]);
        }
    }

    pub fn reserve_work_area(bottom_edge: bool, reserve_pt: f32) -> bool {
        let Some((info, scale)) = query_primary_monitor_info() else {
            return false;
        };
        capture_original_work_area_if_needed(&info);

        let monitor_bounds = [
            info.rcMonitor.left,
            info.rcMonitor.top,
            info.rcMonitor.right,
            info.rcMonitor.bottom,
        ];
        let reserve_px = (reserve_pt * scale).round() as i32;
        let target = compute_reserved_work_area(monitor_bounds, bottom_edge, reserve_px);
        let ok = set_work_area(target, false);
        if ok && let Ok(mut guard) = SAVED.lock() {
            guard.work_area_modified = true;
        }
        ok
    }

    pub fn expand_work_area_to_full_monitor() -> bool {
        let Some((info, _)) = query_primary_monitor_info() else {
            return false;
        };
        capture_original_work_area_if_needed(&info);

        let full_bounds = [
            info.rcMonitor.left,
            info.rcMonitor.top,
            info.rcMonitor.right,
            info.rcMonitor.bottom,
        ];
        let ok = set_work_area(full_bounds, false);
        if ok && let Ok(mut guard) = SAVED.lock() {
            guard.work_area_modified = true;
        }
        ok
    }

    pub fn restore_work_area() {
        let saved = if let Ok(mut guard) = SAVED.lock() {
            let work = guard.original_work_area;
            guard.work_area_modified = false;
            work
        } else {
            None
        };

        if let Some(orig) = saved {
            let _ = set_work_area(orig, false);
        } else if let Some((info, _)) = query_primary_monitor_info() {
            // Standalone recovery (`--restore`): compute monitor minus native Shell_TrayWnd rect.
            let tray = unsafe { FindWindowW(SHELL_TRAY_WND.as_ptr(), null_mut()) };
            if !tray.is_null() {
                let mut tray_rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if unsafe { GetWindowRect(tray, &raw mut tray_rect) } != 0 {
                    let tray_h = (tray_rect.bottom - tray_rect.top).clamp(0, 120);
                    let recovered = [
                        info.rcMonitor.left,
                        info.rcMonitor.top,
                        info.rcMonitor.right,
                        info.rcMonitor.bottom - tray_h,
                    ];
                    let _ = set_work_area(recovered, true);
                }
            }
        }
    }

    pub fn restore_native_taskbar_now() {
        let hwnds = discover_taskbars(true);
        for hwnd in hwnds {
            // SAFETY: Re-show native taskbar without stealing focus.
            unsafe {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
        if let Ok(mut guard) = SAVED.lock() {
            guard.native_hidden = false;
            guard.last_applied_work_area = None;
        }
        restore_work_area();
    }

    unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> BOOL {
        restore_native_taskbar_now();
        0 // Pass through to default termination after restoring taskbar
    }

    pub fn install_emergency_restore_hooks() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // SAFETY: Static extern "system" handler valid for the lifetime of the process.
            unsafe {
                SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
            }
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                restore_native_taskbar_now();
                prev(info);
            }));
        });
    }
}

/// Pure helper: returns `true` only when `target` differs from `last_applied`, avoiding
/// redundant `SPI_SETWORKAREA` + `SPIF_SENDCHANGE` broadcasts.
#[must_use]
pub fn should_apply_work_area(last_applied: Option<[i32; 4]>, target: [i32; 4]) -> bool {
    last_applied != Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_work_area_carves_bottom_or_top_edge() {
        let mon = [0, 0, 1920, 1080];
        assert_eq!(compute_reserved_work_area(mon, true, 56), [0, 0, 1920, 1024]);
        assert_eq!(compute_reserved_work_area(mon, false, 56), [0, 56, 1920, 1080]);
        // Clamps absurd values to 1/3 of screen height
        assert_eq!(compute_reserved_work_area(mon, true, 900), [0, 0, 1920, 720]);
    }

    #[test]
    fn deduplicates_identical_work_area_targets() {
        let target = [0, 0, 1920, 1024];
        assert!(should_apply_work_area(None, target));
        assert!(!should_apply_work_area(Some(target), target));
        assert!(should_apply_work_area(Some(target), [0, 0, 1920, 1080]));
    }

    #[test]
    fn recognizes_windows_shell_flyout_process_stems() {
        assert!(is_shell_flyout_exe_stem("StartMenuExperienceHost"));
        assert!(is_shell_flyout_exe_stem("SearchHost"));
        assert!(is_shell_flyout_exe_stem("searchapp"));
        assert!(is_shell_flyout_exe_stem("ShellExperienceHost"));
        assert!(!is_shell_flyout_exe_stem("explorer"));
        assert!(!is_shell_flyout_exe_stem("chrome"));
        assert!(!is_shell_flyout_exe_stem(""));
    }
}
