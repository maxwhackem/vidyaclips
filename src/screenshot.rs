//! Still screenshots: the replay buffer's newest frame, written as PNG or JPEG.
//!
//! The pixels come from the frame the buffer already holds (see
//! `Recorder::latest_frame_bgra`), so a screenshot never opens a second capture
//! session. Encoding goes through the Windows Imaging Component, which ships
//! with Windows, so no extra crates are needed. The worker hands the finished
//! pixels to a helper thread, so encoding never stalls capture.

use std::iter::once;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng,
    GUID_WICPixelFormat24bppBGR, IWICBitmapFrameEncode, IWICImagingFactory,
    WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::{IPropertyBag2, PROPBAG2};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, IStream};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_R4};
use windows::core::{GUID, Interface, PCWSTR, PWSTR};

/// `GENERIC_WRITE`, passed to `IWICStream::InitializeFromFilename`.
const GENERIC_WRITE: u32 = 0x4000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShotFormat {
    Png,
    /// JPEG with a quality from 1 to 100.
    Jpeg(u8),
}

impl ShotFormat {
    /// `"jpg"` selects JPEG. Anything else, including a hand-edited typo,
    /// falls back to PNG, which never loses detail.
    pub fn from_setting(text: &str, jpeg_quality: u8) -> Self {
        match text {
            "jpg" => Self::Jpeg(jpeg_quality.clamp(1, 100)),
            _ => Self::Png,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg(_) => "jpg",
        }
    }

    fn container(self) -> GUID {
        match self {
            Self::Png => GUID_ContainerFormatPng,
            Self::Jpeg(_) => GUID_ContainerFormatJpeg,
        }
    }
}

/// Encode `bgra` (tightly packed, `width * 4` bytes per row) to `path`.
///
/// The image is written beside the target and renamed into place once it is
/// whole, the same way clips are, so a half-written file never looks finished.
pub fn write(
    format: ShotFormat,
    path: &Path,
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("nothing to capture: the frame is empty");
    }
    let needed = width as usize * 4 * height as usize;
    if bgra.len() < needed {
        bail!("frame buffer is too small ({} < {needed} bytes)", bgra.len());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }

    let tmp = part_path(path);
    if let Err(e) = encode(format, &tmp, width, height, bgra) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("rename screenshot into place: {}", path.display()));
    }
    Ok(())
}

fn part_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// BGRA to BGR, dropping alpha. Both encoders take 24 bpp BGR, and a
/// screenshot has no transparency worth keeping.
fn to_bgr(width: u32, height: u32, bgra: &[u8]) -> Vec<u8> {
    let pixels = width as usize * height as usize;
    let mut out = Vec::with_capacity(pixels * 3);
    for px in bgra[..pixels * 4].chunks_exact(4) {
        out.extend_from_slice(&px[..3]);
    }
    out
}

fn encode(format: ShotFormat, target: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
    let bgr = to_bgr(width, height, bgra);
    let wide: Vec<u16> = target
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let container = format.container();

    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_ALL)
            .context("create the Windows Imaging factory")?;
        let stream = factory.CreateStream().context("create image stream")?;
        stream
            .InitializeFromFilename(PCWSTR(wide.as_ptr()), GENERIC_WRITE)
            .context("open the screenshot file")?;
        let istream: IStream = stream.cast().context("image stream as IStream")?;

        let encoder = factory
            .CreateEncoder(&container, std::ptr::null())
            .context("create image encoder")?;
        encoder
            .Initialize(&istream, WICBitmapEncoderNoCache)
            .context("initialize image encoder")?;

        let mut frame: Option<IWICBitmapFrameEncode> = None;
        let mut options: Option<IPropertyBag2> = None;
        encoder
            .CreateNewFrame(&mut frame, &mut options)
            .context("create image frame")?;
        if let ShotFormat::Jpeg(quality) = format {
            if let Some(bag) = options.as_ref() {
                set_jpeg_quality(bag, quality).context("set JPEG quality")?;
            }
        }
        let frame = frame.context("image encoder returned no frame")?;
        frame
            .Initialize(options.as_ref())
            .context("initialize image frame")?;
        frame.SetSize(width, height).context("set image size")?;
        let mut pixel_format = GUID_WICPixelFormat24bppBGR;
        frame
            .SetPixelFormat(&mut pixel_format)
            .context("set pixel format")?;
        frame
            .WritePixels(height, width * 3, &bgr)
            .context("write pixels")?;
        frame.Commit().context("commit image frame")?;
        encoder.Commit().context("commit image")?;
    }
    Ok(())
}

/// Set the JPEG encoder's `ImageQuality` option. WIC takes it as a float in
/// 0.0..=1.0, and it has to be set before the frame is initialized.
unsafe fn set_jpeg_quality(bag: &IPropertyBag2, quality: u8) -> windows::core::Result<()> {
    let mut name: Vec<u16> = "ImageQuality".encode_utf16().chain(once(0)).collect();
    let option = PROPBAG2 {
        dwType: 1, // PROPBAG2_TYPE_DATA
        vt: VT_R4,
        cfType: 0,
        dwHint: 0,
        pstrName: PWSTR(name.as_mut_ptr()),
        clsid: GUID::default(),
    };
    let value = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_R4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    fltVal: quality as f32 / 100.0,
                },
            }),
        },
    };
    bag.Write(1, &option, &value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_is_packed_to_bgr_without_alpha() {
        // Two pixels: blue, then green with alpha 0 (what DXGI can hand back).
        let bgra = [255, 0, 0, 255, 0, 255, 0, 0];
        assert_eq!(to_bgr(2, 1, &bgra), vec![255, 0, 0, 0, 255, 0]);
    }

    #[test]
    fn unknown_format_falls_back_to_png() {
        assert_eq!(ShotFormat::from_setting("jpg", 90), ShotFormat::Jpeg(90));
        assert_eq!(ShotFormat::from_setting("png", 90), ShotFormat::Png);
        assert_eq!(ShotFormat::from_setting("bmp", 90), ShotFormat::Png);
        assert_eq!(ShotFormat::from_setting("jpg", 0), ShotFormat::Jpeg(1));
        assert_eq!(ShotFormat::Jpeg(90).extension(), "jpg");
    }
}
