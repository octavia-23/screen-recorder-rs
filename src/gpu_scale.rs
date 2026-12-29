//! D3D11 GPU scaler for the recorder's scaled presets (BGRA8 -> BGRA8, Catmull-Rom bicubic).
//!
//! Self-contained module: depends only on the `windows` crate (`windows::...`), no other crates.
//!
//! Pipeline
//! --------
//! Two-pass separable Catmull-Rom bicubic, rendered with a fullscreen triangle (no vertex buffer):
//!
//! ```text
//!   src (src_w x src_h, SRV)  --[H pass]-->  temp (dst_w x src_h, RTV)  --[V pass]-->  dst (dst_w x dst_h, RTV)
//! ```
//!
//! * Upscale (`dst >= src` on both axes): 4-tap Catmull-Rom per axis (weights computed in the
//!   pixel shader, taps fetched with `Texture2D.Load` + clamped integer coordinates, out-of-range
//!   taps dropped and the remaining weights renormalised exactly like `fast_image_resize`'s
//!   `ResizeAlg::Convolution(CatmullRom)`).
//! * Downscale (or mixed axes): adaptive Catmull-Rom, kernel support widened by the downscale
//!   ratio (`filter_scale = max(1, src/dst)`), matching `fast_image_resize`'s adaptive convolution
//!   (e.g. 1920x1080 -> 1280x720 uses 7 taps/axis, 1920x1080 -> 854x480 uses 11 taps/axis).
//! * `dst == src` dimensions: plain `CopyResource`.
//!
//! Properties
//! ----------
//! * Zero CPU copies: the source is sampled directly through an SRV (so a WGC frame texture that
//!   has `D3D11_BIND_SHADER_RESOURCE` is consumed in place; if a texture lacks that bind flag the
//!   caller does one GPU `CopyResource` into an owned SRV texture - still zero CPU copies).
//! * Colors are passed through untouched: no gamma / color-space / YUV conversion, no premultiply.
//!   BGRA8 UNORM in -> BGRA8 UNORM out (RGBA8 UNORM is also accepted for both src and dst).
//! * Alpha is treated as opaque: input alpha is ignored, output alpha is always 255.
//! * Orientation is preserved: source top-left maps to destination top-left (no flip).
//! * The destination texture only needs `D3D11_USAGE_DEFAULT` + `D3D11_BIND_RENDER_TARGET`
//!   (add `D3D11_BIND_SHADER_RESOURCE` if it is also wrapped for MediaStreamSample / read back
//!   through views). It can be wrapped with `CreateDirect3D11SurfaceFromDXGISurface` (see
//!   [`wrap_surface`]) for `MediaStreamSample::CreateFromDirect3D11Surface`.
//!
//! Threading / lifetime
//! --------------------
//! * `scale()` uses the `ID3D11DeviceContext` passed to [`GpuScaler::new`]; call it from the one
//!   thread that owns that immediate context (in the recorder: the capture thread inside
//!   `on_frame_arrived`). It is not internally synchronised.
//! * `scale()` is synchronous on the GPU timeline (it only records commands; the caller's next
//!   GPU work on the same context is ordered after it). No `Flush`, no `Map`, no wait.
//! * `scale()` leaves the context's IA/VS/PS/RS/OM state set to its own pipeline state and unbinds
//!   the render target / shader resource slots it used before returning. It does not touch blend
//!   or depth-stencil *objects* other than binding the defaults (`None`).
//! * The scaler keeps strong references to the source/destination textures it has seen (a small
//!   view cache, 8 entries each) so per-frame view creation is avoided; pooled recorder textures
//!   are long-lived so this does not extend their life in practice.

use std::ffi::CString;
use std::fmt;

use windows::core::{Interface, PCSTR};
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob, ID3DInclude,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_USAGE_STAGING, D3D11_VIEWPORT,
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface;

/// Maximum texture dimension accepted by D3D11 feature level 11.
const MAX_DIMENSION: u32 = 16384;
/// Number of cached (texture, view) pairs for source SRVs (destination RTVs are never cached).
const VIEW_CACHE_CAP: usize = 4;

/// Format of the intermediate (horizontal pass) render target.
///
/// `R16G16B16A16_FLOAT` (8 bytes/pixel) is required for exact Catmull-Rom quality: the filter
/// has negative lobes, so the horizontal pass legitimately overshoots outside [0, 1] at
/// high-contrast edges (up to roughly -0.125..1.125). A UNORM intermediate clamps that
/// overshoot (up to ~21 LSB error in the final image), and `R11G11B10_FLOAT` only has 6-bit
/// mantissas (up to 6 LSB error, even flat colors drift by up to 3 LSB). With RGBA16F the
/// output matches the exact f64 Catmull-Rom filter within 1 LSB on every preset.
/// Cost: 33 MB at 3840x1080 (see report timings: 0.25 ms/frame at 4K on RTX 4050).
const TEMP_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16G16B16A16_FLOAT;

/// Errors returned by [`GpuScaler`].
#[derive(Debug, Clone)]
pub enum GpuScaleError {
    /// A D3D11 call failed.
    Windows(windows::core::Error),
    /// Width/height was zero or exceeded the D3D11 limit.
    InvalidSize {
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    },
    /// Source or destination texture format is not a supported 8-bit UNORM format.
    UnsupportedFormat {
        texture: &'static str,
        format: DXGI_FORMAT,
    },
    /// Texture dimensions (or usage) do not match what the scaler was created for.
    DimensionMismatch {
        texture: &'static str,
        expected_w: u32,
        expected_h: u32,
        actual_w: u32,
        actual_h: u32,
    },
    /// A texture is not usable as a shader resource / render target (e.g. staging usage).
    UnusableUsage {
        texture: &'static str,
        usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE,
        bind_flags: u32,
    },
    /// HLSL compilation failed (message from D3DCompile).
    ShaderCompile(String),
    /// D3D11 returned success but no object.
    NullObject(&'static str),
}

impl fmt::Display for GpuScaleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Windows(e) => write!(f, "D3D11 error: {e}"),
            Self::InvalidSize {
                src_w,
                src_h,
                dst_w,
                dst_h,
            } => write!(
                f,
                "invalid scaler size: {src_w}x{src_h} -> {dst_w}x{dst_h} (must be 1..={MAX_DIMENSION})"
            ),
            Self::UnsupportedFormat { texture, format } => write!(
                f,
                "{texture} texture format {format:?} is not supported (expected B8G8R8A8_UNORM or R8G8B8A8_UNORM)"
            ),
            Self::DimensionMismatch {
                texture,
                expected_w,
                expected_h,
                actual_w,
                actual_h,
            } => write!(
                f,
                "{texture} texture is {actual_w}x{actual_h}, scaler was created for {expected_w}x{expected_h}"
            ),
            Self::UnusableUsage {
                texture,
                usage,
                bind_flags,
            } => write!(
                f,
                "{texture} texture usage {usage:?} / bind flags 0x{bind_flags:x} cannot be used by the GPU scaler"
            ),
            Self::ShaderCompile(msg) => write!(f, "shader compilation failed: {msg}"),
            Self::NullObject(what) => write!(f, "D3D11 returned no {what}"),
        }
    }
}

impl std::error::Error for GpuScaleError {}

impl From<windows::core::Error> for GpuScaleError {
    fn from(e: windows::core::Error) -> Self {
        Self::Windows(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// dst == src: plain CopyResource.
    Copy,
    /// Both axes upscale: 4-tap separable Catmull-Rom.
    TwoPass4,
    /// At least one axis downscales: adaptive separable Catmull-Rom with `max_taps` taps/axis.
    TwoPassAdaptive { max_taps: u32 },
}

struct TempTarget {
    _texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    srv: ID3D11ShaderResourceView,
}

/// GPU BGRA8 -> BGRA8 Catmull-Rom scaler bound to fixed source/destination dimensions.
pub struct GpuScaler {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    mode: Mode,
    scale_x: f32,
    scale_y: f32,
    vs: Option<ID3D11VertexShader>,
    ps_h: Option<ID3D11PixelShader>,
    ps_v: Option<ID3D11PixelShader>,
    rs: Option<ID3D11RasterizerState>,
    cb: Option<ID3D11Buffer>,
    temp: Option<TempTarget>,
    src_views: Vec<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
}

impl GpuScaler {
    /// Creates a scaler for `src_w x src_h` -> `dst_w x dst_h`.
    ///
    /// Compiles the shaders once (~10-30 ms); call it when a recording starts or the preset
    /// changes, never per frame. `device`/`context` must be the D3D11 device/context the capture
    /// textures live on (for the recorder: the device created by `windows-capture`'s
    /// `d3d11::create_d3d_device()` and the context of the capture thread).
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Self, GpuScaleError> {
        if src_w == 0
            || src_h == 0
            || dst_w == 0
            || dst_h == 0
            || src_w > MAX_DIMENSION
            || src_h > MAX_DIMENSION
            || dst_w > MAX_DIMENSION
            || dst_h > MAX_DIMENSION
        {
            return Err(GpuScaleError::InvalidSize {
                src_w,
                src_h,
                dst_w,
                dst_h,
            });
        }

        let scale_x = src_w as f32 / dst_w as f32;
        let scale_y = src_h as f32 / dst_h as f32;

        let mut scaler = Self {
            device: device.clone(),
            context: context.clone(),
            src_w,
            src_h,
            dst_w,
            dst_h,
            mode: Mode::Copy,
            scale_x,
            scale_y,
            vs: None,
            ps_h: None,
            ps_v: None,
            rs: None,
            cb: None,
            temp: None,
            src_views: Vec::with_capacity(VIEW_CACHE_CAP),
        };

        if src_w == dst_w && src_h == dst_h {
            return Ok(scaler);
        }

        let mode = if scale_x <= 1.0 && scale_y <= 1.0 {
            Mode::TwoPass4
        } else {
            let filter_scale = scale_x.max(1.0).max(scale_y.max(1.0));
            // fast_image_resize: radius = 2 * filter_scale, window = 2 * ceil(radius) + 1.
            // Add +2 headroom so 1-ULP rounding of `2.0 / invFS` in HLSL cannot clip the last tap.
            let max_taps = 2 * (2.0 * filter_scale).ceil() as u32 + 3;
            Mode::TwoPassAdaptive { max_taps }
        };
        scaler.mode = mode;

        let source = format!(
            "#define MAX_TAPS {}\n{}",
            match mode {
                Mode::TwoPassAdaptive { max_taps } => max_taps,
                _ => 5,
            },
            HLSL
        );

        let vs_code = compile(&source, "VSMain", "vs_5_0")?;
        let ps_h_code = compile(
            &source,
            match mode {
                Mode::TwoPass4 => "PSH4",
                _ => "PSDownH",
            },
            "ps_5_0",
        )?;
        let ps_v_code = compile(
            &source,
            match mode {
                Mode::TwoPass4 => "PSV4",
                _ => "PSDownV",
            },
            "ps_5_0",
        )?;

        unsafe {
            let mut vs = None;
            device.CreateVertexShader(&vs_code, None, Some(&mut vs))?;
            scaler.vs = Some(vs.ok_or(GpuScaleError::NullObject("vertex shader"))?);

            let mut ps_h = None;
            device.CreatePixelShader(&ps_h_code, None, Some(&mut ps_h))?;
            scaler.ps_h = Some(ps_h.ok_or(GpuScaleError::NullObject("pixel shader"))?);

            let mut ps_v = None;
            device.CreatePixelShader(&ps_v_code, None, Some(&mut ps_v))?;
            scaler.ps_v = Some(ps_v.ok_or(GpuScaleError::NullObject("pixel shader"))?);

            let rs_desc = D3D11_RASTERIZER_DESC {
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
            let mut rs = None;
            device.CreateRasterizerState(&rs_desc, Some(&mut rs))?;
            scaler.rs = Some(rs.ok_or(GpuScaleError::NullObject("rasterizer state"))?);

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cb = None;
            device.CreateBuffer(&cb_desc, None, Some(&mut cb))?;
            scaler.cb = Some(cb.ok_or(GpuScaleError::NullObject("constant buffer"))?);

            let temp_desc = D3D11_TEXTURE2D_DESC {
                Width: dst_w,
                Height: src_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: TEMP_FORMAT,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut temp_tex = None;
            device.CreateTexture2D(&temp_desc, None, Some(&mut temp_tex))?;
            let temp_tex = temp_tex.ok_or(GpuScaleError::NullObject("intermediate texture"))?;
            let mut temp_rtv = None;
            device.CreateRenderTargetView(&temp_tex, None, Some(&mut temp_rtv))?;
            let temp_rtv = temp_rtv.ok_or(GpuScaleError::NullObject("intermediate RTV"))?;
            let mut temp_srv = None;
            device.CreateShaderResourceView(&temp_tex, None, Some(&mut temp_srv))?;
            let temp_srv = temp_srv.ok_or(GpuScaleError::NullObject("intermediate SRV"))?;
            scaler.temp = Some(TempTarget {
                _texture: temp_tex,
                rtv: temp_rtv,
                srv: temp_srv,
            });
        }

        Ok(scaler)
    }

    /// Source dimensions the scaler was created for.
    #[inline]
    pub fn src_size(&self) -> (u32, u32) {
        (self.src_w, self.src_h)
    }

    /// Destination dimensions the scaler was created for.
    #[inline]
    pub fn dst_size(&self) -> (u32, u32) {
        (self.dst_w, self.dst_h)
    }


    /// Scales `src` into `dst` on the GPU (no CPU copies, no readback, no flush).
    ///
    /// * `src`: BGRA8 (or RGBA8) texture of size `src_w x src_h` created on the scaler's device,
    ///   with `D3D11_BIND_SHADER_RESOURCE` (WGC frame textures can be passed directly when they
    ///   have that bind flag).
    /// * `dst`: BGRA8 (or RGBA8) texture of size `dst_w x dst_h`, `D3D11_USAGE_DEFAULT`, with
    ///   `D3D11_BIND_RENDER_TARGET`.
    ///
    /// Only records commands on the context; the result is ready for any later GPU work on the
    /// same context (e.g. the encoder sampling the surface) without a CPU wait.
    pub fn scale(
        &mut self,
        src: &ID3D11Texture2D,
        dst: &ID3D11Texture2D,
    ) -> Result<(), GpuScaleError> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        let mut dst_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src.GetDesc(&mut src_desc);
            dst.GetDesc(&mut dst_desc);
        }

        validate_texture("source", &src_desc, self.src_w, self.src_h, true)?;
        validate_texture("destination", &dst_desc, self.dst_w, self.dst_h, false)?;

        if src == dst {
            return Ok(());
        }

        if self.mode == Mode::Copy {
            unsafe { self.context.CopyResource(dst, src) };
            return Ok(());
        }

        let src_srv = self.src_srv(src)?;
        // The destination RTV is created per call and dropped before returning: a cached RTV
        // would hold a COM reference on the (pooled) destination texture, keeping the surface
        // pool's reference probe from ever seeing the slot as free again.
        let mut dst_rtv = None;
        unsafe { self.device.CreateRenderTargetView(dst, None, Some(&mut dst_rtv))? };
        let dst_rtv = dst_rtv.ok_or(GpuScaleError::NullObject("destination RTV"))?;
        let temp = self.temp.as_ref().expect("temp target in non-copy mode");
        let vs = self.vs.as_ref().expect("vs");
        let ps_h = self.ps_h.as_ref().expect("ps_h");
        let ps_v = self.ps_v.as_ref().expect("ps_v");
        let rs = self.rs.as_ref().expect("rs");
        let cb = self.cb.as_ref().expect("cb");

        let ctx = &self.context;
        let vp_h = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.dst_w as f32,
            Height: self.src_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let vp_v = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.dst_w as f32,
            Height: self.dst_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        let params_h;
        let params_v;
        match self.mode {
            Mode::TwoPass4 => {
                params_h = [self.scale_x, self.scale_y, self.src_w as f32, self.src_h as f32];
                params_v = params_h;
            }
            Mode::TwoPassAdaptive { .. } => {
                let fs_x = self.scale_x.max(1.0);
                let fs_y = self.scale_y.max(1.0);
                params_h = [self.scale_x, 1.0 / fs_x, self.src_w as f32, self.dst_w as f32];
                params_v = [self.scale_y, 1.0 / fs_y, self.src_h as f32, self.dst_h as f32];
            }
            Mode::Copy => unreachable!(),
        }

        unsafe {
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(vs, None);
            ctx.RSSetState(rs);
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.OMSetDepthStencilState(None, 0);

            // Pass 1: horizontal -> temp
            write_params(ctx, cb, &params_h)?;
            ctx.RSSetViewports(Some(&[vp_h]));
            ctx.OMSetRenderTargets(
                Some(&[Some(temp.rtv.clone())]),
                None::<&windows::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
            );
            ctx.PSSetShader(ps_h, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(src_srv)]));
            ctx.Draw(3, 0);

            // Pass 2: vertical -> dst
            write_params(ctx, cb, &params_v)?;
            ctx.RSSetViewports(Some(&[vp_v]));
            ctx.OMSetRenderTargets(
                Some(&[Some(dst_rtv.clone())]),
                None::<&windows::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
            );
            ctx.PSSetShader(ps_v, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(temp.srv.clone())]));
            ctx.Draw(3, 0);

            // Unbind outputs/inputs so the caller can immediately use `dst` as an SRV / wrap it as
            // a Direct3D surface without debug-layer hazards.
            ctx.OMSetRenderTargets(
                None,
                None::<&windows::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
            );
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.PSSetConstantBuffers(0, Some(&[None]));
        }
        // Release the per-call RTV now that it is unbound from the pipeline.
        drop(dst_rtv);

        Ok(())
    }

    fn src_srv(&mut self, src: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView, GpuScaleError> {
        if let Some((_, srv)) = self.src_views.iter().find(|(t, _)| t == src) {
            return Ok(srv.clone());
        }
        let mut srv = None;
        unsafe { self.device.CreateShaderResourceView(src, None, Some(&mut srv))? };
        let srv = srv.ok_or(GpuScaleError::NullObject("source SRV"))?;
        if self.src_views.len() >= VIEW_CACHE_CAP {
            self.src_views.remove(0);
        }
        self.src_views.push((src.clone(), srv.clone()));
        Ok(srv)
    }
}

/// Wraps a D3D11 texture (e.g. the scaler's destination) as a WinRT `IDirect3DSurface` suitable
/// for `MediaStreamSample::CreateFromDirect3D11Surface`.
///
/// The texture should be created with `D3D11_USAGE_DEFAULT` and
/// `D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE` (the recorder's existing DirectX
/// sample texture descriptor). The returned surface keeps the texture alive.
#[allow(dead_code)]
pub fn wrap_surface(texture: &ID3D11Texture2D) -> Result<IDirect3DSurface, GpuScaleError> {
    let dxgi_surface: IDXGISurface = texture.cast()?;
    let inspectable = unsafe { CreateDirect3D11SurfaceFromDXGISurface(&dxgi_surface)? };
    let surface: IDirect3DSurface = inspectable.cast()?;
    Ok(surface)
}

fn validate_texture(
    which: &'static str,
    desc: &D3D11_TEXTURE2D_DESC,
    expected_w: u32,
    expected_h: u32,
    is_source: bool,
) -> Result<(), GpuScaleError> {
    if desc.Width != expected_w || desc.Height != expected_h {
        return Err(GpuScaleError::DimensionMismatch {
            texture: which,
            expected_w,
            expected_h,
            actual_w: desc.Width,
            actual_h: desc.Height,
        });
    }
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM && desc.Format != DXGI_FORMAT_R8G8B8A8_UNORM {
        return Err(GpuScaleError::UnsupportedFormat {
            texture: which,
            format: desc.Format,
        });
    }
    let required = if is_source {
        D3D11_BIND_SHADER_RESOURCE.0 as u32
    } else {
        D3D11_BIND_RENDER_TARGET.0 as u32
    };
    if desc.Usage == D3D11_USAGE_STAGING || (desc.BindFlags & required) == 0 {
        return Err(GpuScaleError::UnusableUsage {
            texture: which,
            usage: desc.Usage,
            bind_flags: desc.BindFlags,
        });
    }
    Ok(())
}

unsafe fn write_params(
    ctx: &ID3D11DeviceContext,
    cb: &ID3D11Buffer,
    params: &[f32; 4],
) -> Result<(), GpuScaleError> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        ctx.Map(cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
        std::ptr::copy_nonoverlapping(
            params.as_ptr() as *const u8,
            mapped.pData as *mut u8,
            std::mem::size_of::<[f32; 4]>(),
        );
        ctx.Unmap(cb, 0);
    }
    Ok(())
}

fn compile(source: &str, entry: &str, target: &str) -> Result<Vec<u8>, GpuScaleError> {
    let entry_c = CString::new(entry).unwrap();
    let target_c = CString::new(target).unwrap();
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let result = unsafe {
        D3DCompile(
            source.as_ptr() as *const core::ffi::c_void,
            source.len(),
            PCSTR::null(),
            None,
            None::<&ID3DInclude>,
            PCSTR::from_raw(entry_c.as_ptr() as *const u8),
            PCSTR::from_raw(target_c.as_ptr() as *const u8),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors as *mut _),
        )
    };
    if let Err(e) = result {
        let msg = errors
            .map(|blob| unsafe {
                let ptr = blob.GetBufferPointer() as *const u8;
                let len = blob.GetBufferSize();
                String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
            })
            .unwrap_or_else(|| e.to_string());
        return Err(GpuScaleError::ShaderCompile(format!("{entry}: {msg}")));
    }
    let blob = code.ok_or(GpuScaleError::ShaderCompile(format!(
        "{entry}: D3DCompile produced no bytecode"
    )))?;
    Ok(unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
            .to_vec()
    })
}

const HLSL: &str = r#"
cbuffer Params : register(b0) {
    float4 params0;
};

Texture2D<float4> Src : register(t0);

float4 VSMain(uint vid : SV_VertexID) : SV_Position {
    float2 uv = float2((vid << 1) & 2, vid & 2);
    return float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
}

void cr_weights(float t, out float w0, out float w1, out float w2, out float w3) {
    float t2 = t * t;
    float t3 = t2 * t;
    w0 = -0.5 * t3 + t2 - 0.5 * t;
    w1 =  1.5 * t3 - 2.5 * t2 + 1.0;
    w2 = -1.5 * t3 + 2.0 * t2 + 0.5 * t;
    w3 =  0.5 * t3 - 0.5 * t2;
}

float cr_kernel(float x) {
    x = abs(x);
    float x2 = x * x;
    if (x < 1.0) return (1.5 * x - 2.5) * x2 + 1.0;
    if (x < 2.0) return ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0;
    return 0.0;
}

// Upscale horizontal pass (4-tap Catmull-Rom): src (W x H) -> temp (dstW x H).
// params0 = (scale_x, scale_y, src_w, src_h)
float4 PSH4(float4 pos : SV_Position) : SV_Target {
    float p = pos.x * params0.x - 0.5;
    float i0 = floor(p);
    float t = p - i0;
    float w0, w1, w2, w3;
    cr_weights(t, w0, w1, w2, w3);
    int x0 = (int)i0;
    int inW = (int)params0.z;
    int y = (int)pos.y;
    float e0 = ((x0 - 1) >= 0 && (x0 - 1) < inW) ? w0 : 0.0;
    float e1 = (x0 >= 0 && x0 < inW) ? w1 : 0.0;
    float e2 = ((x0 + 1) >= 0 && (x0 + 1) < inW) ? w2 : 0.0;
    float e3 = ((x0 + 2) >= 0 && (x0 + 2) < inW) ? w3 : 0.0;
    float wsum = e0 + e1 + e2 + e3;
    float inv = (wsum != 0.0) ? 1.0 / wsum : 0.0;
    float3 c = e0 * Src.Load(int3(clamp(x0 - 1, 0, inW - 1), y, 0)).rgb
             + e1 * Src.Load(int3(clamp(x0,     0, inW - 1), y, 0)).rgb
             + e2 * Src.Load(int3(clamp(x0 + 1, 0, inW - 1), y, 0)).rgb
             + e3 * Src.Load(int3(clamp(x0 + 2, 0, inW - 1), y, 0)).rgb;
    return float4(c * inv, 1.0);
}

// Upscale vertical pass (4-tap Catmull-Rom): temp (dstW x H) -> dst (dstW x dstH).
// params0 = (scale_x, scale_y, src_w, src_h)
float4 PSV4(float4 pos : SV_Position) : SV_Target {
    float p = pos.y * params0.y - 0.5;
    float i0 = floor(p);
    float t = p - i0;
    float w0, w1, w2, w3;
    cr_weights(t, w0, w1, w2, w3);
    int y0 = (int)i0;
    int inH = (int)params0.w;
    int x = (int)pos.x;
    float e0 = ((y0 - 1) >= 0 && (y0 - 1) < inH) ? w0 : 0.0;
    float e1 = (y0 >= 0 && y0 < inH) ? w1 : 0.0;
    float e2 = ((y0 + 1) >= 0 && (y0 + 1) < inH) ? w2 : 0.0;
    float e3 = ((y0 + 2) >= 0 && (y0 + 2) < inH) ? w3 : 0.0;
    float wsum = e0 + e1 + e2 + e3;
    float inv = (wsum != 0.0) ? 1.0 / wsum : 0.0;
    float3 c = e0 * Src.Load(int3(x, clamp(y0 - 1, 0, inH - 1), 0)).rgb
             + e1 * Src.Load(int3(x, clamp(y0,     0, inH - 1), 0)).rgb
             + e2 * Src.Load(int3(x, clamp(y0 + 1, 0, inH - 1), 0)).rgb
             + e3 * Src.Load(int3(x, clamp(y0 + 2, 0, inH - 1), 0)).rgb;
    return float4(c * inv, 1.0);
}

// Adaptive horizontal pass: src (W x H) -> temp (dstW x H).
// params0 = (scale, inv_filter_scale, in_size, out_size)
float4 PSDownH(float4 pos : SV_Position) : SV_Target {
    float inCenter = pos.x * params0.x;
    float invFS = params0.y;
    float inSize = params0.z;
    float radius = 2.0 / invFS;
    float center = inCenter - 0.5;
    int xmin = (int)max(0.0, floor(inCenter - radius));
    int xmax = (int)min(inSize, ceil(inCenter + radius));
    int y = (int)pos.y;
    float3 acc = 0.0;
    float wsum = 0.0;
    for (int k = 0; k < MAX_TAPS; ++k) {
        int i = xmin + k;
        if (i >= xmax) break;
        float w = cr_kernel(((float)i - center) * invFS);
        acc += w * Src.Load(int3(i, y, 0)).rgb;
        wsum += w;
    }
    float inv = (wsum != 0.0) ? 1.0 / wsum : 0.0;
    return float4(acc * inv, 1.0);
}

// Adaptive vertical pass: temp (dstW x H) -> dst (dstW x dstH).
// params0 = (scale, inv_filter_scale, in_size, out_size)
float4 PSDownV(float4 pos : SV_Position) : SV_Target {
    float inCenter = pos.y * params0.x;
    float invFS = params0.y;
    float inSize = params0.z;
    float radius = 2.0 / invFS;
    float center = inCenter - 0.5;
    int ymin = (int)max(0.0, floor(inCenter - radius));
    int ymax = (int)min(inSize, ceil(inCenter + radius));
    int x = (int)pos.x;
    float3 acc = 0.0;
    float wsum = 0.0;
    for (int k = 0; k < MAX_TAPS; ++k) {
        int i = ymin + k;
        if (i >= ymax) break;
        float w = cr_kernel(((float)i - center) * invFS);
        acc += w * Src.Load(int3(x, i, 0)).rgb;
        wsum += w;
    }
    float inv = (wsum != 0.0) ? 1.0 / wsum : 0.0;
    return float4(acc * inv, 1.0);
}
"#;
