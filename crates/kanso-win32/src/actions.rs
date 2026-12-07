//! Live desktop window switching, application launching, and Windows 11 shell triggers.

/// Focuses `hwnd` (restoring it if minimized), without minimizing an already-focused window.
pub fn focus_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        win_imp::focus_window(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

/// Focuses `hwnd` (restoring it if minimized), or minimizes it if it is already focused.
pub fn focus_or_toggle_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        win_imp::focus_or_toggle_window(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

/// Minimizes the target window.
pub fn minimize_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        win_imp::minimize_window(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

/// Sends `WM_CLOSE` to politely close the target window.
pub fn close_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        win_imp::close_window(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

/// Launches a `.lnk` shortcut or executable via `ShellExecuteW`.
pub fn launch_shortcut(path: &str) {
    #[cfg(target_os = "windows")]
    {
        win_imp::launch_shortcut(path);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
    }
}

/// Opens the native Windows 11 Start Menu (`Win`).
pub fn open_start_menu() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(None);
    }
}

/// Opens Windows Search (`Win + S`).
pub fn open_search() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x53)); // 'S'
    }
}

/// Opens Windows Task View (`Win + Tab`).
pub fn open_task_view() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x09)); // VK_TAB
    }
}

/// Toggles system media play/pause (`VK_MEDIA_PLAY_PAUSE`).
pub fn media_play_pause() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xB3);
    }
}

/// Skips to the next media track (`VK_MEDIA_NEXT_TRACK`).
pub fn media_next() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xB0);
    }
}

/// Skips to the previous media track (`VK_MEDIA_PREV_TRACK`).
pub fn media_prev() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xB1);
    }
}

/// Toggles master system volume mute (`VK_VOLUME_MUTE`).
pub fn toggle_volume_mute() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xAD);
    }
}

/// Opens Windows Quick Settings (`Win + A`).
pub fn open_quick_settings() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x41)); // 'A'
    }
}

/// Opens Windows Notification Center & Calendar (`Win + N`).
pub fn open_notifications() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x4E)); // 'N'
    }
}

/// Toggles Show Desktop (`Win + D`).
pub fn show_desktop() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x44)); // 'D'
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use std::mem::size_of;
    use std::ptr::null;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_LWIN,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow,
        GetWindowThreadProcessId, IsIconic, IsWindow, PostMessageW, SW_MINIMIZE, SW_RESTORE,
        SW_SHOWNORMAL, SetForegroundWindow, ShowWindow, SwitchToThisWindow, WM_CLOSE,
    };

    pub fn focus_window(hwnd_val: isize) {
        let hwnd = hwnd_val as HWND;
        // SAFETY: Validating live HWND and performing standard Win32 restore/foreground activation.
        unsafe {
            if hwnd.is_null() || IsWindow(hwnd) == 0 {
                return;
            }
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }

            let _ = AllowSetForegroundWindow(ASFW_ANY);

            let fg = GetForegroundWindow();
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if !fg.is_null() {
                GetWindowThreadProcessId(fg, std::ptr::null_mut())
            } else {
                0
            };
            let target_tid = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());

            let attached_fg =
                fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
            let attached_target = target_tid != 0
                && target_tid != cur_tid
                && target_tid != fg_tid
                && AttachThreadInput(cur_tid, target_tid, 1) != 0;

            BringWindowToTop(hwnd);
            let ok = SetForegroundWindow(hwnd) != 0;

            if attached_target {
                AttachThreadInput(cur_tid, target_tid, 0);
            }
            if attached_fg {
                AttachThreadInput(cur_tid, fg_tid, 0);
            }

            if !ok || GetForegroundWindow() != hwnd {
                SwitchToThisWindow(hwnd, 1);
            }
        }
    }

    pub fn focus_or_toggle_window(hwnd_val: isize) {
        let hwnd = hwnd_val as HWND;
        // SAFETY: Standard Win32 minimize check before delegating to `focus_window`.
        unsafe {
            if hwnd.is_null() || IsWindow(hwnd) == 0 {
                return;
            }
            let fg = GetForegroundWindow();
            if fg == hwnd && IsIconic(hwnd) == 0 {
                ShowWindow(hwnd, SW_MINIMIZE);
                return;
            }
        }
        focus_window(hwnd_val);
    }

    pub fn minimize_window(hwnd_val: isize) {
        let hwnd = hwnd_val as HWND;
        if !hwnd.is_null() {
            // SAFETY: Valid top-level window handle.
            unsafe {
                ShowWindow(hwnd, SW_MINIMIZE);
            }
        }
    }

    pub fn close_window(hwnd_val: isize) {
        let hwnd = hwnd_val as HWND;
        if !hwnd.is_null() {
            // SAFETY: Valid top-level window handle.
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }

    pub fn launch_shortcut(path: &str) {
        if path.trim().is_empty() {
            return;
        }
        let open_w: Vec<u16> = "open\0".encode_utf16().collect();
        let file_w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: Null-terminated UTF-16 verb and file path passed to `ShellExecuteW`.
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                open_w.as_ptr(),
                file_w.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
        }
    }

    fn key_input(vk: u16, flags: u32) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    pub fn send_single_vk(vk: u16) {
        let inputs = [key_input(vk, 0), key_input(vk, KEYEVENTF_KEYUP)];
        // SAFETY: Contiguous array of two initialized `INPUT` structs.
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            );
        }
    }

    pub fn send_win_chord(key: Option<u16>) {
        let mut inputs = Vec::with_capacity(4);
        inputs.push(key_input(VK_LWIN, 0));
        if let Some(vk) = key {
            inputs.push(key_input(vk, 0));
            inputs.push(key_input(vk, KEYEVENTF_KEYUP));
        }
        inputs.push(key_input(VK_LWIN, KEYEVENTF_KEYUP));
        // SAFETY: Contiguous array of initialized `INPUT` structs.
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            );
        }
    }
}
