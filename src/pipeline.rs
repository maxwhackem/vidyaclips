//! Capture -> convert -> encode -> ring, plus save.
//!
//! One `Recorder` owns the GPU converter, the hardware encoder and the packet
//! ring. Both the synthetic source (headless tests) and the WGC capture path
//! feed it, so the interesting logic exists in exactly one place.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};

use crate::audio::{self, AudioConfig, AudioPipeline};
use crate::encode::{CodecParams, EncodedPacket, Encoder, EncoderConfig};
use crate::gpu::Gpu;
use crate::mux::{self, Sample, VideoTrackInfo};
use crate::ring::{Packet, Ring};

/// Keep this much more than the clip length so a save is never starved.
pub const HISTORY_MARGIN_SECS: f32 = 6.0;

/// How long a known-broken capture source may go without a real frame before
/// saves are refused. Bridges ordinary mode switches (a second or so), but is
/// far too short to let an exclusive-fullscreen stall masquerade as recording.
pub const CAPTURE_STALE_GRACE: Duration = Duration::from_secs(2);

/// How long the encoder may go without producing a single packet before it is
/// considered wedged. Duplicates keep it fed every 100 ms on a healthy static
/// screen, so any gap this long means no output is coming at all — currently
/// the only symptom of a wedged MFT (or leaked converter slots) was the ring
/// freezing silently on an old segment while the tray claimed a full buffer.
pub const ENCODER_STALL_GRACE: Duration = Duration::from_secs(5);

pub struct Recorder {
    pub gpu: Gpu,
    enc: Encoder,
    ring: Ring,
    cfg: EncoderConfig,
    keep_secs: f32,
    frame_dur: i64,
    free_slots: Vec<usize>,
    bgra_cursor: usize,
    /// Timestamp of the most recent frame actually handed to the encoder.
    last_pts: i64,
    /// When the most recent *real* captured frame arrived. Duplicates do not
    /// touch this: it is the freshness signal for refusing stale saves.
    last_real_at: Option<Instant>,
    /// Set by the caller from the capture source's health. While true (past
    /// [`CAPTURE_STALE_GRACE`]) the newest picture in the ring is old no matter
    /// what its timestamps say, so snapshots are refused.
    capture_down: bool,
    capture_device_removed: bool,
    /// When the most recent encoded packet entered the ring (seeded at
    /// construction so a from-the-start wedge is also caught). Capture can be
    /// healthy while this goes stale — that is the encoder-wedge signal.
    last_packet_at: Option<Instant>,
    audio: Option<AudioPipeline>,
    pub frames: u64,
    pub duplicated: u64,
    pub skipped: u64,
}

#[derive(Clone, Debug)]
pub struct SaveReport {
    pub path: std::path::PathBuf,
    pub samples: usize,
    pub bytes: u64,
    pub span_secs: f64,
    pub elapsed_ms: f64,
    pub audio_frames: usize,
    pub audio_bytes: u64,
}

impl Recorder {
    pub fn new(cfg: EncoderConfig, keep_secs: f32) -> Result<Self> {
        // The budget is derived from the *peak* bitrate so a bursty scene cannot
        // push the ring over the intended memory ceiling.
        let keep = keep_secs + HISTORY_MARGIN_SECS;
        let max_bytes =
            ((cfg.peak_bitrate() as f64 / 8.0) * keep as f64 * 1.25) as usize + (16 << 20);

        let gpu = Gpu::new(cfg.width, cfg.height, cfg.width, cfg.height)
            .context("create D3D11 device")?;
        let enc = Encoder::new(cfg, &gpu.device_manager).context("create hardware encoder")?;
        let free_slots = (0..gpu.nv12_count()).collect();

        Ok(Self {
            gpu,
            enc,
            ring: Ring::new(keep, max_bytes),
            cfg,
            keep_secs,
            frame_dur: 10_000_000 / cfg.fps.max(1) as i64,
            free_slots,
            bgra_cursor: 0,
            last_pts: 0,
            last_real_at: None,
            capture_down: false,
            capture_device_removed: false,
            last_packet_at: Some(Instant::now()),
            audio: None,
            frames: 0,
            duplicated: 0,
            skipped: 0,
        })
    }

    pub fn config(&self) -> EncoderConfig {
        self.cfg
    }

    /// Start capturing system audio and/or the microphone alongside video.
    pub fn attach_audio(&mut self, cfg: AudioConfig) {
        self.audio = Some(AudioPipeline::start(cfg, self.keep_secs));
    }

    /// Feed a generated tone instead of devices (headless verification).
    pub fn attach_synthetic_audio(&mut self, bitrate: u32) {
        self.audio = Some(AudioPipeline::synthetic(self.keep_secs, bitrate));
    }

    pub fn push_test_tone(&mut self, pts: i64, frames: u32) {
        if let Some(a) = self.audio.as_mut() {
            a.push_tone(pts, frames);
        }
    }

    pub fn audio_describe(&self) -> Option<String> {
        self.audio.as_ref().map(|a| a.describe())
    }

    pub fn audio_warnings(&self) -> Vec<String> {
        self.audio
            .as_ref()
            .map(|a| a.warnings.clone())
            .unwrap_or_default()
    }

    /// Mirror the capture source's health into the recorder, so a save can tell
    /// "the newest frame is old because the source is down" from "the screen
    /// simply has not changed". Free to call every loop iteration.
    pub fn set_capture_down(&mut self, down: bool, device_removed: bool) {
        self.capture_down = down;
        self.capture_device_removed = device_removed;
    }

    pub fn capture_down(&self) -> bool {
        self.capture_down
    }

    /// Why a snapshot would be a lie right now, or `None` if the newest real
    /// frame is fresh enough to save. A healthy but static screen is fine:
    /// only a source that *reports itself down* trips this, and only once the
    /// grace period for ordinary mode switches has passed.
    fn stale_capture_reason(&self) -> Option<String> {
        if self.capture_down {
            let age = self.last_real_at.map(|t| t.elapsed());
            match age {
                Some(a) if a <= CAPTURE_STALE_GRACE => {}
                Some(a) => {
                    let what = if self.capture_device_removed {
                        "capture stalled (GPU device suspended — exclusive fullscreen app?)"
                    } else {
                        "capture stalled (desktop duplication down)"
                    };
                    return Some(format!(
                        "{what}: last new frame was {} ago; the buffer is paused, not \
                         recording new pictures. Switch the game to borderless/windowed \
                         or exit fullscreen, then save again",
                        fmt_age(a)
                    ));
                }
                None => {
                    return Some(
                        "capture is down and no frame has arrived yet (still warming up?)"
                            .to_string(),
                    );
                }
            }
        }
        // Encoder wedge: capture may be delivering frames happily, but nothing
        // is being encoded into the ring, so its newest packet is old no
        // matter what the timestamps say. Duplicates keep packets flowing on
        // a healthy static screen, so a gap here cannot be a pause — the
        // pipeline is stuck and every save would loop the same old segment.
        if let Some(a) = self.last_packet_at.map(|t| t.elapsed()) {
            if a > ENCODER_STALL_GRACE {
                return Some(format!(
                    "encoder stalled: no new encoded frame for {}; the buffer is \
                     wedged (VidyaClips is rebuilding it) — try saving again in a \
                     few seconds, or restart recording if it persists",
                    fmt_age(a)
                ));
            }
        }
        None
    }

    /// How long since the last encoded packet entered the ring.
    pub fn last_packet_age(&self) -> Option<Duration> {
        self.last_packet_at.map(|t| t.elapsed())
    }

    /// When the last encoded packet entered the ring. Lets recovery logic
    /// require a packet strictly newer than a rebuild, rather than trusting
    /// the seeded clock.
    pub fn last_packet_instant(&self) -> Option<Instant> {
        self.last_packet_at
    }

    /// How long since a real captured frame was actually submitted to the
    /// encoder (a frame dropped for lack of a converter slot does not count:
    /// the encoder is the thing that decides whether packets can flow).
    pub fn last_real_age(&self) -> Option<Duration> {
        self.last_real_at.map(|t| t.elapsed())
    }

    /// `(frames_in, frames_out, frames_dropped, no_sample_outputs, inflight,
    /// free_converter_slots)` — the encoder-health counters for diagnostics.
    /// `inflight` pinned at the pool size (3) with `frames_in` still climbing
    /// is the signature of a wedged transform.
    pub fn encoder_stats(&self) -> (u64, u64, u64, u64, usize, usize) {
        (
            self.enc.frames_in,
            self.enc.frames_out,
            self.enc.frames_dropped,
            self.enc.no_sample_outputs,
            self.enc.inflight_len(),
            self.free_slots.len(),
        )
    }

    /// Re-open audio sources that failed at startup or died mid-run. Returns a
    /// note for each source that just connected; empty (and free) while every
    /// wanted source is healthy.
    pub fn retry_audio(&mut self) -> Vec<String> {
        self.audio
            .as_mut()
            .map(|a| a.retry_missing())
            .unwrap_or_default()
    }

    pub fn frame_dur(&self) -> i64 {
        self.frame_dur
    }

    /// True when the encoder will take another frame without dropping one. The
    /// synthetic path uses this to pace itself; live capture must not block, so
    /// it offers regardless.
    pub fn is_ready(&self) -> bool {
        self.enc.is_ready()
    }

    pub fn ring_span_secs(&self) -> f32 {
        self.ring.span_secs()
    }

    pub fn ring_bytes(&self) -> usize {
        self.ring.bytes()
    }

    pub fn max_bytes(&self) -> usize {
        self.ring.max_bytes_capacity()
    }

    /// Ensure the capture-side pool matches the incoming frame size.
    pub fn set_source_size(&mut self, width: u32, height: u32) -> Result<()> {
        self.gpu.configure_source(width, height)
    }

    /// Feed a captured texture. It is copied onto our device's converter input
    /// and immediately converted to NV12.
    pub fn push_captured(&mut self, texture: &ID3D11Texture2D, pts: i64) -> Result<()> {
        // The capture surface can change size mid-session: a mode switch on
        // Desktop Duplication, or a frame pool re-created by the OS for WGC.
        // `CopyResource` between differently sized textures silently does
        // nothing, which used to leave the buffer "recording" a frozen picture.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width > 0
            && desc.Height > 0
            && (desc.Width, desc.Height) != self.gpu.source_size()
        {
            self.set_source_size(desc.Width, desc.Height)?;
        }

        let idx = self.bgra_cursor;
        self.bgra_cursor = (self.bgra_cursor + 1) % self.gpu.bgra_count();
        self.gpu.copy_bgra(idx, texture);
        let submitted_before = self.enc.frames_in;
        let result = self.encode(idx, pts);
        if result.is_ok() && self.enc.frames_in > submitted_before {
            self.last_real_at = Some(Instant::now());
        }
        result
    }

    /// Feed a CPU BGRA frame (synthetic path).
    pub fn push_bgra(&mut self, data: &[u8], row_pitch: u32, pts: i64) -> Result<()> {
        let idx = self.bgra_cursor;
        self.bgra_cursor = (self.bgra_cursor + 1) % self.gpu.bgra_count();
        self.gpu.upload_bgra(idx, data, row_pitch);
        let submitted_before = self.enc.frames_in;
        let result = self.encode(idx, pts);
        if result.is_ok() && self.enc.frames_in > submitted_before {
            self.last_real_at = Some(Instant::now());
        }
        result
    }

    /// Copy the newest captured frame to the CPU as BGRA, at capture
    /// resolution. It is the frame the buffer already holds, so a screenshot
    /// costs one GPU copy and never starts a second capture session.
    pub fn latest_frame_bgra(&self) -> Result<(u32, u32, Vec<u8>)> {
        if self.frames == 0 {
            bail!("no frame captured yet (capture still warming up?)");
        }
        let count = self.gpu.bgra_count();
        let idx = (self.bgra_cursor + count - 1) % count;
        self.gpu.read_back_bgra(idx)
    }

    /// Re-encode the newest frame under a new timestamp. WGC only delivers frames
    /// when the screen changes, so a paused game would otherwise leave holes in
    /// the timeline and make clips play back too fast. Callers must only use
    /// this for a healthy-but-static screen (briefly, while a down source
    /// recovers): stretching it across a long outage re-stamps an old picture
    /// as current, which is exactly what the stale-save guard refuses.
    pub fn duplicate_last(&mut self, pts: i64) -> Result<()> {
        let idx = (self.bgra_cursor + self.gpu.bgra_count() - 1) % self.gpu.bgra_count();
        let submitted_before = self.enc.frames_in;
        self.encode(idx, pts)?;
        // Only count duplicates the encoder actually took; a wedged encoder
        // drops them on the floor (see `skipped`), and the counter should
        // say what reached the ring's input, not what was attempted.
        if self.enc.frames_in > submitted_before {
            self.duplicated += 1;
        }
        Ok(())
    }

    fn encode(&mut self, bgra_idx: usize, pts: i64) -> Result<()> {
        self.collect()?;
        self.free_slots.extend(self.enc.take_free_slots());

        let Some(slot) = self.free_slots.pop() else {
            // Every converter output is still owned by the encoder: drop rather
            // than stall the capture thread.
            self.skipped += 1;
            return Ok(());
        };

        self.gpu.convert(bgra_idx, slot);
        self.enc
            .offer(self.gpu.nv12_texture(slot), slot, pts, self.frame_dur)
            .context("hand frame to encoder")?;
        self.enc.poll()?;
        self.last_pts = pts;
        self.frames += 1;
        self.collect()
    }

    fn collect(&mut self) -> Result<()> {
        for p in self.enc.take_packets() {
            self.push_packet(p);
        }
        Ok(())
    }

    fn push_packet(&mut self, p: EncodedPacket) {
        self.last_packet_at = Some(Instant::now());
        self.ring.push(Packet {
            pts: p.pts,
            dur: p.dur,
            keyframe: p.keyframe,
            data: p.data,
        });
    }

    /// Pump the encoder without adding a frame; needed while waiting on capture
    /// so output keeps flowing.
    pub fn pump(&mut self) -> Result<()> {
        self.enc.poll()?;
        self.free_slots.extend(self.enc.take_free_slots());
        self.collect()
    }

    /// Replace the hardware encoder with a fresh one on the same device,
    /// keeping the ring and audio. Recovery for a wedged transform or leaked
    /// converter slots: the old encoder merely borrowed the NV12 pool, so its
    /// slots are simply reclaimed. Parameter sets repopulate on the next
    /// keyframe; the ring keeps its invariant meanwhile.
    pub fn rebuild_encoder(&mut self) -> Result<()> {
        self.enc = Encoder::new(self.cfg, &self.gpu.device_manager)
            .context("create replacement hardware encoder")?;
        self.free_slots = (0..self.gpu.nv12_count()).collect();
        Ok(())
    }

    /// Replace the whole GPU device, encoder and ring (audio is kept).
    /// Recovery for a suspended/removed device instance, which no amount of
    /// encoder rebuilding on the same device can fix. The caller must drop
    /// anything borrowing the old device (the capture source) first, then
    /// re-create it from the new device and call `set_source_size` again.
    /// Buffered video is discarded — by the time this runs it is stale.
    pub fn rebuild_device(&mut self) -> Result<()> {
        let gpu = Gpu::new(
            self.cfg.width,
            self.cfg.height,
            self.cfg.width,
            self.cfg.height,
        )
        .context("create replacement D3D11 device")?;
        let enc = Encoder::new(self.cfg, &gpu.device_manager)
            .context("create hardware encoder on replacement device")?;
        let keep = self.keep_secs + HISTORY_MARGIN_SECS;
        let max_bytes =
            ((self.cfg.peak_bitrate() as f64 / 8.0) * keep as f64 * 1.25) as usize + (16 << 20);
        self.gpu = gpu;
        self.enc = enc;
        self.ring = Ring::new(keep, max_bytes);
        self.free_slots = (0..self.gpu.nv12_count()).collect();
        self.bgra_cursor = 0;
        self.last_pts = 0;
        self.last_real_at = None;
        self.last_packet_at = Some(Instant::now());
        self.frames = 0;
        self.duplicated = 0;
        self.skipped = 0;
        Ok(())
    }

    /// Flush the encoder and drain everything it still holds.
    pub fn finish(&mut self) -> Result<()> {
        for _ in 0..400 {
            self.enc.poll()?;
            self.free_slots.extend(self.enc.take_free_slots());
            self.collect()?;
            if self.enc.frames_out == self.enc.frames_in {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        self.enc.finish()?;
        self.collect()
    }

    pub fn save(&self, secs: f32, path: &Path) -> Result<SaveReport> {
        self.snapshot(secs)?.save(path)
    }

    /// Take a consistent copy of the last `secs` of video plus the matching PCM
    /// window. This is cheap enough to run on the capture thread (a clone of the
    /// encoded packets and ~6 MB of audio) and lets the actual encode/write
    /// happen on a saver thread while recording continues.
    pub fn snapshot(&self, secs: f32) -> Result<ClipSnapshot> {
        // Refuse to write a clip whose newest picture is old. Duplicated
        // frames carry current timestamps, so without this check an
        // exclusive-fullscreen stall saved an hour-old frame under today's
        // filename, with live audio over it.
        if let Some(reason) = self.stale_capture_reason() {
            bail!(reason);
        }
        let mut clip = self.ring.extract(secs);
        if clip.is_empty() {
            bail!("nothing buffered yet (capture still warming up?)");
        }
        if !clip[0].keyframe {
            bail!("internal error: clip does not start on a keyframe");
        }

        // The newest packet has no successor yet, so its duration is still 0.
        // Filling it from the timestamp delta (or a nominal frame) keeps the
        // muxer's timeline strictly increasing and gives the last frame a
        // sensible display time. Same treatment for any zero-duration gap.
        fill_durations(&mut clip, self.frame_dur.max(1));

        let params = self
            .enc
            .params
            .clone()
            .ok_or_else(|| anyhow!("encoder has not produced parameter sets yet"))?;
        let codec = match params {
            CodecParams::Avc { sps, pps } => mux::CodecConfig::Avc { sps, pps },
            CodecParams::Hevc { vps, sps, pps } => mux::CodecConfig::Hevc { vps, sps, pps },
        };

        let samples: Vec<Sample> = clip
            .iter()
            .map(|p| Sample {
                pts: p.pts,
                dur: p.dur,
                keyframe: p.keyframe,
                data: p.data.clone(),
            })
            .collect();

        let start = samples[0].pts;
        let end = samples.last().unwrap().pts + samples.last().unwrap().dur;
        let (audio_pcm, audio_bitrate) = match self.audio.as_ref().filter(|a| a.active()) {
            Some(a) => {
                let pcm = a.mix(start, end);
                if pcm.iter().any(|&s| s != 0) {
                    (Some(pcm), a.bitrate())
                } else {
                    (None, a.bitrate())
                }
            }
            None => (None, 192_000),
        };

        Ok(ClipSnapshot {
            video: VideoTrackInfo {
                width: self.cfg.width,
                height: self.cfg.height,
                codec,
            },
            samples,
            audio_pcm,
            audio_bitrate,
            start,
            end,
        })
    }
}

/// Human-friendly age for user-facing messages: `42s`, `7m`.
fn fmt_age(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 120 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

/// Give every packet a positive duration. Ring packets get their duration from
/// the next packet's timestamp, so the newest one arrives with 0; the MP4 sample
/// table must not contain a zero-length sample or the timeline repeats a DTS.
fn fill_durations(packets: &mut [Packet], fallback: i64) {
    let mut prev = fallback.max(1);
    for i in 0..packets.len() {
        if packets[i].dur <= 0 {
            let next = packets.get(i + 1).map(|p| p.pts);
            packets[i].dur = match next {
                Some(next) if next > packets[i].pts => next - packets[i].pts,
                _ => prev,
            };
        }
        prev = packets[i].dur;
    }
}

fn sidecar_part_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// Everything needed to write one clip, independent of the live recorder.
pub struct ClipSnapshot {
    pub video: VideoTrackInfo,
    pub samples: Vec<Sample>,
    pub audio_pcm: Option<Vec<i16>>,
    pub audio_bitrate: u32,
    pub start: i64,
    pub end: i64,
}

impl ClipSnapshot {
    pub fn span_secs(&self) -> f64 {
        (self.end - self.start) as f64 / 1e7
    }

    pub fn video_bytes(&self) -> u64 {
        self.samples.iter().map(|s| s.data.len() as u64).sum()
    }

    /// Encode audio (if any) and write the MP4. Safe to call on a worker thread;
    /// it initializes Media Foundation for that thread itself.
    pub fn save(&self, path: &Path) -> Result<SaveReport> {
        let started = Instant::now();
        let aac = self.audio_pcm.as_ref().and_then(|pcm| {
            let _mf = crate::mf::MfGuard::init().ok()?;
            match audio::encode_aac(pcm, self.audio_bitrate, self.start) {
                Ok(track) => Some(track),
                Err(e) => {
                    eprintln!("warning: audio encode failed, saving video only: {e:#}");
                    None
                }
            }
        });

        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }

        let aac_info = aac.as_ref().map(|t| mux::AacTrackInfo {
            asc: t.asc.clone(),
            sample_rate: t.sample_rate,
            channels: t.channels,
            bitrate: self.audio_bitrate,
        });
        let aac_samples: Vec<mux::AacSample> = aac
            .iter()
            .flat_map(|t| t.frames.iter())
            .map(|f| mux::AacSample {
                pts: f.pts,
                dur: f.dur,
                data: f.data.clone(),
            })
            .collect();
        let audio_ref = aac_info.as_ref().map(|info| (info, aac_samples.as_slice()));

        // Write beside the final name and rename only once the file is whole.
        // VidyaClips may be closed while a save is in flight, and a half-written
        // MP4 would otherwise look like a valid clip in the folder.
        let tmp = sidecar_part_path(path);
        if let Err(e) = mux::write_mp4(&tmp, &self.video, &self.samples, audio_ref) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("rename clip into place: {}", path.display()));
        }

        Ok(SaveReport {
            path: path.to_path_buf(),
            samples: self.samples.len(),
            bytes: self.video_bytes(),
            span_secs: self.span_secs(),
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            audio_frames: aac_samples.len(),
            audio_bytes: aac_samples.iter().map(|s| s.data.len() as u64).sum(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pts: i64, dur: i64) -> Packet {
        Packet {
            pts,
            dur,
            keyframe: false,
            data: Vec::new(),
        }
    }

    #[test]
    fn zero_durations_are_filled_monotonically() {
        let mut packets = vec![packet(0, 100), packet(100, 0), packet(130, 0)];
        fill_durations(&mut packets, 50);
        assert_eq!(packets[0].dur, 100);
        assert_eq!(packets[1].dur, 30, "gap to the next timestamp");
        assert_eq!(packets[2].dur, 30, "newest packet reuses the previous one");

        let mut single = vec![packet(0, 0)];
        fill_durations(&mut single, 83333);
        assert_eq!(single[0].dur, 83333);
    }
}
