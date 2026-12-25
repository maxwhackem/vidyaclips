//! DXGI Desktop Duplication capture.
//!
//! The reason this backend exists: Windows Graphics Capture draws a yellow
//! border around the captured display, and the API that hides it
//! (`IGraphicsCaptureSession3::SetIsBorderRequired`) only exists from build
//! 20348 onwards, plus needs a package capability. Desktop Duplication is the
//! documented, pre-WGC way to read the composed desktop and has no border at
//! all. It is what OBS's normal display capture uses.
//!
//! Like WGC this is a passive OS API: no injection, no hooks, nothing that
//! touches the game process, so it is anti-cheat safe. It also matches what
//! windowed-fullscreen games present to the desktop.
//!
//! Frames are copied into a private texture before the duplication surface is
//! released, so a desktop update can never overwrite pixels that are still
//! queued for the converter.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::LUID;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_INVALID_CALL, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC, IDXGIDevice, IDXGIFactory1, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::{HRESULT, IUnknown, Interface};

/// 100 ns ticks per second, matching Media Foundation timestamps.
const TICKS: i64 = 10_000_000;

/// `E_ACCESSDENIED` shows up when the secure desktop (UAC / lock screen) takes
/// over; it is temporary, so the buffer keeps running and skips those frames.
const E_ACCESSDENIED: HRESULT = HRESULT(0x8007_0005u32 as i32);

/// While the display is off or the session is locked, `DuplicateOutput` keeps
/// failing. Retrying once a second is enough to pick the desktop back up the
/// moment it becomes available again.
const REACQUIRE_INTERVAL: Duration = Duration::from_secs(1);

pub struct DesktopDuplication {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    monitor: HMONITOR,
    /// Kept alive for the lifetime of the duplication.
    _output: IDXGIOutput1,
    /// `None` while the previous interface is being replaced. DXGI allows a
    /// single duplication per output, so the old interface has to be *released*
    /// before a replacement can be created; keeping it alive here was why a
    /// display change used to end the recording.
    duplication: Option<IDXGIOutputDuplication>,
    /// Private copy of the last desktop frame, so `ReleaseFrame` is safe.
    copy: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    qpc_freq: i64,
    secure_desktop_logged: bool,
    /// True once a duplication loss has been logged and not yet followed by a
    /// healthy acquire (a released frame or a wait timeout). Keeps the log
    /// quiet if `DuplicateOutput` succeeds repeatedly during an outage while
    /// `AcquireNextFrame` keeps rejecting the new interface.
    outage_logged: bool,
    /// When the last re-acquire attempt ran, so failures retry at a sane rate.
    last_attempt: Option<Instant>,
    /// First failure of the current outage, kept so recovery can be logged once.
    last_error: Option<String>,
    /// True while the duplication is known-broken: invalidated by a display
    /// transition (mode switch, lock, exclusive fullscreen) and not yet proven
    /// live again. Only a real presented frame clears it — a wait timeout or a
    /// successful `DuplicateOutput` alone does not, because an exclusive-
    /// fullscreen app can accept the new interface while never showing up on
    /// the composed desktop. The worker uses this to tell "source down" apart
    /// from "screen is static": duplicates are fine for the latter, but for the
    /// former they would silently re-stamp an old picture with fresh timestamps.
    down: bool,
    /// True when a reopen failed with `DXGI_ERROR_DEVICE_REMOVED` (the GPU
    /// device instance was suspended, typically by an exclusive-fullscreen app
    /// taking the display). Rebuilding on the same device keeps failing with
    /// that code until the display comes back, so it is reported separately.
    device_removed: bool,
    /// When the last presented frame was copied. Diagnostic only.
    last_present_at: Option<Instant>,
}

impl DesktopDuplication {
    /// Start duplicating the output that shows `monitor`.
    pub fn open(device: &ID3D11Device, monitor: HMONITOR) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            let (adapter, output, width, height) = find_output(&factory, monitor)?;

            // Duplication only works when the device lives on the adapter that
            // drives the output. On a single-GPU machine this always matches;
            // on a laptop with a muxed iGPU it can legitimately refuse.
            let dxgi_device: IDXGIDevice = device.cast().context("IDXGIDevice")?;
            let device_adapter = dxgi_device.GetAdapter().context("device adapter")?;
            let device_luid: LUID = device_adapter.GetDesc()?.AdapterLuid;
            let output_luid = adapter.GetDesc()?.AdapterLuid;
            if device_luid.LowPart != output_luid.LowPart
                || device_luid.HighPart != output_luid.HighPart
            {
                bail!(
                    "the display is driven by a different GPU than the encoder; \
                     use the Windows Graphics Capture backend instead"
                );
            }

            let unknown: IUnknown = device.cast()?;
            let duplication = output
                .DuplicateOutput(&unknown)
                .context("DuplicateOutput")?;

            let mut freq = 0i64;
            let _ = QueryPerformanceFrequency(&mut freq);
            let context = device.GetImmediateContext().context("immediate context")?;

            Ok(Self {
                device: device.clone(),
                context,
                monitor,
                _output: output,
                duplication: Some(duplication),
                copy: None,
                width,
                height,
                qpc_freq: freq.max(1),
                secure_desktop_logged: false,
                outage_logged: false,
                last_attempt: None,
                last_error: None,
                down: false,
                device_removed: false,
                last_present_at: None,
            })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Whether the duplication is known-broken and no new desktop picture can
    /// be expected until a presented frame proves otherwise. Distinct from a
    /// healthy-but-static desktop, which simply times out.
    pub fn is_down(&self) -> bool {
        self.down
    }

    /// Whether reopening most recently failed because the GPU device instance
    /// was suspended (`DXGI_ERROR_DEVICE_REMOVED`).
    pub fn device_removed(&self) -> bool {
        self.device_removed
    }

    /// How long ago the last presented frame was copied, if any has been.
    pub fn last_present_age(&self) -> Option<Duration> {
        self.last_present_at.map(|t| t.elapsed())
    }

    /// Wait up to `timeout_ms` for the next desktop update. Returns the frame's
    /// timestamp in 100 ns units and a private copy of the pixels.
    ///
    /// A display change (screen off, lock screen, resolution switch, a game
    /// entering or leaving fullscreen) invalidates the duplication. That is a
    /// normal event, not a fatal error: the interface is released and rebuilt,
    /// and the buffer waits for the desktop to come back instead of stopping.
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<(i64, ID3D11Texture2D)>> {
        // Take ownership rather than cloning so only one COM reference to the
        // duplication exists. DXGI allows a single duplication per output, so a
        // live local clone across `self.reacquire` used to block the immediate
        // `DuplicateOutput` call.
        let Some(duplication) = self.duplication.take() else {
            return Ok(self.reacquire(timeout_ms));
        };

        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        let acquired = unsafe { duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) };
        if let Err(e) = acquired {
            drop(resource);
            let code = e.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                // No new frame, but the interface is intact. Deliberately do
                // NOT mark healthy here: after an invalidation this is exactly
                // what an exclusive-fullscreen app looks like (the rebuilt
                // interface is accepted, AcquireNextFrame just times out
                // forever), and calling it healthy used to leave the worker
                // duplicating the last frame indefinitely.
                self.duplication = Some(duplication);
                return Ok(None);
            }
            if needs_reacquire(code) {
                // Release the dead interface *before* creating its replacement.
                drop(duplication);
                self.invalidate("AcquireNextFrame", code);
                return Ok(self.reacquire(timeout_ms));
            }
            if code == E_ACCESSDENIED {
                self.duplication = Some(duplication);
                if !self.secure_desktop_logged {
                    self.secure_desktop_logged = true;
                    crate::config::log_line(
                        "capture: desktop is locked or a secure prompt is up; pausing frames",
                    );
                }
                return Ok(None);
            }
            self.duplication = Some(duplication);
            return Err(e).context("AcquireNextFrame");
        }

        let result = self.copy_frame(&info, resource.as_ref());
        // Drop the acquired desktop surface before returning the frame to DXGI.
        drop(resource);
        // ReleaseFrame must happen once per successful acquire, even if copying
        // failed. If ReleaseFrame itself reports the duplication is lost (or
        // out of sync), discard it immediately instead of letting the next
        // AcquireNextFrame fail with DXGI_ERROR_INVALID_CALL.
        let released = unsafe { duplication.ReleaseFrame() };
        if let Err(e) = released {
            drop(duplication);
            let code = e.code();
            if needs_reacquire(code) || code == E_ACCESSDENIED {
                self.invalidate("ReleaseFrame", code);
                return Ok(self.reacquire(timeout_ms));
            }
            self.copy = None;
            return Err(e).context("ReleaseFrame");
        }

        self.duplication = Some(duplication);
        // Only a copied, presented frame proves the source is live again.
        // Pointer-only updates (copy_frame -> None) and failed copies do not.
        if matches!(result, Ok(Some(_))) {
            self.last_present_at = Some(Instant::now());
            self.mark_healthy();
        }
        result
    }

    fn invalidate(&mut self, call: &str, code: HRESULT) {
        self.duplication = None;
        self.copy = None;
        self.down = true;
        if code == DXGI_ERROR_DEVICE_REMOVED {
            self.device_removed = true;
        }
        self.secure_desktop_logged = false;
        if !self.outage_logged {
            self.outage_logged = true;
            crate::config::log_line(&format!(
                "capture: desktop duplication invalidated ({call}: 0x{:08X} — screen off, lock, \
                 secure prompt, mode switch or fullscreen app); re-acquiring",
                code.0 as u32
            ));
        }
    }

    fn mark_healthy(&mut self) {
        self.down = false;
        self.device_removed = false;
        self.secure_desktop_logged = false;
        if self.outage_logged {
            self.outage_logged = false;
            if let Some(error) = self.last_error.take() {
                crate::config::log_line(&format!(
                    "capture: desktop duplication re-acquired (was: {error})"
                ));
            } else {
                crate::config::log_line(
                    "capture: desktop duplication re-acquired after a display change",
                );
            }
        }
    }

    /// Try to rebuild the duplication, at most once per [`REACQUIRE_INTERVAL`].
    /// Always returns `None`: while the desktop is unavailable no picture can
    /// be produced, so the caller pauses (see [`DesktopDuplication::is_down`])
    /// instead of stamping the last frame with fresh timestamps, and the next
    /// call retries.
    fn reacquire(&mut self, timeout_ms: u32) -> Option<(i64, ID3D11Texture2D)> {
        if let Some(delay) = retry_delay(self.last_attempt, timeout_ms) {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            return None;
        }
        self.last_attempt = Some(Instant::now());

        if let Err(e) = self.reopen() {
            // Log once per outage: a locked machine would otherwise fill
            // the log with one line per second.
            if self.last_error.is_none() {
                let text = format!("{e:#}");
                crate::config::log_line(&format!(
                    "capture: desktop duplication unavailable ({text}); retrying (the \
                     buffer is paused, not recording new pictures)"
                ));
                self.last_error = Some(text);
            }
        }
        None
    }

    fn copy_frame(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<&IDXGIResource>,
    ) -> Result<Option<(i64, ID3D11Texture2D)>> {
        let Some(resource) = resource else {
            return Ok(None);
        };
        // Pointer-only updates carry no new desktop image; the worker already
        // duplicates the newest frame on a timer, so dropping these is cheaper
        // than encoding an identical picture.
        if info.LastPresentTime <= 0 && info.AccumulatedFrames == 0 {
            return Ok(None);
        }

        let texture: ID3D11Texture2D = resource.cast().context("duplicated resource")?;
        self.ensure_copy(&texture)?;
        let copy = self
            .copy
            .as_ref()
            .expect("copy texture created above")
            .clone();
        unsafe {
            self.context.CopyResource(&copy, &texture);
        }

        let pts = if info.LastPresentTime > 0 {
            self.to_ticks(info.LastPresentTime)
        } else {
            now_ticks()
        };
        Ok(Some((pts, copy)))
    }

    /// Keep a private texture that matches the duplication surface. Its
    /// lifetime is independent of the frame the OS hands out.
    fn ensure_copy(&mut self, source: &ID3D11Texture2D) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        if let Some(copy) = &self.copy {
            let mut have = D3D11_TEXTURE2D_DESC::default();
            unsafe { copy.GetDesc(&mut have) };
            if have.Width == desc.Width
                && have.Height == desc.Height
                && have.Format == desc.Format
                && have.SampleDesc.Count == desc.SampleDesc.Count
            {
                return Ok(());
            }
        }
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = 0;
        desc.MiscFlags = 0;
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .context("create duplication copy texture")?;
        let texture = texture.context("CreateTexture2D returned no texture")?;
        self.copy = Some(texture);
        Ok(())
    }

    /// Re-create the duplication after a display mode change, lock screen or
    /// driver reset. The device and output handle stay valid in practice, but
    /// re-enumerating costs nothing and covers a monitor being re-attached.
    ///
    /// The old duplication and its private frame copy are dropped first: DXGI
    /// hands out one duplication per output, and `DuplicateOutput` fails with
    /// `E_INVALIDARG` ("output already duplicated") while the previous one is
    /// still referenced.
    fn reopen(&mut self) -> Result<()> {
        self.duplication = None;
        self.copy = None;
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            let (_adapter, output, width, height) = find_output(&factory, self.monitor)?;
            let unknown: IUnknown = self.device.cast()?;
            let duplication = match output.DuplicateOutput(&unknown) {
                Ok(d) => d,
                Err(e) => {
                    // DEVICE_REMOVED here means the device instance is
                    // suspended (exclusive fullscreen took the display).
                    // Remember it: the worker reports it, and rebuilding on
                    // this device will keep failing until the desktop returns.
                    if e.code() == DXGI_ERROR_DEVICE_REMOVED {
                        self.device_removed = true;
                    }
                    return Err(e).context("DuplicateOutput (reopen)");
                }
            };
            self._output = output;
            self.duplication = Some(duplication);
            self.width = width;
            self.height = height;
        }
        Ok(())
    }

    fn to_ticks(&self, qpc: i64) -> i64 {
        (qpc as u128 * TICKS as u128 / self.qpc_freq as u128) as i64
    }
}

/// Whether an error from `AcquireNextFrame` or `ReleaseFrame` means the current
/// duplication interface is gone or out of sync and should be recreated.
///
/// Alongside `ACCESS_LOST` and `SESSION_DISCONNECTED`, DXGI can return
/// `DXGI_ERROR_INVALID_CALL` (0x887A0001) on desktop transitions (such as UAC
/// or lock-screen switches) or when the previous frame was not cleanly released.
fn needs_reacquire(code: HRESULT) -> bool {
    code == DXGI_ERROR_ACCESS_LOST
        || code == DXGI_ERROR_SESSION_DISCONNECTED
        || code == DXGI_ERROR_INVALID_CALL
        || code == DXGI_ERROR_DEVICE_REMOVED
}

/// How long the caller should wait before the next re-acquire attempt.
/// `None` means "attempt now": either nothing has been tried yet, or the last
/// attempt is old enough. The wait never exceeds the capture timeout, so a
/// locked desktop is retried at a steady pace instead of spinning.
fn retry_delay(last_attempt: Option<Instant>, timeout_ms: u32) -> Option<Duration> {
    let at = last_attempt?;
    let since = at.elapsed();
    if since >= REACQUIRE_INTERVAL {
        return None;
    }
    Some((REACQUIRE_INTERVAL - since).min(Duration::from_millis(timeout_ms.max(1) as u64)))
}

/// Locate the adapter and output that display `monitor`.
fn find_output(
    factory: &IDXGIFactory1,
    monitor: HMONITOR,
) -> Result<(
    windows::Win32::Graphics::Dxgi::IDXGIAdapter1,
    IDXGIOutput1,
    u32,
    u32,
)> {
    unsafe {
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else {
                break;
            };
            for j in 0.. {
                let Ok(output) = adapter.EnumOutputs(j) else {
                    break;
                };
                let desc: DXGI_OUTPUT_DESC = output.GetDesc().context("IDXGIOutput::GetDesc")?;
                if desc.Monitor != monitor {
                    continue;
                }
                let RECT {
                    left,
                    top,
                    right,
                    bottom,
                } = desc.DesktopCoordinates;
                let width = (right - left).max(0) as u32;
                let height = (bottom - top).max(0) as u32;
                return Ok((adapter, output.cast()?, width, height));
            }
        }
    }
    bail!("no DXGI output is attached to the selected monitor")
}

fn now_ticks() -> i64 {
    let mut freq = 0i64;
    let mut qpc = 0i64;
    unsafe {
        if QueryPerformanceFrequency(&mut freq).is_err() || freq <= 0 {
            return 0;
        }
        if QueryPerformanceCounter(&mut qpc).is_err() {
            return 0;
        }
    }
    (qpc as u128 * TICKS as u128 / freq as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reacquire_is_throttled_to_one_attempt_per_interval() {
        // Nothing tried yet: go straight to the desktop.
        assert!(retry_delay(None, 20).is_none());

        // An attempt that just failed must not be repeated immediately, and the
        // pause may not exceed the caller's frame wait.
        let delay = retry_delay(Some(Instant::now()), 20).expect("throttled");
        assert!(!delay.is_zero());
        assert!(delay <= Duration::from_millis(20), "delay {delay:?}");

        // Once the interval has passed the desktop is probed again.
        let old = Instant::now() - REACQUIRE_INTERVAL - Duration::from_millis(1);
        assert!(retry_delay(Some(old), 20).is_none());
    }

    #[test]
    fn invalid_call_triggers_reacquire_alongside_access_lost() {
        assert!(needs_reacquire(DXGI_ERROR_ACCESS_LOST));
        assert!(needs_reacquire(DXGI_ERROR_SESSION_DISCONNECTED));
        assert!(needs_reacquire(DXGI_ERROR_INVALID_CALL));
        assert!(needs_reacquire(HRESULT(0x887A_0001u32 as i32)));
        // Exclusive fullscreen suspending the device must also drop the
        // interface, not leave the worker waiting on a dead one.
        assert!(needs_reacquire(DXGI_ERROR_DEVICE_REMOVED));
        assert!(needs_reacquire(HRESULT(0x887A_0005u32 as i32)));

        assert!(!needs_reacquire(DXGI_ERROR_WAIT_TIMEOUT));
        assert!(!needs_reacquire(E_ACCESSDENIED));
        assert!(!needs_reacquire(HRESULT(0)));
    }
}
