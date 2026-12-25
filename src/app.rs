//! The tray application: global hotkeys, menu, notifications, worker control.
//!
//! One hidden window owns the tray icon and the hotkey registrations. All
//! capture work lives on the worker thread (see `worker.rs`), so the message
//! loop only ever does cheap bookkeeping.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    POINT, RPC_E_CHANGED_MODE, WPARAM,
};
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::capture::{MonitorInfo, monitors, primary_monitor};
use crate::config::{Hotkey, Settings, default_out_dir, log_line};
use crate::key_hook;
use crate::screenshot::ShotFormat;
use crate::settings_ui::{self, WM_APP_SETTINGS_CLOSED};
use crate::toaster;
use crate::worker::{Notifier, Status, UiEvent, WM_APP_EVENT, Worker};

const WM_APP_TRAY: u32 = WM_APP + 1;
const ID_HOTKEY_FULL: i32 = 1;
const ID_HOTKEY_SHORT: i32 = 2;
const ID_HOTKEY_SHOT: i32 = 3;
/// `VK_SNAPSHOT`. Windows keeps this key for itself unless it has a modifier,
/// but a bare PrtScrn is the screenshot key on request, so it is allowed there.
const VK_SNAPSHOT: u32 = 0x2C;

const MENU_STATUS: usize = 2100;
const MENU_SAVE: usize = 2101;
const MENU_SHORT: usize = 2102;
const MENU_TOGGLE: usize = 2103;
const MENU_SETTINGS: usize = 2104;
const MENU_FOLDER: usize = 2105;
const MENU_EXIT: usize = 2106;
const MENU_SCREENSHOT: usize = 2107;

pub struct App {
    pub(crate) hwnd: HWND,
    notifier: Arc<Notifier>,
    pub(crate) settings: Settings,
    pub(crate) settings_hwnd: Option<HWND>,
    worker: Option<Worker>,
    hotkey_full: i32,
    hotkey_short: i32,
    hotkey_shot: i32,
    tray_added: bool,
    saves_in_flight: u32,
    status: Option<Status>,
    /// Path handed to the most recent save, so two saves inside the same
    /// second cannot be given the same filename.
    last_save_path: std::path::PathBuf,
    /// Same idea for screenshots: the encoder thread may not have written the
    /// previous file yet when the next key press asks for a name.
    last_shot_path: std::path::PathBuf,
    tip: String,
    quit_done: bool,
}

/// Start the tray app and run its message loop until Exit.
pub fn run(settings: Settings) -> Result<()> {
    unsafe {
        // STA for the shell folder picker; the recording and save threads take
        // care of their own apartments.
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            hr.ok()?;
        }
    }

    let instance_guard = SingleInstance::acquire()?;
    if instance_guard.already_running {
        unsafe {
            MessageBoxW(
                None,
                w!("VidyaClips is already running. Look for its icon in the notification area."),
                w!("VidyaClips"),
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return Ok(());
    }

    let instance = HINSTANCE(unsafe { GetModuleHandleW(None)?.0 });
    register_tray_class(instance)?;

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("VidyaClipsTray"),
            w!("VidyaClips"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .context("create tray window")?;

    let app = Box::new(App {
        hwnd,
        notifier: Notifier::new(hwnd),
        settings,
        settings_hwnd: None,
        worker: None,
        hotkey_full: 0,
        hotkey_short: 0,
        hotkey_shot: 0,
        tray_added: false,
        saves_in_flight: 0,
        status: None,
        last_save_path: std::path::PathBuf::new(),
        last_shot_path: std::path::PathBuf::new(),
        tip: String::new(),
        quit_done: false,
    });
    let app_ptr = Box::into_raw(app);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, app_ptr as isize);
        (*app_ptr).startup();
    }

    let mut msg = MSG::default();
    loop {
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 <= 0 {
            break;
        }
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut App;
        let mut handled = false;
        if !ptr.is_null() {
            let settings_hwnd = unsafe { (*ptr).settings_hwnd };
            if let Some(sh) = settings_hwnd {
                // Gives the settings window Tab order, Enter = Save and
                // Escape = Cancel for free.
                if unsafe { IsDialogMessageW(sh, &msg).as_bool() } {
                    handled = true;
                }
            }
        }
        if !handled {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    // Normally WM_DESTROY already cleaned up; this covers GetMessage errors.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut App;
    if !ptr.is_null() {
        unsafe {
            (*ptr).shutdown();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
        }
    }
    Ok(())
}

/// Entry point for the windows-subsystem binary: never shows a console, and
/// turns a fatal error into a message box plus a log line.
pub fn run_gui() {
    let (settings, warning) = Settings::load();
    if let Some(warning) = warning {
        log_line(&format!("settings warning: {warning}"));
    }
    if let Err(e) = run(settings) {
        log_line(&format!("fatal: {e:#}"));
        let text = format!("{e:#}");
        let text = wide(&text);
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(text.as_ptr()),
                w!("VidyaClips could not start"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

impl App {
    fn startup(&mut self) {
        log_line(&format!(
            "vidyaclips {} started ({} {} fps, {} Mbps, {} s buffer)",
            env!("CARGO_PKG_VERSION"),
            self.settings.codec,
            self.settings.fps,
            self.settings.bitrate_mbps,
            self.settings.clip_secs
        ));
        self.ask_for_folder_once();
        if let Err(e) = self.tray_add() {
            log_line(&format!("tray icon failed: {e:#}"));
            // Without a tray icon there is no UI at all, so this is one of the
            // few places a modal message box is the right answer.
            let text = wide(&format!(
                "Could not add the notification-area icon:\n\n{e:#}\n\nHotkeys still work, but there is no menu. Check that Explorer is running, then restart VidyaClips."
            ));
            unsafe {
                MessageBoxW(
                    None,
                    PCWSTR(text.as_ptr()),
                    w!("VidyaClips"),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
        self.register_hotkeys();
        if self.settings.autostart {
            if let Err(e) = self.start_worker() {
                self.fail_start(e);
            }
        } else {
            log_line("buffer not started (autostart is off)");
            self.balloon(
                "VidyaClips is paused",
                "Use the tray menu to start the replay buffer.",
                false,
            );
        }
        self.refresh_tip();
    }

    /// On the very first run there is no settings file yet, so nobody has told
    /// us where clips belong. Ask, instead of assuming a folder that may not
    /// exist on this machine. The answer is written straight away, which also
    /// means the question is asked exactly once.
    fn ask_for_folder_once(&mut self) {
        if Settings::stored() {
            return;
        }
        let picked = unsafe {
            settings_ui::pick_folder(self.hwnd, "Where should VidyaClips save your clips?")
        };
        let dir = picked.unwrap_or_else(default_out_dir);
        log_line(&format!("first run: clips will be saved to {dir}"));
        self.settings.out_dir = dir;
        if let Err(e) = self.settings.save() {
            log_line(&format!("could not write settings: {e:#}"));
        }
    }

    fn shutdown(&mut self) {
        if self.quit_done {
            return;
        }
        self.quit_done = true;
        self.stop_worker();
        // The settings window holds a pointer to this App, so it must be gone
        // before this App is dropped at the end of the tray window procedure.
        if let Some(settings_hwnd) = self.settings_hwnd.take() {
            unsafe {
                let _ = DestroyWindow(settings_hwnd);
            }
        }
        unsafe {
            if self.tray_added {
                let nid = self.base_nid();
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                self.tray_added = false;
            }
            if self.hotkey_full != 0 {
                let _ = UnregisterHotKey(Some(self.hwnd), self.hotkey_full);
                self.hotkey_full = 0;
            }
            if self.hotkey_short != 0 {
                let _ = UnregisterHotKey(Some(self.hwnd), self.hotkey_short);
                self.hotkey_short = 0;
            }
            key_hook::remove();
            if self.hotkey_shot != 0 {
                let _ = UnregisterHotKey(Some(self.hwnd), self.hotkey_shot);
                self.hotkey_shot = 0;
            }
        }
        log_line("vidyaclips stopped");
    }

    // -- worker lifecycle ---------------------------------------------------

    fn resolve_monitor(&self) -> Result<MonitorInfo> {
        if self.settings.monitor != "primary" {
            if let Ok(index) = self.settings.monitor.parse::<usize>() {
                if let Ok(all) = monitors() {
                    if let Some(m) = all.get(index) {
                        return Ok(*m);
                    }
                }
            }
        }
        primary_monitor()
    }

    fn start_worker(&mut self) -> Result<()> {
        let monitor = self.resolve_monitor()?;
        let cfg = self.settings.encoder_config();
        let audio = if self.settings.audio_game || self.settings.audio_mic {
            Some(self.settings.audio_config())
        } else {
            None
        };
        let worker = Worker::spawn(
            cfg,
            self.settings.clip_secs,
            monitor,
            self.settings.capture_backend(),
            audio,
            self.notifier.clone(),
        )?;
        log_line(&format!(
            "worker started: {}x{}@{} {:?} {:.0} Mbps, monitor {}",
            cfg.width,
            cfg.height,
            cfg.fps,
            cfg.codec,
            cfg.bitrate as f64 / 1e6,
            monitor.label()
        ));
        self.worker = Some(worker);
        self.status = None;
        self.saves_in_flight = 0;
        Ok(())
    }

    fn stop_worker(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.stop();
            log_line("worker stopped");
        }
        self.status = None;
        self.saves_in_flight = 0;
    }

    fn fail_start(&mut self, e: anyhow::Error) {
        let text = format!("{e:#}");
        log_line(&format!("could not start recording: {text}"));
        self.balloon("Recording is not running", &text, true);
    }

    // -- hotkeys ------------------------------------------------------------

    fn register_hotkeys(&mut self) {
        unsafe {
            for id in [ID_HOTKEY_FULL, ID_HOTKEY_SHORT, ID_HOTKEY_SHOT] {
                self.unregister_hotkey(id);
            }

            let mut wanted = vec![
                (
                    ID_HOTKEY_FULL,
                    self.settings.hotkey_save.clone(),
                    "full",
                ),
                (
                    ID_HOTKEY_SHORT,
                    self.settings.hotkey_short.clone(),
                    "short",
                ),
            ];
            // Turning screenshots off releases their hotkey entirely.
            if self.settings.screenshot_enabled {
                wanted.push((
                    ID_HOTKEY_SHOT,
                    self.settings.hotkey_screenshot.clone(),
                    "screenshot",
                ));
            }

            for (id, text, which) in wanted {
                let Some(hk) = Hotkey::parse(&text) else {
                    continue;
                };
                // Windows owns a bare PrtScrn, so RegisterHotKey cannot be trusted
                // with it. Watch the key with a keyboard hook instead.
                if id == ID_HOTKEY_SHOT && hk.vk == VK_SNAPSHOT && hk.mods == 0 {
                    match key_hook::watch_screenshot_key(self.hwnd) {
                        Ok(()) => {
                            log_line(&format!("hotkey {which}: {} (keyboard hook)", hk.pretty()));
                            self.hotkey_shot = id;
                        }
                        Err(e) => {
                            let msg = format!(
                                "Could not watch {} for screenshots ({e}).",
                                hk.pretty()
                            );
                            log_line(&msg);
                            self.balloon("Hotkey unavailable", &msg, true);
                        }
                    }
                    continue;
                }
                let bare_printscreen_ok = id == ID_HOTKEY_SHOT && hk.vk == VK_SNAPSHOT;
                if Hotkey::is_reserved(hk.vk) && hk.mods == 0 && !bare_printscreen_ok {
                    let msg = format!(
                        "The {which} hotkey {} is reserved by Windows and cannot be grabbed. Add a modifier (Ctrl, Alt, Shift) or pick another key.",
                        hk.pretty()
                    );
                    log_line(&msg);
                    self.balloon("Hotkey unavailable", &msg, true);
                    continue;
                }
                let mods = HOT_KEY_MODIFIERS(hk.mods) | MOD_NOREPEAT;
                match RegisterHotKey(Some(self.hwnd), id, mods, hk.vk) {
                    Ok(()) => {
                        log_line(&format!("hotkey {which}: {}", hk.pretty()));
                        match id {
                            ID_HOTKEY_FULL => self.hotkey_full = id,
                            ID_HOTKEY_SHORT => self.hotkey_short = id,
                            _ => self.hotkey_shot = id,
                        }
                    }
                    Err(e) => {
                        let msg = format!(
                            "The {which} hotkey {} is already in use by another app ({e}). Pick a different one in Settings.",
                            hk.pretty()
                        );
                        log_line(&msg);
                        self.balloon("Hotkey unavailable", &msg, true);
                    }
                }
            }
        }
    }

    /// Release one registration if this window holds it. Harmless when it
    /// does not, so callers can clear all of them before re-registering.
    unsafe fn unregister_hotkey(&mut self, id: i32) {
        if id == ID_HOTKEY_SHOT {
            key_hook::unwatch_screenshot_key();
        }
        let held = match id {
            ID_HOTKEY_FULL => &mut self.hotkey_full,
            ID_HOTKEY_SHORT => &mut self.hotkey_short,
            _ => &mut self.hotkey_shot,
        };
        if *held != 0 {
            let _ = UnregisterHotKey(Some(self.hwnd), id);
            *held = 0;
        }
    }

    // -- saving -------------------------------------------------------------

    fn request_save(&mut self, secs: f32) {
        let Some(worker) = &self.worker else {
            self.balloon(
                "Buffer is stopped",
                "Use \"Start buffer\" in the tray menu first.",
                true,
            );
            return;
        };
        if self.saves_in_flight >= 2 {
            self.balloon("Still saving", "A clip is already being written.", true);
            return;
        }

        // `clip_path(0)` is the plain timestamped name. If that name is already
        // taken (same second, or a file from an earlier run) walk the numeric
        // suffix until we find one that is both unused and not currently being
        // written by another save thread.
        let mut suffix = 0u64;
        let path = loop {
            let candidate = self.settings.clip_path(suffix);
            if candidate != self.last_save_path && !candidate.exists() {
                break candidate;
            }
            suffix += 1;
        };
        self.last_save_path = path.clone();
        self.saves_in_flight = self.saves_in_flight.saturating_add(1);

        log_line(&format!(
            "save requested: {:.1} s -> {}",
            secs,
            path.display()
        ));
        if !worker.save(secs, path) {
            // The recorder thread is gone (usually because it already reported
            // a fatal error). Do not let the slot stay reserved.
            self.saves_in_flight = self.saves_in_flight.saturating_sub(1);
            log_line("save request dropped: recorder thread is not running");
        }
    }

    fn request_screenshot(&mut self) {
        if !self.settings.screenshot_enabled {
            return;
        }
        let Some(worker) = &self.worker else {
            self.balloon(
                "Buffer is stopped",
                "Screenshots come from the replay buffer. Use \"Start buffer\" in the tray menu first.",
                true,
            );
            return;
        };

        let mut suffix = 0u64;
        let path = loop {
            let candidate = self.settings.screenshot_path(suffix);
            if candidate != self.last_shot_path && !candidate.exists() {
                break candidate;
            }
            suffix += 1;
        };
        self.last_shot_path = path.clone();
        let format = ShotFormat::from_setting(
            &self.settings.screenshot_format,
            self.settings.screenshot_jpeg_quality,
        );

        log_line(&format!("screenshot requested -> {}", path.display()));
        // A bare PrtScrn also copies the shot to the clipboard, as Windows' own
        // PrtScn does, since this app takes the key over.
        let clipboard = Hotkey::parse(&self.settings.hotkey_screenshot)
            .is_some_and(|hk| hk.vk == VK_SNAPSHOT && hk.mods == 0);
        if !worker.screenshot(path, format, clipboard) {
            log_line("screenshot dropped: recorder thread is not running");
        }
    }

    // -- UI events ----------------------------------------------------------

    fn pump_events(&mut self) {
        for event in self.notifier.drain() {
            self.handle_event(event);
        }

        // A recorder thread normally reports its own error before it exits. If it
        // vanished without one (panic in native code, for example), say so and
        // switch the tray back to "stopped" instead of showing a stale status
        // and silently dropping save requests.
        if self.worker.as_ref().map(|w| w.finished()).unwrap_or(false) {
            // Handle the error event that may already be queued, then re-check:
            // that path already explains what happened.
            for event in self.notifier.drain() {
                self.handle_event(event);
            }
            if self.worker.as_ref().map(|w| w.finished()).unwrap_or(false) {
                self.worker = None;
                self.status = None;
                self.saves_in_flight = 0;
                log_line("recording stopped: recorder thread exited unexpectedly");
                self.balloon(
                    "Recording stopped",
                    "The recorder thread exited unexpectedly. See the log, then start the buffer again.",
                    true,
                );
                self.refresh_tip();
            }
        }
    }

    fn handle_event(&mut self, event: UiEvent) {
        match event {
            UiEvent::Started {
                monitor,
                source,
                audio,
            } => {
                log_line(&format!(
                    "recording started: {monitor} ({source}), audio={:?}",
                    audio
                ));
                self.status = Some(Status {
                    fps: self.settings.fps,
                    codec: self.settings.encoder_config().codec.pretty(),
                    audio: audio.clone(),
                    ..Default::default()
                });
                let hotkey = Hotkey::parse(&self.settings.hotkey_save)
                    .map(|h| h.pretty())
                    .unwrap_or_default();
                let text = format!(
                    "Keeping {} s. Press {hotkey} to save.",
                    num_secs(self.settings.clip_secs)
                );
                self.balloon("VidyaClips is recording", &text, false);
                self.refresh_tip();
            }
            UiEvent::Warning(text) => {
                log_line(&format!("warning: {text}"));
                self.balloon("VidyaClips", &text, true);
            }
            UiEvent::Notice(text) => {
                log_line(&text);
                self.balloon("VidyaClips", &text, false);
            }
            UiEvent::Error(text) => {
                log_line(&format!("recording stopped: {text}"));
                self.worker = None;
                self.status = None;
                self.saves_in_flight = 0;
                self.balloon("Recording stopped", &text, true);
                self.refresh_tip();
            }
            UiEvent::Status(status) => {
                self.status = Some(status);
                self.refresh_tip();
            }
            UiEvent::SaveStarted { path, secs } => {
                log_line(&format!("saving {:.1} s clip to {}", secs, path.display()));
            }
            UiEvent::SaveDone(report) => {
                self.saves_in_flight = self.saves_in_flight.saturating_sub(1);
                log_line(&format!(
                    "saved {} ({:.2} s video, {:.1} MB, {} AAC frames) in {:.0} ms",
                    report.path.display(),
                    report.span_secs,
                    report.bytes as f64 / 1e6,
                    report.audio_frames,
                    report.elapsed_ms
                ));
                let name = report
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                // Name and length only: the size and the audio track are in
                // the log for anyone who needs them, not on screen.
                let detail = format!("{} · {:.1} s", name, report.span_secs);
                self.balloon("Clip saved", &detail, false);
            }
            UiEvent::SaveFailed { path, error } => {
                self.saves_in_flight = self.saves_in_flight.saturating_sub(1);
                log_line(&format!("save failed for {}: {error}", path.display()));
                let detail = format!("{}: {error}", path.display());
                self.balloon("Clip not saved", &detail, true);
            }
            UiEvent::ScreenshotSaved(path) => {
                log_line(&format!("screenshot saved: {}", path.display()));
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                self.screenshot_balloon("Screenshot saved", &name, false);
            }
            UiEvent::ScreenshotFailed { path, error } => {
                log_line(&format!("screenshot failed for {}: {error}", path.display()));
                let detail = format!("{}: {error}", path.display());
                self.balloon("Screenshot not saved", &detail, true);
            }
        }
    }

    // -- settings / commands ------------------------------------------------

    pub(crate) fn apply_settings(&mut self, settings: Settings) {
        let restart = settings.recording_changed(&self.settings);
        let rekey = settings.hotkey_save != self.settings.hotkey_save
            || settings.hotkey_short != self.settings.hotkey_short
            || settings.hotkey_screenshot != self.settings.hotkey_screenshot
            || settings.screenshot_enabled != self.settings.screenshot_enabled;
        let was_running = self.worker.is_some();
        self.settings = settings;
        if let Err(e) = self.settings.save() {
            let msg = format!("Could not write settings: {e:#}");
            log_line(&msg);
            self.balloon("Settings", &msg, true);
        }
        if rekey {
            self.register_hotkeys();
        }
        // Only rebuild a running pipeline: if the user had stopped the buffer,
        // editing settings must not silently start recording again.
        if restart && was_running {
            self.stop_worker();
            if let Err(e) = self.start_worker() {
                self.fail_start(e);
            }
        } else if restart {
            log_line("settings changed while the buffer was stopped; will apply on next start");
        }
        self.refresh_tip();
    }

    pub(crate) fn settings_closed(&mut self) {
        self.settings_hwnd = None;
    }

    fn open_settings(&mut self) {
        if let Some(hwnd) = self.settings_hwnd {
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
            return;
        }
        let settings = self.settings.clone();
        if let Err(e) = unsafe { settings_ui::open(self as *mut App, settings) } {
            let msg = format!("Could not open the settings window: {e:#}");
            log_line(&msg);
            self.balloon("Settings", &msg, true);
        }
    }

    fn open_folder(&mut self) {
        let dir = self.settings.out_dir.clone();
        let _ = std::fs::create_dir_all(&dir);
        if let Err(e) = std::process::Command::new("explorer").arg(&dir).spawn() {
            self.balloon("Clips folder", &format!("Could not open {dir}: {e}"), true);
        }
    }

    // -- tray plumbing ------------------------------------------------------

    fn base_nid(&self) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd;
        nid.uID = 1;
        nid
    }

    fn tray_add(&mut self) -> Result<()> {
        let instance = HINSTANCE(unsafe { GetModuleHandleW(None)?.0 });
        let icon = unsafe { LoadIconW(Some(instance), PCWSTR(1 as *const u16)) }?;
        let mut nid = self.base_nid();
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = icon;
        let tip = self.tooltip();
        fill(&tip, &mut nid.szTip);
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
        if !ok {
            bail!("Shell_NotifyIcon(NIM_ADD) failed");
        }
        self.tip = tip;
        self.tray_added = true;
        Ok(())
    }

    fn refresh_tip(&mut self) {
        if !self.tray_added {
            return;
        }
        let tip = self.tooltip();
        if tip == self.tip {
            return;
        }
        self.tip = tip;
        let mut nid = self.base_nid();
        nid.uFlags = NIF_TIP;
        fill(&self.tip, &mut nid.szTip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn tooltip(&self) -> String {
        let mut text = String::from("VidyaClips");
        if self.worker.is_some() {
            text.push_str(" · recording");
            if let Some(status) = &self.status {
                text.push_str(&format!(" · {:.0}s buffered", status.buffered_secs.floor()));
                if status.capture_stale {
                    text.push_str(" · capture stalled");
                }
            }
        } else {
            text.push_str(" · paused");
        }
        if let Some(hk) = Hotkey::parse(&self.settings.hotkey_save) {
            text.push_str(&format!(
                " · {} saves {}s",
                hk.pretty(),
                num_secs(self.settings.clip_secs)
            ));
        }
        if text.chars().count() > 120 {
            text = text.chars().take(119).collect::<String>();
            text.push('…');
        }
        text
    }

    fn balloon(&self, title: &str, body: &str, warning: bool) {
        // The Steam-style toast replaces the system balloon: same information,
        // but on screen for a few seconds with a quiet click on success.
        if !self.tray_added || !self.settings.toast_enabled {
            return;
        }
        let sound = !warning && title == "Clip saved" && self.settings.toast_sound;
        self.show_toast(title, body, sound);
    }

    /// Toast for a finished screenshot. Its own switch, so it can be silenced
    /// without losing clip toasts, and vice versa. Same position and sound.
    fn screenshot_balloon(&self, title: &str, body: &str, warning: bool) {
        if !self.tray_added || !self.settings.screenshot_toast {
            return;
        }
        let sound = !warning && self.settings.toast_sound;
        self.show_toast(title, body, sound);
    }

    fn show_toast(&self, title: &str, body: &str, sound: bool) {
        toaster::show(
            title,
            body,
            sound,
            &self.settings.toast_position,
            self.settings.toast_x,
            self.settings.toast_y,
        );
    }

    fn on_tray(&mut self, event: u32) {
        match event {
            WM_RBUTTONUP | WM_CONTEXTMENU | WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                self.show_menu();
            }
            _ => {}
        }
    }

    fn show_menu(&mut self) {
        let status = match (&self.worker, &self.status) {
            (None, _) => "Buffer stopped".to_string(),
            (Some(_), Some(s)) if s.capture_stale => {
                "Recording paused · capture stalled (no new frames)".to_string()
            }
            (Some(_), Some(s)) => format!("Recording · {:.1} s buffered", s.buffered_secs),
            (Some(_), None) => "Starting...".to_string(),
        };
        let running = self.worker.is_some();
        let save_label = format!(
            "Save last {} s\t{}",
            num_secs(self.settings.clip_secs),
            Hotkey::parse(&self.settings.hotkey_save)
                .map(|h| h.pretty())
                .unwrap_or_default()
        );
        let short_label = format!(
            "Save last {} s\t{}",
            num_secs(self.settings.short_clip_secs),
            Hotkey::parse(&self.settings.hotkey_short)
                .map(|h| h.pretty())
                .unwrap_or_default()
        );
        let shot_label = format!(
            "Take screenshot\t{}",
            Hotkey::parse(&self.settings.hotkey_screenshot)
                .map(|h| h.pretty())
                .unwrap_or_default()
        );
        let toggle_label = if running {
            "Stop buffer"
        } else {
            "Start buffer"
        };

        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let _ = AppendMenuW(
                menu,
                MF_STRING | MF_GRAYED,
                MENU_STATUS,
                PCWSTR(wide(&status).as_ptr()),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let item_flags = if running {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            let _ = AppendMenuW(
                menu,
                item_flags,
                MENU_SAVE,
                PCWSTR(wide(&save_label).as_ptr()),
            );
            let _ = AppendMenuW(
                menu,
                item_flags,
                MENU_SHORT,
                PCWSTR(wide(&short_label).as_ptr()),
            );
            if self.settings.screenshot_enabled {
                let _ = AppendMenuW(
                    menu,
                    item_flags,
                    MENU_SCREENSHOT,
                    PCWSTR(wide(&shot_label).as_ptr()),
                );
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_TOGGLE,
                PCWSTR(wide(toggle_label).as_ptr()),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_SETTINGS,
                PCWSTR(wide("Settings...").as_ptr()),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_FOLDER,
                PCWSTR(wide("Open clips folder").as_ptr()),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, PCWSTR(wide("Exit").as_ptr()));

            let _ = SetForegroundWindow(self.hwnd);
            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            let chosen = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                None,
                self.hwnd,
                None,
            )
            .0 as usize;
            let _ = DestroyMenu(menu);
            // Without this the menu can refuse to close on the next click.
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));

            match chosen {
                MENU_SAVE | MENU_SHORT | MENU_SCREENSHOT | MENU_TOGGLE | MENU_SETTINGS
                | MENU_FOLDER | MENU_EXIT => {
                    self.on_menu(chosen);
                }
                _ => {}
            }
        }
    }

    /// One place for every menu command. `show_menu` calls it with the value
    /// `TrackPopupMenu` returned; the window procedure also accepts WM_COMMAND
    /// so the same actions can be driven without opening the popup.
    fn on_menu(&mut self, id: usize) {
        match id {
            MENU_SAVE => {
                let secs = self.settings.clip_secs;
                self.request_save(secs);
            }
            MENU_SHORT => {
                let secs = self.settings.short_clip_secs;
                self.request_save(secs);
            }
            MENU_SCREENSHOT => self.request_screenshot(),
            MENU_TOGGLE => {
                if self.worker.is_some() {
                    self.stop_worker();
                } else if let Err(e) = self.start_worker() {
                    self.fail_start(e);
                }
                self.refresh_tip();
            }
            MENU_SETTINGS => self.open_settings(),
            MENU_FOLDER => self.open_folder(),
            MENU_EXIT => unsafe {
                let _ = DestroyWindow(self.hwnd);
            },
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Win32 plumbing
// ---------------------------------------------------------------------------

struct SingleInstance {
    handle: HANDLE,
    already_running: bool,
}

impl SingleInstance {
    fn acquire() -> Result<Self> {
        unsafe {
            // Keep the old mutex name so a legacy Clipsmith process cannot
            // record alongside the renamed VidyaClips application.
            let handle = CreateMutexW(None, true, w!("Global\\clipsmith-replay-buffer"))
                .context("create single-instance mutex")?;
            let already_running = GetLastError() == ERROR_ALREADY_EXISTS;
            Ok(Self {
                handle,
                already_running,
            })
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

fn register_tray_class(instance: HINSTANCE) -> Result<()> {
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            hInstance: instance,
            hIcon: LoadIconW(Some(instance), PCWSTR(1 as *const u16)).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: w!("VidyaClipsTray"),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            bail!("RegisterClassW(VidyaClipsTray) failed");
        }
    }
    Ok(())
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut App;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let app = unsafe { &mut *ptr };

    match msg {
        WM_HOTKEY => {
            match wparam.0 as i32 {
                ID_HOTKEY_FULL => {
                    let secs = app.settings.clip_secs;
                    app.request_save(secs);
                }
                ID_HOTKEY_SHORT => {
                    let secs = app.settings.short_clip_secs;
                    app.request_save(secs);
                }
                ID_HOTKEY_SHOT => app.request_screenshot(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_TRAY => {
            app.on_tray(lparam.0 as u32);
            LRESULT(0)
        }
        WM_APP_EVENT => {
            app.pump_events();
            LRESULT(0)
        }
        WM_APP_SETTINGS_CLOSED => {
            app.settings_closed();
            LRESULT(0)
        }
        key_hook::WM_APP_PRINTSCREEN => {
            app.request_screenshot();
            LRESULT(0)
        }
        WM_COMMAND => {
            // The tray menu is normally driven through TrackPopupMenu, but
            // accepting WM_COMMAND keeps the actions reachable from the shell
            // and from tests.
            let id = (wparam.0 & 0xffff) as usize;
            if (MENU_SAVE..=MENU_SCREENSHOT).contains(&id) {
                app.on_menu(id);
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                app.shutdown();
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            app.shutdown();
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn fill(text: &str, out: &mut [u16]) {
    let mut n = 0usize;
    for unit in text.encode_utf16() {
        if n + 1 >= out.len() {
            break;
        }
        out[n] = unit;
        n += 1;
    }
    for slot in &mut out[n..] {
        *slot = 0;
    }
}

fn num_secs(secs: f32) -> String {
    let rounded = secs.round();
    if (secs - rounded).abs() < 0.05 {
        format!("{rounded:.0}")
    } else {
        format!("{secs:.1}")
    }
}
