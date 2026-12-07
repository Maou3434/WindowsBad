//! Zero-registry global `Win + 1`..`Win + 0` (and `Win + Shift + 1..0`) keyboard hook.
//!
//! Uses a purely in-memory `WH_KEYBOARD_LL` hook that only intercepts `Win + <digit>`
//! when Kanso's shortcut toggle is active, never touches the Windows Registry,
//! and cleanly unhooks on quit, crash, or `restore_native_taskbar_now()`.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Trigger emitted when the user presses `Win + 1..0` (or `Win + Shift + 1..0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WinNumberHotkey {
    /// Zero-based taskbar slot index (`0` = `Win+1` ... `9` = `Win+0`).
    pub slot_index: usize,
    /// `true` when `Shift` was held (`Win + Shift + <num>` -> launch a new instance).
    pub new_instance: bool,
}

/// Virtual key code for `'A'` (`Win + A` toggles Kanso Notch and suppresses native Quick Settings).
pub const VK_NOTCH_TOGGLE: u32 = 0x41;

/// Maps Win32 virtual key codes `'1'..='9'` and `'0'` to zero-based taskbar indices `0..=9`.
#[must_use]
pub const fn map_vk_to_taskbar_slot(vk: u32) -> Option<usize> {
    match vk {
        0x31..=0x39 => Some((vk - 0x31) as usize),
        0x30 => Some(9),
        _ => None,
    }
}

/// Registers an optional `Win + A` toggle handler for **Kanso Notch** on the shared
/// `WH_KEYBOARD_LL` hook, suppressing Windows' native Quick Settings flyout while enabled.
pub fn set_notch_toggle_handler<F>(enabled: Arc<AtomicBool>, on_toggle: F)
where
    F: Fn() + Send + Sync + 'static,
{
    #[cfg(target_os = "windows")]
    {
        win_imp::set_notch_toggle_handler(enabled, on_toggle);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (enabled, on_toggle);
    }
}

/// Starts the background `WH_KEYBOARD_LL` thread and invokes `on_trigger` off the hook thread.
pub fn start_win_number_hook<F>(enabled: Arc<AtomicBool>, on_trigger: F)
where
    F: Fn(WinNumberHotkey) + Send + Sync + 'static,
{
    #[cfg(target_os = "windows")]
    {
        win_imp::start_win_number_hook(enabled, on_trigger);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (enabled, on_trigger);
    }
}

/// Stops and unhooks the `WH_KEYBOARD_LL` listener cleanly.
pub fn stop_win_number_hook() {
    #[cfg(target_os = "windows")]
    {
        win_imp::stop_win_number_hook();
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::*;
    use std::mem::size_of;
    use std::ptr::null_mut;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::{self, Sender};
    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
        VK_CONTROL, VK_LWIN, VK_MENU, VK_NONAME, VK_RWIN, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PostThreadMessageW,
        SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
        WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    static HOOK_ENABLED: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
    static HOTKEY_TX: Mutex<Option<Sender<WinNumberHotkey>>> = Mutex::new(None);
    static NOTCH_ENABLED: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
    static NOTCH_TX: Mutex<Option<Sender<()>>> = Mutex::new(None);
    static NOTCH_KEY_HELD: AtomicBool = AtomicBool::new(false);
    static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

    fn is_enabled() -> bool {
        HOOK_ENABLED
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|flag| flag.load(Ordering::Relaxed)))
            .unwrap_or(false)
    }

    fn is_notch_enabled() -> bool {
        NOTCH_ENABLED
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|flag| flag.load(Ordering::Relaxed)))
            .unwrap_or(false)
    }

    fn key_down(vk: u16) -> bool {
        // SAFETY: Querying virtual key state has no pointer invariants.
        let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
        (state as u16 & 0x8000) != 0
    }

    fn suppress_start_menu_on_win_release() {
        let mut inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_NONAME,
                        wScan: 0,
                        dwFlags: 0,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_NONAME,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
        ];
        // SAFETY: Passing stack-allocated valid `INPUT` structs; `VK_NONAME` is marked `LLKHF_INJECTED` so the hook ignores it.
        unsafe {
            SendInput(inputs.len() as u32, inputs.as_mut_ptr(), size_of::<INPUT>() as i32);
        }
    }

    unsafe extern "system" fn low_level_kb_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 {
            let msg = wparam as u32;
            // SAFETY: `lparam` points to a valid `KBDLLHOOKSTRUCT` when `code >= 0` in `WH_KEYBOARD_LL`.
            let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            if (msg == WM_KEYUP || msg == WM_SYSKEYUP) && kb.vkCode == VK_NOTCH_TOGGLE {
                NOTCH_KEY_HELD.store(false, Ordering::Release);
            } else if (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN)
                && (kb.flags & LLKHF_INJECTED) == 0
            {
                let win_held = key_down(VK_LWIN) || key_down(VK_RWIN);
                let ctrl_or_alt = key_down(VK_CONTROL) || key_down(VK_MENU);
                if win_held && !ctrl_or_alt {
                    if kb.vkCode == VK_NOTCH_TOGGLE
                        && !key_down(VK_SHIFT)
                        && is_notch_enabled()
                    {
                        if !NOTCH_KEY_HELD.swap(true, Ordering::AcqRel)
                            && let Ok(guard) = NOTCH_TX.lock()
                            && let Some(tx) = guard.as_ref()
                        {
                            let _ = tx.send(());
                        }
                        suppress_start_menu_on_win_release();
                        return 1;
                    }
                    if is_enabled()
                        && let Some(slot_index) = map_vk_to_taskbar_slot(kb.vkCode)
                    {
                        let new_instance = key_down(VK_SHIFT);
                        if let Ok(guard) = HOTKEY_TX.lock()
                            && let Some(tx) = guard.as_ref()
                        {
                            let _ = tx.send(WinNumberHotkey {
                                slot_index,
                                new_instance,
                            });
                        }
                        suppress_start_menu_on_win_release();
                        return 1;
                    }
                }
            }
        }

        // SAFETY: Forwarding unhandled events to the next hook in the Windows hook chain.
        unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
    }

    pub fn set_notch_toggle_handler<F>(enabled: Arc<AtomicBool>, on_toggle: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        if let Ok(mut guard) = NOTCH_ENABLED.lock() {
            *guard = Some(enabled);
        }
        let (tx, rx) = mpsc::channel::<()>();
        if let Ok(mut guard) = NOTCH_TX.lock() {
            *guard = Some(tx);
        }
        let _ = std::thread::Builder::new()
            .name("kanso-notch-hotkey-dispatch".to_owned())
            .spawn(move || {
                while rx.recv().is_ok() {
                    on_toggle();
                }
            });
    }

    pub fn start_win_number_hook<F>(enabled: Arc<AtomicBool>, on_trigger: F)
    where
        F: Fn(WinNumberHotkey) + Send + Sync + 'static,
    {
        if let Ok(mut guard) = HOOK_ENABLED.lock() {
            *guard = Some(enabled);
        }

        let (tx, rx) = mpsc::channel::<WinNumberHotkey>();
        if let Ok(mut guard) = HOTKEY_TX.lock() {
            *guard = Some(tx);
        }

        if HOOK_THREAD_ID.load(Ordering::Acquire) != 0 {
            return;
        }

        let _ = std::thread::Builder::new()
            .name("kanso-win-hotkey-dispatch".to_owned())
            .spawn(move || {
                while let Ok(hotkey) = rx.recv() {
                    on_trigger(hotkey);
                }
            });

        let _ = std::thread::Builder::new()
            .name("kanso-win-hotkey-hook".to_owned())
            .spawn(|| {
                // SAFETY: `GetCurrentThreadId` returns this thread's OS ID.
                let tid = unsafe { GetCurrentThreadId() };
                HOOK_THREAD_ID.store(tid, Ordering::Release);

                // SAFETY: Installing a process-wide low-level keyboard hook serviced by this message loop.
                let hook = unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_kb_proc), null_mut(), 0)
                };
                if hook.is_null() {
                    HOOK_THREAD_ID.store(0, Ordering::Release);
                    return;
                }

                // SAFETY: `MSG` is a plain Win32 C struct where all-zeros is valid before `GetMessageW` fills it.
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                loop {
                    // SAFETY: Pumping thread messages until `WM_QUIT` or fatal error (`-1`).
                    let ret = unsafe { GetMessageW(&raw mut msg, null_mut(), 0, 0) };
                    if ret <= 0 {
                        break;
                    }
                }

                // SAFETY: `hook` is a valid `HHOOK` returned by `SetWindowsHookExW`.
                unsafe {
                    UnhookWindowsHookEx(hook);
                }
                HOOK_THREAD_ID.store(0, Ordering::Release);
            });
    }

    pub fn stop_win_number_hook() {
        if let Ok(mut guard) = HOTKEY_TX.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = NOTCH_TX.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = NOTCH_ENABLED.lock() {
            *guard = None;
        }
        NOTCH_KEY_HELD.store(false, Ordering::Release);
        let tid = HOOK_THREAD_ID.swap(0, Ordering::AcqRel);
        if tid != 0 {
            // SAFETY: Posting `WM_QUIT` to our own hook thread ID to exit `GetMessageW` and unhook cleanly.
            unsafe {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_digit_keys_to_taskbar_slots() {
        assert_eq!(map_vk_to_taskbar_slot(0x31), Some(0)); // '1'
        assert_eq!(map_vk_to_taskbar_slot(0x35), Some(4)); // '5'
        assert_eq!(map_vk_to_taskbar_slot(0x39), Some(8)); // '9'
        assert_eq!(map_vk_to_taskbar_slot(0x30), Some(9)); // '0'
        assert_eq!(map_vk_to_taskbar_slot(0x41), None); // 'A'
    }
}
