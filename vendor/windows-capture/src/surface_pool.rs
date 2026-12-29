//! Reusable Direct3D 11 texture pool and CPU staging helpers for the zero-copy encode path.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface;
use windows::core::{Interface, IUnknown_Vtbl};

use crate::d3d11::SendDirectX;
use crate::frame::Frame;

/// Reads the COM reference count of an interface by calling `AddRef` then `Release` through the
/// `IUnknown` vtable (which is always the first three entries of any COM interface vtable).
fn com_refcount<T: Interface>(iface: &T) -> u32 {
    unsafe {
        let raw = iface.as_raw().cast::<c_void>();
        let vtable = *(raw.cast::<*const IUnknown_Vtbl>());
        let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 = (*vtable).AddRef;
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = (*vtable).Release;
        let count = add_ref(raw);
        release(raw);
        count
    }
}

struct SlotTextures {
    texture: SendDirectX<ID3D11Texture2D>,
    surface: SendDirectX<IDirect3DSurface>,
    baseline_texture_refs: u32,
    baseline_surface_refs: u32,
}

impl SlotTextures {
    /// `true` when no external holder (e.g. a media sample still owned by the transcoder) holds
    /// a COM reference to either the texture or the WinRT surface wrapper.
    fn is_unreferenced(&self) -> bool {
        let texture_refs = com_refcount(&self.texture.0);
        let surface_refs = com_refcount(&self.surface.0);
        texture_refs == self.baseline_texture_refs && surface_refs == self.baseline_surface_refs
    }
}

struct PoolState {
    slots: Vec<Arc<SlotTextures>>,
    free: VecDeque<usize>,
}

struct PoolInner {
    device: SendDirectX<ID3D11Device>,
    context: SendDirectX<ID3D11DeviceContext>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    max_slots: usize,
    state: Mutex<PoolState>,
    /// Slots skipped during `acquire` because the media pipeline still referenced them.
    busy_skips: AtomicU64,
    /// Slots that were allocated lazily.
    slots_created: AtomicU64,
}

#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for PoolInner {}
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Sync for PoolInner {}

/// A bounded pool of GPU textures (with WinRT surface wrappers) that can be handed to
/// `MediaStreamSample::CreateFromDirect3D11Surface` without per-frame allocation.
///
/// Slots are leased with [`SurfaceLease`] and return to the pool when the lease is dropped.
/// Before a slot is handed out again its COM reference count is probed: if the media pipeline
/// still holds a reference to the surface/texture (it reads surface samples asynchronously), the
/// slot is skipped so the capture thread never overwrites pixels still in use. The pool never
/// allocates more than `max_slots` textures; `acquire` returns `None` once every slot is either
/// leased or still referenced by the encoder so callers can drop the frame instead of blocking.
pub struct SurfacePool {
    inner: Arc<PoolInner>,
}

#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for SurfacePool {}
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Sync for SurfacePool {}

impl SurfacePool {
    /// Creates a pool description from the frame's device/context and the requested geometry.
    /// Textures are created lazily on first [`SurfacePool::acquire`].
    pub fn new_for_frame(frame: &Frame, width: u32, height: u32, max_slots: usize) -> Self {
        let format = frame.desc().Format;
        Self::new(frame.device(), frame.device_context(), width, height, format, max_slots)
    }

    /// Creates a pool description bound to `device`/`context` and the requested geometry.
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        max_slots: usize,
    ) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                device: SendDirectX::new(device.clone()),
                context: SendDirectX::new(context.clone()),
                width,
                height,
                format,
                max_slots: max_slots.max(1),
                state: Mutex::new(PoolState { slots: Vec::new(), free: VecDeque::new() }),
                busy_skips: AtomicU64::new(0),
                slots_created: AtomicU64::new(0),
            }),
        }
    }

    /// Width of the pooled textures.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.inner.width
    }

    /// Height of the pooled textures.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.inner.height
    }

    /// Returns `true` when the pool matches the given geometry and pixel format.
    #[must_use]
    pub fn matches(&self, width: u32, height: u32, format: DXGI_FORMAT) -> bool {
        self.inner.width == width && self.inner.height == height && self.inner.format == format
    }

    /// Maximum number of textures this pool will ever allocate.
    #[must_use]
    pub fn max_slots(&self) -> usize {
        self.inner.max_slots
    }

    /// Leases a free texture slot whose COM references are exclusively owned by the pool,
    /// creating a new slot if the pool has not reached `max_slots`. Returns `None` when every
    /// slot is leased or still referenced by the media pipeline.
    #[must_use]
    pub fn acquire(&self) -> Option<SurfaceLease> {
        let mut state = self.inner.state.lock();
        let candidates = state.free.len();
        for _ in 0..candidates {
            let Some(index) = state.free.pop_front() else { break };
            let slot = state.slots[index].clone();
            if slot.is_unreferenced() {
                return Some(SurfaceLease { pool: self.inner.clone(), index, slot });
            }
            self.inner.busy_skips.fetch_add(1, Ordering::Relaxed);
            state.free.push_back(index);
        }
        if state.slots.len() < self.inner.max_slots {
            let slot = create_slot(&self.inner.device.0, self.inner.width, self.inner.height, self.inner.format).ok()?;
            let index = state.slots.len();
            state.slots.push(slot.clone());
            self.inner.slots_created.fetch_add(1, Ordering::Relaxed);
            return Some(SurfaceLease { pool: self.inner.clone(), index, slot });
        }
        None
    }

    /// GPU-copies the captured frame texture into the leased texture and flushes the context.
    ///
    /// # Errors
    ///
    /// Returns a Windows error if the copy fails.
    pub fn copy_frame_into(&self, lease: &SurfaceLease, frame: &Frame) -> Result<(), windows::core::Error> {
        unsafe {
            self.inner.context.0.CopyResource(lease.texture(), frame.as_raw_texture());
            self.inner.context.0.Flush();
        }
        Ok(())
    }

    /// Number of slots currently allocated (for diagnostics).
    #[must_use]
    pub fn allocated_slots(&self) -> usize {
        self.inner.state.lock().slots.len()
    }

    /// Number of slots currently leased (for diagnostics).
    #[must_use]
    pub fn leased_slots(&self) -> usize {
        let state = self.inner.state.lock();
        state.slots.len() - state.free.len()
    }

    /// Number of times a slot had to be skipped because the media pipeline still referenced it.
    #[must_use]
    pub fn busy_skips(&self) -> u64 {
        self.inner.busy_skips.load(Ordering::Relaxed)
    }

    /// Number of slots that were allocated lazily.
    #[must_use]
    pub fn slots_created(&self) -> u64 {
        self.inner.slots_created.load(Ordering::Relaxed)
    }
}

fn create_slot(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<Arc<SlotTextures>, windows::core::Error> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    let texture = texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
    let dxgi_surface: IDXGISurface = texture.cast()?;
    let inspectable = unsafe { CreateDirect3D11SurfaceFromDXGISurface(&dxgi_surface)? };
    let surface: IDirect3DSurface = inspectable.cast()?;
    drop(inspectable);
    drop(dxgi_surface);
    let baseline_texture_refs = com_refcount(&texture);
    let baseline_surface_refs = com_refcount(&surface);
    Ok(Arc::new(SlotTextures {
        texture: SendDirectX::new(texture),
        surface: SendDirectX::new(surface),
        baseline_texture_refs,
        baseline_surface_refs,
    }))
}

/// A lease on one pooled GPU texture. Returns the slot to the pool when dropped.
pub struct SurfaceLease {
    pool: Arc<PoolInner>,
    index: usize,
    slot: Arc<SlotTextures>,
}

#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for SurfaceLease {}
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Sync for SurfaceLease {}

impl SurfaceLease {
    /// The leased D3D11 texture.
    #[must_use]
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.slot.texture.0
    }

    /// The WinRT surface wrapper around the leased texture.
    #[must_use]
    pub fn surface(&self) -> &IDirect3DSurface {
        &self.slot.surface.0
    }
}

impl Drop for SurfaceLease {
    fn drop(&mut self) {
        self.pool.state.lock().free.push_back(self.index);
    }
}

/// A single reusable CPU-readable staging texture that copies a captured GPU frame, maps it,
/// and hands the tightly packed pixels to a closure (unmapping afterwards).
pub struct ReusableStaging {
    texture: SendDirectX<ID3D11Texture2D>,
    context: SendDirectX<ID3D11DeviceContext>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    scratch: Vec<u8>,
}

#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for ReusableStaging {}

impl ReusableStaging {
    /// Creates a staging texture matching `frame`'s device and the given geometry/format.
    ///
    /// # Errors
    ///
    /// Returns a Windows error when the staging texture cannot be created.
    pub fn new_for_frame(
        frame: &Frame,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<Self, windows::core::Error> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe { frame.device().CreateTexture2D(&desc, None, Some(&mut texture))? };
        let texture = texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
        Ok(Self {
            texture: SendDirectX::new(texture),
            context: SendDirectX::new(frame.device_context().clone()),
            width,
            height,
            format,
            scratch: Vec::new(),
        })
    }

    /// Returns `true` when this staging texture matches the given geometry/format.
    #[must_use]
    pub fn matches(&self, width: u32, height: u32, format: DXGI_FORMAT) -> bool {
        self.width == width && self.height == height && self.format == format
    }

    /// Copies `frame` into the staging texture, maps it, and invokes `f` with tightly packed
    /// rows (`width * 4` bytes per row). Unmaps before returning.
    ///
    /// # Errors
    ///
    /// Returns a Windows error if the copy or map fails.
    pub fn with_frame<R>(&mut self, frame: &Frame, f: impl FnOnce(&[u8]) -> R) -> Result<R, windows::core::Error> {
        unsafe {
            self.context.0.CopyResource(&self.texture.0, frame.as_raw_texture());
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context.0.Map(&self.texture.0, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }
        let row_bytes = self.width as usize * 4;
        let rows = self.height as usize;
        let row_pitch = mapped.RowPitch as usize;
        let out = if row_pitch == row_bytes {
            let slice = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), row_bytes * rows) };
            f(slice)
        } else {
            self.scratch.resize(row_bytes * rows, 0);
            unsafe {
                let src = mapped.pData.cast::<u8>();
                for y in 0..rows {
                    std::ptr::copy_nonoverlapping(
                        src.add(y * row_pitch),
                        self.scratch.as_mut_ptr().add(y * row_bytes),
                        row_bytes,
                    );
                }
            }
            f(&self.scratch)
        };
        unsafe {
            self.context.0.Unmap(&self.texture.0, 0);
        }
        Ok(out)
    }
}
