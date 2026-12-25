//! `vidyaclips-cli` — the headless test harness.
//!
//! The tray application (`vidyaclips.exe`) is a Windows-subsystem binary and
//! therefore unsuitable for command-line work: a shell does not wait for it and
//! never gets an exit code. This separate console binary owns the same pipeline
//! modules so capture, encoding and muxing can be exercised without the GUI.

use anyhow::{Context, Result, bail};
use vidyaclips::audio::{self, AudioConfig, AudioPipeline};
use vidyaclips::capture::{Backend, Source, monitors, primary_monitor};
use vidyaclips::encode::{Codec, EncoderConfig, RateControl};
use vidyaclips::mf::MfGuard;
use vidyaclips::pipeline::Recorder;
use vidyaclips::source::SyntheticSource;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("synth") => synth(&args[1..]),
        Some("capture") => capture(&args[1..]),
        Some("audio") => audio_check(&args[1..]),
        Some("monitors") => list_monitors(),
        Some("help") | Some("--help") | Some("-h") | Some("/?") => {
            usage();
            Ok(())
        }
        _ => {
            usage();
            Ok(())
        }
    }
}

fn usage() {
    println!(
        "vidyaclips-cli — test harness for the vidyaclips replay buffer\n\n\
         usage:\n\
         \x20 vidyaclips-cli synth   [--seconds N] [--clip S] [--codec hevc|h264]\n\
         \x20                       [--fps N] [--bitrate BPS] [--rc vbr|quality|cbr]\n\
         \x20                       [--tone] [--audio-bitrate BPS] [--out PATH]\n\
         \x20 vidyaclips-cli capture [--seconds N] [--clip S] [--codec hevc|h264]\n\
         \x20                       [--fps N] [--bitrate BPS] [--rc vbr|quality|cbr]\n\
         \x20                       [--monitor primary|INDEX] [--capture auto|wgc|dup] [--out PATH]\n\
         \x20                       [--no-audio] [--mic] [--game-gain G] [--mic-gain G]\n\
         \x20                       [--audio-bitrate BPS]\n\
         \x20 vidyaclips-cli monitors\n\
         \x20 vidyaclips-cli audio   [--seconds N] [--mic]\n\n\
         synth runs the whole pipeline from a generated pattern (no game, no display).\n\
         capture records the chosen monitor for --seconds, then saves a --clip long file.\n\
         --tone adds a generated audio track to synth; capture records system audio by\n\
         default and the microphone when --mic is given.\n\n\
         The tray application is the separate `vidyaclips.exe`.\n\
         Settings live in %APPDATA%\\vidyaclips\\config.toml and are edited from the tray menu."
    );
}

struct Args {
    inner: Vec<String>,
}

impl Args {
    fn new(v: &[String]) -> Self {
        Self { inner: v.to_vec() }
    }

    fn get(&self, key: &str) -> Option<&str> {
        let idx = self.inner.iter().position(|a| a == key)?;
        self.inner.get(idx + 1).map(String::as_str)
    }

    fn get_or<T: std::str::FromStr>(&self, key: &str, default: T) -> T {
        self.get(key)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }
}

fn parse_codec(a: &Args) -> Result<Codec> {
    match a.get("--codec").unwrap_or("hevc") {
        "h264" => Ok(Codec::H264),
        "hevc" => Ok(Codec::Hevc),
        other => bail!("unknown codec {other}"),
    }
}

fn parse_rc(a: &Args) -> Result<RateControl> {
    let s = a.get("--rc").unwrap_or("vbr");
    RateControl::parse(s).ok_or_else(|| anyhow::anyhow!("unknown rate control {s}"))
}

fn default_out(stem: &str) -> PathBuf {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    PathBuf::from(format!("F:\\clips\\{stem}_{ts}.mp4"))
}

fn print_report(report: &vidyaclips::pipeline::SaveReport) {
    let audio = if report.audio_frames > 0 {
        format!(
            " + {} AAC frames, {:.1} kB audio",
            report.audio_frames,
            report.audio_bytes as f64 / 1e3
        )
    } else {
        String::new()
    };
    println!(
        "saved {} ({} samples, {:.2} s, {:.1} MB{}) in {:.1} ms",
        report.path.display(),
        report.samples,
        report.span_secs,
        report.bytes as f64 / 1e6,
        audio,
        report.elapsed_ms,
    );
}

fn list_monitors() -> Result<()> {
    let supported = vidyaclips::capture::wgc_supported();
    println!(
        "Windows Graphics Capture: {}",
        if supported {
            "supported"
        } else {
            "NOT supported"
        }
    );
    for (i, m) in monitors()?.iter().enumerate() {
        println!("  [{i}] {}", m.label());
    }
    Ok(())
}

/// Capture audio only and report levels. This is the non-invasive way to prove
/// the WASAPI path: no screen is recorded and nothing is written to disk.
fn audio_check(args: &[String]) -> Result<()> {
    let a = Args::new(args);
    let secs: f32 = a.get_or("--seconds", 2.0);
    let cfg = AudioConfig {
        game: true,
        mic: a.get("--mic").is_some(),
        game_gain: 1.0,
        mic_gain: 1.0,
        bitrate: a.get_or("--audio-bitrate", 192_000),
    };
    let mut pipe = AudioPipeline::start(cfg, secs + 5.0);
    for w in &pipe.warnings {
        eprintln!("warning: {w}");
    }
    if !pipe.warnings.is_empty() {
        eprintln!("probing for up to 10 s...");
    }
    // Autostart-style failure: keep probing until the source opens, the same
    // way the tray app does while the buffer runs.
    let probe_until = Instant::now() + Duration::from_secs(10);
    while !pipe.active() && Instant::now() < probe_until {
        for note in pipe.retry_missing() {
            println!("{note}");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if !pipe.active() {
        bail!("no audio source available");
    }
    println!("listening for {secs:.1} s...");
    let listen_until = Instant::now() + Duration::from_secs_f32(secs);
    while Instant::now() < listen_until {
        for note in pipe.retry_missing() {
            println!("{note}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let end = audio::now_ticks();
    let start = end - (secs as f64 * audio::TICKS as f64) as i64;
    let pcm = pipe.mix(start, end);
    let frames = pcm.len() / 2;
    let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    let rms = (pcm.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / pcm.len().max(1) as f64)
        .sqrt();

    println!("{}", pipe.describe());
    println!(
        "window {:.2} s, peak {peak}, rms {rms:.0}{}",
        frames as f32 / audio::SAMPLE_RATE as f32,
        if peak == 0 { " (silence)" } else { "" }
    );
    Ok(())
}

fn synth(args: &[String]) -> Result<()> {
    let a = Args::new(args);
    let width: u32 = a.get_or("--width", 1920);
    let height: u32 = a.get_or("--height", 1080);
    let fps: u32 = a.get_or("--fps", 60);
    let seconds: u32 = a.get_or("--seconds", 8);
    let clip_secs: f32 = a.get_or("--clip", 5.0);
    let bitrate: u32 = a.get_or("--bitrate", 20_000_000);
    let codec = parse_codec(&a)?;
    let rc = parse_rc(&a)?;
    let quality: u32 = a.get_or("--quality", 70);
    let out = a
        .get("--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_out("synth"));

    let _mf = MfGuard::init()?;
    let cfg = EncoderConfig {
        width,
        height,
        fps,
        bitrate,
        codec,
        gop_secs: 1,
        rc,
        quality,
    };
    println!(
        "encoder: {} {}x{}@{} {:.0} Mbps ({:?}), GOP {}s",
        codec.pretty(),
        width,
        height,
        fps,
        bitrate as f64 / 1e6,
        rc,
        cfg.gop_secs
    );

    let mut rec = Recorder::new(cfg, clip_secs)?;
    if a.get("--tone").is_some() {
        rec.attach_synthetic_audio(a.get_or("--audio-bitrate", 192_000));
        println!("audio: generated 440 Hz tone");
    }
    let mut src = SyntheticSource::new(width, height);
    let frame_dur = rec.frame_dur();
    let audio_frames = vidyaclips::audio::ticks_to_frames(frame_dur).max(0) as u32;
    let total = seconds * fps;
    let started = Instant::now();

    for i in 0..total {
        while !rec.is_ready() {
            rec.pump()?;
            std::thread::yield_now();
        }
        let pts = i as i64 * frame_dur;
        let pitch = src.row_pitch();
        let data = src.advance();
        rec.push_bgra(data, pitch, pts)?;
        rec.push_test_tone(pts, audio_frames);
    }
    rec.finish()?;

    let wall = started.elapsed();
    println!(
        "encoded {} frames in {:?} ({:.1} fps wall), skipped {}, ring {:.1} s / {:.1} MB (cap {:.0} MB)",
        rec.frames,
        wall,
        rec.frames as f64 / wall.as_secs_f64(),
        rec.skipped,
        rec.ring_span_secs(),
        rec.ring_bytes() as f64 / 1e6,
        rec.max_bytes() as f64 / 1e6,
    );

    let report = rec.save(clip_secs, &out)?;
    print_report(&report);
    Ok(())
}

fn capture(args: &[String]) -> Result<()> {
    let a = Args::new(args);
    let width: u32 = a.get_or("--width", 1920);
    let height: u32 = a.get_or("--height", 1080);
    let fps: u32 = a.get_or("--fps", 120);
    let seconds: u32 = a.get_or("--seconds", 20);
    let clip_secs: f32 = a.get_or("--clip", 30.0);
    let bitrate: u32 = a.get_or("--bitrate", 40_000_000);
    let codec = parse_codec(&a)?;
    let rc = parse_rc(&a)?;
    let quality: u32 = a.get_or("--quality", 70);
    let out = a
        .get("--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_out("clip"));

    let capture = match a
        .get("--capture")
        .unwrap_or("auto")
        .to_ascii_lowercase()
        .as_str()
    {
        "auto" => Backend::Auto,
        "wgc" => Backend::Wgc,
        "dup" | "desktop_dup" => Backend::DesktopDup,
        other => bail!("--capture wants auto, wgc or dup (got {other})"),
    };

    let mon = match a.get("--monitor").unwrap_or("primary") {
        "primary" => primary_monitor()?,
        idx => {
            let all = monitors()?;
            let i: usize = idx
                .parse()
                .context("--monitor wants 'primary' or an index")?;
            *all.get(i)
                .ok_or_else(|| anyhow::anyhow!("monitor index {i} out of range"))?
        }
    };
    println!("monitor: {}", mon.label());

    let _mf = MfGuard::init()?;
    let cfg = EncoderConfig {
        width,
        height,
        fps,
        bitrate,
        codec,
        gop_secs: 1,
        rc,
        quality,
    };
    println!(
        "encoder: {} {}x{}@{} {:.0} Mbps ({:?})",
        codec.pretty(),
        width,
        height,
        fps,
        bitrate as f64 / 1e6,
        rc
    );

    let mut rec = Recorder::new(cfg, clip_secs)?;
    if a.get("--no-audio").is_none() {
        rec.attach_audio(AudioConfig {
            game: true,
            mic: a.get("--mic").is_some(),
            game_gain: a.get_or("--game-gain", 1.0f32),
            mic_gain: a.get_or("--mic-gain", 1.0f32),
            bitrate: a.get_or("--audio-bitrate", 192_000),
        });
        for w in rec.audio_warnings() {
            eprintln!("warning: {w}");
        }
        if let Some(s) = rec.audio_describe() {
            println!("{s}");
        }
    }
    let mut cap =
        Source::monitor(&rec.gpu.device, mon.hmonitor(), capture).context("start capture")?;
    let (mut sw, mut sh) = cap.size();
    rec.set_source_size(sw, sh)?;
    println!("capturing {} {sw}x{sh} -> {width}x{height}", cap.backend());

    let frame_dur = rec.frame_dur();
    let deadline = Instant::now() + Duration::from_secs(seconds as u64);
    // One frame of patience: a stalled source is filled with duplicates, but a
    // live 120 Hz feed still gets a chance to deliver before we fake a frame.
    let wait_ms = ((frame_dur / 10_000) as u32).clamp(1, 34);
    let mut last_pts = 0i64;
    let mut seen_any = false;
    let mut last_real_at = Instant::now();
    let mut stale_warned = false;

    while Instant::now() < deadline {
        // Same reconnect behaviour as the tray app: a source that failed to
        // open is probed until it connects, and the note is printed once.
        for note in rec.retry_audio() {
            println!("{note}");
        }
        let (w, h) = cap.size();
        if (w, h) != (sw, sh) {
            rec.set_source_size(w, h)?;
            sw = w;
            sh = h;
            println!("source is now {w}x{h}");
        }
        let signalled = cap.wait(wait_ms)?;
        let mut got = 0u32;
        if signalled {
            cap.drain(|f| {
                // Real capture timestamps come from the display clock, which is
                // also what the wall clock uses, so keep them and only drop the
                // rare repeated or backward frame.
                if f.pts > last_pts || !seen_any {
                    rec.push_captured(&f.texture, f.pts)?;
                    last_pts = f.pts;
                    got += 1;
                }
                Ok(true)
            })?;
        }
        // Same health gate as the tray app: while the source reports itself
        // down (e.g. exclusive fullscreen took the display), stop stamping
        // duplicates beyond the grace window, and let the save below refuse
        // rather than write the last frame over and over.
        let source_down = cap.capture_down();
        rec.set_capture_down(source_down, cap.device_removed());
        if source_down && seen_any && !stale_warned
            && last_real_at.elapsed() >= vidyaclips::pipeline::CAPTURE_STALE_GRACE
        {
            stale_warned = true;
            eprintln!(
                "warning: capture stalled (no new frame for {}s); buffer paused",
                last_real_at.elapsed().as_secs()
            );
        } else if !source_down && stale_warned {
            stale_warned = false;
            println!("capture recovered");
        }
        if got == 0 {
            rec.pump()?;
            let within_grace =
                last_real_at.elapsed() < vidyaclips::pipeline::CAPTURE_STALE_GRACE;
            if seen_any && (!source_down || within_grace) {
                // Stamp duplicates from the wall clock, exactly like the tray
                // app, so a real frame arriving after a stall is never clamped
                // to "one tick later".
                let next = audio::now_ticks().max(last_pts + 1);
                rec.duplicate_last(next)?;
                last_pts = next;
            }
        } else {
            seen_any = true;
            last_real_at = Instant::now();
        }
    }

    rec.finish()?;
    println!(
        "captured {} frames ({} duplicated), ring {:.1} s / {:.1} MB (cap {:.0} MB)",
        rec.frames,
        rec.duplicated,
        rec.ring_span_secs(),
        rec.ring_bytes() as f64 / 1e6,
        rec.max_bytes() as f64 / 1e6,
    );
    if let Some(s) = rec.audio_describe() {
        println!("{s}");
    }

    let report = rec.save(clip_secs, &out)?;
    print_report(&report);
    Ok(())
}
