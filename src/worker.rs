//! Background recording worker.
//!
//! The UI thread never touches D3D or Media Foundation. It owns the tray icon
//! and hotkeys, and talks to this worker through a command channel. The worker
//! owns the capture session, the encoder and the packet ring for its whole
//! lifetime, so a settings change is a clean stop/start rather than a pile of
//! half-reconfigured state.
//!
//! Saving is deliberately split into two steps: the worker takes a snapshot of
//! the encoded packets and matching PCM (a memcpy, no encoding), then a fresh
//! thread encodes the audio and writes the MP4. That keeps the hotkey path
//! short enough that it cannot visibly stall capture.

use std::path::PathBuf;
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::audio::{self, AudioConfig};
use crate::capture::{Backend, MonitorInfo, Source};
use crate::config::log_line;
use crate::encode::EncoderConfig;
use crate::mf::MfGuard;
use crate::pipeline::{Recorder, SaveReport};
use crate::screenshot::{self, ShotFormat};

/// Posted to the tray window whenever a [`UiEvent`] is queued.
pub const WM_APP_EVENT: u32 = WM_APP + 2;

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub buffered_secs: f32,
    pub ring_mb: f64,
    pub frames: u64,
    pub duplicated: u64,
    pub skipped: u64,
    pub fps: u32,
    pub codec: &'static str,
    pub audio: Option<String>,
    pub uptime_secs: u64,
    /// True while the capture source is down past the grace period: the ring's
    /// newest picture is old and saves will be refused until it recovers.
    pub capture_stale: bool,
}

#[derive(Clone, Debug)]
pub enum UiEvent {
    Started {
        monitor: String,
        source: String,
        audio: Option<String>,
    },
    Warning(String),
    /// Informational, e.g. an audio source that came up after being retried.
    Notice(String),
    Error(String),
    Status(Status),
    SaveStarted {
        path: PathBuf,
        secs: f32,
    },
    SaveDone(SaveReport),
    SaveFailed {
        path: PathBuf,
        error: String,
    },
    ScreenshotSaved(PathBuf),
    ScreenshotFailed {
        path: PathBuf,
        error: String,
    },
}

/// Thread-safe event queue that pokes the (single) UI window when something
/// arrives. `hwnd` is kept as a raw integer so this type is `Send + Sync`.
pub struct Notifier {
    hwnd: isize,
    events: Mutex<Vec<UiEvent>>,
}

impl Notifier {
    pub fn new(hwnd: HWND) -> Arc<Self> {
        Arc::new(Self {
            hwnd: hwnd.0 as isize,
            events: Mutex::new(Vec::new()),
        })
    }

    pub fn post(&self, event: UiEvent) {
        if let Ok(mut q) = self.events.lock() {
            q.push(event);
        }
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_APP_EVENT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    pub fn drain(&self) -> Vec<UiEvent> {
        self.events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }
}

pub enum Command {
    Save { secs: f32, path: PathBuf },
    Screenshot {
        path: PathBuf,
        format: ShotFormat,
        clipboard: bool,
    },
    Stop,
}

/// Handle to a running worker. Dropping it stops and joins the thread.
pub struct Worker {
    tx: Sender<Command>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    pub fn spawn(
        cfg: EncoderConfig,
        clip_secs: f32,
        monitor: MonitorInfo,
        capture: Backend,
        audio: Option<AudioConfig>,
        notify: Arc<Notifier>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let join = std::thread::Builder::new()
            .name("vidyaclips-recorder".into())
            .spawn(move || {
                if let Err(e) = record_loop(cfg, clip_secs, monitor, capture, audio, &notify, rx) {
                    notify.post(UiEvent::Error(format!("{e:#}")));
                }
            })
            .context("spawn recorder thread")?;
        Ok(Self {
            tx,
            join: Some(join),
        })
    }

    /// Queue a save. Returns false when the recorder thread has already ended.
    pub fn save(&self, secs: f32, path: PathBuf) -> bool {
        self.tx.send(Command::Save { secs, path }).is_ok()
    }

    /// Queue a screenshot of the newest frame. Returns false when the recorder
    /// thread has already ended.
    pub fn screenshot(&self, path: PathBuf, format: ShotFormat, clipboard: bool) -> bool {
        self.tx
            .send(Command::Screenshot {
                path,
                format,
                clipboard,
            })
            .is_ok()
    }

    /// True once the recorder thread is gone. The UI uses this so a thread that
    /// died without reporting (a panic inside native code, for example) cannot
    /// leave the tray claiming to record.
    pub fn finished(&self) -> bool {
        self.join.as_ref().map(|j| j.is_finished()).unwrap_or(true)
    }

    pub fn stop(&mut self) {
        let _ = self.tx.send(Command::Stop);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn record_loop(
    cfg: EncoderConfig,
    clip_secs: f32,
    monitor: MonitorInfo,
    capture: Backend,
    audio: Option<AudioConfig>,
    notify: &Arc<Notifier>,
    rx: mpsc::Receiver<Command>,
) -> Result<()> {
    let _mf = MfGuard::init().context("Media Foundation on recorder thread")?;
    let mut rec = Recorder::new(cfg, clip_secs)?;

    if let Some(a) = audio {
        rec.attach_audio(a);
        for w in rec.audio_warnings() {
            notify.post(UiEvent::Warning(w));
        }
    }

    let mut cap =
        Source::monitor(&rec.gpu.device, monitor.hmonitor(), capture).context("start capture")?;
    let (sw, sh) = cap.size();
    rec.set_source_size(sw, sh)?;
    let (mut source_w, mut source_h) = (sw, sh);
    log_line(&format!("capture backend: {}", cap.backend()));

    notify.post(UiEvent::Started {
        monitor: monitor.label(),
        source: format!(
            "{} {}x{} -> {}x{}",
            cap.backend(),
            sw,
            sh,
            cfg.width,
            cfg.height
        ),
        audio: rec.audio_describe(),
    });

    let started = Instant::now();
    let mut next_status = Instant::now();
    let mut last_pts = 0i64;
    let mut seen_any = false;
    // WGC stops delivering frames when nothing on screen changes (a paused game
    // or a menu). Re-encoding the last frame on this cadence keeps the replay
    // timeline continuous without paying full frame-rate encoder cost.
    let idle_dup_after = Duration::from_millis(100);
    // When the last *real* captured frame arrived. Duplicates must not update
    // this: it is how a down source (exclusive fullscreen took the display)
    // is told apart from a merely static screen.
    let mut last_real_at = Instant::now();
    let mut last_duplicate_at = Instant::now();
    // One warning per stall (and one "recovered" notice), not one per loop.
    let mut capture_stale_warned = false;

    loop {
        // Commands first: a save request should be answered before more frames
        // pile up, so the clip ends where the user pressed the key.
        loop {
            match rx.try_recv() {
                Ok(Command::Stop) | Err(TryRecvError::Disconnected) => {
                    let _ = rec.finish();
                    return Ok(());
                }
                Ok(Command::Save { secs, path }) => {
                    do_save(&rec, secs, path, notify);
                }
                Ok(Command::Screenshot {
                    path,
                    format,
                    clipboard,
                }) => {
                    do_screenshot(&rec, path, format, clipboard, notify);
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        // A mode switch (a game going fullscreen, a resolution change) gives the
        // capture source a new frame size. Rebuild the converter's input pool
        // first: a copy between textures of different sizes silently does
        // nothing, which would freeze the picture while still "recording".
        let (w, h) = cap.size();
        if (w, h) != (source_w, source_h) {
            rec.set_source_size(w, h)?;
            source_w = w;
            source_h = h;
            log_line(&format!("capture: source is now {w}x{h}"));
        }

        let signalled = cap.wait(20)?;
        if signalled {
            let mut pushed = 0usize;
            cap.drain(|frame| {
                // WGC timestamps can occasionally repeat or step backwards
                // after a mode change; the encoder requires strict ordering.
                if frame.pts > last_pts || !seen_any {
                    rec.push_captured(&frame.texture, frame.pts)?;
                    last_pts = frame.pts;
                    seen_any = true;
                    pushed += 1;
                }
                Ok(true)
            })?;
            if pushed == 0 {
                // Either the frame pool handed back nothing usable or every
                // frame was stale; either way the encoder still needs service.
                rec.pump()?;
            }
            if pushed > 0 {
                last_real_at = Instant::now();
            }
        } else {
            rec.pump()?;
        }

        // Mirror the source's health into the recorder (so saves are refused
        // while it is down) and tell the user once, clearly, instead of
        // letting the tray keep claiming a full buffer of fresh video.
        let source_down = cap.capture_down();
        rec.set_capture_down(source_down, cap.device_removed());
        let capture_stale = source_down
            && seen_any
            && last_real_at.elapsed() >= crate::pipeline::CAPTURE_STALE_GRACE;
        if capture_stale && !capture_stale_warned {
            capture_stale_warned = true;
            let age = last_real_at.elapsed().as_secs();
            notify.post(UiEvent::Warning(format!(
                "capture stalled: no new frame for {age}s — the buffer is paused, \
                 not recording new pictures. Switch the game to borderless/windowed \
                 or exit fullscreen"
            )));
        } else if !source_down && capture_stale_warned {
            capture_stale_warned = false;
            notify.post(UiEvent::Notice("capture recovered".to_string()));
        }

        // Static screen: duplicate the newest frame now and then so a clip
        // captured after a long pause still covers the requested wall-clock
        // span instead of stopping at the last delivered frame. While the
        // source is *down*, only duplicate inside the brief grace window that
        // bridges an ordinary mode switch; beyond it, stop advancing the
        // timeline — a frozen ring plus a refused save beats an hour-old
        // picture stamped with today's time.
        if rec.frames > 0 && last_duplicate_at.elapsed() >= idle_dup_after {
            let within_grace = last_real_at.elapsed() < crate::pipeline::CAPTURE_STALE_GRACE;
            if !source_down || within_grace {
                let pts = audio::now_ticks();
                if pts > last_pts {
                    rec.duplicate_last(pts)?;
                    last_pts = pts;
                    last_duplicate_at = Instant::now();
                }
            }
        }

        // Audio sources that failed to open (autostart can beat the audio
        // service to the default endpoint) or died mid-run are probed until
        // they connect; a note is posted the moment one does. This is free
        // while every source is healthy.
        for note in rec.retry_audio() {
            notify.post(UiEvent::Notice(note));
        }

        if Instant::now() >= next_status {
            notify.post(UiEvent::Status(Status {
                buffered_secs: rec.ring_span_secs(),
                ring_mb: rec.ring_bytes() as f64 / 1e6,
                frames: rec.frames,
                duplicated: rec.duplicated,
                skipped: rec.skipped,
                fps: cfg.fps,
                codec: cfg.codec.pretty(),
                audio: rec.audio_describe(),
                uptime_secs: started.elapsed().as_secs(),
                capture_stale,
            }));
            next_status = Instant::now() + Duration::from_secs(1);
        }
    }
}

fn do_save(rec: &Recorder, secs: f32, path: PathBuf, notify: &Arc<Notifier>) {
    notify.post(UiEvent::SaveStarted {
        path: path.clone(),
        secs,
    });

    let snapshot = match rec.snapshot(secs) {
        Ok(s) => s,
        Err(e) => {
            notify.post(UiEvent::SaveFailed {
                path,
                error: format!("{e:#}"),
            });
            return;
        }
    };

    let notify_thread = notify.clone();
    let path_thread = path.clone();
    let spawned = std::thread::Builder::new()
        .name("vidyaclips-save".into())
        .spawn(move || match snapshot.save(&path_thread) {
            Ok(report) => notify_thread.post(UiEvent::SaveDone(report)),
            Err(e) => notify_thread.post(UiEvent::SaveFailed {
                path: path_thread,
                error: format!("{e:#}"),
            }),
        });

    if let Err(e) = spawned {
        notify.post(UiEvent::SaveFailed {
            path,
            error: anyhow!("could not start save thread: {e}").to_string(),
        });
    }
}

/// Copy the newest frame off the GPU here, where the recorder lives, then
/// encode it on a helper thread. The copy is a single texture read; encoding
/// a PNG can take a few hundred milliseconds, which must not stall capture.
fn do_screenshot(
    rec: &Recorder,
    path: PathBuf,
    format: ShotFormat,
    clipboard: bool,
    notify: &Arc<Notifier>,
) {
    let (width, height, pixels) = match rec.latest_frame_bgra() {
        Ok(frame) => frame,
        Err(e) => {
            notify.post(UiEvent::ScreenshotFailed {
                path,
                error: format!("{e:#}"),
            });
            return;
        }
    };

    let notify_thread = notify.clone();
    let path_thread = path.clone();
    let spawned = std::thread::Builder::new()
        .name("vidyaclips-screenshot".into())
        .spawn(move || {
            // The encoder runs on this thread, so it needs COM initialised here.
            let result = crate::mf::MfGuard::init().and_then(|_com| {
                if clipboard {
                    if let Err(e) = screenshot::copy_to_clipboard(width, height, &pixels) {
                        log_line(&format!("screenshot: could not copy to clipboard: {e:#}"));
                    }
                }
                screenshot::write(format, &path_thread, width, height, &pixels)
            });
            match result {
                Ok(()) => notify_thread.post(UiEvent::ScreenshotSaved(path_thread)),
                Err(e) => notify_thread.post(UiEvent::ScreenshotFailed {
                    path: path_thread,
                    error: format!("{e:#}"),
                }),
            }
        });

    if let Err(e) = spawned {
        notify.post(UiEvent::ScreenshotFailed {
            path,
            error: anyhow!("could not start screenshot thread: {e}").to_string(),
        });
    }
}
