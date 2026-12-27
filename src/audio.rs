//! Audio capture, buffering and AAC encoding.
//!
//! Two things happen here:
//!
//! 1. WASAPI shared-mode capture. We ask the audio engine for 48 kHz stereo
//!    16-bit PCM and let its auto-converter handle devices that run at 44.1 kHz
//!    or in float (the speakers on this machine do both), so the rest of the
//!    pipeline only ever sees one format.
//! 2. A PCM ring buffer. Audio is kept as raw PCM until save time, which lets a
//!    clip be cut sample-accurately at the video timestamp instead of being
//!    stuck with whole AAC frames.
//!
//! Encoding to AAC happens once, on save, through Media Foundation's AAC
//! encoder. That keeps the capture thread cheap and avoids the drift that
//! would come from encoding in real time while the video ring prunes.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// The one audio format the pipeline works in.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Media Foundation / packet timeline: 100 ns ticks.
pub const TICKS: i64 = 10_000_000;

/// Tick duration of `frames` samples, rounded up so that converting the
/// result back with [`ticks_to_frames`] never drops a sample.
pub fn frames_to_ticks(frames: u32) -> i64 {
    (frames as i64 * TICKS + SAMPLE_RATE as i64 - 1) / SAMPLE_RATE as i64
}

/// Current QPC time in 100 ns units, the same clock WGC and WASAPI report.
pub fn now_ticks() -> i64 {
    unsafe {
        let mut freq = 0i64;
        if QueryPerformanceFrequency(&mut freq).is_err() || freq <= 0 {
            return 0;
        }
        let mut qpc = 0i64;
        if QueryPerformanceCounter(&mut qpc).is_err() {
            return 0;
        }
        (qpc as u128 * TICKS as u128 / freq as u128) as i64
    }
}

pub fn ticks_to_frames(ticks: i64) -> i64 {
    (ticks as i128 * SAMPLE_RATE as i128 / TICKS as i128) as i64
}

/// Signed duration in ticks to frames, rounded to nearest. Used to anchor clip
/// windows, where a half-sample offset does not matter but the sign does.
fn ticks_to_samples_round(ticks: i64) -> i64 {
    let num = ticks as i128 * SAMPLE_RATE as i128;
    let half = TICKS as i128 / 2;
    let q = if num >= 0 {
        (num + half) / TICKS as i128
    } else {
        -((-num + half) / TICKS as i128)
    };
    q as i64
}

// ---------------------------------------------------------------------------
// PCM ring
// ---------------------------------------------------------------------------

/// A real jump in the stream timestamp beyond this is treated as a gap in the
/// capture (for example loopback going idle while nothing plays), not jitter.
/// QPC wobble between consecutive loopback packets is typically well under
/// 1 ms; 4 ms leaves several times that much headroom.
const JUMP_THRESHOLD_TICKS: i64 = 40_000; // 4 ms

#[derive(Debug)]
pub struct PcmPacket {
    /// First sample of this packet in the ring's contiguous timeline, in
    /// frames at [`SAMPLE_RATE`]. Consecutive packets are chained by frame
    /// counts so timestamp jitter cannot open gaps or overlaps; holes appear
    /// only for real capture discontinuities.
    pub start: i64,
    /// Raw QPC timestamp of the packet's first sample, in 100 ns ticks. Used
    /// only to anchor clip windows to wall time: WASAPI timestamps jitter by
    /// more than a sample between packets, so they are unfit for placing
    /// samples.
    pub qpc: i64,
    /// Interleaved stereo s16.
    pub data: Vec<i16>,
}

impl PcmPacket {
    fn frames(&self) -> u32 {
        (self.data.len() / CHANNELS) as u32
    }

    fn end(&self) -> i64 {
        self.start + self.frames() as i64
    }
}

/// Bounded history of captured PCM, oldest first.
pub struct AudioRing {
    packets: VecDeque<PcmPacket>,
    max_bytes: usize,
    bytes: usize,
    max_secs: f32,
    /// Diagnostics.
    pub received: u64,
}

impl AudioRing {
    pub fn new(keep_secs: f32) -> Self {
        // Same margin philosophy as the video ring: always keep more than a
        // clip so a save never has to touch the encoder's tail.
        let max_secs = keep_secs + 8.0;
        let max_bytes = (max_secs as f64 * SAMPLE_RATE as f64 * CHANNELS as f64 * 2.0) as usize;
        Self {
            packets: VecDeque::new(),
            max_bytes,
            bytes: 0,
            max_secs,
            received: 0,
        }
    }

    /// Append synthetic/offline PCM whose wall-clock position is given
    /// directly as `pts` in ticks (the generated tone shares the video clock).
    pub fn push(&mut self, pts: i64, data: Vec<i16>) {
        self.push_packet(Some(pts), false, data);
    }

    /// Append PCM straight from a WASAPI capture packet.
    ///
    /// `qpc` is the packet's raw QPC timestamp in 100 ns ticks, or `None` when
    /// the device did not provide one. `discontinuity` mirrors the capture
    /// client's data-discontinuity flag. Samples are placed contiguously after
    /// the previous packet; the raw timestamp only opens a silence gap when
    /// the stream actually stopped or jumped, so ordinary timestamp jitter can
    /// no longer carve silent gaps or overlapping copies into the audio.
    pub fn push_captured(&mut self, qpc: Option<i64>, discontinuity: bool, data: Vec<i16>) {
        self.push_packet(qpc, discontinuity, data);
    }

    fn push_packet(&mut self, qpc: Option<i64>, discontinuity: bool, data: Vec<i16>) {
        if data.is_empty() {
            return;
        }
        let (start, qpc) = match self.packets.back() {
            None => (0, qpc.unwrap_or(0)),
            Some(prev) => {
                let expected = prev.qpc + frames_to_ticks(prev.frames());
                let raw = qpc.unwrap_or(expected);
                let delta = raw - expected;
                let mut start = prev.end();
                let jumped = discontinuity || delta.abs() > JUMP_THRESHOLD_TICKS;
                if jumped && delta > 0 {
                    start += ticks_to_samples_round(delta);
                }
                (start, raw)
            }
        };
        self.bytes += data.len() * 2;
        self.received += 1;
        self.packets.push_back(PcmPacket { start, qpc, data });

        while self.packets.len() > 1 {
            let too_long = self.span_secs() > self.max_secs;
            let too_big = self.bytes > self.max_bytes;
            if !too_long && !too_big {
                break;
            }
            if let Some(old) = self.packets.pop_front() {
                self.bytes -= old.data.len() * 2;
            }
        }
    }

    pub fn span_secs(&self) -> f32 {
        match (self.packets.front(), self.packets.back()) {
            (Some(a), Some(b)) => (b.end() - a.start) as f32 / SAMPLE_RATE as f32,
            _ => 0.0,
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn packets(&self) -> usize {
        self.packets.len()
    }

    /// Copy the PCM covering `[start, end)` (wall-clock QPC ticks) into a
    /// fresh buffer, filling any gap with silence. This is what makes
    /// audio/video sync exact: the caller asks for the same tick range the
    /// video clip spans.
    pub fn extract(&self, start: i64, end: i64) -> Vec<i16> {
        let total_frames = ticks_to_frames(end - start).max(0) as usize;
        let mut out = vec![0i16; total_frames * CHANNELS];
        if total_frames == 0 {
            return out;
        }
        // Anchor the window with the packet whose raw timestamp is nearest its
        // start. That packet's qpc <-> sample-position pair maps the requested
        // wall-clock window onto the contiguous sample timeline, staying
        // accurate even if the audio clock drifts from QPC over a long
        // recording, without ever placing samples by jittery timestamps.
        let Some(anchor) = self
            .packets
            .iter()
            .min_by_key(|p| (p.qpc as i128 - start as i128).abs())
        else {
            return out;
        };
        let win_start = anchor.start + ticks_to_samples_round(start - anchor.qpc);
        let win_end = win_start + total_frames as i64;

        for pkt in &self.packets {
            let pkt_start = pkt.start;
            let pkt_end = pkt.end();
            let ov_start = pkt_start.max(win_start);
            let ov_end = pkt_end.min(win_end);
            if ov_end <= ov_start {
                continue;
            }
            let src_off = (ov_start - pkt_start) as usize;
            let dst_off = (ov_start - win_start) as usize;
            let n = ((ov_end - ov_start) as usize)
                .min(pkt.frames() as usize - src_off)
                .min(total_frames.saturating_sub(dst_off));
            if n == 0 {
                continue;
            }
            let src = &pkt.data[src_off * CHANNELS..(src_off + n) * CHANNELS];
            out[dst_off * CHANNELS..(dst_off + n) * CHANNELS].copy_from_slice(src);
        }
        out
    }
}

/// Sum two equally sized stereo buffers with per-source gain, clipping to s16.
pub fn mix(a: Option<&[i16]>, b: Option<&[i16]>, gain_a: f32, gain_b: f32) -> Vec<i16> {
    let len = a
        .map(|s| s.len())
        .or_else(|| b.map(|s| s.len()))
        .unwrap_or(0);
    let mut out = vec![0i16; len];
    for i in 0..len {
        let mut v = 0.0f32;
        if let Some(s) = a {
            v += s.get(i).copied().unwrap_or(0) as f32 / 32768.0 * gain_a;
        }
        if let Some(s) = b {
            v += s.get(i).copied().unwrap_or(0) as f32 / 32768.0 * gain_b;
        }
        out[i] = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
    }
    out
}

// ---------------------------------------------------------------------------
// WASAPI capture
// ---------------------------------------------------------------------------

/// A running capture thread plus its stop flag. Dropping it stops the stream.
pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    error: Arc<Mutex<Option<String>>>,
    pub label: &'static str,
}

impl AudioCapture {
    /// Desktop audio via loopback on the default render endpoint.
    pub fn loopback(ring: Arc<Mutex<AudioRing>>) -> Result<Self> {
        Self::start(eRender, "system", ring)
    }

    /// Default microphone.
    pub fn microphone(ring: Arc<Mutex<AudioRing>>) -> Result<Self> {
        Self::start(eCapture, "mic", ring)
    }

    fn start(flow: EDataFlow, label: &'static str, ring: Arc<Mutex<AudioRing>>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<Result<()>>();

        let stop_thread = stop.clone();
        let error_thread = error.clone();
        let join = std::thread::Builder::new()
            .name(format!("audio-{label}"))
            .spawn(move || {
                let result = capture_loop(flow, &ring, &stop_thread, &error_thread, &tx);
                if let Err(e) = result {
                    *error_thread.lock().unwrap() = Some(format!("{e:#}"));
                }
            })
            .context("spawn audio thread")?;

        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                join: Some(join),
                error,
                label,
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                let _ = join.join();
                Err(anyhow!("{label} audio capture did not start in time"))
            }
        }
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    pub fn alive(&self) -> bool {
        self.error.lock().unwrap().is_none() && self.join.is_some()
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn capture_loop(
    flow: EDataFlow,
    ring: &Arc<Mutex<AudioRing>>,
    stop: &Arc<AtomicBool>,
    error: &Arc<Mutex<Option<String>>>,
    ready: &mpsc::Sender<Result<()>>,
) -> Result<()> {
    unsafe {
        // This thread gets its own apartment; the main thread's is not shared.
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() && hr != windows::Win32::Foundation::RPC_E_CHANGED_MODE {
            hr.ok()?;
        }

        let init = (|| -> Result<(IAudioClient, IAudioCaptureClient)> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("create MMDeviceEnumerator")?;
            let device = enumerator
                .GetDefaultAudioEndpoint(flow, eConsole)
                .context("no default audio endpoint")?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .context("activate IAudioClient")?;

            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: CHANNELS as u16,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * 2,
                nBlockAlign: (CHANNELS * 2) as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            // Shared mode + auto conversion: one format, any device.
            let mut flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if flow == eRender {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    2_000_000, // 200 ms buffer
                    0,
                    &format,
                    None,
                )
                .context("Initialize shared-mode capture")?;
            let capture: IAudioCaptureClient = client
                .GetService()
                .context("GetService(IAudioCaptureClient)")?;
            client.Start().context("start audio capture")?;
            Ok((client, capture))
        })();

        let (client, capture) = match init {
            Ok(v) => {
                let _ = ready.send(Ok(()));
                v
            }
            Err(e) => {
                let _ = ready.send(Err(e));
                return Ok(());
            }
        };

        let mut freq = 0i64;
        QueryPerformanceFrequency(&mut freq).ok();

        while !stop.load(Ordering::Relaxed) {
            let pending = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(e) => {
                    *error.lock().unwrap() = Some(format!("GetNextPacketSize: {e}"));
                    break;
                }
            };
            if pending == 0 {
                std::thread::sleep(Duration::from_millis(3));
                continue;
            }

            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            if let Err(e) =
                capture.GetBuffer(&mut ptr, &mut frames, &mut flags, None, Some(&mut qpc))
            {
                *error.lock().unwrap() = Some(format!("GetBuffer: {e}"));
                break;
            }

            let silence = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            let mut data = vec![0i16; frames as usize * CHANNELS];
            if !silence && !ptr.is_null() && frames > 0 {
                let bytes =
                    std::slice::from_raw_parts(ptr as *const u8, frames as usize * CHANNELS * 2);
                // WASAPI hands us aligned s16, but read through bytes to avoid
                // any alignment assumptions about the COM buffer.
                for (i, chunk) in bytes.chunks_exact(2).enumerate() {
                    data[i] = i16::from_le_bytes([chunk[0], chunk[1]]);
                }
            }

            let qpc_ticks = if qpc != 0 && freq > 0 {
                Some((qpc as u128 * TICKS as u128 / freq as u128) as i64)
            } else {
                None
            };
            let discontinuity = (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0;

            if let Err(e) = capture.ReleaseBuffer(frames) {
                *error.lock().unwrap() = Some(format!("ReleaseBuffer: {e}"));
                break;
            }

            if let Ok(mut r) = ring.lock() {
                r.push_captured(qpc_ticks, discontinuity, data);
            }
        }

        let _ = client.Stop();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// AAC encoding
// ---------------------------------------------------------------------------

pub struct AacFrame {
    pub pts: i64,
    pub dur: i64,
    pub data: Vec<u8>,
}

pub struct AacTrack {
    pub frames: Vec<AacFrame>,
    /// AudioSpecificConfig for the `esds` box.
    pub asc: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
}

/// Encode a PCM window to raw AAC access units.
///
/// `start_pts` only seeds the MFT's sample timestamps; the muxer lays the
/// first AAC frame down at movie time zero, so absolute values do not leak into
/// the file.
pub fn encode_aac(pcm: &[i16], bitrate: u32, start_pts: i64) -> Result<AacTrack> {
    if pcm.is_empty() {
        bail!("no audio to encode");
    }
    unsafe { encode_aac_inner(pcm, bitrate, start_pts) }
}

unsafe fn encode_aac_inner(pcm: &[i16], bitrate: u32, start_pts: i64) -> Result<AacTrack> {
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    let mut activations: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    MFTEnumEx(
        MFT_CATEGORY_AUDIO_ENCODER,
        MFT_ENUM_FLAG_ALL | MFT_ENUM_FLAG_SORTANDFILTER,
        None,
        Some(&output_info),
        &mut activations,
        &mut count,
    )
    .context("enumerate AAC encoders")?;
    if count == 0 || activations.is_null() {
        bail!("no AAC encoder available");
    }
    let list = std::slice::from_raw_parts(activations, count as usize);
    let activate = list
        .iter()
        .flatten()
        .next()
        .ok_or_else(|| anyhow!("AAC encoder list was empty"))?
        .clone();
    CoTaskMemFree(Some(activations as *const c_void));

    let transform: IMFTransform = activate.ActivateObject().context("activate AAC encoder")?;
    if let Ok(attrs) = transform.GetAttributes() {
        let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
    }

    let output_type = pick_aac_output(&transform, bitrate)?;
    // The Microsoft encoder reports HEAACWAVEINFO here (payload type + profile
    // + struct type), not an AudioSpecificConfig, so only trust the blob if it
    // parses as a real ASC. Otherwise build one from the format we requested.
    let asc = read_asc(&output_type)
        .filter(|b| valid_asc(b))
        .unwrap_or_else(|| aac_asc(SAMPLE_RATE, CHANNELS as u16));
    transform
        .SetOutputType(0, &output_type, 0)
        .context("SetOutputType(AAC)")?;

    let input_type = pick_pcm_input(&transform)?;
    transform
        .SetInputType(0, &input_type, 0)
        .context("SetInputType(PCM)")?;

    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

    let info = transform.GetOutputStreamInfo(0)?;
    let provides_samples = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
    let mut out_size = info.cbSize.max(64 * 1024);

    let total_frames = pcm.len() / CHANNELS;
    // AAC frames are 1024 samples. Pad the tail to a whole frame, plus two
    // frames of slack: the encoder keeps two frames in its pipeline and will
    // not emit them unless more input follows. Without the slack the last ~40 ms
    // of every clip would be missing.
    let target_frames = (total_frames + 1023) / 1024;
    let padded_samples = (target_frames + 2) * 1024 * CHANNELS;
    let mut padded = Vec::with_capacity(padded_samples);
    padded.extend_from_slice(pcm);
    padded.resize(padded_samples, 0);

    let chunk_frames = 4800usize; // 100 ms
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut pts = start_pts;

    for chunk in padded.chunks(chunk_frames * CHANNELS) {
        let n_frames = chunk.len() / CHANNELS;
        let dur = frames_to_ticks(n_frames as u32);

        let buffer = MFCreateMemoryBuffer((chunk.len() * 2) as u32)?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(chunk.as_ptr() as *const u8, ptr, chunk.len() * 2);
        buffer.Unlock()?;
        buffer.SetCurrentLength((chunk.len() * 2) as u32)?;

        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts)?;
        sample.SetSampleDuration(dur)?;
        transform
            .ProcessInput(0, &sample, 0)
            .context("AAC ProcessInput")?;
        pts += dur;

        drain_aac(&transform, provides_samples, &mut out_size, &mut frames)?;
    }

    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
    // Drain whatever the encoder still holds. Bounded so a stuck MFT cannot
    // hang a save.
    for _ in 0..64 {
        let before = frames.len();
        drain_aac(&transform, provides_samples, &mut out_size, &mut frames)?;
        if frames.len() == before {
            break;
        }
    }

    if frames.is_empty() {
        bail!("AAC encoder produced no output");
    }

    // Drop the two slack frames the padding produced. The grid is exact by
    // construction; trusting MFT timestamps is unnecessary and some encoders
    // report zero.
    let frames: Vec<Vec<u8>> = frames.into_iter().take(target_frames).collect();
    let total_ticks = frames_to_ticks(total_frames as u32);
    let frame_ticks = frames_to_ticks(1024);
    let n = frames.len();
    let mut out = Vec::with_capacity(n);
    for (i, data) in frames.into_iter().enumerate() {
        let pts = frame_ticks * i as i64;
        let dur = if i + 1 == n {
            (total_ticks - pts).max(1)
        } else {
            frame_ticks
        };
        out.push(AacFrame { pts, dur, data });
    }

    Ok(AacTrack {
        frames: out,
        asc,
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS as u16,
    })
}

unsafe fn drain_aac(
    transform: &IMFTransform,
    provides_samples: bool,
    out_size: &mut u32,
    frames: &mut Vec<Vec<u8>>,
) -> Result<()> {
    loop {
        let mut buffer = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        if !provides_samples {
            let sample = MFCreateSample()?;
            let mem = MFCreateMemoryBuffer(*out_size)?;
            sample.AddBuffer(&mem)?;
            buffer.pSample = ManuallyDrop::new(Some(sample));
        }

        let mut status = 0u32;
        match transform.ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut status) {
            Ok(()) => {
                let sample = ManuallyDrop::take(&mut buffer.pSample);
                let events = ManuallyDrop::take(&mut buffer.pEvents);
                drop(events);
                if let Some(sample) = sample {
                    let buf = sample.ConvertToContiguousBuffer()?;
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut len = 0u32;
                    buf.Lock(&mut ptr, None, Some(&mut len))?;
                    if !ptr.is_null() && len > 0 {
                        frames.push(std::slice::from_raw_parts(ptr, len as usize).to_vec());
                    }
                    let _ = buf.Unlock();
                }
            }
            Err(e) => {
                let code = e.code();
                if code == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    return Ok(());
                }
                if code == MF_E_TRANSFORM_STREAM_CHANGE {
                    renegotiate_audio_output(transform)?;
                    continue;
                }
                if code == MF_E_BUFFERTOOSMALL {
                    *out_size = out_size.saturating_mul(2);
                    continue;
                }
                bail!("AAC ProcessOutput failed: {e}");
            }
        }
    }
}

unsafe fn renegotiate_audio_output(transform: &IMFTransform) -> Result<()> {
    let mut idx = 0u32;
    loop {
        match transform.GetOutputAvailableType(0, idx) {
            Ok(t) => {
                if transform.SetOutputType(0, &t, 0).is_ok() {
                    return Ok(());
                }
                idx += 1;
            }
            Err(_) => bail!("AAC stream change but no usable output type"),
        }
    }
}

unsafe fn pick_aac_output(transform: &IMFTransform, bitrate: u32) -> Result<IMFMediaType> {
    let mut idx = 0u32;
    loop {
        let mt = transform
            .GetOutputAvailableType(0, idx)
            .with_context(|| format!("AAC output type {idx}"))?;
        let subtype = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
        if subtype != MFAudioFormat_AAC {
            idx += 1;
            continue;
        }

        let _ = mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32);
        let _ = mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE);
        let _ = mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
        let _ = mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, (CHANNELS * 2) as u32);
        let _ = mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate / 8);
        let _ = mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0); // raw AAC, no ADTS
        let _ = mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29); // AAC-LC

        if transform
            .SetOutputType(0, &mt, MFT_SET_TYPE_TEST_ONLY.0 as u32)
            .is_ok()
        {
            return Ok(mt);
        }
        // Fall back to the MFT's own defaults rather than refusing to record
        // audio at all.
        let base = transform.GetOutputAvailableType(0, idx)?;
        if transform
            .SetOutputType(0, &base, MFT_SET_TYPE_TEST_ONLY.0 as u32)
            .is_ok()
        {
            return Ok(base);
        }
        bail!("AAC encoder rejected every output type");
    }
}

unsafe fn pick_pcm_input(transform: &IMFTransform) -> Result<IMFMediaType> {
    let mut idx = 0u32;
    loop {
        let mt = transform
            .GetInputAvailableType(0, idx)
            .with_context(|| format!("AAC input type {idx}"))?;
        let subtype = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
        let sr = mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0);
        let ch = mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0);
        let bits = mt.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0);
        if subtype == MFAudioFormat_PCM && sr == SAMPLE_RATE && ch == CHANNELS as u32 && bits == 16
        {
            return Ok(mt);
        }
        idx += 1;
    }
}

unsafe fn read_asc(mt: &IMFMediaType) -> Option<Vec<u8>> {
    let size = mt.GetBlobSize(&MF_MT_USER_DATA).ok()?;
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let mut got = 0u32;
    mt.GetBlob(&MF_MT_USER_DATA, &mut buf, Some(&mut got))
        .ok()?;
    buf.truncate(got as usize);
    if buf.is_empty() { None } else { Some(buf) }
}

/// Does this blob start with a plausible AudioSpecificConfig?
fn valid_asc(b: &[u8]) -> bool {
    if b.len() < 2 {
        return false;
    }
    let object_type = b[0] >> 3;
    let freq_index = ((b[0] & 0x07) << 1) | (b[1] >> 7);
    let channels = (b[1] >> 3) & 0x0f;
    (1..=4).contains(&object_type) && freq_index <= 12 && channels > 0
}

/// Build a two-byte AAC-LC AudioSpecificConfig for the format we asked the
/// encoder for.
fn aac_asc(sample_rate: u32, channels: u16) -> Vec<u8> {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let index = RATES.iter().position(|&r| r == sample_rate).unwrap_or(3) as u32;
    let v = (2u32 << 11) | (index << 7) | ((channels as u32 & 0x0f) << 3);
    vec![(v >> 8) as u8, v as u8]
}

// ---------------------------------------------------------------------------
// Synthetic tone (tests / headless verification)
// ---------------------------------------------------------------------------

pub struct ToneGen {
    phase: f32,
    freq: f32,
}

impl ToneGen {
    pub fn new(freq: f32) -> Self {
        Self { phase: 0.0, freq }
    }

    /// Generate `frames` stereo samples at 440 Hz. Amplitude is deliberately
    /// modest so the mixed test tone never clips.
    pub fn next(&mut self, frames: u32) -> Vec<i16> {
        let step = std::f32::consts::TAU * self.freq / SAMPLE_RATE as f32;
        let mut out = Vec::with_capacity(frames as usize * CHANNELS);
        for _ in 0..frames {
            let s = (self.phase.sin() * 0.18 * 32767.0).round() as i16;
            self.phase = (self.phase + step) % std::f32::consts::TAU;
            out.push(s);
            out.push(s);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Pipeline glue
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct AudioConfig {
    pub game: bool,
    pub mic: bool,
    pub game_gain: f32,
    pub mic_gain: f32,
    pub bitrate: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            game: true,
            mic: false,
            game_gain: 1.0,
            mic_gain: 1.0,
            bitrate: 192_000,
        }
    }
}

/// How long to wait between probes of a source that has not opened yet.
///
/// Autostart is the motivating case: VidyaClips can be running before Windows
/// has published a default audio endpoint, so the first open fails and has to
/// be retried until the audio service is up. Probing stops for good the moment
/// a source connects.
const PROBE_INTERVAL: Duration = Duration::from_secs(2);

/// Which wanted source a [`SourceSlot`] stands for.
#[derive(Clone, Copy)]
enum SourceKind {
    System,
    Mic,
}

impl SourceKind {
    fn label(self) -> &'static str {
        match self {
            SourceKind::System => "system",
            SourceKind::Mic => "mic",
        }
    }

    fn friendly(self) -> &'static str {
        match self {
            SourceKind::System => "system audio",
            SourceKind::Mic => "microphone",
        }
    }
}

/// What a background probe hands back: a live capture plus the ring it writes
/// into (the existing ring when reconnecting, a fresh one otherwise).
type ProbeResult = Result<(AudioCapture, Arc<Mutex<AudioRing>>)>;

/// One audio source and its retry state.
struct SourceSlot {
    /// PCM history. Survives a capture that dies so a reconnect does not
    /// throw away what the buffer already recorded.
    ring: Option<Arc<Mutex<AudioRing>>>,
    cap: Option<AudioCapture>,
    /// Set while a probe thread is opening the device. The record loop only
    /// ever polls it, never waits on it.
    probe: Option<mpsc::Receiver<ProbeResult>>,
    /// No new probe starts before this instant.
    next_probe: Instant,
}

impl SourceSlot {
    fn new() -> Self {
        Self {
            ring: None,
            cap: None,
            probe: None,
            next_probe: Instant::now(),
        }
    }

    /// The capture thread exists and has not reported an error.
    fn connected(&self) -> bool {
        self.cap.as_ref().is_some_and(|c| c.alive())
    }
}

/// Owns the capture threads and the PCM rings for every enabled source.
pub struct AudioPipeline {
    game: SourceSlot,
    mic: SourceSlot,
    want_game: bool,
    want_mic: bool,
    keep_secs: f32,
    game_gain: f32,
    mic_gain: f32,
    bitrate: u32,
    tone: Option<ToneGen>,
    pub warnings: Vec<String>,
}

impl AudioPipeline {
    /// Start whichever sources were requested. A source that fails (unplugged
    /// mic, no default device yet) is reported as a warning instead of
    /// aborting the whole recording, and [`Self::retry_missing`] keeps
    /// opening it in the background until it comes up.
    pub fn start(cfg: AudioConfig, keep_secs: f32) -> Self {
        let mut pipe = Self {
            game: SourceSlot::new(),
            mic: SourceSlot::new(),
            want_game: cfg.game,
            want_mic: cfg.mic,
            keep_secs,
            game_gain: cfg.game_gain,
            mic_gain: cfg.mic_gain,
            bitrate: cfg.bitrate,
            tone: None,
            warnings: Vec::new(),
        };

        if cfg.game {
            pipe.open_now(SourceKind::System, "system audio unavailable");
        }
        if cfg.mic {
            pipe.open_now(SourceKind::Mic, "microphone unavailable");
        }
        pipe
    }

    /// Open a source once, synchronously, before recording starts. A failure
    /// becomes a warning plus a scheduled probe rather than a dead source.
    fn open_now(&mut self, kind: SourceKind, what: &str) {
        let ring = Arc::new(Mutex::new(AudioRing::new(self.keep_secs)));
        let opened = match kind {
            SourceKind::System => AudioCapture::loopback(ring.clone()),
            SourceKind::Mic => AudioCapture::microphone(ring.clone()),
        };
        match opened {
            Ok(cap) => {
                let slot = self.slot_mut(kind);
                slot.ring = Some(ring);
                slot.cap = Some(cap);
            }
            Err(e) => {
                self.warnings.push(format!("{what}: {e:#}"));
                self.slot_mut(kind).next_probe = Instant::now() + PROBE_INTERVAL;
            }
        }
    }

    /// A pipeline with no devices, fed a generated tone. Lets the whole audio
    /// path (ring -> mix -> AAC -> MP4) be tested without touching hardware.
    pub fn synthetic(keep_secs: f32, bitrate: u32) -> Self {
        let mut game = SourceSlot::new();
        game.ring = Some(Arc::new(Mutex::new(AudioRing::new(keep_secs))));
        Self {
            game,
            mic: SourceSlot::new(),
            want_game: false,
            want_mic: false,
            keep_secs,
            game_gain: 1.0,
            mic_gain: 1.0,
            bitrate,
            tone: Some(ToneGen::new(440.0)),
            warnings: Vec::new(),
        }
    }

    pub fn active(&self) -> bool {
        self.game.ring.is_some() || self.mic.ring.is_some()
    }

    fn wanted(&self, kind: SourceKind) -> bool {
        match kind {
            SourceKind::System => self.want_game,
            SourceKind::Mic => self.want_mic,
        }
    }

    fn slot(&self, kind: SourceKind) -> &SourceSlot {
        match kind {
            SourceKind::System => &self.game,
            SourceKind::Mic => &self.mic,
        }
    }

    fn slot_mut(&mut self, kind: SourceKind) -> &mut SourceSlot {
        match kind {
            SourceKind::System => &mut self.game,
            SourceKind::Mic => &mut self.mic,
        }
    }

    /// Re-open every wanted source that is missing or whose capture thread has
    /// died (no default endpoint at startup, mic unplugged mid-session).
    ///
    /// The record loop calls this while the buffer runs. It never blocks — a
    /// probe opens the device on its own thread — and it does nothing at all
    /// while a source is healthy, so an open source is never probed again.
    /// Returns a note for each source that just connected.
    pub fn retry_missing(&mut self) -> Vec<String> {
        let mut notes = Vec::new();
        self.pump(SourceKind::System, &mut notes);
        self.pump(SourceKind::Mic, &mut notes);
        notes
    }

    fn pump(&mut self, kind: SourceKind, notes: &mut Vec<String>) {
        if !self.wanted(kind) {
            return;
        }
        let keep_secs = self.keep_secs;
        let now = Instant::now();
        let slot = self.slot_mut(kind);

        if slot.connected() {
            // Open and healthy: nothing to re-check.
            return;
        }
        let outcome = slot.probe.as_ref().map(|rx| rx.try_recv());
        if let Some(outcome) = outcome {
            match outcome {
                Ok(Ok((cap, ring))) => {
                    slot.ring = Some(ring);
                    slot.cap = Some(cap);
                    slot.probe = None;
                    notes.push(format!("{} connected", kind.friendly()));
                }
                Ok(Err(_)) => {
                    // Endpoint still missing; try again after the interval.
                    slot.probe = None;
                    slot.next_probe = now + PROBE_INTERVAL;
                }
                Err(mpsc::TryRecvError::Empty) => {} // still opening
                Err(_) => {
                    // Probe thread died without reporting; start another.
                    slot.probe = None;
                    slot.next_probe = now + PROBE_INTERVAL;
                }
            }
            return;
        }
        if now < slot.next_probe {
            return;
        }

        // Opening a device can block while the audio service is still coming
        // up, so every probe runs on its own thread and this loop only polls
        // for the result on a later call.
        let ring = slot.ring.clone();
        let (tx, rx) = mpsc::channel::<ProbeResult>();
        let spawned = std::thread::Builder::new()
            .name(format!("audio-probe-{}", kind.label()))
            .spawn(move || {
                let ring = ring.unwrap_or_else(|| Arc::new(Mutex::new(AudioRing::new(keep_secs))));
                let result = match kind {
                    SourceKind::System => AudioCapture::loopback(ring.clone()),
                    SourceKind::Mic => AudioCapture::microphone(ring.clone()),
                };
                let _ = tx.send(result.map(|cap| (cap, ring)));
            });
        match spawned {
            Ok(_) => slot.probe = Some(rx),
            Err(_) => slot.next_probe = now + PROBE_INTERVAL,
        }
    }

    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    pub fn push_tone(&mut self, pts: i64, frames: u32) {
        let Some(tone) = self.tone.as_mut() else {
            return;
        };
        let pcm = tone.next(frames);
        if let Some(ring) = &self.game.ring {
            if let Ok(mut r) = ring.lock() {
                r.push(pts, pcm);
            }
        }
    }

    /// Mixed PCM for the exact video window.
    pub fn mix(&self, start: i64, end: i64) -> Vec<i16> {
        let game = self
            .game
            .ring
            .as_ref()
            .map(|r| r.lock().unwrap().extract(start, end));
        let mic = self
            .mic
            .ring
            .as_ref()
            .map(|r| r.lock().unwrap().extract(start, end));
        mix(
            game.as_deref(),
            mic.as_deref(),
            self.game_gain,
            self.mic_gain,
        )
    }

    /// One-line state for the CLI, including any source that died mid-record.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        for kind in [SourceKind::System, SourceKind::Mic] {
            let slot = self.slot(kind);
            let Some(ring) = &slot.ring else {
                continue;
            };
            // A live capture, or the synthetic tone source that needs no
            // device: report what has been recorded so far.
            if slot.connected() || slot.cap.is_none() {
                let ring = ring.lock().unwrap();
                parts.push(format!(
                    "{} {:.1}s/{} pkt",
                    kind.label(),
                    ring.span_secs(),
                    ring.packets()
                ));
            } else if let Some(e) = slot.cap.as_ref().and_then(|c| c.error()) {
                parts.push(format!("{} failed: {}", kind.label(), e));
            }
        }
        if parts.is_empty() {
            "audio: off".into()
        } else {
            format!("audio: {} ({} kbps)", parts.join(", "), self.bitrate / 1000)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(frames: u32, value: i16) -> Vec<i16> {
        vec![value; frames as usize * CHANNELS]
    }

    #[test]
    fn extract_is_sample_accurate() {
        let mut ring = AudioRing::new(30.0);
        // Two contiguous 10 ms packets.
        let dur = frames_to_ticks(480);
        ring.push(1_000_000, pcm(480, 100));
        ring.push(1_000_000 + dur, pcm(480, 200));

        let out = ring.extract(1_000_000 + dur / 2, 1_000_000 + dur + dur / 2);
        let frames = out.len() / CHANNELS;
        assert!((frames as i64 - 480).abs() <= 1, "frames {frames}");
        assert_eq!(out[0], 100);
        assert_eq!(out[out.len() - CHANNELS], 200);
    }

    #[test]
    fn gaps_are_silence() {
        let mut ring = AudioRing::new(30.0);
        ring.push(0, pcm(480, 300));
        // A full second later, a second packet.
        ring.push(TICKS, pcm(480, 400));

        // 20 ms window strictly inside the gap.
        let out = ring.extract(frames_to_ticks(480), frames_to_ticks(1440));
        assert!(!out.is_empty());
        assert!(out.iter().all(|&s| s == 0), "expected silence in the gap");
    }

    #[test]
    fn qpc_jitter_does_not_gap_or_duplicate_audio() {
        let mut ring = AudioRing::new(30.0);
        let base = 5_000_000_000i64;
        let dur = frames_to_ticks(480);
        // Sub-millisecond timestamp wobble like real loopback packets show.
        let jitter = [0i64, 110, -125, 90, -70, 210, 0, -230, 45, -55, 150, -150];
        let count = 48u32;
        for i in 0..count {
            let raw = base + i as i64 * dur + jitter[i as usize % jitter.len()];
            ring.push_captured(Some(raw), false, pcm(480, (i + 1) as i16));
        }

        // Start of packet 6, whose raw timestamp has no error.
        let start = base + 6 * dur;
        let out = ring.extract(start, start + 10 * dur);
        assert_eq!(out.len(), 10 * 480 * CHANNELS);
        for k in 0..10 {
            let expect = (6 + k + 1) as i16;
            let block = &out[k * 480 * CHANNELS..(k + 1) * 480 * CHANNELS];
            assert!(
                block.iter().all(|&s| s == expect),
                "packet {k} corrupted (expected {expect}, got {})",
                block[0]
            );
        }
    }

    #[test]
    fn real_gap_is_silence_and_jitter_is_absorbed_after_it() {
        let mut ring = AudioRing::new(30.0);
        let base = 2_000_000_000i64;
        let dur = frames_to_ticks(480);
        let gap = TICKS / 2; // 500 ms with no loopback packets
        ring.push_captured(Some(base), false, pcm(480, 1));
        ring.push_captured(Some(base + dur + gap + 75), false, pcm(480, 2));
        ring.push_captured(Some(base + 2 * dur + gap + 30), false, pcm(480, 3));

        let out = ring.extract(base, base + 2 * dur + gap + dur);
        let frames = out.len() / CHANNELS;
        assert_eq!(frames, 480 + 24_000 + 480 + 480);
        let sample = |f: usize| out[f * CHANNELS];
        assert_eq!(sample(0), 1);
        assert_eq!(sample(479), 1);
        assert!(
            out[480 * CHANNELS..24_480 * CHANNELS]
                .iter()
                .all(|&s| s == 0),
            "500 ms gap should be silence"
        );
        assert_eq!(sample(24_480), 2);
        assert_eq!(sample(24_959), 2);
        assert_eq!(sample(24_960), 3);
        assert_eq!(sample(25_439), 3);
    }

    #[test]
    fn discontinuity_flag_keeps_even_small_gaps() {
        let mut ring = AudioRing::new(30.0);
        let base = 1_000_000_000i64;
        let dur = frames_to_ticks(480);
        ring.push_captured(Some(base), false, pcm(480, 5));
        // 2 ms late, under the jump threshold, but flagged as a discontinuity.
        ring.push_captured(Some(base + dur + 20_000), true, pcm(480, 6));

        let out = ring.extract(base, base + 2 * dur + 20_000);
        let frames = out.len() / CHANNELS;
        assert_eq!(frames, 480 + 96 + 480);
        assert_eq!(out[0], 5);
        assert_eq!(out[479 * CHANNELS], 5);
        assert!(
            out[480 * CHANNELS..576 * CHANNELS]
                .iter()
                .all(|&s| s == 0),
            "flagged gap should be silence"
        );
        assert_eq!(out[576 * CHANNELS], 6);
    }

    #[test]
    fn extract_anchors_to_nearest_packet_under_clock_drift() {
        let mut ring = AudioRing::new(30.0);
        let base = 3_000_000_000i64;
        let dur = frames_to_ticks(480);
        // Audio clock ~200 ppm slower than QPC: 20 extra ticks per 10 ms packet.
        let drift = 20i64;
        let count = 200u32;
        for i in 0..count {
            let raw = base + i as i64 * (dur + drift);
            ring.push_captured(Some(raw), false, pcm(480, (i % 1000 + 1) as i16));
        }

        let k = 180usize;
        let start = base + k as i64 * (dur + drift);
        let out = ring.extract(start, start + 5 * dur);
        assert_eq!(out.len(), 5 * 480 * CHANNELS);
        for j in 0..5usize {
            let expect = ((k + j) % 1000 + 1) as i16;
            let block = &out[j * 480 * CHANNELS..(j + 1) * 480 * CHANNELS];
            assert!(
                block.iter().all(|&s| s == expect),
                "packet {} misaligned (expected {expect}, got {})",
                k + j,
                block[0]
            );
        }
    }

    #[test]
    fn frame_tick_roundtrip_never_loses_a_sample() {
        for n in [1u32, 441, 446, 448, 480, 799, 1024, 4800] {
            let ticks = frames_to_ticks(n);
            assert_eq!(ticks_to_frames(ticks), n as i64, "roundtrip {n}");
        }
    }

    #[test]
    fn ring_prunes_by_time_not_all_at_once() {
        let mut ring = AudioRing::new(0.01);
        for i in 0..10 {
            ring.push(i * TICKS, pcm(480, 1));
        }
        assert!(ring.packets() >= 1);
        assert!(ring.span_secs() <= 9.0);
    }

    #[test]
    fn mix_clips_and_applies_gain() {
        let a = vec![8000i16, -8000];
        let b = vec![8000i16, -8000];
        let out = mix(Some(&a), Some(&b), 1.0, 1.0);
        assert!((out[0] as i32 - 16_000).abs() <= 1, "sum {}", out[0]);
        assert!((out[1] as i32 + 16_000).abs() <= 1, "sum {}", out[1]);

        let out = mix(Some(&a), None, 2.0, 1.0);
        assert!((out[0] as i32 - 16_000).abs() <= 1, "gain {}", out[0]);

        let loud = vec![30_000i16];
        let out = mix(Some(&loud), Some(&loud), 1.0, 1.0);
        assert_eq!(out[0], 32767);
    }

    #[test]
    fn tone_has_expected_length() {
        let mut t = ToneGen::new(440.0);
        let pcm = t.next(480);
        assert_eq!(pcm.len(), 480 * CHANNELS);
        assert!(pcm.iter().any(|&s| s != 0));
    }

    #[test]
    fn retry_stays_silent_when_nothing_is_wanted() {
        // Nothing to open means nothing to probe: the retry path must not
        // touch a device, spawn a thread or report a connection.
        let mut pipe = AudioPipeline::start(
            AudioConfig {
                game: false,
                mic: false,
                ..AudioConfig::default()
            },
            30.0,
        );
        assert!(pipe.warnings.is_empty());
        assert!(!pipe.active());
        assert!(pipe.retry_missing().is_empty());

        let mut tone = AudioPipeline::synthetic(30.0, 192_000);
        assert!(tone.retry_missing().is_empty());
        assert!(tone.active());
    }
}
