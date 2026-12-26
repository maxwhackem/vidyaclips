//! D3D11 device + GPU-side BGRA -> NV12 conversion.
//!
//! Windows' Video Processor MFT crashes on this machine, so we convert with a
//! two-pass pixel shader we control: pass 1 writes the luma plane, pass 2 writes
//! half-resolution chroma. BT.709 limited range, which is what game capture
//! should be for SDR footage.
//!
//! Source and encode sizes are independent: the capture surface is whatever the
//! monitor actually is (say 2560x1440) while the encoder always sees our target
//! (1920x1080). Linear sampling in the shader does the rescale for free, so no
//! separate scaling pass is needed.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::c_void;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};
use windows::core::{Interface, PCSTR};

const HLSL: &str = r#"
struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut vs_main(uint id : SV_VertexID) {
    VsOut o;
    float2 p = float2((id << 1) & 2, id & 2);
    o.uv = p;
    o.pos = float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
    return o;
}

Texture2D<float4> src : register(t0);
SamplerState smp : register(s0);

// BT.709 luma, limited (16..235)
float4 ps_y(VsOut i) : SV_Target {
    float3 rgb = src.SampleLevel(smp, i.uv, 0).rgb;
    float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    y = y * (219.0 / 255.0) + (16.0 / 255.0);
    return float4(y, 0, 0, 1);
}

// BT.709 chroma, limited (16..240), written into an R8G8 target
float4 ps_uv(VsOut i) : SV_Target {
    float3 rgb = src.SampleLevel(smp, i.uv, 0).rgb;
    float u = -0.11457 * rgb.r - 0.38543 * rgb.g + 0.5 * rgb.b;
    float v =  0.5 * rgb.r - 0.45415 * rgb.g - 0.04585 * rgb.b;
    u = u * (224.0 / 255.0) + 0.5;
    v = v * (224.0 / 255.0) + 0.5;
    return float4(u, v, 0, 1);
}
"#;

struct Nv12Target {
    texture: ID3D11Texture2D,
    y_rtv: ID3D11RenderTargetView,
    uv_rtv: ID3D11RenderTargetView,
}

struct Converter {
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
}

/// Owns the D3D11 device plus the texture pools used by the pipeline.
pub struct Gpu {
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub device_manager: IMFDXGIDeviceManager,
    pub reset_token: u32,
    src_w: u32,
    src_h: u32,
    enc_w: u32,
    enc_h: u32,
    conv: Converter,
    /// Captured BGRA frames, already bound as shader resources.
    bgra: Vec<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
    nv12: Vec<Nv12Target>,
}

impl Gpu {
    pub fn new(src_w: u32, src_h: u32, enc_w: u32, enc_h: u32) -> Result<Self> {
        unsafe {
            let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut ctx = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .context("D3D11CreateDevice")?;
            let device: ID3D11Device = device.unwrap();
            let ctx: ID3D11DeviceContext = ctx.unwrap();

            // Media Foundation drives the encoder from its own worker threads.
            let mt: ID3D11Multithread = device.cast()?;
            let _ = mt.SetMultithreadProtected(true);

            let mut reset_token = 0u32;
            let mut device_manager = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut device_manager)?;
            let device_manager = device_manager.unwrap();
            device_manager.ResetDevice(&device, reset_token)?;

            let conv = Converter::new(&device)?;

            let mut gpu = Self {
                device,
                ctx,
                device_manager,
                reset_token,
                src_w: 0,
                src_h: 0,
                enc_w: 0,
                enc_h: 0,
                conv,
                bgra: Vec::new(),
                nv12: Vec::new(),
            };
            gpu.configure_encode(enc_w, enc_h)?;
            gpu.configure_source(src_w, src_h)?;
            Ok(gpu)
        }
    }

    pub fn encode_size(&self) -> (u32, u32) {
        (self.enc_w, self.enc_h)
    }

    pub fn source_size(&self) -> (u32, u32) {
        (self.src_w, self.src_h)
    }

    /// Rebuild the capture-side texture pool. Called when the capture source
    /// changes size (resolution switch, different monitor).
    pub fn configure_source(&mut self, width: u32, height: u32) -> Result<()> {
        if self.src_w == width && self.src_h == height && !self.bgra.is_empty() {
            return Ok(());
        }
        unsafe {
            self.bgra.clear();
            self.src_w = width;
            self.src_h = height;

            for _ in 0..3 {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let tex: ID3D11Texture2D = tex.unwrap();
                let mut srv = None;
                self.device
                    .CreateShaderResourceView(&tex, None, Some(&mut srv))?;
                self.bgra.push((tex, srv.unwrap()));
            }
        }
        Ok(())
    }

    fn configure_encode(&mut self, width: u32, height: u32) -> Result<()> {
        if self.enc_w == width && self.enc_h == height && !self.nv12.is_empty() {
            return Ok(());
        }
        self.nv12.clear();
        self.enc_w = width;
        self.enc_h = height;
        // Eight converter targets, not three: sustained encode throughput is
        // capped at slots / encoder latency, and 3 slots at ~70 ms latency
        // measurably throttled 60 fps capture to ~43 fps recorded ("skipped"
        // frames). Eight absorbs normal MFT latency with headroom; the cost
        // is ~8 encode-sized NV12 textures of VRAM (~100 MB at 4K, ~37 MB at
        // 1440p).
        for _ in 0..8 {
            self.nv12
                .push(Nv12Target::new(&self.device, width, height)?);
        }
        Ok(())
    }

    pub fn bgra_count(&self) -> usize {
        self.bgra.len()
    }

    pub fn nv12_count(&self) -> usize {
        self.nv12.len()
    }

    pub fn bgra_texture(&self, idx: usize) -> &ID3D11Texture2D {
        &self.bgra[idx].0
    }

    pub fn copy_bgra(&self, dst_idx: usize, src: &ID3D11Texture2D) {
        unsafe {
            self.ctx.CopyResource(&self.bgra[dst_idx].0, src);
        }
    }

    /// Upload a CPU BGRA frame into one of the capture textures (synthetic mode).
    pub fn upload_bgra(&self, idx: usize, data: &[u8], row_pitch: u32) {
        unsafe {
            let bx = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: self.src_w,
                bottom: self.src_h,
                back: 1,
            };
            self.ctx.UpdateSubresource(
                &self.bgra[idx].0,
                0,
                Some(&bx),
                data.as_ptr() as *const c_void,
                row_pitch,
                row_pitch * self.src_h,
            );
        }
    }

    pub fn nv12_texture(&self, idx: usize) -> &ID3D11Texture2D {
        &self.nv12[idx].texture
    }

    /// GPU convert frame `bgra_idx` into NV12 target `nv12_idx`, rescaling from
    /// the source size to the encode size.
    pub fn convert(&self, bgra_idx: usize, nv12_idx: usize) {
        let (_, srv) = &self.bgra[bgra_idx];
        let target = &self.nv12[nv12_idx];
        let ctx = &self.ctx;
        unsafe {
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.RSSetState(&self.conv.raster);
            ctx.PSSetSamplers(0, Some(&[Some(self.conv.sampler.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            ctx.VSSetShader(&self.conv.vs, None);

            // luma plane
            ctx.OMSetRenderTargets(Some(&[Some(target.y_rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[viewport(self.enc_w, self.enc_h)]));
            ctx.PSSetShader(&self.conv.ps_y, None);
            ctx.Draw(3, 0);

            // chroma plane (half resolution)
            ctx.OMSetRenderTargets(Some(&[Some(target.uv_rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[viewport(self.enc_w / 2, self.enc_h / 2)]));
            ctx.PSSetShader(&self.conv.ps_uv, None);
            ctx.Draw(3, 0);

            // detach so the encoder can safely read the texture
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.Flush();
        }
    }

    /// Copy one captured BGRA frame to the CPU as tightly packed rows
    /// (`width * 4` bytes each). Used for screenshots; the GPU copy is a
    /// snapshot, so the pool texture is free to be reused straight afterwards.
    pub fn read_back_bgra(&self, idx: usize) -> Result<(u32, u32, Vec<u8>)> {
        unsafe {
            let src = &self.bgra[idx].0;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            src.GetDesc(&mut desc);
            let (w, h) = (desc.Width as usize, desc.Height as usize);
            let staging = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging_tex = None;
            self.device
                .CreateTexture2D(&staging, None, Some(&mut staging_tex))?;
            let staging_tex: ID3D11Texture2D = staging_tex.unwrap();
            self.ctx.CopyResource(&staging_tex, src);
            self.ctx.Flush();

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("Map staging BGRA")?;
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *const u8;

            let row_bytes = w * 4;
            let mut out = vec![0u8; row_bytes * h];
            for y in 0..h {
                let row = std::slice::from_raw_parts(base.add(y * pitch), row_bytes);
                out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(row);
            }
            self.ctx.Unmap(&staging_tex, 0);
            Ok((desc.Width, desc.Height, out))
        }
    }

    /// Copy a texture to the CPU as tightly packed NV12 (Y plane then UV
    /// plane). Used by tests to prove the BT.709 conversion without an encoder in
    /// the loop.
    pub fn read_back_nv12(&self, idx: usize) -> Result<Vec<u8>> {
        unsafe {
            let src = &self.nv12[idx].texture;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            src.GetDesc(&mut desc);
            let (w, h) = (desc.Width as usize, desc.Height as usize);
            let staging = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging_tex = None;
            self.device
                .CreateTexture2D(&staging, None, Some(&mut staging_tex))?;
            let staging_tex: ID3D11Texture2D = staging_tex.unwrap();
            self.ctx.CopyResource(&staging_tex, src);
            self.ctx.Flush();

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("Map staging NV12")?;
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *const u8;

            let mut out = vec![0u8; w * h * 3 / 2];
            for y in 0..h {
                let row = std::slice::from_raw_parts(base.add(y * pitch), w);
                out[y * w..(y + 1) * w].copy_from_slice(row);
            }
            let uv_start = w * h;
            for y in 0..h / 2 {
                let row = std::slice::from_raw_parts(base.add((h + y) * pitch), w);
                out[uv_start + y * w..uv_start + (y + 1) * w].copy_from_slice(row);
            }
            self.ctx.Unmap(&staging_tex, 0);
            Ok(out)
        }
    }
}

fn viewport(w: u32, h: u32) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: w as f32,
        Height: h as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }
}

impl Nv12Target {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let texture: ID3D11Texture2D = tex.unwrap();

            let y = plane_rtv(device, &texture, DXGI_FORMAT_R8_UNORM).context("Y plane RTV")?;
            let uv = plane_rtv(device, &texture, DXGI_FORMAT_R8G8_UNORM).context("UV plane RTV")?;

            Ok(Self {
                texture,
                y_rtv: y,
                uv_rtv: uv,
            })
        }
    }
}

/// Create a render-target view onto one plane of an NV12 texture. The plane is
/// selected by the view format: R8 -> luma, R8G8 -> chroma.
unsafe fn plane_rtv(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> Result<ID3D11RenderTargetView> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
        },
    };
    let mut rtv = None;
    device.CreateRenderTargetView(texture, Some(&desc), Some(&mut rtv))?;
    Ok(rtv.unwrap())
}

impl Converter {
    fn new(device: &ID3D11Device) -> Result<Self> {
        unsafe {
            let vs_blob = compile(HLSL, "vs_main", "vs_5_0")?;
            let ps_y_blob = compile(HLSL, "ps_y", "ps_5_0")?;
            let ps_uv_blob = compile(HLSL, "ps_uv", "ps_5_0")?;

            let mut vs = None;
            device.CreateVertexShader(&vs_blob, None, Some(&mut vs))?;
            let mut ps_y = None;
            device.CreatePixelShader(&ps_y_blob, None, Some(&mut ps_y))?;
            let mut ps_uv = None;
            device.CreatePixelShader(&ps_uv_blob, None, Some(&mut ps_uv))?;

            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: f32::MAX,
            };
            let mut sampler = None;
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler))?;

            let raster_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                FrontCounterClockwise: false.into(),
                DepthBias: 0,
                DepthBiasClamp: 0.0,
                SlopeScaledDepthBias: 0.0,
                DepthClipEnable: true.into(),
                ScissorEnable: false.into(),
                MultisampleEnable: false.into(),
                AntialiasedLineEnable: false.into(),
            };
            let mut raster = None;
            device.CreateRasterizerState(&raster_desc, Some(&mut raster))?;

            Ok(Self {
                vs: vs.unwrap(),
                ps_y: ps_y.unwrap(),
                ps_uv: ps_uv.unwrap(),
                sampler: sampler.unwrap(),
                raster: raster.unwrap(),
            })
        }
    }
}

fn compile(src: &str, entry: &str, target: &str) -> Result<Vec<u8>> {
    let entry_c = std::ffi::CString::new(entry)?;
    let target_c = std::ffi::CString::new(target)?;
    let mut blob = None;
    let mut errors = None;
    unsafe {
        D3DCompile(
            src.as_ptr() as *const c_void,
            src.len(),
            PCSTR::null(),
            None,
            None::<&ID3DInclude>,
            PCSTR(entry_c.as_ptr() as *const u8),
            PCSTR(target_c.as_ptr() as *const u8),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut blob,
            Some(&mut errors),
        )
        .map_err(|e| {
            let detail = errors
                .map(|b| blob_to_string(&b))
                .unwrap_or_else(|| "<no compiler output>".into());
            anyhow!("shader compile failed ({e}): {detail}")
        })?;
    }
    let blob = blob.ok_or_else(|| anyhow!("shader compiler returned no bytecode"))?;
    unsafe {
        let ptr = blob.GetBufferPointer() as *const u8;
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 {
            bail!("empty shader bytecode");
        }
        Ok(std::slice::from_raw_parts(ptr, len).to_vec())
    }
}

fn blob_to_string(blob: &ID3DBlob) -> String {
    unsafe {
        let ptr = blob.GetBufferPointer() as *const u8;
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 {
            return String::new();
        }
        let bytes = std::slice::from_raw_parts(ptr, len);
        String::from_utf8_lossy(bytes)
            .trim_end_matches('\0')
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mf::MfGuard;

    const W: u32 = 64;
    const H: u32 = 64;

    /// Solid BGRA frame (alpha ignored by the shader).
    fn solid(b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut v = Vec::with_capacity((W * H * 4) as usize);
        for _ in 0..(W * H) {
            v.extend_from_slice(&[b, g, r, 255]);
        }
        v
    }

    /// Average a block of the plane to shrug off any sampling rounding.
    fn mean(plane: &[u8]) -> i32 {
        let sum: u32 = plane.iter().map(|&v| v as u32).sum();
        (sum as f64 / plane.len() as f64).round() as i32
    }

    #[test]
    fn conversion_matches_bt709_limited_range() {
        let _mf = MfGuard::init().unwrap();
        let gpu = Gpu::new(W, H, W, H).unwrap();
        let pitch = W * 4;
        let uv_start = (W * H) as usize;

        // Black -> Y 16, neutral chroma 128.
        gpu.upload_bgra(0, &solid(0, 0, 0), pitch);
        gpu.convert(0, 0);
        let nv = gpu.read_back_nv12(0).unwrap();
        assert!(
            (mean(&nv[..32]) - 16).abs() <= 1,
            "black Y {}",
            mean(&nv[..32])
        );
        let uv = &nv[uv_start..];
        assert!((uv[0] as i32 - 128).abs() <= 2, "black U {}", uv[0]);
        assert!((uv[1] as i32 - 128).abs() <= 2, "black V {}", uv[1]);

        // White -> Y 235, neutral chroma.
        gpu.upload_bgra(0, &solid(255, 255, 255), pitch);
        gpu.convert(0, 0);
        let nv = gpu.read_back_nv12(0).unwrap();
        assert!(
            (mean(&nv[..32]) - 235).abs() <= 1,
            "white Y {}",
            mean(&nv[..32])
        );
        let uv = &nv[uv_start..];
        assert!((uv[0] as i32 - 128).abs() <= 2, "white U {}", uv[0]);
        assert!((uv[1] as i32 - 128).abs() <= 2, "white V {}", uv[1]);

        // Pure red: V above neutral, U below.
        gpu.upload_bgra(0, &solid(0, 0, 255), pitch);
        gpu.convert(0, 0);
        let nv = gpu.read_back_nv12(0).unwrap();
        let uv = &nv[uv_start..];
        assert!(uv[0] < 120, "red U {}", uv[0]);
        assert!(uv[1] > 136, "red V {}", uv[1]);

        // Pure blue: U above neutral, V below.
        gpu.upload_bgra(0, &solid(255, 0, 0), pitch);
        gpu.convert(0, 0);
        let nv = gpu.read_back_nv12(0).unwrap();
        let uv = &nv[uv_start..];
        assert!(uv[0] > 136, "blue U {}", uv[0]);
        assert!(uv[1] < 120, "blue V {}", uv[1]);
    }
}
