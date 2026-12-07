//! Real desktop window enumeration (`EnumWindows` + `DWMWA_CLOAKED` + UWP child PID resolution),
//! pinned taskbar `.lnk` discovery, and high-resolution `64×64` straight-RGBA icon extraction
//! (`IShellItemImageFactory::GetImage(128×128)` / `PrivateExtractIconsW(128×128)` supersampled).

use std::path::Path;

/// Exported straight-RGBA icon dimensions (`64 × 64` pixels = `16,384` bytes).
pub const ICON_EXPORT_SIZE: u32 = 64;

/// A live top-level desktop window eligible to appear in the Windows taskbar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopWindow {
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub exe_path: String,
    pub exe_stem: String,
    pub is_focused: bool,
    pub is_minimized: bool,
}

/// A pinned Windows 11 taskbar shortcut discovered from the user's Quick Launch folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedShortcut {
    pub name: String,
    pub lnk_path: String,
    pub target_exe_stem: Option<String>,
}

/// Premultiplied-alpha-aware area/box downsample from `src_w × src_h` straight RGBA to `dst_w × dst_h`.
/// Prevents dark fringes around anti-aliased transparent icon edges.
#[must_use]
pub fn downsample_rgba_box(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    if src_w == 0
        || src_h == 0
        || dst_w == 0
        || dst_h == 0
        || src.len() < (src_w * src_h * 4) as usize
    {
        return vec![0; (dst_w * dst_h * 4) as usize];
    }
    if src_w == dst_w && src_h == dst_h {
        return src[..(dst_w * dst_h * 4) as usize].to_vec();
    }

    let mut dst = Vec::with_capacity((dst_w * dst_h * 4) as usize);
    for dy in 0..dst_h {
        let sy0 = (dy * src_h) / dst_h;
        let sy1 = (((dy + 1) * src_h) / dst_h).max(sy0 + 1).min(src_h);
        for dx in 0..dst_w {
            let sx0 = (dx * src_w) / dst_w;
            let sx1 = (((dx + 1) * src_w) / dst_w).max(sx0 + 1).min(src_w);

            let mut sum_r: f32 = 0.0;
            let mut sum_g: f32 = 0.0;
            let mut sum_b: f32 = 0.0;
            let mut sum_a: f32 = 0.0;
            let mut count: f32 = 0.0;

            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let i = ((sy * src_w + sx) * 4) as usize;
                    let a = f32::from(src[i + 3]) / 255.0;
                    sum_r += f32::from(src[i]) * a;
                    sum_g += f32::from(src[i + 1]) * a;
                    sum_b += f32::from(src[i + 2]) * a;
                    sum_a += a;
                    count += 1.0;
                }
            }

            let avg_a = (sum_a / count).clamp(0.0, 1.0);
            if avg_a > 1e-4 {
                let r = (sum_r / sum_a).round().clamp(0.0, 255.0) as u8;
                let g = (sum_g / sum_a).round().clamp(0.0, 255.0) as u8;
                let b = (sum_b / sum_a).round().clamp(0.0, 255.0) as u8;
                let a = (avg_a * 255.0).round().clamp(0.0, 255.0) as u8;
                dst.extend_from_slice(&[r, g, b, a]);
            } else {
                dst.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    dst
}

/// Extracts the lowercase `.exe` file stem (e.g. `"zen"`, `"explorer"`) referenced inside
/// raw `.lnk` binary bytes by scanning both ASCII and UTF-16LE paths.
#[must_use]
pub fn extract_exe_stem_from_lnk_bytes(bytes: &[u8]) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();

    // 1. Scan ASCII substrings ending with ".exe"
    let mut cur = String::new();
    for &b in bytes {
        if (0x20..=0x7E).contains(&b) {
            cur.push(b as char);
        } else if !cur.is_empty() {
            if let Some(stem) = take_exe_stem(&cur) {
                candidates.push(stem);
            }
            cur.clear();
        }
    }
    if let Some(stem) = take_exe_stem(&cur) {
        candidates.push(stem);
    }

    // 2. Scan UTF-16LE sequences (both 2-byte alignments)
    for offset in [0usize, 1usize] {
        if offset >= bytes.len() {
            continue;
        }
        let mut units: Vec<u16> = Vec::new();
        for chunk in bytes[offset..].chunks_exact(2) {
            let u = u16::from_le_bytes([chunk[0], chunk[1]]);
            if (0x20..=0x7E).contains(&u) {
                units.push(u);
            } else if !units.is_empty() {
                let s = String::from_utf16_lossy(&units);
                if let Some(stem) = take_exe_stem(&s) {
                    candidates.push(stem);
                }
                units.clear();
            }
        }
        if !units.is_empty() {
            let s = String::from_utf16_lossy(&units);
            if let Some(stem) = take_exe_stem(&s) {
                candidates.push(stem);
            }
        }
    }

    candidates
        .iter()
        .find(|s| {
            !matches!(
                s.as_str(),
                "rundll32" | "cmd" | "conhost" | "unins000" | "uninstall"
            )
        })
        .cloned()
        .or_else(|| candidates.into_iter().next())
}

fn take_exe_stem(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let idx = lower.rfind(".exe")?;
    let before = &raw[..idx + 4];
    let file_part = before.rsplit(['\\', '/']).next().unwrap_or(before);
    let stem = Path::new(file_part)
        .file_stem()?
        .to_str()?
        .trim()
        .to_ascii_lowercase();
    if stem.is_empty() || stem.len() > 64 {
        None
    } else {
        Some(stem)
    }
}

/// Initializes COM apartment on the current background worker thread (safe to call once per thread).
pub fn init_com_apartment() {
    #[cfg(target_os = "windows")]
    {
        win_imp::init_com_apartment();
    }
}

/// Initializes a multithreaded COM apartment (MTA) on the current background worker thread
/// (safe to call once per thread; suited for WinRT workers without a Win32 message loop).
pub fn init_com_mta() {
    #[cfg(target_os = "windows")]
    {
        win_imp::init_com_mta();
    }
}

/// Enumerates real visible, uncloaked, non-tool top-level windows currently open on the desktop,
/// excluding any window belonging to `exclude_pid`.
#[must_use]
pub fn enumerate_taskbar_windows(exclude_pid: u32) -> Vec<DesktopWindow> {
    #[cfg(target_os = "windows")]
    {
        win_imp::enumerate_taskbar_windows(exclude_pid)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = exclude_pid;
        Vec::new()
    }
}

/// Enumerates real visible, uncloaked, non-tool top-level windows currently open on the desktop,
/// excluding specific `HWND`s (such as the taskbar overlay itself) while keeping same-process
/// application windows like Kanso Studio visible in the taskbar.
#[must_use]
pub fn enumerate_taskbar_windows_excluding(exclude_hwnds: &[isize]) -> Vec<DesktopWindow> {
    #[cfg(target_os = "windows")]
    {
        win_imp::enumerate_taskbar_windows_excluding(exclude_hwnds)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = exclude_hwnds;
        Vec::new()
    }
}

/// Discovers the user's real pinned Windows taskbar `.lnk` shortcuts.
#[must_use]
pub fn discover_pinned_shortcuts() -> Vec<PinnedShortcut> {
    let Ok(appdata) = std::env::var("APPDATA") else {
        return Vec::new();
    };
    let dir = Path::new(&appdata)
        .join("Microsoft")
        .join("Internet Explorer")
        .join("Quick Launch")
        .join("User Pinned")
        .join("TaskBar");

    let Ok(read_dir) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };

    let mut shortcuts: Vec<PinnedShortcut> = read_dir
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            if !path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
            {
                return None;
            }
            let name = path.file_stem()?.to_str()?.trim().to_owned();
            if name.is_empty() {
                return None;
            }
            let bytes = std::fs::read(&path).unwrap_or_default();
            let target_exe_stem = extract_exe_stem_from_lnk_bytes(&bytes);
            Some(PinnedShortcut {
                name,
                lnk_path: path.to_string_lossy().into_owned(),
                target_exe_stem,
            })
        })
        .collect();

    shortcuts.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    shortcuts
}

/// Extracts a crisp `64×64` straight-RGBA icon for an open window.
#[must_use]
pub fn extract_window_icon_rgba(hwnd: isize, exe_path: &str) -> Option<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        win_imp::extract_window_icon_rgba(hwnd, exe_path)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (hwnd, exe_path);
        None
    }
}

/// Extracts a crisp `64×64` straight-RGBA icon from a `.exe` or `.lnk` file.
#[must_use]
pub fn extract_file_icon_rgba(path: &str) -> Option<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        win_imp::extract_file_icon_rgba(path)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        None
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::*;
    use std::ffi::c_void;
    use std::mem::{MaybeUninit, size_of};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{BOOL, CloseHandle, HANDLE, HWND, LPARAM, RECT, SIZE};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits, GetObjectW, HBITMAP, SelectObject,
    };
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::Shell::{
        SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DI_NORMAL, DestroyIcon, DrawIconEx, EnumChildWindows, EnumWindows, GCLP_HICON,
        GCLP_HICONSM, GW_OWNER, GetClassLongPtrW, GetForegroundWindow, GetWindow,
        GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
        GWL_EXSTYLE, HICON, ICON_BIG, ICON_SMALL, ICON_SMALL2, IsIconic, IsWindowVisible,
        PrivateExtractIconsW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETICON,
        WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };
    use windows_sys::core::GUID;

    const EXTRACT_SRC_SIZE: i32 = 128;

    pub fn init_com_apartment() {
        // SAFETY: One-time COM apartment init on the calling thread for `SHCreateItemFromParsingName` / `SHGetFileInfoW`.
        unsafe {
            let _ = CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED as u32);
        }
    }

    pub fn init_com_mta() {
        // SAFETY: One-time COM multithreaded apartment init for background WinRT workers without a message pump.
        unsafe {
            let _ = CoInitializeEx(null_mut(), COINIT_MULTITHREADED as u32);
        }
    }

    struct EnumState<'a> {
        exclude_pid: u32,
        exclude_hwnds: &'a [isize],
        foreground: HWND,
        out: Vec<DesktopWindow>,
    }

    fn is_taskbar_eligible(hwnd: HWND) -> bool {
        // SAFETY: Inspecting window visibility, ownership, styles, and DWM cloaking.
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return false;
            }
            if !GetWindow(hwnd, GW_OWNER).is_null() {
                return false;
            }
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_APPWINDOW) == 0 {
                if (ex_style & WS_EX_TOOLWINDOW) != 0 || (ex_style & WS_EX_NOACTIVATE) != 0 {
                    return false;
                }
            }
            let mut cloaked: u32 = 0;
            let hr = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&raw mut cloaked).cast::<c_void>(),
                size_of::<u32>() as u32,
            );
            if hr >= 0 && cloaked != 0 {
                return false;
            }
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(hwnd, &raw mut rect) == 0 {
                return false;
            }
            if IsIconic(hwnd) == 0
                && ((rect.right - rect.left) <= 1 || (rect.bottom - rect.top) <= 1)
            {
                return false;
            }
            true
        }
    }

    fn query_process_exe(pid: u32) -> (String, String) {
        if pid == 0 {
            return (String::new(), String::new());
        }
        // SAFETY: Opens process with `PROCESS_QUERY_LIMITED_INFORMATION` only and closes handle.
        unsafe {
            let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return (String::new(), String::new());
            }
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                buf.as_mut_ptr(),
                &raw mut len,
            );
            CloseHandle(handle);
            if ok == 0 || len == 0 {
                return (String::new(), String::new());
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            let stem = Path::new(&full)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            (full, stem)
        }
    }

    struct UwpChildSearch {
        host_pid: u32,
        real_pid: Option<u32>,
    }

    unsafe extern "system" fn find_uwp_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `UwpChildSearch` alive for `EnumChildWindows`.
        let search = unsafe { &mut *(lparam as *mut UwpChildSearch) };
        let mut child_pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &raw mut child_pid);
        }
        if child_pid != 0 && child_pid != search.host_pid {
            search.real_pid = Some(child_pid);
            return 0; // stop enumeration
        }
        1
    }

    fn resolve_real_window_exe(hwnd: HWND, host_pid: u32) -> (String, String) {
        let (path, stem) = query_process_exe(host_pid);
        if stem == "applicationframehost" {
            let mut search = UwpChildSearch {
                host_pid,
                real_pid: None,
            };
            // SAFETY: Searches child CoreWindow inside `ApplicationFrameHost` for real UWP app PID.
            unsafe {
                EnumChildWindows(hwnd, Some(find_uwp_child_proc), (&raw mut search) as LPARAM);
            }
            if let Some(real_pid) = search.real_pid {
                let real = query_process_exe(real_pid);
                if !real.0.is_empty() {
                    return real;
                }
            }
        }
        (path, stem)
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `EnumState` alive on the stack for the duration of `EnumWindows`.
        let state = unsafe { &mut *(lparam as *mut EnumState<'_>) };
        if state.exclude_hwnds.contains(&(hwnd as isize)) {
            return 1;
        }
        if !is_taskbar_eligible(hwnd) {
            return 1;
        }

        let mut pid: u32 = 0;
        // SAFETY: Valid `hwnd` and `pid` pointer.
        unsafe {
            GetWindowThreadProcessId(hwnd, &raw mut pid);
        }
        if pid == 0 || (state.exclude_pid != 0 && pid == state.exclude_pid) {
            return 1;
        }

        let mut title_buf = [0u16; 256];
        // SAFETY: `hwnd` is alive; reads at most 256 UTF-16 code units.
        let tlen = unsafe { GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32) };
        if tlen <= 0 {
            return 1;
        }
        let title = String::from_utf16_lossy(&title_buf[..tlen as usize])
            .trim()
            .to_owned();
        if title.is_empty()
            || title.eq_ignore_ascii_case("Program Manager")
            || title.eq_ignore_ascii_case("Windows Input Experience")
            || title.eq_ignore_ascii_case("Microsoft Text Input Application")
        {
            return 1;
        }

        let (exe_path, exe_stem) = resolve_real_window_exe(hwnd, pid);
        if matches!(
            exe_stem.as_str(),
            "searchhost" | "startmenuexperiencehost" | "shellexperiencehost"
        ) {
            return 1;
        }

        // SAFETY: Standard Win32 state query.
        let is_minimized = unsafe { IsIconic(hwnd) != 0 };
        state.out.push(DesktopWindow {
            hwnd: hwnd as isize,
            pid,
            title,
            exe_path,
            exe_stem,
            is_focused: hwnd == state.foreground,
            is_minimized,
        });
        1
    }

    pub fn enumerate_taskbar_windows(exclude_pid: u32) -> Vec<DesktopWindow> {
        let foreground = unsafe { GetForegroundWindow() };
        let mut state = EnumState {
            exclude_pid,
            exclude_hwnds: &[],
            foreground,
            out: Vec::new(),
        };
        // SAFETY: `&raw mut state` stays valid until `EnumWindows` returns.
        unsafe {
            EnumWindows(Some(enum_proc), (&raw mut state) as LPARAM);
        }
        state.out
    }

    pub fn enumerate_taskbar_windows_excluding(exclude_hwnds: &[isize]) -> Vec<DesktopWindow> {
        let foreground = unsafe { GetForegroundWindow() };
        let mut state = EnumState {
            exclude_pid: 0,
            exclude_hwnds,
            foreground,
            out: Vec::new(),
        };
        // SAFETY: `&raw mut state` stays valid until `EnumWindows` returns.
        unsafe {
            EnumWindows(Some(enum_proc), (&raw mut state) as LPARAM);
        }
        state.out
    }

    // Minimal COM wrapper for `IShellItemImageFactory` (`{BCC18B79-BA16-442F-80C4-8A59C30C463B}`).
    const IID_ISHELL_ITEM_IMAGE_FACTORY: GUID = GUID {
        data1: 0xBCC1_8B79,
        data2: 0xBA16,
        data3: 0x442F,
        data4: [0x80, 0xC4, 0x8A, 0x59, 0xC3, 0x0C, 0x46, 0x3B],
    };

    #[repr(C)]
    struct IShellItemImageFactoryRaw {
        lp_vtbl: *const IShellItemImageFactoryVtbl,
    }

    #[repr(C)]
    struct IShellItemImageFactoryVtbl {
        query_interface: unsafe extern "system" fn(
            *mut IShellItemImageFactoryRaw,
            *const GUID,
            *mut *mut c_void,
        ) -> i32,
        add_ref: unsafe extern "system" fn(*mut IShellItemImageFactoryRaw) -> u32,
        release: unsafe extern "system" fn(*mut IShellItemImageFactoryRaw) -> u32,
        get_image: unsafe extern "system" fn(
            *mut IShellItemImageFactoryRaw,
            SIZE,
            u32,
            *mut HBITMAP,
        ) -> i32,
    }

    fn hbitmap_to_rgba64(hbm: HBITMAP) -> Option<Vec<u8>> {
        if hbm.is_null() {
            return None;
        }
        // SAFETY: Reads BITMAP dimensions and pixel bits via `GetDIBits`, un-premultiplies if needed,
        // and area-downsamples to `ICON_EXPORT_SIZE × ICON_EXPORT_SIZE` straight RGBA.
        unsafe {
            let mut bm: BITMAP = MaybeUninit::zeroed().assume_init();
            if GetObjectW(hbm, size_of::<BITMAP>() as i32, (&raw mut bm).cast::<c_void>()) == 0 {
                return None;
            }
            let w = bm.bmWidth.max(0) as u32;
            let h = bm.bmHeight.max(0) as u32;
            if w == 0 || h == 0 || w > 512 || h > 512 {
                return None;
            }

            let hdc = CreateCompatibleDC(null_mut());
            if hdc.is_null() {
                return None;
            }
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [MaybeUninit::zeroed().assume_init(); 1],
            };
            let px_count = (w * h) as usize;
            let mut raw = vec![0u32; px_count];
            let lines = GetDIBits(
                hdc,
                hbm,
                0,
                h,
                raw.as_mut_ptr().cast::<c_void>(),
                &raw mut bmi,
                DIB_RGB_COLORS,
            );
            DeleteDC(hdc);
            if lines == 0 {
                return None;
            }

            let has_alpha = raw.iter().any(|&c| ((c >> 24) & 0xFF) != 0);
            let mut straight = Vec::with_capacity(px_count * 4);
            for bgra in raw {
                let b = (bgra & 0xFF) as u8;
                let g = ((bgra >> 8) & 0xFF) as u8;
                let r = ((bgra >> 16) & 0xFF) as u8;
                let a = if has_alpha {
                    ((bgra >> 24) & 0xFF) as u8
                } else if (r | g | b) != 0 {
                    255
                } else {
                    0
                };
                if a > 0 && a < 255 {
                    let ur = ((u16::from(r) * 255) / u16::from(a)).min(255) as u8;
                    let ug = ((u16::from(g) * 255) / u16::from(a)).min(255) as u8;
                    let ub = ((u16::from(b) * 255) / u16::from(a)).min(255) as u8;
                    straight.extend_from_slice(&[ur, ug, ub, a]);
                } else {
                    straight.extend_from_slice(&[r, g, b, a]);
                }
            }

            if !straight.chunks_exact(4).any(|p| p[3] != 0) {
                return None;
            }
            Some(downsample_rgba_box(
                &straight,
                w,
                h,
                ICON_EXPORT_SIZE,
                ICON_EXPORT_SIZE,
            ))
        }
    }

    fn extract_shell_item_image_rgba(path: &str) -> Option<Vec<u8>> {
        if path.trim().is_empty() {
            return None;
        }
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let iid = IID_ISHELL_ITEM_IMAGE_FACTORY;
        let mut factory_ptr: *mut c_void = null_mut();
        // SAFETY: Standard Shell COM call with COM initialized on this thread.
        let hr = unsafe {
            SHCreateItemFromParsingName(
                wide.as_ptr(),
                null_mut(),
                &raw const iid,
                &raw mut factory_ptr,
            )
        };
        if hr < 0 || factory_ptr.is_null() {
            return None;
        }
        let factory = factory_ptr.cast::<IShellItemImageFactoryRaw>();
        let mut hbm: HBITMAP = null_mut();
        // `SIIGBF_BIGGERSIZEOK (0x01) | SIIGBF_ICONONLY (0x04)` = 0x05
        // SAFETY: `factory` is a valid `IShellItemImageFactory`; releases when finished.
        let img_hr = unsafe {
            ((*(*factory).lp_vtbl).get_image)(
                factory,
                SIZE {
                    cx: EXTRACT_SRC_SIZE,
                    cy: EXTRACT_SRC_SIZE,
                },
                0x05,
                &raw mut hbm,
            )
        };
        unsafe {
            ((*(*factory).lp_vtbl).release)(factory);
        }
        if img_hr < 0 || hbm.is_null() {
            return None;
        }
        let out = hbitmap_to_rgba64(hbm);
        // SAFETY: `hbm` returned by `GetImage` is caller-owned.
        unsafe {
            DeleteObject(hbm);
        }
        out
    }

    fn render_hicon_dib(hicon: HICON, size: i32, bg_color_u32: u32) -> Option<Vec<u8>> {
        // SAFETY: Creates a temporary memory DC + 32-bit top-down DIB section, draws `hicon`,
        // copies bytes out, and frees every GDI handle before returning.
        unsafe {
            let hdc = CreateCompatibleDC(null_mut());
            if hdc.is_null() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size,
                    biHeight: -size, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [MaybeUninit::zeroed().assume_init(); 1],
            };
            let mut bits: *mut c_void = null_mut();
            let hbm = CreateDIBSection(
                hdc,
                &raw const bmi,
                DIB_RGB_COLORS,
                &raw mut bits,
                null_mut(),
                0,
            );
            if hbm.is_null() || bits.is_null() {
                if !hbm.is_null() {
                    DeleteObject(hbm);
                }
                DeleteDC(hdc);
                return None;
            }
            let prev = SelectObject(hdc, hbm);
            let px_count = (size * size) as usize;
            let buf_u32 = std::slice::from_raw_parts_mut(bits.cast::<u32>(), px_count);
            buf_u32.fill(bg_color_u32);

            let ok = DrawIconEx(hdc, 0, 0, hicon, size, size, 0, null_mut(), DI_NORMAL);
            let copied = buf_u32.to_vec();
            SelectObject(hdc, prev);
            DeleteObject(hbm);
            DeleteDC(hdc);

            if ok == 0 {
                return None;
            }
            let mut out = Vec::with_capacity(px_count * 4);
            for bgra in copied {
                let b = (bgra & 0xFF) as u8;
                let g = ((bgra >> 8) & 0xFF) as u8;
                let r = ((bgra >> 16) & 0xFF) as u8;
                let a = ((bgra >> 24) & 0xFF) as u8;
                out.extend_from_slice(&[r, g, b, a]);
            }
            Some(out)
        }
    }

    fn hicon_to_rgba64(hicon: HICON, src_render_size: i32) -> Option<Vec<u8>> {
        if hicon.is_null() {
            return None;
        }
        let mut rgba = render_hicon_dib(hicon, src_render_size, 0x0000_0000)?;
        let has_alpha = rgba.chunks_exact(4).any(|p| p[3] != 0);
        if has_alpha {
            for px in rgba.chunks_exact_mut(4) {
                let a = px[3];
                if a > 0 && a < 255 {
                    px[0] = ((u16::from(px[0]) * 255) / u16::from(a)).min(255) as u8;
                    px[1] = ((u16::from(px[1]) * 255) / u16::from(a)).min(255) as u8;
                    px[2] = ((u16::from(px[2]) * 255) / u16::from(a)).min(255) as u8;
                }
            }
            return Some(downsample_rgba_box(
                &rgba,
                src_render_size as u32,
                src_render_size as u32,
                ICON_EXPORT_SIZE,
                ICON_EXPORT_SIZE,
            ));
        }

        // Legacy mask icon recovery via white background
        let white = render_hicon_dib(hicon, src_render_size, 0x00FF_FFFF)?;
        for (b_px, w_px) in rgba.chunks_exact_mut(4).zip(white.chunks_exact(4)) {
            let diff = w_px[0].saturating_sub(b_px[0]);
            let a = 255u8.saturating_sub(diff);
            b_px[3] = a;
            if a > 0 && a < 255 {
                b_px[0] = ((u16::from(b_px[0]) * 255) / u16::from(a)).min(255) as u8;
                b_px[1] = ((u16::from(b_px[1]) * 255) / u16::from(a)).min(255) as u8;
                b_px[2] = ((u16::from(b_px[2]) * 255) / u16::from(a)).min(255) as u8;
            }
        }
        Some(downsample_rgba_box(
            &rgba,
            src_render_size as u32,
            src_render_size as u32,
            ICON_EXPORT_SIZE,
            ICON_EXPORT_SIZE,
        ))
    }

    fn extract_private_exe_icon_rgba(path: &str) -> Option<Vec<u8>> {
        if !path.to_ascii_lowercase().ends_with(".exe") {
            return None;
        }
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let mut hicon: HICON = null_mut();
        // SAFETY: Requests 1 icon at 128×128 from PE resources; destroys `hicon` right after conversion.
        let extracted = unsafe {
            PrivateExtractIconsW(
                wide.as_ptr(),
                0,
                EXTRACT_SRC_SIZE,
                EXTRACT_SRC_SIZE,
                &raw mut hicon,
                null_mut(),
                1,
                0,
            )
        };
        if extracted == 0 || hicon.is_null() {
            return None;
        }
        let rgba = hicon_to_rgba64(hicon, EXTRACT_SRC_SIZE);
        unsafe {
            DestroyIcon(hicon);
        }
        rgba
    }

    pub fn extract_file_icon_rgba(path: &str) -> Option<Vec<u8>> {
        if path.trim().is_empty() {
            return None;
        }
        // 1. Prefer high-res 128×128 Shell Item Image Factory (handles .lnk, .exe, and UWP targets cleanly)
        if let Some(rgba) = extract_shell_item_image_rgba(path) {
            return Some(rgba);
        }
        // 2. Fallback to 128×128 PE resource icon extraction for .exe binaries
        if let Some(rgba) = extract_private_exe_icon_rgba(path) {
            return Some(rgba);
        }
        // 3. Final fallback to SHGetFileInfoW
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is null-terminated UTF-16; owned `shfi.hIcon` is destroyed right after conversion.
        unsafe {
            let mut shfi: SHFILEINFOW = MaybeUninit::zeroed().assume_init();
            let res = SHGetFileInfoW(
                wide.as_ptr(),
                0,
                &raw mut shfi,
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_LARGEICON,
            );
            if res == 0 || shfi.hIcon.is_null() {
                return None;
            }
            let rgba = hicon_to_rgba64(shfi.hIcon, ICON_EXPORT_SIZE as i32);
            DestroyIcon(shfi.hIcon);
            rgba
        }
    }

    fn is_generic_host_exe(exe_path: &str) -> bool {
        let stem = Path::new(exe_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        matches!(
            stem.as_str(),
            "applicationframehost"
                | "javaw"
                | "java"
                | "pythonw"
                | "python"
                | "electron"
                | "kanso-daemon"
        )
    }

    pub fn extract_window_icon_rgba(hwnd_val: isize, exe_path: &str) -> Option<Vec<u8>> {
        // For normal desktop apps (Chrome, Zen, Explorer, VS Code, Terminal, Antigravity),
        // prefer the crisp 128×128 file icon over tiny 16×16/32×32 `WM_GETICON` handles.
        if !exe_path.trim().is_empty()
            && !is_generic_host_exe(exe_path)
            && let Some(rgba) = extract_file_icon_rgba(exe_path)
        {
            return Some(rgba);
        }

        let hwnd = hwnd_val as HWND;
        if !hwnd.is_null() {
            for kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
                let mut result: usize = 0;
                // SAFETY: `SendMessageTimeoutW` safely aborts if window doesn't respond in 40ms.
                let ok = unsafe {
                    SendMessageTimeoutW(
                        hwnd,
                        WM_GETICON,
                        kind as usize,
                        0,
                        SMTO_ABORTIFHUNG,
                        40,
                        &raw mut result,
                    )
                };
                if ok != 0 && result != 0 {
                    // Borrowed HICON from target window — do NOT call DestroyIcon on it.
                    if let Some(rgba) = hicon_to_rgba64(result as HICON, ICON_EXPORT_SIZE as i32) {
                        return Some(rgba);
                    }
                }
            }

            for idx in [GCLP_HICON, GCLP_HICONSM] {
                // SAFETY: Reading window class icon handle.
                let icon_ptr = unsafe { GetClassLongPtrW(hwnd, idx) };
                if icon_ptr != 0
                    && let Some(rgba) = hicon_to_rgba64(icon_ptr as HICON, ICON_EXPORT_SIZE as i32)
                {
                    return Some(rgba);
                }
            }
        }

        extract_file_icon_rgba(exe_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_exe_stem_from_ascii_and_utf16_lnk_bytes() {
        let ascii = b"prefix\0C:\\Program Files\\Zen Browser\\zen.exe\0suffix";
        assert_eq!(
            extract_exe_stem_from_lnk_bytes(ascii).as_deref(),
            Some("zen")
        );

        let mut utf16_bytes = Vec::new();
        for u in r"C:\Windows\explorer.exe".encode_utf16() {
            utf16_bytes.extend_from_slice(&u.to_le_bytes());
        }
        utf16_bytes.extend_from_slice(&[0, 0]);
        assert_eq!(
            extract_exe_stem_from_lnk_bytes(&utf16_bytes).as_deref(),
            Some("explorer")
        );
    }

    #[test]
    fn box_downsampler_preserves_premultiplied_edges() {
        // 2x2 image: two opaque white pixels + two transparent black pixels -> 1x1 must remain pure white @ ~50% alpha, not grey!
        let src = [
            255, 255, 255, 255, 255, 255, 255, 255, // top row white opaque
            0, 0, 0, 0, 0, 0, 0, 0, // bottom row transparent
        ];
        let out = downsample_rgba_box(&src, 2, 2, 1, 1);
        assert_eq!(out, vec![255, 255, 255, 128]);
    }

    #[cfg(target_os = "windows")]
    mod win_tests {
        use super::*;
        use std::mem::size_of;
        use std::ptr::null_mut;
        use std::sync::Mutex;
        use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CW_USEDEFAULT, CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyIcon,
            DestroyWindow, HICON, ICON_BIG, ICONINFO, IsIconic, RegisterClassExW, SW_MINIMIZE,
            SW_SHOW, SW_SHOWNOACTIVATE, SendMessageW, ShowWindow, WM_SETICON, WNDCLASSEXW,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP,
        };

        static WIN_ENUM_TEST_LOCK: Mutex<()> = Mutex::new(());

        unsafe extern "system" fn test_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        struct TestWindow {
            hwnd: HWND,
        }

        impl TestWindow {
            fn create(title: &str, ex_style: u32, style: u32, show_cmd: i32) -> Self {
                let class_name: Vec<u16> = "KansoWin32EnumTestClass\0".encode_utf16().collect();
                let title_w: Vec<u16> = format!("{title}\0").encode_utf16().collect();
                // SAFETY: Creating a test HWND owned by `TestWindow` and cleaned up in `Drop`.
                unsafe {
                    let hinstance = GetModuleHandleW(null_mut());
                    let mut wc: WNDCLASSEXW = std::mem::zeroed();
                    wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
                    wc.lpfnWndProc = Some(test_wnd_proc);
                    wc.hInstance = hinstance;
                    wc.lpszClassName = class_name.as_ptr();
                    let _ = RegisterClassExW(&raw const wc);

                    let hwnd = CreateWindowExW(
                        ex_style,
                        class_name.as_ptr(),
                        title_w.as_ptr(),
                        style,
                        CW_USEDEFAULT,
                        CW_USEDEFAULT,
                        320,
                        240,
                        null_mut(),
                        null_mut(),
                        hinstance,
                        null_mut(),
                    );
                    assert!(!hwnd.is_null(), "CreateWindowExW failed for {title}");
                    let _ = ShowWindow(hwnd, show_cmd);
                    Self { hwnd }
                }
            }

            fn hwnd_raw(&self) -> isize {
                self.hwnd as isize
            }
        }

        impl Drop for TestWindow {
            fn drop(&mut self) {
                // SAFETY: Destroying test HWND created in `TestWindow::create`.
                unsafe {
                    let _ = DestroyWindow(self.hwnd);
                }
            }
        }

        #[test]
        fn enumerate_excluding_hwnd_includes_same_process_studio_window_and_excludes_overlay() {
            let _guard = WIN_ENUM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let studio = TestWindow::create("Kanso Studio", 0, WS_OVERLAPPEDWINDOW, SW_SHOW);
            let overlay = TestWindow::create(
                "Kanso Taskbar",
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                WS_POPUP,
                SW_SHOWNOACTIVATE,
            );

            let listed = enumerate_taskbar_windows_excluding(&[overlay.hwnd_raw()]);
            assert!(
                listed.iter().any(|w| w.hwnd == studio.hwnd_raw()),
                "same-process Studio window should appear in taskbar enumeration: {listed:?}"
            );
            assert!(
                !listed.iter().any(|w| w.hwnd == overlay.hwnd_raw()),
                "excluded overlay HWND must not appear in taskbar enumeration: {listed:?}"
            );

            // Minimized Studio must still remain in the taskbar and restore via `focus_window`.
            unsafe {
                let _ = ShowWindow(studio.hwnd, SW_MINIMIZE);
            }
            let listed_min = enumerate_taskbar_windows_excluding(&[overlay.hwnd_raw()]);
            let studio_min = listed_min
                .iter()
                .find(|w| w.hwnd == studio.hwnd_raw())
                .expect("minimized Studio window should still be enumerated");
            assert!(studio_min.is_minimized);

            crate::actions::focus_window(studio.hwnd_raw());
            unsafe {
                assert_eq!(IsIconic(studio.hwnd), 0);
            }

            // Legacy PID exclusion still excludes same-process windows when requested.
            let pid_excluded = enumerate_taskbar_windows(std::process::id());
            assert!(!pid_excluded.iter().any(|w| w.hwnd == studio.hwnd_raw()));

            let studio_hwnd = studio.hwnd_raw();
            drop(studio);
            let after_drop = enumerate_taskbar_windows_excluding(&[overlay.hwnd_raw()]);
            assert!(!after_drop.iter().any(|w| w.hwnd == studio_hwnd));
        }

        #[test]
        fn kanso_daemon_prefers_window_icon_via_wm_geticon() {
            let _guard = WIN_ENUM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let win = TestWindow::create("Kanso Studio", 0, WS_OVERLAPPEDWINDOW, SW_SHOW);

            // SAFETY: Creating a solid 16×16 HICON and attaching it via `WM_SETICON`.
            let hicon: HICON = unsafe {
                let bgra = vec![0xFFu8; 16 * 16 * 4];
                let color_bm = CreateBitmap(16, 16, 1, 32, bgra.as_ptr().cast());
                let mask_bits = [0u8; 32];
                let mask_bm = CreateBitmap(16, 16, 1, 1, mask_bits.as_ptr().cast());
                let info = ICONINFO {
                    fIcon: 1,
                    xHotspot: 0,
                    yHotspot: 0,
                    hbmMask: mask_bm,
                    hbmColor: color_bm,
                };
                let icon = CreateIconIndirect(&raw const info);
                let _ = DeleteObject(color_bm);
                let _ = DeleteObject(mask_bm);
                assert!(!icon.is_null());
                SendMessageW(win.hwnd, WM_SETICON, ICON_BIG as usize, icon as isize);
                icon
            };

            let rgba = extract_window_icon_rgba(
                win.hwnd_raw(),
                "C:\\Program Files\\Kanso\\kanso-daemon.exe",
            );
            unsafe {
                let _ = DestroyIcon(hicon);
            }

            let rgba = rgba.expect("expected WM_GETICON RGBA for kanso-daemon");
            assert_eq!(rgba.len(), (ICON_EXPORT_SIZE * ICON_EXPORT_SIZE * 4) as usize);
            assert!(rgba.chunks_exact(4).any(|px| px[3] > 0));
        }
    }
}
