//! Monitor capture through Windows Graphics Capture (WGC).
//!
//! Chosen deliberately over injection or DXGI desktop duplication: WGC is a
//! documented, passive OS capture path. It never touches the game process, so it
//! cannot conflict with anti-cheat, and it hands us D3D11 textures directly on
//! our own device, so no pixels are copied through the CPU.
//!
//! Frames arrive on a free-threaded pool; a Win32 event is signalled for every
//! frame so the pipeline thread can block instead of spin.
//!
//! Exclusive-fullscreen games are out of scope by design (that would need hooks);
//! windowed/borderless games capture fine.

// The DXGI interop interface below mirrors the COM vtable exactly, including the
// `GetInterface` method name the OS looks up.
#![allow(non_snake_case)]

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::c_void;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::core::{BOOL, GUID, HRESULT, IInspectable, IUnknown, Interface};

/// `MONITORINFOF_PRIMARY` is not re-exported by the bindings we use.
const MONITORINFOF_PRIMARY: u32 = 1;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

// `IDirect3DDxgiInterfaceAccess` is a hand-written interop interface that the
// Windows metadata does not describe, so the `windows` crate cannot generate it.
// Without it there is no supported way to reach the D3D11 texture behind a
// capture surface.
windows::core::interface_decl! {
    unsafe trait IDirect3DDxgiInterfaceAccess(
        IDirect3DDxgiInterfaceAccess_Vtbl,
        IDirect3DDxgiInterfaceAccess_Impl
    ) : IUnknown = 0xa9b3d012_3df2_4ee3_b8d1_8695f457d3c1
    {
        unsafe fn GetInterface(
            &self,
            iid: *const GUID,
            result: *mut *mut c_void,
        ) -> HRESULT;
    }
}

fn surface_texture(surface: &IDirect3DSurface) -> Result<ID3D11Texture2D> {
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .context("capture surface is not DXGI-backed")?;
    let mut raw: *mut c_void = std::ptr::null_mut();
    unsafe {
        access
            .GetInterface(&ID3D11Texture2D::IID, &mut raw)
            .ok()
            .context("GetInterface(ID3D11Texture2D)")?;
        if raw.is_null() {
            bail!("capture surface returned a null texture");
        }
        Ok(ID3D11Texture2D::from_raw(raw))
    }
}

/// Whether this OS build exposes Windows Graphics Capture at all.
pub fn wgc_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// Which capture API to use. WGC draws a yellow border that Windows 10 cannot
/// disable; DXGI Desktop Duplication has no border and is the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// Desktop Duplication when possible, WGC otherwise.
    Auto,
    /// Windows Graphics Capture only.
    Wgc,
    /// Desktop Duplication only.
    DesktopDup,
}

impl Backend {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "wgc" => Some(Self::Wgc),
            "dup" | "desktop_dup" => Some(Self::DesktopDup),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Wgc => "wgc",
            Self::DesktopDup => "desktop_dup",
        }
    }
}

pub struct Frame {
    pub texture: ID3D11Texture2D,
    /// Media Foundation style 100 ns timestamp, from WGC's system-relative clock.
    pub pts: i64,
}

pub struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    /// Kept alive: the pool only holds a weak reference to the delegate.
    _handler: TypedEventHandler<Direct3D11CaptureFramePool, IInspectable>,
    event: HANDLE,
    size: (u32, u32),
}

impl Capture {
    /// Start capturing a monitor. The device must have been created with
    /// `D3D11_CREATE_DEVICE_BGRA_SUPPORT`, which `gpu::Gpu` does.
    pub fn monitor(
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        monitor: HMONITOR,
    ) -> Result<Self> {
        if !wgc_supported() {
            bail!("Windows Graphics Capture is not supported on this system");
        }
        unsafe {
            // WGC speaks the WinRT flavour of ID3D11Device.
            let dxgi: IDXGIDevice = device.cast().context("IDXGIDevice")?;
            let inspectable =
                CreateDirect3D11DeviceFromDXGIDevice(&dxgi).context("wrap D3D11 device")?;
            let rt_device: IDirect3DDevice = inspectable.cast().context("WinRT IDirect3DDevice")?;

            let interop: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .context("GraphicsCaptureItem activation factory")?;
            let item: GraphicsCaptureItem = interop
                .CreateForMonitor(monitor)
                .context("CreateForMonitor")?;
            let sz: SizeInt32 = item.Size()?;

            // Six-deep pool (not three): absorbs bursts where the record loop
            // is briefly busy converting/encoding, instead of the OS dropping
            // presented frames that we then never see.
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &rt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                6,
                sz,
            )
            .context("CreateFreeThreaded frame pool")?;
            let session = pool
                .CreateCaptureSession(&item)
                .context("CreateCaptureSession")?;
            let _ = session.SetIsCursorCaptureEnabled(false);
            // The border API arrived with Windows 11 (`IGraphicsCaptureSession3`);
            // on Windows 10 the cast fails and the yellow border stays.
            match session.SetIsBorderRequired(false) {
                Ok(()) => crate::config::log_line("capture: yellow border disabled"),
                Err(e) => crate::config::log_line(&format!(
                    "capture: border could not be disabled ({})",
                    e.code().0
                )),
            }

            let event = CreateEventW(None, false, false, None).context("CreateEventW")?;
            let handle = event.0 as isize;
            let handler =
                TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                    let _ = SetEvent(HANDLE(handle as *mut c_void));
                    Ok(())
                });
            pool.FrameArrived(&handler).context("FrameArrived")?;
            session.StartCapture().context("StartCapture")?;

            Ok(Self {
                pool,
                session,
                _handler: handler,
                event,
                size: (sz.Width.max(0) as u32, sz.Height.max(0) as u32),
            })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Block until a frame is available or the timeout elapses.
    pub fn wait(&self, timeout_ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.event, timeout_ms) == WAIT_OBJECT_0 }
    }

    /// Pull the next queued frame, if any. WGC only delivers on content change,
    /// so a static screen legitimately yields nothing.
    pub fn next_frame(&self) -> Result<Option<Frame>> {
        match self.pool.TryGetNextFrame() {
            Ok(frame) => {
                let pts = frame.SystemRelativeTime()?.duration;
                let surface: IDirect3DSurface = frame.Surface()?;
                let texture = surface_texture(&surface)?;
                let _ = frame.Close();
                Ok(Some(Frame { texture, pts }))
            }
            Err(_) => Ok(None),
        }
    }

    /// Drain every queued frame. The callback returns `false` to stop early.
    pub fn drain(&self, mut f: impl FnMut(Frame) -> Result<bool>) -> Result<usize> {
        let mut n = 0usize;
        while let Some(frame) = self.next_frame()? {
            n += 1;
            if !f(frame)? {
                break;
            }
        }
        Ok(n)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.session.Close();
            let _ = self.pool.Close();
            let _ = CloseHandle(self.event);
        }
    }
}

/// Capture source with a backend chosen at start time.
///
/// Both backends expose the same shape to the worker: block for a frame, then
/// drain whatever is queued. They only differ in how a frame is obtained.
pub struct Source {
    inner: Inner,
}

enum Inner {
    Wgc(Capture),
    Dup {
        dup: crate::dup::DesktopDuplication,
        /// Frame fetched by `wait` and handed out by the next `next_frame`.
        pending: Option<Frame>,
    },
}

impl Source {
    pub fn monitor(
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        monitor: HMONITOR,
        backend: Backend,
    ) -> Result<Self> {
        match backend {
            Backend::Wgc => Self::wgc(device, monitor),
            Backend::DesktopDup => Self::dup(device, monitor).context("DXGI desktop duplication"),
            Backend::Auto => match Self::dup(device, monitor) {
                Ok(source) => Ok(source),
                Err(e) => {
                    crate::config::log_line(&format!(
                        "capture: desktop duplication unavailable ({e:#}); \
                         falling back to Windows Graphics Capture"
                    ));
                    Self::wgc(device, monitor)
                }
            },
        }
    }

    fn wgc(
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        monitor: HMONITOR,
    ) -> Result<Self> {
        let cap = Capture::monitor(device, monitor).context("Windows Graphics Capture")?;
        Ok(Self {
            inner: Inner::Wgc(cap),
        })
    }

    fn dup(
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        monitor: HMONITOR,
    ) -> Result<Self> {
        let dup = crate::dup::DesktopDuplication::open(device, monitor)?;
        Ok(Self {
            inner: Inner::Dup { dup, pending: None },
        })
    }

    /// Human-readable backend name for logs and the tray tooltip.
    pub fn backend(&self) -> &'static str {
        match &self.inner {
            Inner::Wgc(_) => "Windows Graphics Capture",
            Inner::Dup { .. } => "desktop duplication",
        }
    }

    /// Whether the capture source is known-broken (desktop duplication
    /// invalidated and not yet proven live again by a presented frame), as
    /// opposed to healthy-but-static. WGC has no equivalent signal, so it
    /// always reports healthy here and the worker falls back to duplicating.
    pub fn capture_down(&self) -> bool {
        match &self.inner {
            Inner::Wgc(_) => false,
            Inner::Dup { dup, .. } => dup.is_down(),
        }
    }

    /// Whether the last duplication failure was the GPU device instance being
    /// suspended (`DXGI_ERROR_DEVICE_REMOVED`).
    pub fn device_removed(&self) -> bool {
        match &self.inner {
            Inner::Wgc(_) => false,
            Inner::Dup { dup, .. } => dup.device_removed(),
        }
    }

    /// Current frame size. Desktop Duplication can come back at a different
    /// resolution after a mode change, so this is asked every loop pass instead
    /// of being cached when the source was created.
    pub fn size(&self) -> (u32, u32) {
        match &self.inner {
            Inner::Wgc(cap) => cap.size(),
            Inner::Dup { dup, .. } => dup.size(),
        }
    }

    /// Block until a frame may be available.
    pub fn wait(&mut self, timeout_ms: u32) -> Result<bool> {
        match &mut self.inner {
            Inner::Wgc(cap) => Ok(cap.wait(timeout_ms)),
            Inner::Dup { dup, pending } => {
                if pending.is_some() {
                    return Ok(true);
                }
                if let Some((pts, texture)) = dup.acquire(timeout_ms)? {
                    *pending = Some(Frame { texture, pts });
                    return Ok(true);
                }
                Ok(false)
            }
        }
    }

    /// Pull the next queued frame, if any.
    pub fn next_frame(&mut self) -> Result<Option<Frame>> {
        match &mut self.inner {
            Inner::Wgc(cap) => cap.next_frame(),
            Inner::Dup { dup, pending } => {
                if let Some(frame) = pending.take() {
                    return Ok(Some(frame));
                }
                match dup.acquire(0)? {
                    Some((pts, texture)) => Ok(Some(Frame { texture, pts })),
                    None => Ok(None),
                }
            }
        }
    }

    /// Drain every queued frame. The callback returns `false` to stop early.
    pub fn drain(&mut self, mut f: impl FnMut(Frame) -> Result<bool>) -> Result<usize> {
        let mut n = 0usize;
        while let Some(frame) = self.next_frame()? {
            n += 1;
            if !f(frame)? {
                break;
            }
        }
        Ok(n)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MonitorInfo {
    pub handle: isize,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl MonitorInfo {
    pub fn hmonitor(&self) -> HMONITOR {
        HMONITOR(self.handle as *mut c_void)
    }

    pub fn label(&self) -> String {
        format!(
            "{}x{} at ({}, {}){}",
            self.width,
            self.height,
            self.left,
            self.top,
            if self.primary { " [primary]" } else { "" }
        )
    }
}

/// Enumerate attached monitors in the order the OS reports them. Index 0 is
/// usually the primary display, but use `primary` rather than assuming it.
pub fn monitors() -> Result<Vec<MonitorInfo>> {
    let mut list: Vec<MonitorInfo> = Vec::new();
    let data = LPARAM(&mut list as *mut Vec<MonitorInfo> as isize);
    unsafe {
        let ok = EnumDisplayMonitors(None, None, Some(enum_monitor), data);
        if ok == BOOL(0) && list.is_empty() {
            return Err(anyhow!("EnumDisplayMonitors returned no monitors"));
        }
    }
    Ok(list)
}

unsafe extern "system" fn enum_monitor(
    monitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let list = unsafe { &mut *(data.0 as *mut Vec<MonitorInfo>) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        list.push(MonitorInfo {
            handle: monitor.0 as isize,
            left: info.rcMonitor.left,
            top: info.rcMonitor.top,
            width: (info.rcMonitor.right - info.rcMonitor.left).max(0) as u32,
            height: (info.rcMonitor.bottom - info.rcMonitor.top).max(0) as u32,
            primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
        });
    }
    BOOL(1)
}

/// The primary display, which is where a fullscreen game usually lives.
pub fn primary_monitor() -> Result<MonitorInfo> {
    let all = monitors()?;
    all.iter()
        .find(|m| m.primary)
        .or_else(|| all.first())
        .copied()
        .ok_or_else(|| anyhow!("no monitors found"))
}

#[cfg(test)]
mod tests {
    use super::Backend;

    #[test]
    fn backend_names_round_trip() {
        for backend in [Backend::Auto, Backend::Wgc, Backend::DesktopDup] {
            assert_eq!(Backend::parse(backend.name()), Some(backend));
        }
        assert_eq!(Backend::parse("dup"), Some(Backend::DesktopDup));
        assert_eq!(Backend::parse(" WGC "), Some(Backend::Wgc));
        assert_eq!(Backend::parse("desktop"), None);
    }
}
