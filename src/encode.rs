//! Hardware H.264/HEVC encoding through an async Media Foundation MFT.
//!
//! Input is a D3D11 NV12 texture handed over as an `IMFDXGIBuffer`, so pixels
//! never touch system memory. Output samples carry the elementary stream, which
//! we normalise into length-prefixed NAL units for the ring buffer.
//!
//! Async MFTs have a strict protocol: input may only be submitted after
//! `METransformNeedInput`, and output may only be pulled after
//! `METransformHaveOutput`. Violating that yields E_UNEXPECTED, so everything
//! here is driven by the transform's event generator.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VT_UI4};
use windows::core::Interface;

use crate::mf::pack_u64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn pretty(&self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RateControl {
    /// Target a fixed bitrate no matter how simple the scene is.
    Cbr,
    /// Constant quality; bitrate floats and is only loosely capped.
    Quality,
    /// Quality-driven but bounded: best fit for a memory-capped ring buffer.
    PeakVbr,
}

impl RateControl {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cbr" => Some(Self::Cbr),
            "quality" => Some(Self::Quality),
            "vbr" | "peakvbr" => Some(Self::PeakVbr),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub codec: Codec,
    pub gop_secs: u32,
    pub rc: RateControl,
    /// 0..=100, only meaningful for `RateControl::Quality`.
    pub quality: u32,
}

impl EncoderConfig {
    /// Peak bitrate ceiling used for memory accounting and `PeakVbr`.
    pub fn peak_bitrate(&self) -> u32 {
        match self.rc {
            RateControl::Quality => self.bitrate,
            _ => self.bitrate.saturating_mul(2),
        }
    }
}

#[derive(Clone)]
pub enum CodecParams {
    Avc {
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
    Hevc {
        vps: Vec<u8>,
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
}

pub struct EncodedPacket {
    pub pts: i64,
    pub dur: i64,
    pub keyframe: bool,
    /// 4-byte big-endian length prefixed NAL units, parameter sets stripped.
    pub data: Vec<u8>,
}

struct PendingFrame {
    texture: ID3D11Texture2D,
    /// Caller-side pool slot, so it can be recycled once consumed.
    slot: usize,
    pts: i64,
    dur: i64,
}

pub struct Encoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    cfg: EncoderConfig,
    need_input: bool,
    output_ready: u32,
    /// `ProcessOutput` asked for another attempt (stream change / bigger
    /// buffer) without consuming the queued output.
    retry_output: bool,
    pending: Option<PendingFrame>,
    /// Slots handed to the MFT and not yet released by an output sample.
    inflight: VecDeque<usize>,
    /// Slots the caller may reuse.
    done_slots: Vec<usize>,
    provides_samples: bool,
    out_sample_size: u32,
    packets: Vec<EncodedPacket>,
    pub params: Option<CodecParams>,
    pub frames_in: u64,
    pub frames_out: u64,
    /// Output samples the MFT has actually handed back. A sample may carry no
    /// packet (parameter sets only), but it still frees the converter slot of
    /// the frame it was produced from.
    pulled_outputs: u64,
    pub frames_dropped: u64,
    pub stream_changes: u32,
    /// `ProcessOutput` successes that handed back no sample. Each one strands
    /// its converter slot in `inflight` forever (the slot-release accounting
    /// keys off pulled samples), so this counter is the fingerprint of an
    /// encoder that is slowly leaking its way to a full stall.
    pub no_sample_outputs: u64,
}

impl Encoder {
    pub fn new(cfg: EncoderConfig, manager: &IMFDXGIDeviceManager) -> Result<Self> {
        unsafe { Self::new_inner(cfg, manager) }
    }

    unsafe fn new_inner(cfg: EncoderConfig, manager: &IMFDXGIDeviceManager) -> Result<Self> {
        let subtype = match cfg.codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };

        let mut activations: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out_info),
            &mut activations,
            &mut count,
        )?;

        if count == 0 || activations.is_null() {
            bail!(
                "no hardware {} encoder found on this system",
                cfg.codec.pretty()
            );
        }

        let list = std::slice::from_raw_parts(activations, count as usize);
        let activate = list
            .iter()
            .flatten()
            .next()
            .ok_or_else(|| anyhow!("encoder activation list was empty"))?
            .clone();
        CoTaskMemFree(Some(activations as *const std::ffi::c_void));

        let transform: IMFTransform = activate.ActivateObject()?;

        // Async MFTs reject media types until explicitly unlocked.
        let attrs = transform.GetAttributes()?;
        attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);

        // NB: the parameter is the device manager pointer itself, not its token.
        transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

        let output_type =
            pick_output_type(&transform, &cfg).context("no acceptable output media type")?;
        transform
            .SetOutputType(0, &output_type, 0)
            .with_context(|| {
                format!(
                    "SetOutputType failed for {} {}x{}@{}",
                    cfg.codec.pretty(),
                    cfg.width,
                    cfg.height,
                    cfg.fps
                )
            })?;

        let input_type = pick_input_type(&transform, &cfg).context("no NV12 input media type")?;
        transform
            .SetInputType(0, &input_type, 0)
            .context("SetInputType(NV12)")?;

        // MF_MT_AVG_BITRATE on the output type is advisory; AMD's encoder only
        // honours real rate control through ICodecAPI. Treat failure as
        // non-fatal so an unusual MFT still records.
        if let Err(e) = tune_codec_api(&transform, &cfg) {
            eprintln!("warning: rate control not applied: {e:#}");
        }

        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

        let events: IMFMediaEventGenerator = transform.cast()?;
        let info = transform.GetOutputStreamInfo(0)?;
        let provides_samples = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

        Ok(Self {
            transform,
            events,
            cfg,
            need_input: true,
            output_ready: 0,
            retry_output: false,
            pending: None,
            inflight: VecDeque::new(),
            done_slots: Vec::new(),
            provides_samples,
            out_sample_size: info.cbSize.max(2 * 1024 * 1024),
            packets: Vec::new(),
            params: None,
            frames_in: 0,
            frames_out: 0,
            pulled_outputs: 0,
            frames_dropped: 0,
            stream_changes: 0,
            no_sample_outputs: 0,
        })
    }

    pub fn config(&self) -> EncoderConfig {
        self.cfg
    }

    /// Offer a frame. If the encoder is still holding a previous one that was
    /// never consumed, that slot is returned so the caller can recycle it.
    pub fn offer(
        &mut self,
        texture: &ID3D11Texture2D,
        slot: usize,
        pts: i64,
        dur: i64,
    ) -> Result<()> {
        if let Some(old) = self.pending.take() {
            // The encoder never asked for the previous frame: newest wins.
            self.frames_dropped += 1;
            self.done_slots.push(old.slot);
        }
        self.pending = Some(PendingFrame {
            texture: texture.clone(),
            slot,
            pts,
            dur,
        });
        self.poll()?;
        Ok(())
    }

    /// True when the transform will take another frame without dropping one.
    pub fn is_ready(&self) -> bool {
        self.need_input && self.pending.is_none()
    }

    /// Texture slots the caller may write into again.
    pub fn take_free_slots(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.done_slots)
    }

    /// Converter slots currently owned by the transform (submitted, output not
    /// yet pulled). Diagnostic: pinned at the pool size while `frames_in`
    /// climbs means the encoder has wedged and every new frame will be dropped.
    pub fn inflight_len(&self) -> usize {
        self.inflight.len()
    }

    /// Drive the transform: consume events, submit the pending frame if wanted,
    /// pull finished samples. Cheap when there is nothing to do.
    pub fn poll(&mut self) -> Result<()> {
        unsafe {
            let mut guard = 0;
            loop {
                guard += 1;
                if guard > 64 {
                    break;
                }
                let mut progressed = false;

                while let Ok(ev) = self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    match ev.GetType()? as u32 {
                        t if t == METransformNeedInput.0 as u32 => {
                            self.need_input = true;
                        }
                        t if t == METransformHaveOutput.0 as u32 => {
                            self.output_ready += 1;
                        }
                        _ => {}
                    }
                }

                if self.need_input && self.pending.is_some() {
                    let frame = self.pending.take().unwrap();
                    self.submit(&frame)?;
                    self.need_input = false;
                    progressed = true;
                }

                if self.output_ready > 0 || self.retry_output {
                    if self.output_ready > 0 {
                        self.output_ready -= 1;
                    }
                    self.retry_output = false;
                    self.read_one()?;
                    progressed = true;
                }

                if !progressed {
                    break;
                }
            }

            // A submitted frame is finished once its output sample has been
            // pulled; release those slots in submission order. Counting pulled
            // samples (not packets) matters: a sample that only carried
            // parameter sets still leaves its slot reusable, and counting it as
            // in-flight would leak a slot every GOP until capture starved.
            let in_use = self.frames_in.saturating_sub(self.pulled_outputs) as usize;
            while self.inflight.len() > in_use {
                if let Some(slot) = self.inflight.pop_front() {
                    self.done_slots.push(slot);
                }
            }
        }
        Ok(())
    }

    pub fn take_packets(&mut self) -> Vec<EncodedPacket> {
        std::mem::take(&mut self.packets)
    }

    fn submit(&mut self, frame: &PendingFrame) -> Result<()> {
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &frame.texture, 0, false)
                .context("MFCreateDXGISurfaceBuffer")?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(frame.pts)?;
            sample.SetSampleDuration(frame.dur)?;
            self.transform
                .ProcessInput(0, &sample, 0)
                .context("ProcessInput")?;
            self.frames_in += 1;
            self.inflight.push_back(frame.slot);
        }
        Ok(())
    }

    unsafe fn read_one(&mut self) -> Result<()> {
        let mut buffer = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };

        if !self.provides_samples {
            let sample = MFCreateSample()?;
            let mem = MFCreateMemoryBuffer(self.out_sample_size)?;
            sample.AddBuffer(&mem)?;
            buffer.pSample = ManuallyDrop::new(Some(sample));
        }

        let mut status = 0u32;
        match self
            .transform
            .ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut status)
        {
            Ok(()) => {}
            Err(e) => {
                let code = e.code();
                if code == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    self.need_input = true;
                    return Ok(());
                }
                if code == MF_E_TRANSFORM_STREAM_CHANGE {
                    // The queued output is still waiting inside the MFT: retry
                    // after installing the new media type instead of dropping
                    // the "have output" event on the floor.
                    self.retry_output = true;
                    self.renegotiate_output()?;
                    return Ok(());
                }
                if code == MF_E_BUFFERTOOSMALL {
                    // Same sample again, with a bigger buffer.
                    self.out_sample_size = self.out_sample_size.saturating_mul(2);
                    self.retry_output = true;
                    return Ok(());
                }
                return Err(anyhow!("ProcessOutput failed: {e}"));
            }
        }

        let sample = unsafe { ManuallyDrop::take(&mut buffer.pSample) };
        // The MFT may attach an event collection to an output sample; it is ours
        // to release, and leaking one per frame would grow without bound.
        let events = unsafe { ManuallyDrop::take(&mut buffer.pEvents) };
        drop(events);
        match sample {
            Some(sample) => {
                self.pulled_outputs += 1;
                if let Some(pkt) = self.sample_to_packet(&sample)? {
                    self.frames_out += 1;
                    self.packets.push(pkt);
                }
            }
            None => {
                // ProcessOutput said success but produced nothing. Counted so
                // a slow slot leak is visible in diagnostics instead of
                // silently starving the ring hours later.
                self.no_sample_outputs += 1;
            }
        }
        Ok(())
    }

    unsafe fn renegotiate_output(&mut self) -> Result<()> {
        let mut idx = 0u32;
        loop {
            match self.transform.GetOutputAvailableType(0, idx) {
                Ok(t) => {
                    if self.transform.SetOutputType(0, &t, 0).is_ok() {
                        if let Ok(info) = self.transform.GetOutputStreamInfo(0) {
                            self.out_sample_size = info.cbSize.max(self.out_sample_size);
                        }
                        self.stream_changes += 1;
                        return Ok(());
                    }
                    idx += 1;
                }
                Err(_) => bail!("stream change but no usable output type"),
            }
        }
    }

    unsafe fn sample_to_packet(&mut self, sample: &IMFSample) -> Result<Option<EncodedPacket>> {
        let pts = sample.GetSampleTime().unwrap_or(0);
        let dur = sample.GetSampleDuration().unwrap_or(0);

        let buf = sample.ConvertToContiguousBuffer()?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut len))?;
        let data = if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr, len as usize).to_vec()
        };
        let _ = buf.Unlock();

        if data.is_empty() {
            return Ok(None);
        }

        let clean_point = sample
            .GetUINT32(&MFSampleExtension_CleanPoint)
            .map(|v| v != 0)
            .unwrap_or(false);

        let nals = split_nals(&data);
        if nals.is_empty() {
            return Ok(None);
        }

        let mut keyframe = clean_point;
        let mut out = Vec::with_capacity(data.len());
        for nal in &nals {
            match self.cfg.codec {
                Codec::H264 => {
                    if nal.is_empty() {
                        continue;
                    }
                    match nal[0] & 0x1f {
                        7 => {
                            self.set_avc_sps(nal);
                            continue;
                        }
                        8 => {
                            self.set_avc_pps(nal);
                            continue;
                        }
                        9 => continue, // access unit delimiter
                        5 => keyframe = true,
                        _ => {}
                    }
                }
                Codec::Hevc => {
                    if nal.len() < 2 {
                        continue;
                    }
                    match (nal[0] >> 1) & 0x3f {
                        32 => {
                            self.set_hevc_vps(nal);
                            continue;
                        }
                        33 => {
                            self.set_hevc_sps(nal);
                            continue;
                        }
                        34 => {
                            self.set_hevc_pps(nal);
                            continue;
                        }
                        39 | 40 => continue, // SEI prefix/suffix
                        16..=21 => keyframe = true,
                        _ => {}
                    }
                }
            }
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }

        if out.is_empty() {
            return Ok(None);
        }

        Ok(Some(EncodedPacket {
            pts,
            dur,
            keyframe,
            data: out,
        }))
    }

    fn set_avc_sps(&mut self, nal: &[u8]) {
        if !matches!(self.params, Some(CodecParams::Avc { .. })) {
            self.params = Some(CodecParams::Avc {
                sps: Vec::new(),
                pps: Vec::new(),
            });
        }
        if let Some(CodecParams::Avc { sps, .. }) = &mut self.params {
            *sps = nal.to_vec();
        }
    }

    fn set_avc_pps(&mut self, nal: &[u8]) {
        if !matches!(self.params, Some(CodecParams::Avc { .. })) {
            self.params = Some(CodecParams::Avc {
                sps: Vec::new(),
                pps: Vec::new(),
            });
        }
        if let Some(CodecParams::Avc { pps, .. }) = &mut self.params {
            *pps = nal.to_vec();
        }
    }

    fn ensure_hevc(&mut self) {
        if self.params.is_none() {
            self.params = Some(CodecParams::Hevc {
                vps: Vec::new(),
                sps: Vec::new(),
                pps: Vec::new(),
            });
        }
    }

    fn set_hevc_vps(&mut self, nal: &[u8]) {
        self.ensure_hevc();
        if let Some(CodecParams::Hevc { vps, .. }) = &mut self.params {
            *vps = nal.to_vec();
        }
    }

    fn set_hevc_sps(&mut self, nal: &[u8]) {
        self.ensure_hevc();
        if let Some(CodecParams::Hevc { sps, .. }) = &mut self.params {
            *sps = nal.to_vec();
        }
    }

    fn set_hevc_pps(&mut self, nal: &[u8]) {
        self.ensure_hevc();
        if let Some(CodecParams::Hevc { pps, .. }) = &mut self.params {
            *pps = nal.to_vec();
        }
    }

    /// End the stream and wait briefly for the encoder to emit everything.
    pub fn finish(&mut self) -> Result<()> {
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
        }
        for _ in 0..500 {
            self.poll()?;
            if self.pending.is_none() && self.output_ready == 0 && self.packets.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        Ok(())
    }
}

fn var_u32(v: u32) -> VARIANT {
    let mut var = VARIANT::default();
    // SAFETY: freshly zeroed VARIANT, union is plain data.
    unsafe {
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = v;
    }
    var
}

/// Apply rate control + GOP policy through the codec's `ICodecAPI`.
unsafe fn tune_codec_api(transform: &IMFTransform, cfg: &EncoderConfig) -> Result<()> {
    let api: ICodecAPI = transform
        .cast()
        .context("encoder does not expose ICodecAPI")?;

    let set = |guid: &windows::core::GUID, value: u32| -> windows::core::Result<()> {
        api.SetValue(guid, &var_u32(value))
    };

    let mode = match cfg.rc {
        RateControl::Cbr => eAVEncCommonRateControlMode_CBR,
        RateControl::Quality => eAVEncCommonRateControlMode_Quality,
        RateControl::PeakVbr => eAVEncCommonRateControlMode_PeakConstrainedVBR,
    };
    set(&CODECAPI_AVEncCommonRateControlMode, mode.0 as u32).context("rate control mode")?;

    match cfg.rc {
        RateControl::Cbr => {
            set(&CODECAPI_AVEncCommonMeanBitRate, cfg.bitrate).context("mean bitrate")?;
        }
        RateControl::Quality => {
            set(&CODECAPI_AVEncCommonQuality, cfg.quality.clamp(0, 100)).context("quality")?;
            let _ = set(&CODECAPI_AVEncCommonMaxBitRate, cfg.bitrate);
        }
        RateControl::PeakVbr => {
            set(&CODECAPI_AVEncCommonMeanBitRate, cfg.bitrate).context("mean bitrate")?;
            let _ = set(&CODECAPI_AVEncCommonMaxBitRate, cfg.peak_bitrate());
        }
    }

    // Short GOPs keep the replay buffer responsive: a keyframe near the front of
    // the ring means less wasted video and a cheap save.
    let _ = set(&CODECAPI_AVEncMPVGOPSize, cfg.fps * cfg.gop_secs);
    Ok(())
}

unsafe fn set_bt709_limited_metadata(media_type: &IMFMediaType) {
    let _ = media_type.SetUINT32(
        &MF_MT_VIDEO_NOMINAL_RANGE,
        MFNominalRange_16_235.0 as u32,
    );
    let _ = media_type.SetUINT32(
        &MF_MT_YUV_MATRIX,
        MFVideoTransferMatrix_BT709.0 as u32,
    );
    let _ = media_type.SetUINT32(
        &MF_MT_VIDEO_PRIMARIES,
        MFVideoPrimaries_BT709.0 as u32,
    );
    let _ = media_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
}

unsafe fn pick_output_type(transform: &IMFTransform, cfg: &EncoderConfig) -> Result<IMFMediaType> {
    let wanted = match cfg.codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
    };
    let mut idx = 0u32;
    loop {
        match transform.GetOutputAvailableType(0, idx) {
            Ok(mt) => {
                let subtype = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
                if subtype != wanted {
                    idx += 1;
                    continue;
                }
                mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(cfg.width, cfg.height))?;
                mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(cfg.fps, 1))?;
                mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
                mt.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
                mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                // The GPU produces studio-range BT.709 NV12. Keep all color
                // metadata aligned; the transfer-function tag is distinct from
                // the YUV matrix tag (confusing them changes displayed gamma).
                set_bt709_limited_metadata(&mt);
                let profile = match cfg.codec {
                    Codec::H264 => eAVEncH264VProfile_High.0 as u32,
                    Codec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
                };
                let _ = mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
                let _ = mt.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, cfg.fps * cfg.gop_secs);

                if transform
                    .SetOutputType(0, &mt, MFT_SET_TYPE_TEST_ONLY.0 as u32)
                    .is_ok()
                {
                    return Ok(mt);
                }
                // Encoder rejected our edits: fall back to its own defaults so we
                // still record something.
                let base = transform.GetOutputAvailableType(0, idx)?;
                if transform
                    .SetOutputType(0, &base, MFT_SET_TYPE_TEST_ONLY.0 as u32)
                    .is_ok()
                {
                    return Ok(base);
                }
                bail!("encoder rejected every output type it advertised");
            }
            Err(e) => bail!("no output types available: {e}"),
        }
    }
}

unsafe fn pick_input_type(transform: &IMFTransform, cfg: &EncoderConfig) -> Result<IMFMediaType> {
    let mut idx = 0u32;
    loop {
        match transform.GetInputAvailableType(0, idx) {
            Ok(mt) => {
                let subtype = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
                if subtype == MFVideoFormat_NV12 {
                    mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(cfg.width, cfg.height))?;
                    mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(cfg.fps, 1))?;
                    mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    set_bt709_limited_metadata(&mt);
                    return Ok(mt);
                }
                idx += 1;
            }
            Err(e) => bail!("no NV12 input type available: {e}"),
        }
    }
}

/// Split an elementary stream into NAL units, accepting both Annex B start
/// codes and 4-byte length prefixes (encoders differ).
fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let annex_b = data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]);

    if annex_b {
        let mut out = Vec::new();
        let mut i = 0usize;
        let mut start: Option<usize> = None;
        while i + 3 <= data.len() {
            let is_sc = (data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1)
                || (i + 4 <= data.len()
                    && data[i] == 0
                    && data[i + 1] == 0
                    && data[i + 2] == 0
                    && data[i + 3] == 1);
            if is_sc {
                if let Some(s) = start {
                    let mut e = i;
                    while e > s && data[e - 1] == 0 {
                        e -= 1;
                    }
                    if e > s {
                        out.push(&data[s..e]);
                    }
                }
                i += if data[i + 2] == 1 { 3 } else { 4 };
                start = Some(i);
            } else {
                i += 1;
            }
        }
        if let Some(s) = start {
            if s < data.len() {
                out.push(&data[s..]);
            }
        }
        return out;
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 4 <= data.len() {
        let len = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        i += 4;
        if len == 0 || i + len > data.len() {
            break;
        }
        out.push(&data[i..i + len]);
        i += len;
    }
    out
}
