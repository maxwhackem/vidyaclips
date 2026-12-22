//! PrtScrn, taken before Windows sees it.
//!
//! Windows owns PrtScrn: the Snipping Tool takes the press before any window
//! or `RegisterHotKey` registration can. A low-level keyboard hook sees the
//! key first and can swallow it. The hook is installed only while something
//! needs the key, and it hands the press to one of two places:
//!
//! - **Capture:** the settings hotkey field has focus, so the press is posted
//!   to that field as a key-down and the field records "PrintScreen".
//! - **Screenshot:** the screenshot hotkey is a bare PrtScrn, so the press is
//!   posted to the tray window. Ctrl/Alt/Shift/Win combinations pass through.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, HHOOK, KBDLLHOOKSTRUCT, PostMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// Posted to the tray window when a bare PrtScrn goes down.
pub const WM_APP_PRINTSCREEN: u32 = WM_APP + 4;

const VK_SNAPSHOT: u32 = 0x2C;
/// Shift, Ctrl, Alt, and both Windows keys.
const MODIFIER_KEYS: [i32; 5] = [0x10, 0x11, 0x12, 0x5B, 0x5C];

/// Tray window that receives `WM_APP_PRINTSCREEN`.
static TARGET: AtomicIsize = AtomicIsize::new(0);
/// The screenshot hotkey is a bare PrtScrn.
static WANT_SCREENSHOT: AtomicBool = AtomicBool::new(false);
/// Hotkey field waiting for a key, or 0.
static CAPTURE: AtomicIsize = AtomicIsize::new(0);
static HOOK: AtomicIsize = AtomicIsize::new(0);
/// True between a swallowed key-down and its key-up.
static KEY_DOWN: AtomicBool = AtomicBool::new(false);

/// Screenshot hotkey is a bare PrtScrn: post presses to `target`.
pub fn watch_screenshot_key(target: HWND) -> windows::core::Result<()> {
    TARGET.store(target.0 as isize, Ordering::SeqCst);
    WANT_SCREENSHOT.store(true, Ordering::SeqCst);
    refresh()
}

/// The screenshot hotkey is no longer a bare PrtScrn.
pub fn unwatch_screenshot_key() {
    WANT_SCREENSHOT.store(false, Ordering::SeqCst);
    let _ = refresh();
}

/// A hotkey field gained focus: the next PrtScrn goes to it.
pub fn begin_capture(field: HWND) -> windows::core::Result<()> {
    CAPTURE.store(field.0 as isize, Ordering::SeqCst);
    refresh()
}

/// The hotkey field lost focus or closed.
pub fn end_capture() {
    CAPTURE.store(0, Ordering::SeqCst);
    let _ = refresh();
}

/// Drop every use of the hook and remove it. Used at shutdown.
pub fn remove() {
    WANT_SCREENSHOT.store(false, Ordering::SeqCst);
    CAPTURE.store(0, Ordering::SeqCst);
    TARGET.store(0, Ordering::SeqCst);
    let _ = refresh();
}

/// Install the hook when something wants it, remove it when nothing does.
fn refresh() -> windows::core::Result<()> {
    let wanted = WANT_SCREENSHOT.load(Ordering::SeqCst) || CAPTURE.load(Ordering::SeqCst) != 0;
    let installed = HOOK.load(Ordering::SeqCst) != 0;
    if wanted && !installed {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), Some(instance), 0)?;
            HOOK.store(hook.0 as isize, Ordering::SeqCst);
        }
    } else if !wanted && installed {
        let hook = HOOK.swap(0, Ordering::SeqCst);
        KEY_DOWN.store(false, Ordering::SeqCst);
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(hook as *mut c_void));
        }
    }
    Ok(())
}

fn modifier_held() -> bool {
    MODIFIER_KEYS
        .iter()
        .any(|&vk| unsafe { GetAsyncKeyState(vk) as u16 & 0x8000 != 0 })
}

/// Where a PrtScrn press goes right now, or `None` to let Windows have it.
fn route() -> Option<(HWND, u32)> {
    let field = CAPTURE.load(Ordering::SeqCst);
    if field != 0 {
        // Capture takes every PrtScrn, with or without modifiers, so
        // Ctrl+PrtScrn can be recorded as well.
        return Some((HWND(field as *mut c_void), WM_KEYDOWN));
    }
    if WANT_SCREENSHOT.load(Ordering::SeqCst) && !modifier_held() {
        let target = TARGET.load(Ordering::SeqCst);
        if target != 0 {
            return Some((HWND(target as *mut c_void), WM_APP_PRINTSCREEN));
        }
    }
    None
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        if info.vkCode == VK_SNAPSHOT {
            let msg = wparam.0 as u32;
            if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) {
                if let Some((hwnd, message)) = route() {
                    // Key repeat sends more key-downs; only the first is posted.
                    if !KEY_DOWN.swap(true, Ordering::SeqCst) {
                        let _ = PostMessageW(
                            Some(hwnd),
                            message,
                            WPARAM(VK_SNAPSHOT as usize),
                            LPARAM(0),
                        );
                    }
                    return LRESULT(1);
                }
            } else if matches!(msg, WM_KEYUP | WM_SYSKEYUP) && KEY_DOWN.swap(false, Ordering::SeqCst)
            {
                // Swallow the release of the press we swallowed.
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}
