//! Persistent user settings.
//!
//! Stored as TOML under `%APPDATA%\vidyaclips\config.toml`. The settings window
//! edits this file; the CLI reads it for defaults. Everything is clamped on
//! load so a hand-edited typo can never produce a zero-length buffer or a
//! 12 Mbps 4K stream on this GPU.

use std::path::{Path, PathBuf};

use std::ffi::c_void;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_Pictures, FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
};
use windows::core::{GUID, PWSTR};

use crate::audio::AudioConfig;
use crate::encode::{Codec, EncoderConfig, RateControl};

/// Where clips go unless the user picked a folder: the Windows Videos folder.
///
/// The first-run prompt asks the question; this is the answer when it is
/// cancelled or cannot be shown, and the fallback for an empty setting.
pub fn default_out_dir() -> String {
    known_folder(&FOLDERID_Videos).unwrap_or_else(|| user_folder("Videos"))
}

/// Where screenshots go unless the user picked a folder: the Pictures folder.
pub fn default_pictures_dir() -> String {
    known_folder(&FOLDERID_Pictures).unwrap_or_else(|| user_folder("Pictures"))
}

/// A folder the shell knows about (Videos, Pictures, ...), or `None` when the
/// shell cannot say where it is.
fn known_folder(id: &GUID) -> Option<String> {
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let mut len = 0;
        if !path.0.is_null() {
            while *path.0.add(len) != 0 {
                len += 1;
            }
        }
        let text = if len == 0 {
            String::new()
        } else {
            String::from_utf16_lossy(std::slice::from_raw_parts(path.0, len))
        };
        CoTaskMemFree(Some(path.0 as *const c_void));
        (!text.is_empty()).then_some(text)
    }
}

/// `%USERPROFILE%\<name>`, for when the shell cannot resolve the folder.
fn user_folder(name: &str) -> String {
    match std::env::var("USERPROFILE") {
        Ok(profile) if !profile.is_empty() => format!("{profile}\\{name}"),
        _ => ".".into(),
    }
}

/// Window name, date and time: `Sons of the Forest_2026-12-13_20-01-44`.
/// With nothing in front the name falls back to `2026-12-13_20-01-44`.
pub const DEFAULT_FILENAME: &str = "%windowname%_%fulldate%_%time%";
/// Longest clip name stem we will build. Leaves room for the counter, the
/// extension and the folder inside Windows' 260 character path limit.
const MAX_STEM_CHARS: usize = 120;
pub const DEFAULT_SAVE_HOTKEY: &str = "Ctrl+Alt+F10";
pub const DEFAULT_SHORT_HOTKEY: &str = "Ctrl+Alt+F9";
/// Screenshot hotkey. Bare PrtScrn is allowed for it (see `Hotkey::is_reserved`
/// for why it is otherwise refused); a modifier combo avoids stealing the key
/// from the Snipping Tool.
pub const DEFAULT_SHOT_HOTKEY: &str = "Ctrl+Alt+F8";
/// Screenshot name: same tokens as clips, with a `screenshot_` prefix.
pub const DEFAULT_SHOT_FILENAME: &str = "screenshot_%fulldate%_%time%";
pub const DEFAULT_SHOT_JPEG_QUALITY: u8 = 90;
pub const MIN_SHOT_JPEG_QUALITY: u8 = 60;
pub const MAX_SHOT_JPEG_QUALITY: u8 = 100;

// Limits shared by the settings window, the clamp pass and the hand-edited
// TOML path, so all three agree on what "valid" means.
pub const MIN_CLIP_SECS: f32 = 3.0;
pub const MAX_CLIP_SECS: f32 = 180.0;
pub const MIN_SHORT_CLIP_SECS: f32 = 2.0;
pub const MIN_BITRATE_MBPS: f32 = 5.0;
pub const MAX_BITRATE_MBPS: f32 = 120.0;
pub const MIN_AUDIO_KBPS: u32 = 64;
pub const MAX_AUDIO_KBPS: u32 = 320;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Length of the clip saved by the main hotkey, in seconds.
    pub clip_secs: f32,
    /// Length saved by the secondary hotkey.
    pub short_clip_secs: f32,
    /// "hevc" or "h264".
    pub codec: String,
    pub fps: u32,
    pub bitrate_mbps: f32,
    /// "vbr", "quality" or "cbr".
    pub rate_control: String,
    pub quality: u32,
    pub width: u32,
    pub height: u32,
    /// "primary" or a zero-based monitor index.
    pub monitor: String,
    /// Capture backend: "auto", "wgc" or "desktop_dup". Auto prefers Desktop
    /// Duplication because Windows 10 cannot hide the WGC capture border.
    pub capture: String,
    pub audio_game: bool,
    pub audio_mic: bool,
    pub game_gain: f32,
    pub mic_gain: f32,
    pub audio_kbps: u32,
    pub out_dir: String,
    /// Filename template for saved clips. `%time%`, `%windowname%` and friends
    /// are expanded at save time; see [`clip_stem`].
    pub filename: String,
    /// Show the overlay toast after a save or a warning.
    pub toast_enabled: bool,
    /// Play the quiet click when a clip is saved.
    pub toast_sound: bool,
    pub hotkey_save: String,
    pub hotkey_short: String,
    /// Toast location: top_left, top_right, bottom_left, bottom_right, custom.
    pub toast_position: String,
    /// Custom toast coordinates in screen pixels from the upper-left corner.
    pub toast_x: i32,
    pub toast_y: i32,
    /// Start the buffer when VidyaClips launches. Turning this off is useful
    /// when the tool should sit in the tray until asked.
    pub autostart: bool,
    /// Screenshots from the buffer's newest frame. Off disables the feature
    /// and its hotkey entirely.
    pub screenshot_enabled: bool,
    pub hotkey_screenshot: String,
    /// "png" or "jpg".
    pub screenshot_format: String,
    /// JPEG quality, 60–100. Ignored for PNG.
    pub screenshot_jpeg_quality: u8,
    /// Folder for screenshots. Separate from the clips folder.
    pub screenshot_dir: String,
    /// Filename template for screenshots, expanded like the clip template.
    pub screenshot_filename: String,
    /// Show a toast after a screenshot is saved. Uses the clip toast's
    /// position and sound.
    pub screenshot_toast: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            clip_secs: 30.0,
            short_clip_secs: 15.0,
            codec: "hevc".into(),
            fps: 120,
            bitrate_mbps: 30.0,
            rate_control: "vbr".into(),
            quality: 70,
            width: 1920,
            height: 1080,
            monitor: "primary".into(),
            capture: "auto".into(),
            audio_game: true,
            audio_mic: false,
            game_gain: 1.0,
            mic_gain: 1.0,
            audio_kbps: 192,
            out_dir: default_out_dir(),
            filename: DEFAULT_FILENAME.into(),
            toast_enabled: true,
            toast_sound: true,
            hotkey_save: DEFAULT_SAVE_HOTKEY.into(),
            hotkey_short: DEFAULT_SHORT_HOTKEY.into(),
            toast_position: "top_right".into(),
            toast_x: 24,
            toast_y: 24,
            autostart: true,
            screenshot_enabled: true,
            hotkey_screenshot: DEFAULT_SHOT_HOTKEY.into(),
            screenshot_format: "png".into(),
            screenshot_jpeg_quality: DEFAULT_SHOT_JPEG_QUALITY,
            screenshot_dir: default_pictures_dir(),
            screenshot_filename: DEFAULT_SHOT_FILENAME.into(),
            screenshot_toast: true,
        }
    }
}

impl Settings {
    pub fn codec(&self) -> Codec {
        match self.codec.as_str() {
            "h264" => Codec::H264,
            _ => Codec::Hevc,
        }
    }

    pub fn rate_control(&self) -> RateControl {
        RateControl::parse(&self.rate_control).unwrap_or(RateControl::PeakVbr)
    }

    pub fn capture_backend(&self) -> crate::capture::Backend {
        crate::capture::Backend::parse(&self.capture).unwrap_or(crate::capture::Backend::Auto)
    }

    pub fn encoder_config(&self) -> EncoderConfig {
        EncoderConfig {
            width: (self.width & !1).max(2),
            height: (self.height & !1).max(2),
            fps: self.fps.clamp(1, 480),
            // Round to whole kbps so the numbers on screen match the file.
            bitrate: (((self.bitrate_mbps * 1e6) as u32) / 1000) * 1000,
            codec: self.codec(),
            gop_secs: 1,
            rc: self.rate_control(),
            quality: self.quality.min(100),
        }
    }

    pub fn audio_config(&self) -> AudioConfig {
        AudioConfig {
            game: self.audio_game,
            mic: self.audio_mic,
            game_gain: self.game_gain,
            mic_gain: self.mic_gain,
            bitrate: self.audio_kbps.clamp(32, 512) * 1000,
        }
    }

    /// Fix anything a human (or an older config) could have gotten wrong.
    pub fn clamp(&mut self) {
        self.clip_secs = self.clip_secs.clamp(MIN_CLIP_SECS, MAX_CLIP_SECS);
        self.short_clip_secs = self
            .short_clip_secs
            .clamp(MIN_SHORT_CLIP_SECS, self.clip_secs);
        self.fps = match self.fps {
            0..=119 => 60,
            120..=143 => 120,
            144..=239 => 144,
            240..=479 => 240,
            _ => 480,
        };
        self.bitrate_mbps = self.bitrate_mbps.clamp(MIN_BITRATE_MBPS, MAX_BITRATE_MBPS);
        self.quality = self.quality.min(100);
        self.width = (self.width.clamp(640, 3840)) & !1;
        self.height = (self.height.clamp(480, 2160)) & !1;
        self.game_gain = self.game_gain.clamp(0.0, 8.0);
        self.mic_gain = self.mic_gain.clamp(0.0, 8.0);
        self.audio_kbps = self.audio_kbps.clamp(MIN_AUDIO_KBPS, MAX_AUDIO_KBPS);

        if !matches!(self.codec.as_str(), "hevc" | "h264") {
            self.codec = "hevc".into();
        }
        if !matches!(self.rate_control.as_str(), "vbr" | "quality" | "cbr") {
            self.rate_control = "vbr".into();
        }
        if crate::capture::Backend::parse(&self.capture).is_none() {
            self.capture = "auto".into();
        }
        if self.out_dir.trim().is_empty() {
            self.out_dir = default_out_dir();
        }
        if self.filename.trim().is_empty() {
            self.filename = DEFAULT_FILENAME.into();
        }
        // `%vidyaclips%` only ever expanded to the word itself, so it is gone.
        // Configs written before that keep naming clips exactly as they did.
        if self.filename.contains("%vidyaclips%") {
            self.filename = self.filename.replace("%vidyaclips%", "vidyaclips");
        }
        // A name that was never edited should follow the current default rather
        // than staying on the old one forever.
        if self.filename.trim() == "vidyaclips_%fulldate%_%time%" {
            self.filename = DEFAULT_FILENAME.into();
        }
        if Hotkey::parse(&self.hotkey_save).is_none() {
            self.hotkey_save = DEFAULT_SAVE_HOTKEY.into();
        }
        if Hotkey::parse(&self.hotkey_short).is_none() {
            self.hotkey_short = DEFAULT_SHORT_HOTKEY.into();
        }
        if Hotkey::parse(&self.hotkey_screenshot).is_none()
            || self.hotkey_screenshot == self.hotkey_save
            || self.hotkey_screenshot == self.hotkey_short
        {
            self.hotkey_screenshot = DEFAULT_SHOT_HOTKEY.into();
        }
        self.screenshot_jpeg_quality = self
            .screenshot_jpeg_quality
            .clamp(MIN_SHOT_JPEG_QUALITY, MAX_SHOT_JPEG_QUALITY);
        if !matches!(self.screenshot_format.as_str(), "png" | "jpg") {
            self.screenshot_format = "png".into();
        }
        if self.screenshot_dir.trim().is_empty() {
            self.screenshot_dir = default_pictures_dir();
        }
        if self.screenshot_filename.trim().is_empty() {
            self.screenshot_filename = DEFAULT_SHOT_FILENAME.into();
        }
        if !matches!(
            self.toast_position.as_str(),
            "top_left" | "top_right" | "bottom_left" | "bottom_right" | "custom"
        ) {
            self.toast_position = "top_right".into();
        }
        self.toast_x = self.toast_x.clamp(0, 32_767);
        self.toast_y = self.toast_y.clamp(0, 32_767);
    }

    /// Whether changing to `other` requires restarting the capture pipeline.
    /// Output folder and hotkeys can change live; encoder and buffer settings
    /// cannot, because the ring is built around them.
    pub fn recording_changed(&self, other: &Self) -> bool {
        self.clip_secs != other.clip_secs
            || self.codec != other.codec
            || self.fps != other.fps
            || self.bitrate_mbps != other.bitrate_mbps
            || self.rate_control != other.rate_control
            || self.quality != other.quality
            || self.width != other.width
            || self.height != other.height
            || self.monitor != other.monitor
            || self.capture != other.capture
            || self.audio_game != other.audio_game
            || self.audio_mic != other.audio_mic
            || self.game_gain != other.game_gain
            || self.mic_gain != other.mic_gain
            || self.audio_kbps != other.audio_kbps
    }

    /// Unique path for the next clip, e.g. `C:\Users\you\Videos\vidyaclips_2026-12-13_21-04-17.mp4`.
    ///
    /// `counter` only appears for the second and later clip with the same name,
    /// which keeps colliding templates (a fixed name like `clip`) usable.
    pub fn clip_path(&self, counter: u64) -> PathBuf {
        let base = self.out_dir.trim();
        let time = ClipTime::now();
        let (window, process) = foreground_names();
        let stem = clip_stem(&self.filename, &time, window.as_deref(), process.as_deref());
        let suffix = if counter > 0 {
            format!("_{counter}")
        } else {
            String::new()
        };
        Path::new(base).join(format!("{stem}{suffix}.mp4"))
    }

    /// Unique path for the next screenshot, e.g.
    /// `C:\Users\you\Pictures\screenshot_2026-12-17_18-05-09.png`.
    /// `counter` works like [`Settings::clip_path`]'s.
    pub fn screenshot_path(&self, counter: u64) -> PathBuf {
        let base = self.screenshot_dir.trim();
        let time = ClipTime::now();
        let (window, process) = foreground_names();
        let stem = clip_stem(
            &self.screenshot_filename,
            &time,
            window.as_deref(),
            process.as_deref(),
        );
        let suffix = if counter > 0 {
            format!("_{counter}")
        } else {
            String::new()
        };
        let ext = crate::screenshot::ShotFormat::from_setting(&self.screenshot_format, self.screenshot_jpeg_quality).extension();
        Path::new(base).join(format!("{stem}{suffix}.{ext}"))
    }

    pub fn load() -> (Self, Option<String>) {
        let Some(path) = config_path() else {
            return (
                Self::default(),
                Some("could not locate a settings directory".into()),
            );
        };
        if !path.exists() {
            if let Some(old_path) = legacy_config_path().filter(|old| old.is_file()) {
                if let Some(dir) = path.parent() {
                    if let Err(e) = std::fs::create_dir_all(dir) {
                        return (
                            Self::default(),
                            Some(format!("could not migrate settings from Clipsmith: {e}")),
                        );
                    }
                }
                if let Err(e) = std::fs::copy(&old_path, &path) {
                    return (
                        Self::default(),
                        Some(format!("could not migrate settings from Clipsmith: {e}")),
                    );
                }
                if let (Some(old_dir), Some(new_dir)) = (old_path.parent(), path.parent()) {
                    let old_log = old_dir.join("clipsmith.log");
                    let new_log = new_dir.join("vidyaclips.log");
                    if old_log.is_file() && !new_log.exists() {
                        let _ = std::fs::copy(old_log, new_log);
                    }
                }
            }
            if !path.exists() {
                return (Self::default(), None);
            }
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<Settings>(&text) {
                Ok(mut s) => {
                    s.clamp();
                    (s, None)
                }
                Err(e) => (Self::default(), Some(format!("{}: {e}", path.display()))),
            },
            Err(e) => (Self::default(), Some(format!("{}: {e}", path.display()))),
        }
    }

    /// Whether a settings file exists yet. False on the very first run, which
    /// is when the folder question is still unanswered.
    pub fn stored() -> bool {
        config_path().is_some_and(|path| path.exists())
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path().context("no settings directory")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self)?;
        std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }
}

pub fn data_dir() -> Option<PathBuf> {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return Some(PathBuf::from(appdata).join("vidyaclips"));
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("vidyaclips-data")))
}

pub fn config_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("config.toml"))
}

/// Location used by the previous Clipsmith name, retained for a one-time
/// settings/log migration on upgrade.
fn legacy_config_path() -> Option<PathBuf> {
    let dir = if let Some(appdata) = std::env::var_os("APPDATA") {
        PathBuf::from(appdata).join("clipsmith")
    } else {
        std::env::current_exe()
            .ok()?
            .parent()?
            .join("clipsmith-data")
    };
    Some(dir.join("config.toml"))
}

/// Ceiling for the log file. Once a line would push the file past this, the
/// oldest lines are dropped so it keeps rolling at roughly this size.
pub const LOG_MAX_BYTES: usize = 200_000;

/// The UI thread, the recorder thread and save threads all write the log. One
/// lock keeps a rolling rewrite from racing an append.
static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Keep the newest whole lines of `data` that fit in `max` bytes.
///
/// Cutting at a newline keeps the result valid UTF-8 (lines are written as
/// whole `str`s) and means the file never starts mid-line.
fn tail_lines(data: &[u8], max: usize) -> &[u8] {
    if data.len() <= max {
        return data;
    }
    let start = data.len() - max;
    match data[start..].iter().position(|&b| b == b'\n') {
        Some(offset) => &data[start + offset + 1..],
        None => &[],
    }
}

/// Append one line to the rolling log. Deliberately best-effort: logging must
/// never be the reason recording fails.
///
/// The file is capped at [`LOG_MAX_BYTES`]. When it fills up the oldest lines
/// are discarded rather than the whole file: after a crash or a capture
/// problem, the recent lines are the only ones worth reading.
pub fn log_line(msg: &str) {
    let _guard = LOG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(dir) = data_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("vidyaclips.log");

    let line = format!("{msg}\n");
    let current = std::fs::metadata(&path)
        .map(|m| m.len() as usize)
        .unwrap_or(0);
    if current + line.len() > LOG_MAX_BYTES {
        let keep = LOG_MAX_BYTES.saturating_sub(line.len());
        if let Ok(existing) = std::fs::read(&path) {
            let mut rolled = Vec::with_capacity(keep + line.len());
            rolled.extend_from_slice(tail_lines(&existing, keep));
            rolled.extend_from_slice(line.as_bytes());
            if std::fs::write(&path, rolled).is_ok() {
                return;
            }
        }
        // The old file could not be read or rewritten; start a fresh one rather
        // than letting it grow without bound.
        let _ = std::fs::remove_file(&path);
    }

    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

// ---------------------------------------------------------------------------
// Clip filename template
// ---------------------------------------------------------------------------

/// The wall-clock pieces a filename template can use. A plain struct so the
/// expansion logic can be tested without reading the system clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

impl ClipTime {
    fn now() -> Self {
        unsafe {
            let t = GetLocalTime();
            Self {
                year: t.wYear,
                month: t.wMonth,
                day: t.wDay,
                hour: t.wHour,
                minute: t.wMinute,
                second: t.wSecond,
            }
        }
    }

    /// `2026-12-13`
    fn date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// `20-01-44`
    fn clock(&self) -> String {
        format!("{:02}-{:02}-{:02}", self.hour, self.minute, self.second)
    }
}

/// Expand a filename template into a file name stem (no folder, no `.mp4`).
///
/// Tokens are plain text substitutions; anything that is not a known token is
/// left untouched so a typo stays visible instead of vanishing. The window and
/// process tokens are filled in last, so text from a game title can never be
/// mistaken for another token.
pub fn clip_stem(
    template: &str,
    time: &ClipTime,
    window: Option<&str>,
    process: Option<&str>,
) -> String {
    let mut stem = template.to_string();
    let tokens = [
        ("%fulldate%", time.date()),
        ("%time%", time.clock()),
        ("%year%", format!("{:04}", time.year)),
        ("%month%", format!("{:02}", time.month)),
        ("%day%", format!("{:02}", time.day)),
        ("%hour%", format!("{:02}", time.hour)),
        ("%minute%", format!("{:02}", time.minute)),
        ("%second%", format!("{:02}", time.second)),
    ];
    for (token, value) in tokens {
        stem = stem.replace(token, &value);
    }
    if stem.contains("%windowname%") {
        stem = stem.replace("%windowname%", window.unwrap_or(""));
    }
    if stem.contains("%process%") {
        stem = stem.replace("%process%", process.unwrap_or(""));
    }
    finish_stem(&stem, time)
}

/// The file name the current template would produce right now, extension
/// included. Used by the settings window to show a realistic toast preview.
pub fn preview_filename(template: &str) -> String {
    // Placeholders rather than this window's own title, which would be in front
    // of the settings dialog and read as a mistake.
    let stem = clip_stem(
        template,
        &ClipTime::now(),
        Some("Window name"),
        Some("program"),
    );
    format!("{stem}.mp4")
}

/// Replace characters Windows will not accept in a file name, collapse runs of
/// spaces, trim leading/trailing separators, and cap the length.
fn finish_stem(raw: &str, time: &ClipTime) -> String {
    let mut stem: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '-'
            } else {
                c
            }
        })
        .collect();

    // Game titles are full of double spaces and tabs; keep one space only.
    let mut squeezed = String::with_capacity(stem.len());
    let mut last_space = false;
    for c in stem.chars() {
        if c == ' ' {
            if !last_space {
                squeezed.push(c);
            }
            last_space = true;
        } else {
            squeezed.push(c);
            last_space = false;
        }
    }
    stem = squeezed;

    // A missing window/process token leaves stray separators behind.
    let stem = stem
        .trim_matches(|c: char| c == ' ' || c == '.' || c == '-' || c == '_')
        .to_string();
    // `clip.mp4` should not become `clip.mp4.mp4`.
    let stem = match stem.strip_suffix(".mp4") {
        Some(without) => without.trim_end_matches([' ', '.']).to_string(),
        None => stem,
    };
    let truncated: String = stem.chars().take(MAX_STEM_CHARS).collect();
    let stem = truncated.trim_end_matches([' ', '.']).to_string();

    // `CON.mp4` and friends are device names, not files.
    let stem = if is_reserved(&stem) {
        format!("clip_{stem}")
    } else {
        stem
    };
    if stem.is_empty() {
        return format!("vidyaclips_{}_{}", time.date(), time.clock());
    }
    stem
}

fn is_reserved(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
        || matches!(
            upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT")),
            Some(rest) if rest.len() == 1 && rest.chars().next().is_some_and(|c| ('1'..='9').contains(&c))
        )
}

/// Title of the window in front (usually the game) and the program that owns
/// it, read at save time so the filename describes what was being played.
fn foreground_names() -> (Option<String>, Option<String>) {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return (None, None);
        }
        let len = GetWindowTextLengthW(hwnd);
        let title = if len > 0 {
            let mut buf = vec![0u16; len as usize + 1];
            let n = GetWindowTextW(hwnd, &mut buf);
            let text = String::from_utf16_lossy(&buf[..n.max(0) as usize])
                .trim()
                .to_string();
            (!text.is_empty()).then_some(text)
        } else {
            None
        };
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        (title, process_name(pid))
    }
}

/// Executable stem of a process id, e.g. `SonsOfTheForest`.
unsafe fn process_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buf = [0u16; 260];
    let mut size = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(
        handle,
        PROCESS_NAME_WIN32,
        PWSTR(buf.as_mut_ptr()),
        &mut size,
    )
    .is_ok();
    let _ = CloseHandle(handle);
    if !ok || size == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&buf[..size as usize]);
    Path::new(&path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.is_empty())
}

// ---------------------------------------------------------------------------
// Hotkeys
// ---------------------------------------------------------------------------

/// A parsed global hotkey. Modifier bits deliberately use the same values as
/// Win32's `MOD_*` constants so the UI layer can hand them straight over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub mods: u32,
    pub vk: u32,
}

const MOD_ALT: u32 = 1;
const MOD_CONTROL: u32 = 2;
const MOD_SHIFT: u32 = 4;
const MOD_WIN: u32 = 8;

impl Hotkey {
    /// Parse strings like `Ctrl+Alt+F10`, `Shift+F9` or a bare `F8`.
    ///
    /// Bare keys are allowed, but registration refuses the ones Windows keeps
    /// for itself (Win, Esc, Tab, Alt+Tab, ...); the UI surfaces that error.
    pub fn parse(text: &str) -> Option<Self> {
        let mut mods = 0u32;
        let mut key = None;
        for token in text.split('+') {
            let t = token.trim().to_ascii_lowercase();
            if t.is_empty() {
                return None;
            }
            match t.as_str() {
                "ctrl" | "control" => mods |= MOD_CONTROL,
                "alt" => mods |= MOD_ALT,
                "shift" => mods |= MOD_SHIFT,
                "win" | "super" | "meta" => mods |= MOD_WIN,
                other => {
                    if key.is_some() {
                        return None;
                    }
                    key = Some(vk_for_key(other)?);
                }
            }
        }
        Some(Self { mods, vk: key? })
    }

    /// Keys Windows refuses to hand to other apps via `RegisterHotKey`.
    /// `RegisterHotKey` itself rejects these; check them first so the error
    /// message can explain why instead of blaming another application.
    pub fn is_reserved(vk: u32) -> bool {
        matches!(
            vk,
            0x09   // Tab
            | 0x1B // Esc
            | 0x20 // Space (Alt+Space is the system menu)
            | 0x2C // PrintScreen
            | 0x5B..=0x5F // Win keys
        )
    }

    pub fn pretty(&self) -> String {
        let mut out = String::new();
        for (bit, name) in [
            (MOD_CONTROL, "Ctrl"),
            (MOD_ALT, "Alt"),
            (MOD_SHIFT, "Shift"),
            (MOD_WIN, "Win"),
        ] {
            if self.mods & bit != 0 {
                if !out.is_empty() {
                    out.push('+');
                }
                out.push_str(name);
            }
        }
        if !out.is_empty() {
            out.push('+');
        }
        out.push_str(&vk_name(self.vk));
        out
    }
}

fn vk_for_key(t: &str) -> Option<u32> {
    if let Some(n) = t.strip_prefix('f') {
        let n: u32 = n.parse().ok()?;
        if (1..=24).contains(&n) {
            return Some(0x70 + n - 1);
        }
        return None;
    }
    match t {
        "space" => Some(0x20),
        "tab" => Some(0x09),
        "pause" => Some(0x13),
        "printscreen" | "prtsc" => Some(0x2C),
        "insert" | "ins" => Some(0x2D),
        "delete" | "del" => Some(0x2E),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "`" | "grave" | "tilde" => Some(0xC0),
        "-" | "minus" => Some(0xBD),
        "=" | "equals" => Some(0xBB),
        _ => {
            let b = t.as_bytes();
            if b.len() == 1 {
                match b[0] {
                    b'0'..=b'9' => return Some(0x30 + (b[0] - b'0') as u32),
                    b'a'..=b'z' => return Some(0x41 + (b[0] - b'a') as u32),
                    _ => {}
                }
            }
            None
        }
    }
}

fn vk_name(vk: u32) -> String {
    match vk {
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 => ((b'0' + (vk - 0x30) as u8) as char).to_string(),
        0x41..=0x5A => ((b'A' + (vk - 0x41) as u8) as char).to_string(),
        0x20 => "Space".into(),
        0x09 => "Tab".into(),
        0x13 => "Pause".into(),
        0x2C => "PrintScreen".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0xC0 => "`".into(),
        0xBD => "-".into(),
        0xBB => "=".into(),
        _ => format!("0x{vk:02X}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkeys_round_trip() {
        let hk = Hotkey::parse("Ctrl+Alt+F10").unwrap();
        assert_eq!(hk.vk, 0x79);
        assert_eq!(hk.pretty(), "Ctrl+Alt+F10");

        let hk = Hotkey::parse("shift + f9").unwrap();
        assert_eq!(hk.pretty(), "Shift+F9");

        let hk = Hotkey::parse("ctrl+alt+k").unwrap();
        assert_eq!(hk.pretty(), "Ctrl+Alt+K");
    }

    #[test]
    fn hotkeys_reject_bad_input() {
        assert!(Hotkey::parse("").is_none());
        let bare = Hotkey::parse("F8").unwrap();
        assert_eq!(bare.mods, 0);
        assert_eq!(bare.vk, 0x77);
        assert_eq!(bare.pretty(), "F8");
        assert!(Hotkey::parse("Ctrl+Alt").is_none());
        assert!(Hotkey::parse("Ctrl+F25").is_none());
        assert!(Hotkey::parse("Ctrl+Alt+F10+X").is_none());
    }

    #[test]
    fn printscreen_is_allowed_as_a_screenshot_hotkey() {
        // Bare PrtScrn is reserved for clip hotkeys (RegisterHotKey would
        // steal it from every app), but the screenshot hotkey may use it.
        let hk = Hotkey::parse("PrintScreen").unwrap();
        assert_eq!(hk.vk, 0x2C);
        assert_eq!(hk.mods, 0);
        assert!(Hotkey::is_reserved(hk.vk));
        assert_eq!(Hotkey::parse("prtsc").unwrap(), hk);
    }

    #[test]
    fn screenshot_settings_fall_back_when_invalid() {
        let mut s = Settings {
            hotkey_screenshot: "not a key".into(),
            screenshot_format: "bmp".into(),
            screenshot_jpeg_quality: 200,
            screenshot_dir: "  ".into(),
            screenshot_filename: String::new(),
            ..Settings::default()
        };
        s.clamp();
        assert_eq!(s.hotkey_screenshot, DEFAULT_SHOT_HOTKEY);
        assert_eq!(s.screenshot_format, "png");
        assert_eq!(s.screenshot_jpeg_quality, MAX_SHOT_JPEG_QUALITY);
        assert!(!s.screenshot_dir.trim().is_empty());
        assert_eq!(s.screenshot_filename, DEFAULT_SHOT_FILENAME);

        // A screenshot hotkey equal to a clip hotkey is reset rather than
        // silently losing the registration.
        let mut clash = Settings {
            hotkey_screenshot: DEFAULT_SAVE_HOTKEY.into(),
            ..Settings::default()
        };
        clash.clamp();
        assert_eq!(clash.hotkey_screenshot, DEFAULT_SHOT_HOTKEY);
    }

    #[test]
    fn settings_clamp_keeps_values_sane() {
        let mut s = Settings {
            clip_secs: -4.0,
            short_clip_secs: 999.0,
            fps: 0,
            bitrate_mbps: 1000.0,
            audio_kbps: 5,
            capture: "nonsense".into(),
            filename: "   ".into(),
            toast_position: "nonsense".into(),
            toast_x: -10,
            toast_y: 50_000,
            ..Default::default()
        };
        s.clamp();
        assert_eq!(s.clip_secs, 3.0);
        assert!(s.short_clip_secs <= s.clip_secs);
        assert_eq!(s.fps, 60);
        assert_eq!(s.bitrate_mbps, 120.0);
        assert_eq!(s.audio_kbps, 64);
        assert_eq!(s.capture, "auto");
        assert_eq!(s.toast_position, "top_right");
        assert_eq!(s.toast_x, 0);
        assert_eq!(s.toast_y, 32_767);
        assert_eq!(s.filename, DEFAULT_FILENAME);
    }

    #[test]
    fn settings_round_trip_through_toml() {
        let mut s = Settings::default();
        s.clip_secs = 42.0;
        s.codec = "h264".into();
        s.capture = "desktop_dup".into();
        let text = toml::to_string_pretty(&s).unwrap();
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back.clip_secs, 42.0);
        assert_eq!(back.codec, "h264");
        assert_eq!(back.capture_backend(), crate::capture::Backend::DesktopDup);
        assert_eq!(back.hotkey_save, DEFAULT_SAVE_HOTKEY);
        assert!(back.autostart);
        assert_eq!(back.filename, DEFAULT_FILENAME);
        assert!(back.toast_enabled && back.toast_sound);
    }

    #[test]
    fn encoder_config_is_even_sized() {
        let s = Settings {
            width: 1921,
            height: 1081,
            ..Default::default()
        };
        let cfg = s.encoder_config();
        assert_eq!(cfg.width % 2, 0);
        assert_eq!(cfg.height % 2, 0);
        assert_eq!(cfg.bitrate, 30_000_000);
    }

    #[test]
    fn log_keeps_the_newest_lines_when_it_rolls() {
        let mut data = Vec::new();
        for i in 0..2_000 {
            data.extend_from_slice(format!("line {i}\n").as_bytes());
        }
        let trimmed = tail_lines(&data, 100);
        assert!(trimmed.len() <= 100, "{} bytes", trimmed.len());
        assert!(trimmed.starts_with(b"line "), "starts mid-line");
        assert_eq!(trimmed.last(), Some(&b'\n'), "ends mid-line");
        assert!(trimmed.ends_with(b"line 1999\n"), "newest line lost");
    }

    #[test]
    fn log_trimming_never_leaves_a_partial_line() {
        let data = b"aaaa\nbbbb\ncccc\n";
        // 9 bytes would cut into "bbbb"; the whole partial line is dropped.
        assert_eq!(tail_lines(data, 9), b"cccc\n");
        assert_eq!(tail_lines(data, 100), data);
        assert!(tail_lines(data, 0).is_empty());
    }

    #[test]
    fn log_line_cap_is_two_hundred_kilobytes() {
        assert_eq!(LOG_MAX_BYTES, 200_000);
    }

    fn sample_time() -> ClipTime {
        ClipTime {
            year: 2026,
            month: 12,
            day: 13,
            hour: 20,
            minute: 1,
            second: 44,
        }
    }

    #[test]
    fn default_template_is_window_name_date_and_time() {
        let stem = clip_stem(
            DEFAULT_FILENAME,
            &sample_time(),
            Some("Sons of the Forest"),
            None,
        );
        assert_eq!(stem, "Sons of the Forest_2026-12-13_20-01-44");
        // Nothing in front: the separators tidy themselves away.
        let stem = clip_stem(DEFAULT_FILENAME, &sample_time(), None, None);
        assert_eq!(stem, "2026-12-13_20-01-44");
    }

    #[test]
    fn every_token_expands() {
        let stem = clip_stem(
            "clip_%year%%month%%day%_%hour%%minute%%second%_%fulldate%_%time%",
            &sample_time(),
            None,
            None,
        );
        assert_eq!(stem, "clip_20261213_200144_2026-12-13_20-01-44");
    }

    #[test]
    fn old_defaults_follow_the_new_default() {
        // Both shipped defaults were never customised, so they upgrade.
        for old in [
            "%vidyaclips%_%fulldate%_%time%",
            "vidyaclips_%fulldate%_%time%",
        ] {
            let mut s = Settings {
                filename: old.into(),
                ..Default::default()
            };
            s.clamp();
            assert_eq!(s.filename, DEFAULT_FILENAME);
        }
        // A name the user actually typed is left exactly as it is.
        let mut s = Settings {
            filename: "clip_%time%".into(),
            ..Default::default()
        };
        s.clamp();
        assert_eq!(s.filename, "clip_%time%");
    }

    #[test]
    fn window_and_process_tokens_use_the_foreground_app() {
        let stem = clip_stem(
            "%process% - %windowname%",
            &sample_time(),
            Some("Sons of the Forest"),
            Some("SonsOfTheForest"),
        );
        assert_eq!(stem, "SonsOfTheForest - Sons of the Forest");
    }

    #[test]
    fn missing_window_and_process_leave_no_stray_separators() {
        let stem = clip_stem("%process%_%time%", &sample_time(), None, None);
        assert_eq!(stem, "20-01-44");
    }

    #[test]
    fn illegal_characters_are_replaced() {
        let stem = clip_stem(
            "a/b:c*d?e\"f<g>h|i",
            &sample_time(),
            Some("Tabs\there\nnewline"),
            None,
        );
        assert!(
            stem.chars()
                .all(|c| !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')),
            "unexpected leftover: {stem}"
        );
        assert!(!stem.contains('\n'));
    }

    #[test]
    fn unknown_tokens_are_left_visible() {
        let stem = clip_stem("clip_%nope%", &sample_time(), None, None);
        assert_eq!(stem, "clip_%nope%");
    }

    #[test]
    fn an_empty_template_falls_back_to_the_default_name() {
        assert_eq!(
            clip_stem("", &sample_time(), None, None),
            "vidyaclips_2026-12-13_20-01-44"
        );
    }

    #[test]
    fn a_typed_mp4_extension_is_not_doubled() {
        assert_eq!(clip_stem("clip.mp4", &sample_time(), None, None), "clip");
    }

    #[test]
    fn reserved_device_names_get_a_prefix() {
        assert_eq!(clip_stem("CON", &sample_time(), None, None), "clip_CON");
        assert_eq!(clip_stem("com1", &sample_time(), None, None), "clip_com1");
        assert_eq!(clip_stem("Console", &sample_time(), None, None), "Console");
    }

    #[test]
    fn long_names_are_capped() {
        let stem = clip_stem(&"x".repeat(400), &sample_time(), None, None);
        assert_eq!(stem.chars().count(), MAX_STEM_CHARS);
    }
}
