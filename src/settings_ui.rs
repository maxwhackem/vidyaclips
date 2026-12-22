//! The settings window.
//!
//! Plain Win32 controls, no toolkit and no webview: the whole window is a few
//! hundred lines and opens instantly. It edits a copy of [`Settings`]; nothing
//! touches the live recorder until Save is pressed.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, COLOR_BTNFACE, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DeleteObject, EndPaint, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_NORMAL,
    FrameRect, GetDC, GetTextExtentPoint32W, HBRUSH, HDC, HFONT, HGDIOBJ, PAINTSTRUCT, ReleaseDC,
    ScreenToClient, SelectObject, SetBkMode, SetTextColor, TextOutW, UpdateWindow, TRANSPARENT,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    ICC_TAB_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, NMHDR, TCIF_TEXT, TCITEMW,
    TCM_GETCURSEL, TCM_INSERTITEMW, TCN_SELCHANGE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
use windows::Win32::UI::Shell::{
    BIF_EDITBOX, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW,
    SHGetPathFromIDListW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, w};

use crate::app::App;
use crate::capture::monitors;
use crate::config::{
    DEFAULT_FILENAME, DEFAULT_SHOT_FILENAME, Hotkey, MAX_AUDIO_KBPS, MAX_BITRATE_MBPS,
    MAX_CLIP_SECS, MAX_SHOT_JPEG_QUALITY, MIN_AUDIO_KBPS, MIN_BITRATE_MBPS, MIN_CLIP_SECS,
    MIN_SHORT_CLIP_SECS, MIN_SHOT_JPEG_QUALITY, Settings, preview_filename,
};
use crate::key_hook;

const ID_SAVE: i32 = 1; // IDOK, so Enter works through IsDialogMessage
const ID_CANCEL: i32 = 2; // IDCANCEL, same for Escape

const ID_CLIP: i32 = 100;
const ID_SHORT: i32 = 101;
const ID_HOTKEY_FULL: i32 = 102;
const ID_HOTKEY_SHORT: i32 = 103;
const ID_AUTOSTART: i32 = 104;
const ID_CODEC: i32 = 110;
const ID_FPS: i32 = 111;
const ID_BITRATE: i32 = 112;
const ID_RATE_CONTROL: i32 = 113;
const ID_MONITOR: i32 = 114;
const ID_CAPTURE: i32 = 115;
const ID_GAME: i32 = 120;
const ID_MIC: i32 = 121;
const ID_GAME_GAIN: i32 = 122;
const ID_MIC_GAIN: i32 = 123;
const ID_AUDIO_KBPS: i32 = 124;
const ID_OUT: i32 = 130;
const ID_BROWSE: i32 = 131;
const ID_TOAST_POSITION: i32 = 132;
const ID_TOAST_X: i32 = 133;
const ID_TOAST_Y: i32 = 134;
const ID_FILENAME: i32 = 135;
const ID_TOAST_ENABLED: i32 = 136;
const ID_TOAST_SOUND: i32 = 137;
const ID_TOAST_TEST: i32 = 138;
const ID_GITHUB: i32 = 139;
const ID_FILENAME_DEFAULT: i32 = 140;
const ID_FILENAME_HELP: i32 = 141;
const ID_TABS: i32 = 150;
const ID_SHOT_ENABLED: i32 = 151;
const ID_SHOT_HOTKEY: i32 = 152;
const ID_SHOT_FORMAT: i32 = 153;
const ID_SHOT_OUT: i32 = 154;
const ID_SHOT_BROWSE: i32 = 155;
const ID_SHOT_FILENAME: i32 = 156;
const ID_SHOT_FILENAME_DEFAULT: i32 = 157;
const ID_SHOT_TOAST: i32 = 158;
const ID_SHOT_QUALITY: i32 = 159;
const ID_SHOT_FILENAME_HELP: i32 = 160;
/// How far the Clips page moves down to make room for the tab strip.
const TAB_OFFSET: i32 = 30;

const CLIENT_W: i32 = 486;
const CLIENT_H: i32 = 726;

/// Shown (and opened) at the bottom left of the window. Static link: the app
/// itself never touches the network.
const REPO_URL: &str = "https://github.com/maxwhackem/vidyaclips";
const REPO_LABEL: &str = "Github";

/// Padding inside the help popup and the gap between it and the "?" button.
const HELP_PAD: i32 = 14;
const HELP_GAP: i32 = 6;

/// Shown in the popup behind the filename "?". One token per line: this is the
/// only place the list lives, so it can be as long as it needs to be.
const TOKEN_HELP: &str = "Plain text, replaced when you save:\n\
%fulldate% = 2026-12-13\n\
%time% = 20-01-44\n\
%year% = 2026\n\
%month% = 12\n\
%day% = 13\n\
%hour% = 20\n\
%minute% = 01\n\
%second% = 44\n\
%windowname% = title of the window in front\n\
%process% = its program, e.g. SonsOfTheForest\n\
Anything else is kept exactly as typed.";

/// Metrics the popup needs while painting, handed to it through GWLP_USERDATA
/// so the window procedure needs no globals.
struct HelpLayout {
    font: HFONT,
    line_height: i32,
}

/// 0x00BBGGRR packed colour, like Win32's RGB macro.
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

unsafe extern "system" fn help_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const HelpLayout;
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_invalid() && !ptr.is_null() {
                paint_help(hwnd, hdc, &*ptr);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        // Any click dismisses it; the "?" button brings it back.
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_DESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut HelpLayout;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn paint_help(hwnd: HWND, hdc: HDC, layout: &HelpLayout) {
    let mut rect = RECT::default();
    let _ = GetClientRect(hwnd, &mut rect);
    // One pixel frame, like a classic Windows tooltip.
    let border = CreateSolidBrush(rgb(128, 128, 128));
    let _ = FrameRect(hdc, &rect, border);
    let _ = DeleteObject(border.into());

    let old_font = SelectObject(hdc, HGDIOBJ(layout.font.0));
    let _ = SetBkMode(hdc, TRANSPARENT);
    let _ = SetTextColor(hdc, rgb(16, 16, 16));
    for (i, line) in TOKEN_HELP.lines().enumerate() {
        let text = wide(line);
        let y = HELP_PAD + i as i32 * layout.line_height;
        let _ = TextOutW(hdc, HELP_PAD, y, &text[..text.len() - 1]);
    }
    let _ = SelectObject(hdc, old_font);
}

fn register_help_class() -> Result<()> {
    static READY: AtomicBool = AtomicBool::new(false);
    if READY.load(Ordering::Relaxed) {
        return Ok(());
    }
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(help_proc),
            hInstance: instance,
            // The brush lives as long as the class does, like the system one.
            hbrBackground: CreateSolidBrush(rgb(255, 255, 225)),
            lpszClassName: w!("VidyaClipsHelp"),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            bail!("RegisterClassW(VidyaClipsHelp) failed");
        }
    }
    READY.store(true, Ordering::Relaxed);
    Ok(())
}

/// Posted to the tray window when this window goes away. Sending a message
/// instead of calling back into `App` keeps the two window procedures from
/// re-entering each other while a window is being destroyed.
pub const WM_APP_SETTINGS_CLOSED: u32 = WM_APP + 3;

#[derive(Clone, Copy, Default)]
struct Controls {
    clip: HWND,
    short: HWND,
    hotkey_full: HWND,
    hotkey_short: HWND,
    codec: HWND,
    fps: HWND,
    bitrate: HWND,
    rate_control: HWND,
    monitor: HWND,
    capture: HWND,
    game: HWND,
    mic: HWND,
    game_gain: HWND,
    mic_gain: HWND,
    audio_kbps: HWND,
    out: HWND,
    toast_position: HWND,
    toast_x: HWND,
    toast_y: HWND,
    toast_enabled: HWND,
    toast_sound: HWND,
    filename: HWND,
    help_button: HWND,
    link: HWND,
    autostart: HWND,
    tabs: HWND,
    shot_enabled: HWND,
    shot_hotkey: HWND,
    shot_format: HWND,
    shot_quality: HWND,
    shot_filename_help: HWND,
    shot_out: HWND,
    shot_filename: HWND,
    shot_toast: HWND,
}

pub struct Form {
    app: *mut App,
    /// Tray window, notified when this window closes.
    tray: HWND,
    settings: Settings,
    hwnd: HWND,
    font: HFONT,
    c: Controls,
    monitors: Vec<(String, String)>,
    /// The token popup, once it has been opened at least once.
    help_hwnd: HWND,
    /// Underlined copy of the UI font, so the repository link reads as a link.
    font_link: HFONT,
    /// Controls belonging to each tab page, shown or hidden as the tab changes.
    /// Index 0 is Clips, 1 is Screenshots; the Save bar is on every page.
    pages: [Vec<HWND>; 2],
}

impl Drop for Form {
    fn drop(&mut self) {
        unsafe {
            if !self.font.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font.0));
            }
            if !self.font_link.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font_link.0));
            }
        }
    }
}

/// Open (or create) the settings window. The caller keeps ownership of `app`
/// for the lifetime of the window, which is guaranteed to be shorter than the
/// tray window's.
pub unsafe fn open(app: *mut App, settings: Settings) -> Result<()> {
    register_class()?;
    let form = Box::new(Form {
        app,
        tray: (*app).hwnd,
        monitors: monitor_entries(),
        settings,
        hwnd: HWND::default(),
        font: create_font(),
        c: Controls::default(),
        help_hwnd: HWND::default(),
        font_link: create_font_with(true),
        pages: [Vec::new(), Vec::new()],
    });
    let form_ptr = Box::into_raw(form);

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: CLIENT_W,
        bottom: CLIENT_H,
    };
    AdjustWindowRect(&mut rect, style, false).ok();
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let x = (GetSystemMetrics(SM_CXSCREEN) - width) / 2;
    let y = (GetSystemMetrics(SM_CYSCREEN) - height) / 2;

    let instance = HINSTANCE(GetModuleHandleW(None)?.0);
    let hwnd = match CreateWindowExW(
        WS_EX_CONTROLPARENT,
        w!("VidyaClipsSettings"),
        w!("VidyaClips settings"),
        style,
        x.max(0),
        y.max(0),
        width,
        height,
        None,
        None,
        Some(instance),
        Some(form_ptr as *const c_void),
    ) {
        Ok(hwnd) => hwnd,
        Err(e) => {
            // WM_CREATE never ran, so reclaim the allocation (and font) here.
            drop(Box::from_raw(form_ptr));
            return Err(e).context("create settings window");
        }
    };

    (*app).settings_hwnd = Some(hwnd);
    let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
    let _ = SetForegroundWindow(hwnd);
    Ok(())
}

fn register_class() -> Result<()> {
    static READY: AtomicBool = AtomicBool::new(false);
    if READY.load(Ordering::Relaxed) {
        return Ok(());
    }
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hIcon: LoadIconW(Some(instance), PCWSTR(1 as *const u16)).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            // COLOR_BTNFACE + 1 asks Windows for the dialog-face brush.
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 as isize + 1) as *mut c_void),
            lpszClassName: w!("VidyaClipsSettings"),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            bail!("RegisterClassW(VidyaClipsSettings) failed");
        }
    }
    READY.store(true, Ordering::Relaxed);
    Ok(())
}

fn create_font() -> HFONT {
    create_font_with(false)
}

/// Same face and size as the rest of the window, optionally underlined.
fn create_font_with(underline: bool) -> HFONT {
    unsafe {
        CreateFontW(
            -13,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            if underline { 1 } else { 0 },
            0,
            DEFAULT_CHARSET,
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Segoe UI"),
        )
    }
}

// ---------------------------------------------------------------------------
// Control creation / reading
// ---------------------------------------------------------------------------

unsafe fn child(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: WINDOW_STYLE,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    font: HFONT,
) -> HWND {
    let text = wide(text);
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        class,
        PCWSTR(text.as_ptr()),
        style,
        x,
        y,
        w,
        h,
        Some(parent),
        Some(HMENU(id as isize as *mut c_void)),
        None,
        None,
    )
    .unwrap_or_default();
    if !font.0.is_null() {
        SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    }
    hwnd
}

unsafe fn label(p: HWND, text: &str, x: i32, y: i32, w: i32, h: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("STATIC"),
        text,
        WS_CHILD | WS_VISIBLE,
        0,
        x,
        y,
        w,
        h,
        font,
    )
}

unsafe fn group(p: HWND, text: &str, x: i32, y: i32, w: i32, h: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("BUTTON"),
        text,
        WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_GROUPBOX as u32),
        0,
        x,
        y,
        w,
        h,
        font,
    )
}

unsafe fn edit(p: HWND, text: &str, id: i32, x: i32, y: i32, w: i32, h: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("EDIT"),
        text,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        id,
        x,
        y,
        w,
        h,
        font,
    )
}

/// A read-only edit control that captures the next key combination instead of
/// requiring users to type a hotkey string.
unsafe fn hotkey_edit(
    parent: HWND,
    text: &str,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    font: HFONT,
) -> HWND {
    let hwnd = child(
        parent,
        w!("EDIT"),
        text,
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | WS_BORDER
            | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_READONLY as u32),
        id,
        x,
        y,
        w,
        h,
        font,
    );
    if !hwnd.0.is_null() {
        let old_proc = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, old_proc);
        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, hotkey_edit_proc as usize as isize);
    }
    hwnd
}

unsafe fn combo(p: HWND, id: i32, x: i32, y: i32, w: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("COMBOBOX"),
        "",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        id,
        x,
        y,
        w,
        200,
        font,
    )
}

unsafe fn check(p: HWND, text: &str, id: i32, x: i32, y: i32, w: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("BUTTON"),
        text,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        id,
        x,
        y,
        w,
        20,
        font,
    )
}

unsafe fn button(
    p: HWND,
    text: &str,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    default: bool,
    font: HFONT,
) -> HWND {
    let style = if default {
        BS_DEFPUSHBUTTON
    } else {
        BS_PUSHBUTTON
    };
    child(
        p,
        w!("BUTTON"),
        text,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(style as u32),
        id,
        x,
        y,
        w,
        h,
        font,
    )
}

unsafe fn text_of(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd).max(0) as usize;
    let mut buf = vec![0u16; len + 1];
    let n = GetWindowTextW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe fn set_text(hwnd: HWND, text: &str) {
    let text = wide(text);
    let _ = SetWindowTextW(hwnd, PCWSTR(text.as_ptr()));
}

unsafe fn combo_add(hwnd: HWND, text: &str) {
    let text = wide(text);
    SendMessageW(
        hwnd,
        CB_ADDSTRING,
        Some(WPARAM(0)),
        Some(LPARAM(text.as_ptr() as isize)),
    );
}

unsafe fn combo_select(hwnd: HWND, index: i32) {
    SendMessageW(
        hwnd,
        CB_SETCURSEL,
        Some(WPARAM(index.max(0) as usize)),
        Some(LPARAM(0)),
    );
}

unsafe fn combo_index(hwnd: HWND) -> i32 {
    SendMessageW(hwnd, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 as i32
}

unsafe fn check_state(hwnd: HWND) -> bool {
    SendMessageW(hwnd, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 == 1
}

unsafe fn set_check(hwnd: HWND, on: bool) {
    SendMessageW(
        hwnd,
        BM_SETCHECK,
        Some(WPARAM(if on { 1 } else { 0 })),
        Some(LPARAM(0)),
    );
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn num(v: f32) -> String {
    if (v - v.round()).abs() < 0.001 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

unsafe fn build(form: &mut Form, hwnd: HWND) {
    form.hwnd = hwnd;
    let f = form.font;
    let s = form.settings.clone();

    // The tab strip is created first so it sits below every page in z-order.
    init_tab_classes();
    form.c.tabs = child(
        hwnd,
        w!("SysTabControl32"),
        "",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP,
        ID_TABS,
        12,
        8,
        462,
        650,
        f,
    );
    tab_insert(form.c.tabs, 0, "Clips");
    tab_insert(form.c.tabs, 1, "Screenshots");

    // --- Clips page: laid out at the original coordinates, then moved down.
    let before_clips = children(hwnd);
    group(hwnd, "Buffer", 12, 12, 462, 108, f);
    label(hwnd, "Clip length", 26, 36, 78, 18, f);
    form.c.clip = edit(hwnd, &num(s.clip_secs), ID_CLIP, 108, 33, 56, 23, f);
    label(hwnd, "seconds", 170, 36, 52, 18, f);
    label(hwnd, "Short clip", 246, 36, 64, 18, f);
    form.c.short = edit(hwnd, &num(s.short_clip_secs), ID_SHORT, 314, 33, 52, 23, f);
    label(hwnd, "seconds", 372, 36, 52, 18, f);

    label(hwnd, "Full hotkey", 26, 64, 82, 18, f);
    form.c.hotkey_full = hotkey_edit(hwnd, &s.hotkey_save, ID_HOTKEY_FULL, 112, 61, 96, 23, f);
    label(hwnd, "Short hotkey", 232, 64, 90, 18, f);
    form.c.hotkey_short = hotkey_edit(hwnd, &s.hotkey_short, ID_HOTKEY_SHORT, 326, 61, 96, 23, f);

    form.c.autostart = check(
        hwnd,
        "Start the buffer automatically when VidyaClips launches",
        ID_AUTOSTART,
        26,
        85,
        340,
        f,
    );
    label(
        hwnd,
        "Click a hotkey box, then press a key or combination.",
        26,
        105,
        420,
        14,
        f,
    );

    group(hwnd, "Video", 12, 128, 462, 174, f);
    label(hwnd, "Codec", 26, 152, 44, 18, f);
    form.c.codec = combo(hwnd, ID_CODEC, 76, 149, 130, f);
    label(hwnd, "Frame rate", 226, 152, 66, 18, f);
    form.c.fps = combo(hwnd, ID_FPS, 296, 149, 74, f);

    label(hwnd, "Bitrate", 26, 182, 44, 18, f);
    form.c.bitrate = edit(hwnd, &num(s.bitrate_mbps), ID_BITRATE, 76, 179, 56, 23, f);
    label(hwnd, "Mbps", 138, 182, 44, 18, f);
    label(hwnd, "Rate control", 226, 182, 72, 18, f);
    form.c.rate_control = combo(hwnd, ID_RATE_CONTROL, 304, 179, 150, f);

    label(hwnd, "Display", 26, 212, 44, 18, f);
    form.c.monitor = combo(hwnd, ID_MONITOR, 76, 209, 240, f);
    // One short line: the old wrapped sentence broke "1920x1080" in half.
    label(
        hwnd,
        &format!("Encodes at {}x{}", s.width, s.height),
        322,
        212,
        148,
        18,
        f,
    );

    label(hwnd, "Capture", 26, 242, 60, 18, f);
    form.c.capture = combo(hwnd, ID_CAPTURE, 90, 239, 340, f);

    group(hwnd, "Audio", 12, 310, 462, 126, f);
    form.c.game = check(hwnd, "System audio", ID_GAME, 26, 334, 130, f);
    label(hwnd, "Volume", 196, 334, 48, 18, f);
    form.c.game_gain = edit(
        hwnd,
        &format!("{:.2}", s.game_gain),
        ID_GAME_GAIN,
        250,
        331,
        50,
        23,
        f,
    );

    form.c.mic = check(hwnd, "Microphone", ID_MIC, 26, 358, 120, f);
    label(hwnd, "Volume", 196, 358, 48, 18, f);
    form.c.mic_gain = edit(
        hwnd,
        &format!("{:.2}", s.mic_gain),
        ID_MIC_GAIN,
        250,
        355,
        50,
        23,
        f,
    );

    label(hwnd, "Audio bitrate", 26, 386, 78, 18, f);
    form.c.audio_kbps = edit(
        hwnd,
        &s.audio_kbps.to_string(),
        ID_AUDIO_KBPS,
        110,
        383,
        56,
        23,
        f,
    );
    label(hwnd, "kbps", 172, 386, 40, 18, f);
    label(
        hwnd,
        "AAC-LC, 48 kHz stereo. Volume 1.00 leaves the source untouched.",
        26,
        410,
        430,
        16,
        f,
    );

    group(hwnd, "Output", 12, 444, 462, 96, f);
    label(hwnd, "Folder", 26, 468, 40, 18, f);
    form.c.out = edit(hwnd, &s.out_dir, ID_OUT, 70, 465, 298, 23, f);
    child(
        hwnd,
        w!("BUTTON"),
        "Browse...",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
        ID_BROWSE,
        376,
        463,
        82,
        26,
        f,
    );

    label(hwnd, "Filename", 26, 496, 50, 18, f);
    // The token list lives in a popup behind this button instead of a label, so
    // it can be as long as it needs to be without being clipped by the group.
    form.c.help_button = button(hwnd, "?", ID_FILENAME_HELP, 78, 491, 22, 26, false, f);
    form.c.filename = edit(hwnd, &s.filename, ID_FILENAME, 104, 493, 274, 23, f);
    button(
        hwnd,
        "Default",
        ID_FILENAME_DEFAULT,
        384,
        491,
        72,
        26,
        false,
        f,
    );

    group(hwnd, "Notifications", 12, 548, 462, 96, f);
    label(hwnd, "Toast position", 26, 570, 78, 18, f);
    form.c.toast_position = combo(hwnd, ID_TOAST_POSITION, 108, 567, 150, f);
    label(hwnd, "X", 270, 570, 16, 18, f);
    form.c.toast_x = edit(hwnd, &s.toast_x.to_string(), ID_TOAST_X, 288, 567, 54, 23, f);
    label(hwnd, "Y", 352, 570, 16, 18, f);
    form.c.toast_y = edit(hwnd, &s.toast_y.to_string(), ID_TOAST_Y, 370, 567, 54, 23, f);

    form.c.toast_enabled = check(hwnd, "Show clip toast", ID_TOAST_ENABLED, 26, 595, 130, f);
    form.c.toast_sound = check(hwnd, "Sound", ID_TOAST_SOUND, 166, 595, 90, f);
    button(hwnd, "Test toast", ID_TOAST_TEST, 376, 592, 82, 24, false, f);
    label(
        hwnd,
        "Custom X/Y are pixels from the screen's upper-left corner.",
        26,
        620,
        430,
        16,
        f,
    );

    form.pages[0] = shift_page(hwnd, &before_clips, TAB_OFFSET);

    // --- Screenshots page: coordinates already include the tab offset.
    let before_shots = children(hwnd);
    build_screenshot_page(form, hwnd, &s);
    form.pages[1] = new_children(hwnd, &before_shots);

    // --- Shared bottom bar, present on both tabs.
    button(hwnd, "Save", ID_SAVE, 274, 684, 90, 28, true, f);
    button(hwnd, "Cancel", ID_CANCEL, 374, 684, 90, 28, false, f);

    // Version and repository link hug the bottom-left corner. The link is a
    // static control with SS_NOTIFY (0x0100), so a click arrives as a command.
    label(
        hwnd,
        concat!("VidyaClips ", env!("CARGO_PKG_VERSION")),
        26,
        684,
        160,
        16,
        f,
    );
    form.c.link = child(
        hwnd,
        w!("STATIC"),
        REPO_LABEL,
        WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x0100),
        ID_GITHUB,
        26,
        700,
        // Only as wide as the word: a click anywhere in the control opens it.
        52,
        16,
        f,
    );
    if !form.font_link.0.is_null() {
        SendMessageW(
            form.c.link,
            WM_SETFONT,
            Some(WPARAM(form.font_link.0 as usize)),
            Some(LPARAM(1)),
        );
    }

    // --- populate ---------------------------------------------------------
    combo_add(form.c.codec, "HEVC (H.265)");
    combo_add(form.c.codec, "H.264");
    combo_select(form.c.codec, if s.codec == "h264" { 1 } else { 0 });

    for fps in [60u32, 120, 144, 240] {
        combo_add(form.c.fps, &format!("{fps} fps"));
    }
    let fps_index = match s.fps {
        0..=60 => 0,
        61..=120 => 1,
        121..=144 => 2,
        _ => 3,
    };
    combo_select(form.c.fps, fps_index);

    combo_add(form.c.rate_control, "Variable (peak capped)");
    combo_add(form.c.rate_control, "Constant quality");
    combo_add(form.c.rate_control, "Constant bitrate");
    let rc_index = match s.rate_control.as_str() {
        "quality" => 1,
        "cbr" => 2,
        _ => 0,
    };
    combo_select(form.c.rate_control, rc_index);

    for (label, _) in &form.monitors {
        combo_add(form.c.monitor, label);
    }
    let mon_index = form
        .monitors
        .iter()
        .position(|(_, value)| *value == s.monitor)
        .unwrap_or(0) as i32;
    combo_select(form.c.monitor, mon_index);

    combo_add(form.c.capture, "Automatic (borderless when possible)");
    combo_add(form.c.capture, "Desktop duplication (no border)");
    combo_add(form.c.capture, "Windows Graphics Capture (yellow border)");
    let capture_index = match s.capture.as_str() {
        "wgc" => 2,
        "desktop_dup" => 1,
        _ => 0,
    };
    combo_select(form.c.capture, capture_index);

    for position in [
        "Top right",
        "Top left",
        "Bottom right",
        "Bottom left",
        "Custom coordinates",
    ] {
        combo_add(form.c.toast_position, position);
    }
    let toast_position_index = match s.toast_position.as_str() {
        "top_left" => 1,
        "bottom_right" => 2,
        "bottom_left" => 3,
        "custom" => 4,
        _ => 0,
    };
    combo_select(form.c.toast_position, toast_position_index);

    set_check(form.c.game, s.audio_game);
    set_check(form.c.mic, s.audio_mic);
    set_check(form.c.autostart, s.autostart);
    set_check(form.c.toast_enabled, s.toast_enabled);
    set_check(form.c.toast_sound, s.toast_sound);

    combo_add(form.c.shot_format, "PNG (lossless)");
    combo_add(form.c.shot_format, "JPEG");
    combo_select(form.c.shot_format, if s.screenshot_format == "jpg" { 1 } else { 0 });
    set_text(form.c.shot_quality, &s.screenshot_jpeg_quality.to_string());
    set_check(form.c.shot_enabled, s.screenshot_enabled);
    set_check(form.c.shot_toast, s.screenshot_toast);

    // Start on Clips: the Screenshots page stays hidden until its tab is chosen.
    show_page(form, 0);
}

/// The Screenshots tab. Coordinates are absolute: the tab strip already
/// occupies the space the Clips page was moved out of.
unsafe fn build_screenshot_page(form: &mut Form, hwnd: HWND, s: &Settings) {
    let f = form.font;

    group(hwnd, "Screenshots", 12, 42, 462, 116, f);
    form.c.shot_enabled = check(
        hwnd,
        "Take screenshots with a hotkey",
        ID_SHOT_ENABLED,
        26,
        66,
        300,
        f,
    );
    label(hwnd, "Hotkey", 26, 96, 60, 18, f);
    form.c.shot_hotkey = hotkey_edit(
        hwnd,
        &s.hotkey_screenshot,
        ID_SHOT_HOTKEY,
        90,
        93,
        150,
        23,
        f,
    );
    label(hwnd, "Format", 262, 96, 50, 18, f);
    form.c.shot_format = combo(hwnd, ID_SHOT_FORMAT, 316, 93, 146, f);
    label(
        hwnd,
        "Press a key or combination. PrtScrn works too.",
        26,
        124,
        230,
        16,
        f,
    );
    label(hwnd, "JPEG quality", 262, 124, 84, 18, f);
    form.c.shot_quality = edit(
        hwnd,
        &s.screenshot_jpeg_quality.to_string(),
        ID_SHOT_QUALITY,
        350,
        121,
        50,
        23,
        f,
    );
    label(hwnd, "60-100", 406, 124, 56, 18, f);

    group(hwnd, "Output", 12, 170, 462, 96, f);
    label(hwnd, "Folder", 26, 196, 40, 18, f);
    form.c.shot_out = edit(hwnd, &s.screenshot_dir, ID_SHOT_OUT, 70, 193, 298, 23, f);
    button(
        hwnd,
        "Browse...",
        ID_SHOT_BROWSE,
        376,
        191,
        82,
        26,
        false,
        f,
    );
    label(hwnd, "Filename", 26, 224, 50, 18, f);
    form.c.shot_filename = edit(
        hwnd,
        &s.screenshot_filename,
        ID_SHOT_FILENAME,
        104,
        221,
        240,
        23,
        f,
    );
    form.c.shot_filename_help = button(hwnd, "?", ID_SHOT_FILENAME_HELP, 350, 219, 22, 26, false, f);
    button(
        hwnd,
        "Default",
        ID_SHOT_FILENAME_DEFAULT,
        378,
        219,
        72,
        26,
        false,
        f,
    );

    group(hwnd, "Notifications", 12, 278, 462, 80, f);
    form.c.shot_toast = check(
        hwnd,
        "Show screenshot toast",
        ID_SHOT_TOAST,
        26,
        302,
        200,
        f,
    );
    label(
        hwnd,
        "Position and sound come from the Clips tab.",
        26,
        328,
        430,
        16,
        f,
    );
    label(
        hwnd,
        "Screenshots copy the newest frame of the replay buffer,",
        26,
        372,
        430,
        16,
        f,
    );
    label(
        hwnd,
        "so the buffer has to be running. Toasts never appear in them.",
        26,
        390,
        430,
        16,
        f,
    );
}

/// Register the tab strip's window class. Needed once per process before a
/// `SysTabControl32` can be created.
unsafe fn init_tab_classes() {
    let icc = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_TAB_CLASSES,
    };
    let _ = InitCommonControlsEx(&icc);
}

unsafe fn tab_insert(tabs: HWND, index: usize, text: &str) {
    let mut buf = wide(text);
    let item = TCITEMW {
        mask: TCIF_TEXT,
        pszText: PWSTR(buf.as_mut_ptr()),
        ..Default::default()
    };
    SendMessageW(
        tabs,
        TCM_INSERTITEMW,
        Some(WPARAM(index)),
        Some(LPARAM(&item as *const TCITEMW as isize)),
    );
}

/// Every child window of `parent`, in z-order.
unsafe fn children(parent: HWND) -> Vec<HWND> {
    let mut out = Vec::new();
    let mut c = GetWindow(parent, GW_CHILD).unwrap_or_default();
    while !c.0.is_null() {
        out.push(c);
        c = GetWindow(c, GW_HWNDNEXT).unwrap_or_default();
    }
    out
}

/// Children created since `before` was taken.
unsafe fn new_children(parent: HWND, before: &[HWND]) -> Vec<HWND> {
    children(parent)
        .into_iter()
        .filter(|c| !before.contains(c))
        .collect()
}

/// Move the children created since `before` down by `dy` pixels, and return
/// them as one tab page.
unsafe fn shift_page(parent: HWND, before: &[HWND], dy: i32) -> Vec<HWND> {
    let page = new_children(parent, before);
    for &c in &page {
        shift_down(parent, c, dy);
    }
    page
}

unsafe fn shift_down(parent: HWND, child: HWND, dy: i32) {
    let mut rect = RECT::default();
    if GetWindowRect(child, &mut rect).is_err() {
        return;
    }
    // Screen coordinates to the parent's client area, which is what MoveWindow uses.
    let mut origin = POINT {
        x: rect.left,
        y: rect.top,
    };
    let _ = ScreenToClient(parent, &mut origin);
    let _ = MoveWindow(
        child,
        origin.x,
        origin.y + dy,
        rect.right - rect.left,
        rect.bottom - rect.top,
        true,
    );
}

/// Show one tab page and hide the other.
unsafe fn show_page(form: &Form, index: usize) {
    for (i, page) in form.pages.iter().enumerate() {
        let cmd = if i == index { SW_SHOW } else { SW_HIDE };
        for &c in page {
            let _ = ShowWindow(c, cmd);
        }
    }
}

fn monitor_entries() -> Vec<(String, String)> {
    let mut out = vec![("Primary display".to_string(), "primary".to_string())];
    if let Ok(list) = monitors() {
        for (i, m) in list.iter().enumerate() {
            out.push((format!("Display {i}: {}", m.label()), i.to_string()));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Reading back
// ---------------------------------------------------------------------------

fn parse_num<T: std::str::FromStr>(text: String, what: &str) -> Result<T, String> {
    text.trim()
        .parse()
        .map_err(|_| format!("{what} is not a valid number: \"{}\"", text.trim()))
}

unsafe fn collect(form: &Form) -> Result<Settings, String> {
    let mut s = form.settings.clone();

    s.clip_secs = parse_num(text_of(form.c.clip), "Clip length")?;
    s.short_clip_secs = parse_num(text_of(form.c.short), "Short clip length")?;
    if !(MIN_CLIP_SECS..=MAX_CLIP_SECS).contains(&s.clip_secs) {
        return Err(format!(
            "Clip length must be between {} and {} seconds.",
            MIN_CLIP_SECS, MAX_CLIP_SECS
        ));
    }
    if s.short_clip_secs < MIN_SHORT_CLIP_SECS || s.short_clip_secs > s.clip_secs {
        return Err(format!(
            "Short clip length must be at least {} seconds and no longer than the full clip.",
            MIN_SHORT_CLIP_SECS
        ));
    }

    s.hotkey_save = text_of(form.c.hotkey_full).trim().to_string();
    s.hotkey_short = text_of(form.c.hotkey_short).trim().to_string();
    if Hotkey::parse(&s.hotkey_save).is_none() {
        return Err(format!(
            "\"{}\" is not a usable hotkey. Try a bare key like F8 or a combo like Ctrl+Alt+F10.",
            s.hotkey_save
        ));
    }
    if Hotkey::parse(&s.hotkey_short).is_none() {
        return Err(format!(
            "\"{}\" is not a usable hotkey. Try a bare key like F9 or a combo like Ctrl+Alt+F9.",
            s.hotkey_short
        ));
    }
    if s.hotkey_save == s.hotkey_short {
        return Err("The two hotkeys must be different.".into());
    }

    s.codec = match combo_index(form.c.codec) {
        1 => "h264".into(),
        _ => "hevc".into(),
    };
    s.fps = match combo_index(form.c.fps) {
        0 => 60,
        1 => 120,
        2 => 144,
        _ => 240,
    };
    s.bitrate_mbps = parse_num(text_of(form.c.bitrate), "Bitrate")?;
    if !(MIN_BITRATE_MBPS..=MAX_BITRATE_MBPS).contains(&s.bitrate_mbps) {
        return Err(format!(
            "Bitrate must be between {MIN_BITRATE_MBPS} and {MAX_BITRATE_MBPS} Mbps."
        ));
    }
    s.rate_control = match combo_index(form.c.rate_control) {
        1 => "quality".into(),
        2 => "cbr".into(),
        _ => "vbr".into(),
    };
    let mon = combo_index(form.c.monitor).max(0) as usize;
    s.monitor = form
        .monitors
        .get(mon)
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "primary".into());
    s.capture = match combo_index(form.c.capture) {
        1 => "desktop_dup".into(),
        2 => "wgc".into(),
        _ => "auto".into(),
    };

    s.audio_game = check_state(form.c.game);
    s.audio_mic = check_state(form.c.mic);
    s.game_gain = parse_num(text_of(form.c.game_gain), "System audio volume")?;
    s.mic_gain = parse_num(text_of(form.c.mic_gain), "Microphone volume")?;
    if !(0.0..=8.0).contains(&s.game_gain) || !(0.0..=8.0).contains(&s.mic_gain) {
        return Err("Volumes must be between 0 and 8.".into());
    }
    s.audio_kbps = parse_num(text_of(form.c.audio_kbps), "Audio bitrate")?;
    if !(MIN_AUDIO_KBPS..=MAX_AUDIO_KBPS).contains(&s.audio_kbps) {
        return Err(format!(
            "Audio bitrate must be between {MIN_AUDIO_KBPS} and {MAX_AUDIO_KBPS} kbps."
        ));
    }

    s.out_dir = text_of(form.c.out).trim().to_string();
    if s.out_dir.is_empty() {
        return Err("Choose a folder for clips.".into());
    }

    s.toast_position = toast_position_value(combo_index(form.c.toast_position)).into();
    s.toast_x = parse_num(text_of(form.c.toast_x), "Custom toast X")?;
    s.toast_y = parse_num(text_of(form.c.toast_y), "Custom toast Y")?;
    if !(0..=32_767).contains(&s.toast_x) || !(0..=32_767).contains(&s.toast_y) {
        return Err("Custom toast coordinates must be between 0 and 32767 pixels.".into());
    }

    s.filename = text_of(form.c.filename).trim().to_string();
    s.toast_enabled = check_state(form.c.toast_enabled);
    s.toast_sound = check_state(form.c.toast_sound);

    s.autostart = check_state(form.c.autostart);

    s.screenshot_enabled = check_state(form.c.shot_enabled);
    s.hotkey_screenshot = text_of(form.c.shot_hotkey).trim().to_string();
    let shot_hotkey = match Hotkey::parse(&s.hotkey_screenshot) {
        Some(hk) => hk,
        None => {
            return Err(format!(
                "\"{}\" is not a usable screenshot hotkey. Try PrtScrn, a bare key like F8, or a combo like Ctrl+Alt+F8.",
                s.hotkey_screenshot
            ));
        }
    };
    if Some(shot_hotkey) == Hotkey::parse(&s.hotkey_save)
        || Some(shot_hotkey) == Hotkey::parse(&s.hotkey_short)
    {
        return Err("The screenshot hotkey must differ from the two clip hotkeys.".into());
    }
    s.screenshot_format = match combo_index(form.c.shot_format) {
        1 => "jpg".into(),
        _ => "png".into(),
    };
    s.screenshot_jpeg_quality = parse_num(text_of(form.c.shot_quality), "JPEG quality")?;
    if !(MIN_SHOT_JPEG_QUALITY..=MAX_SHOT_JPEG_QUALITY).contains(&s.screenshot_jpeg_quality) {
        return Err(format!(
            "JPEG quality must be between {} and {}.",
            MIN_SHOT_JPEG_QUALITY, MAX_SHOT_JPEG_QUALITY
        ));
    }
    s.screenshot_dir = text_of(form.c.shot_out).trim().to_string();
    if s.screenshot_dir.is_empty() {
        return Err("Choose a folder for screenshots.".into());
    }
    s.screenshot_filename = text_of(form.c.shot_filename).trim().to_string();
    s.screenshot_toast = check_state(form.c.shot_toast);

    s.clamp();
    Ok(s)
}

/// Show or hide the token guide, positioned below `anchor` (a `?` button).
/// Clicking that button toggles it; clicking the popup, or moving or
/// deactivating the settings window, dismisses it.
unsafe fn toggle_help(form: &mut Form, anchor: HWND) {
    let was_visible = !form.help_hwnd.0.is_null() && IsWindowVisible(form.help_hwnd).as_bool();
    if !form.help_hwnd.0.is_null() {
        let _ = DestroyWindow(form.help_hwnd);
        form.help_hwnd = HWND::default();
    }
    if was_visible || register_help_class().is_err() {
        return;
    }

    let mut button = RECT::default();
    if GetWindowRect(anchor, &mut button).is_err() {
        return;
    }

    // Measure the widest line so nothing wraps and nothing is clipped.
    let hdc = GetDC(None);
    if hdc.is_invalid() {
        return;
    }
    let old_font = SelectObject(hdc, HGDIOBJ(form.font.0));
    let mut text_width = 0;
    let mut line_height = 0;
    for line in TOKEN_HELP.lines() {
        let text = wide(line);
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(hdc, &text[..text.len() - 1], &mut size);
        text_width = text_width.max(size.cx);
        line_height = line_height.max(size.cy);
    }
    let _ = SelectObject(hdc, old_font);
    let _ = ReleaseDC(None, hdc);

    let lines = TOKEN_HELP.lines().count() as i32;
    let line_height = line_height.max(14) + 5;
    let width = text_width + HELP_PAD * 2;
    let height = lines * line_height + HELP_PAD * 2;

    // Below the button, unless that would run off the bottom of the screen.
    let mut x = button.left;
    let mut y = button.bottom + HELP_GAP;
    if y + height > GetSystemMetrics(SM_CYSCREEN) {
        y = (button.top - height - HELP_GAP).max(0);
    }
    x = x.min((GetSystemMetrics(SM_CXSCREEN) - width).max(0)).max(0);

    let hwnd = match CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        w!("VidyaClipsHelp"),
        PCWSTR::null(),
        WS_POPUP,
        x,
        y,
        width,
        height,
        Some(form.hwnd),
        None,
        None,
        None,
    ) {
        Ok(hwnd) => hwnd,
        Err(_) => return,
    };
    let layout = Box::new(HelpLayout {
        font: form.font,
        line_height,
    });
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(layout) as isize);
    form.help_hwnd = hwnd;
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    let _ = UpdateWindow(hwnd);
}

/// Hide the popup if it is up: the window moved or lost focus.
unsafe fn hide_help(form: &Form) {
    if !form.help_hwnd.0.is_null() && IsWindowVisible(form.help_hwnd).as_bool() {
        let _ = ShowWindow(form.help_hwnd, SW_HIDE);
    }
}

fn toast_position_value(index: i32) -> &'static str {
    match index {
        1 => "top_left",
        2 => "bottom_right",
        3 => "bottom_left",
        4 => "custom",
        _ => "top_right",
    }
}

/// Draw a sample toast with the values currently in the window - before Save -
/// so custom X/Y coordinates can be checked against a real overlay. The
/// filename in the sample is the user's own template, expanded with "now".
unsafe fn test_toast(form: &Form) {
    let x = text_of(form.c.toast_x)
        .trim()
        .parse()
        .unwrap_or(form.settings.toast_x);
    let y = text_of(form.c.toast_y)
        .trim()
        .parse()
        .unwrap_or(form.settings.toast_y);
    let template = text_of(form.c.filename);
    let detail = format!(
        "{} · {:.1} s",
        preview_filename(&template),
        form.settings.clip_secs
    );
    crate::toaster::show(
        "Clip saved",
        &detail,
        check_state(form.c.toast_sound),
        toast_position_value(combo_index(form.c.toast_position)),
        x,
        y,
    );
}

/// Hand the repository URL to the shell. The app itself stays offline: this
/// only runs when the user clicks the link.
unsafe fn open_repo(owner: HWND) {
    let url = wide(REPO_URL);
    let _ = ShellExecuteW(
        Some(owner),
        w!("open"),
        PCWSTR(url.as_ptr()),
        PCWSTR::null(),
        PCWSTR::null(),
        SW_SHOWNORMAL,
    );
}

// ---------------------------------------------------------------------------
// Hotkey capture / window procedure
// ---------------------------------------------------------------------------

unsafe extern "system" fn hotkey_edit_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // While a hotkey field has focus, PrtScrn is routed to it, because
    // Windows would otherwise take the press for its own screenshot.
    if msg == WM_SETFOCUS {
        let _ = key_hook::begin_capture(hwnd);
    } else if msg == WM_KILLFOCUS {
        key_hook::end_capture();
    }
    if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) {
        let vk = wparam.0 as u32;
        // Modifier keys are only part of a chord; wait for the non-modifier
        // key before updating the field.
        if matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C) {
            return LRESULT(0);
        }
        if vk == 0x0D || vk == 0x1B {
            // Preserve Enter = Save and Escape = Cancel dialog behavior.
        } else if let Some(key) = hotkey_key_name(vk) {
            let mut parts = Vec::with_capacity(4);
            if key_down(0x11) {
                parts.push("Ctrl");
            }
            if key_down(0x12) {
                parts.push("Alt");
            }
            if key_down(0x10) {
                parts.push("Shift");
            }
            if key_down(0x5B) || key_down(0x5C) {
                parts.push("Win");
            }
            parts.push(&key);
            let candidate = parts.join("+");
            if let Some(hotkey) = Hotkey::parse(&candidate) {
                let text = wide(&hotkey.pretty());
                let _ = SetWindowTextW(hwnd, PCWSTR(text.as_ptr()));
            }
            return LRESULT(0);
        } else {
            // Ignore unsupported keys rather than letting the edit control
            // insert arbitrary text into the binding.
            return LRESULT(0);
        }
    }

    if matches!(msg, WM_CHAR | WM_SYSCHAR) {
        return LRESULT(0);
    }
    if matches!(msg, WM_KEYUP | WM_SYSKEYUP)
        && matches!(wparam.0 as u32, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C)
    {
        return LRESULT(0);
    }

    let old_proc = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if old_proc == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    CallWindowProcW(
        Some(std::mem::transmute(old_proc)),
        hwnd,
        msg,
        wparam,
        lparam,
    )
}

fn key_down(vk: i32) -> bool {
    unsafe { GetKeyState(vk) as u16 & 0x8000 != 0 }
}

fn hotkey_key_name(vk: u32) -> Option<String> {
    if (0x41..=0x5A).contains(&vk) || (0x30..=0x39).contains(&vk) {
        return char::from_u32(vk).map(|key| key.to_string());
    }
    if (0x70..=0x87).contains(&vk) {
        return Some(format!("F{}", vk - 0x6F));
    }
    let name = match vk {
        0x09 => "Tab",
        0x13 => "Pause",
        0x20 => "Space",
        0x2C => "PrintScreen",
        0x2D => "Insert",
        0x2E => "Delete",
        0x21 => "PageUp",
        0x22 => "PageDown",
        0x23 => "End",
        0x24 => "Home",
        0xBD => "-",
        0xBB => "=",
        0xC0 => "`",
        _ => return None,
    };
    Some(name.to_string())
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = lparam.0 as *const CREATESTRUCTW;
        if !cs.is_null() {
            let form = (*cs).lpCreateParams as *mut Form;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, form as isize);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Form;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let form = &mut *ptr;

    match msg {
        WM_CREATE => {
            build(form, hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            match id {
                ID_SAVE => {
                    match collect(form) {
                        Ok(settings) => {
                            (*form.app).apply_settings(settings);
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(message) => {
                            let text = wide(&message);
                            MessageBoxW(
                                Some(hwnd),
                                PCWSTR(text.as_ptr()),
                                w!("Check these settings"),
                                MB_OK | MB_ICONWARNING,
                            );
                        }
                    }
                    LRESULT(0)
                }
                ID_CANCEL => {
                    let _ = DestroyWindow(hwnd);
                    LRESULT(0)
                }
                ID_BROWSE => {
                    browse(form);
                    LRESULT(0)
                }
                ID_FILENAME_DEFAULT => {
                    set_text(form.c.filename, DEFAULT_FILENAME);
                    LRESULT(0)
                }
                ID_SHOT_BROWSE => {
                    browse_shots(form);
                    LRESULT(0)
                }
                ID_SHOT_FILENAME_DEFAULT => {
                    set_text(form.c.shot_filename, DEFAULT_SHOT_FILENAME);
                    LRESULT(0)
                }
                ID_SHOT_FILENAME_HELP => {
                    toggle_help(form, form.c.shot_filename_help);
                    LRESULT(0)
                }
                ID_FILENAME_HELP => {
                    toggle_help(form, form.c.help_button);
                    LRESULT(0)
                }
                ID_TOAST_TEST => {
                    test_toast(form);
                    LRESULT(0)
                }
                ID_GITHUB => {
                    open_repo(hwnd);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
        WM_CTLCOLORSTATIC => {
            // Labels on a plain window otherwise paint on a white background.
            let hdc = HDC(wparam.0 as *mut c_void);
            SetBkMode(hdc, TRANSPARENT);
            // 0x00BBGGRR: the repository link reads as a link, everything else
            // keeps the default text colour.
            let color = if lparam.0 as *mut c_void == form.c.link.0 {
                COLORREF(0x00d4_6f1a)
            } else {
                COLORREF(0)
            };
            SetTextColor(hdc, color);
            LRESULT(COLOR_BTNFACE.0 as isize + 1)
        }
        WM_SETCURSOR => {
            // A hand cursor over the repository link is the other half of the
            // "this is clickable" cue, next to the underline.
            let child = HWND(wparam.0 as *mut c_void);
            if (lparam.0 & 0xffff) as u32 == HTCLIENT && child == form.c.link {
                if let Ok(hand) = LoadCursorW(None, IDC_HAND) {
                    SetCursor(Some(hand));
                }
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NOTIFY => {
            // The tab strip reports a change of page with TCN_SELCHANGE.
            let hdr = lparam.0 as *const NMHDR;
            if !hdr.is_null() && (*hdr).idFrom == ID_TABS as usize && (*hdr).code == TCN_SELCHANGE {
                let index = SendMessageW(
                    form.c.tabs,
                    TCM_GETCURSEL,
                    Some(WPARAM(0)),
                    Some(LPARAM(0)),
                )
                .0;
                show_page(form, index.clamp(0, 1) as usize);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ACTIVATE => {
            // Leaving the window (or clicking another app) closes the popup.
            if wparam.0 & 0xffff == 0 {
                hide_help(form);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOVE => {
            // A popup left behind by a dragged window looks broken.
            hide_help(form);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            key_hook::end_capture();
            let tray = form.tray;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            let _ = PostMessageW(Some(tray), WM_APP_SETTINGS_CLOSED, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn browse(form: &Form) {
    if let Some(folder) = pick_folder(form.hwnd, "Choose where clips are saved") {
        set_text(form.c.out, &folder);
    }
}

unsafe fn browse_shots(form: &Form) {
    if let Some(folder) = pick_folder(form.hwnd, "Choose where screenshots are saved") {
        set_text(form.c.shot_out, &folder);
    }
}

/// Ask for a folder with the shell's picker. `None` means the user cancelled.
/// Also used for the first-run question, before this window exists.
pub unsafe fn pick_folder(owner: HWND, title: &str) -> Option<String> {
    let mut display = [0u16; 260];
    let title = wide(title);
    let info = BROWSEINFOW {
        hwndOwner: owner,
        pszDisplayName: PWSTR(display.as_mut_ptr()),
        lpszTitle: PCWSTR(title.as_ptr()),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
        ..Default::default()
    };
    let pidl = SHBrowseForFolderW(&info);
    if pidl.is_null() {
        return None;
    }
    let mut path = [0u16; 260];
    let picked = if SHGetPathFromIDListW(pidl, &mut path).as_bool() {
        let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        Some(String::from_utf16_lossy(&path[..end]))
    } else {
        None
    };
    CoTaskMemFree(Some(pidl as *const c_void));
    picked
}
