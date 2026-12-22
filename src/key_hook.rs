//! Bare PrtScrn as the screenshot hotkey.
//!
//! Windows owns PrtScrn: the Snipping Tool can take it before any app starts,
//! so `RegisterHotKey` for that key may fail, and when it succeeds the shell
//! can still act on the press. A low-level keyboard hook sees the key first
//! and can swallow it. The hook is only installed while the screenshot hotkey
//! is a bare PrtScrn, and it lets Ctrl/Alt/Shift/Win combinations through.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, HHOOK, KBDLLHOOKSTRUCT, PostMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// Posted to the tray window when the key goes down.
pub const WM_APP_PRINTSCREEN: u32 = WM_APP + 4;

const VK_SNAPSHOT: u32 = 0x2C;
/// Shift, Ctrl, Alt, and both Windows keys.
const MODIFIER_KEYS: [i32; 5] = [0x10, 0x11, 0x12, 0x5B, 0x5C];

static TARGET: AtomicIsize = AtomicIsize::new(0);
static HOOK: AtomicIsize = AtomicIsize::new(0);
/// True between a swallowed key-down and its key-up, so repeats and the
/// release are handled as one press.
static KEY_DOWN: AtomicBool = AtomicBool::new(false);

/// Start swallowing bare PrtScrn and posting `WM_APP_PRINTSCREEN` to `target`.
/// Must be called on the thread that pumps the window's messages.
pub fn install(target: HWND) -> windows::core::Result<()> {
    remove();
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), Some(instance), 0)?;
        TARGET.store(target.0 as isize, Ordering::SeqCst);
        HOOK.store(hook.0 as isize, Ordering::SeqCst);
    }
    Ok(())
}

/// Remove the hook if one is installed. Harmless when none is.
pub fn remove() {
    let hook = HOOK.swap(0, Ordering::SeqCst);
    if hook != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(hook as *mut c_void));
        }
    }
    TARGET.store(0, Ordering::SeqCst);
    KEY_DOWN.store(false, Ordering::SeqCst);
}

fn modifier_held() -> bool {
    MODIFIER_KEYS
        .iter()
        .any(|&vk| unsafe { GetAsyncKeyState(vk) as u16 & 0x8000 != 0 })
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        if info.vkCode == VK_SNAPSHOT {
            let msg = wparam.0 as u32;
            if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) && !modifier_held() {
                // Key repeat sends further key-downs; only the first one counts.
                if !KEY_DOWN.swap(true, Ordering::SeqCst) {
                    let target = TARGET.load(Ordering::SeqCst);
                    if target != 0 {
                        let _ = PostMessageW(
                            Some(HWND(target as *mut c_void)),
                            WM_APP_PRINTSCREEN,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                return LRESULT(1);
            }
            if matches!(msg, WM_KEYUP | WM_SYSKEYUP) && KEY_DOWN.swap(false, Ordering::SeqCst) {
                // Swallow the release of the press we swallowed.
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}
