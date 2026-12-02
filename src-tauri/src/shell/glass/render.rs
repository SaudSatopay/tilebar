//! The glass renderer (v2 spec §5.1 steps 1 and 4), ported from the glass spike: a D3D11 device on
//! the dock monitor's adapter, a DirectComposition target on the dock HWND *below* the WebView2
//! (`topmost = FALSE`), a premultiplied composition swap chain as its content, and the 5-pass
//! shader in `shader.hlsl`. Task B1 found the `IDCompositionSurface` no cheaper than the swap
//! chain while a capture runs, so the spike's swap chain stays.
//!
//! Not thread-safe by itself: the glass module keeps it behind a mutex. The device is
//! multithread-protected because the capture callback copies crops on another thread.

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

use anyhow::{anyhow, Context};
use windows::core::{Interface, BOOL, PCSTR, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND, INVALID_HANDLE_VALUE, RECT};
use windows::Win32::System::Threading::{RegisterWaitForSingleObject, UnregisterWaitEx, INFINITE, WT_EXECUTEONLYONCE};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, CreateDXGIFactory2, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIFactory2,
    IDXGISwapChain1, DXGI_CREATE_FACTORY_FLAGS, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};

use super::super::geometry::Rect;
use crate::config::{DockEdge, DockShape};

const HLSL: &str = include_str!("shader.hlsl");

/// The dock height the knobs below are tuned for (CSS px at 100 %, size M). Every length scales
/// with the dock's real height, so DPI and the S/M/L sizes keep the look.
const KNOB_HEIGHT: f64 = 60.0;
/// The tuning knobs at a 60 px dock (v2 spec §5.1 step 4, the spike's values).
mod knob {
    /// Corner radius; matches `--dock-radius`, so the glass lines up with the CSS rim.
    pub const RADIUS: f32 = 18.0;
    /// Width of the refracting rim band.
    pub const BEVEL: f32 = 16.0;
    /// How far the rim reaches outside the shape for its content.
    pub const REFRACT: f32 = 14.0;
    /// The glass blur.
    pub const SIGMA: f32 = 9.0;
    /// The softer blur under tiles.
    pub const SIGMA_TILES: f32 = 14.0;
    /// How much unblurred backdrop the rim mixes in, so the bend reads.
    pub const EDGE_SHARP: f32 = 0.55;
    /// Matches `--tile-radius`.
    pub const TILE_RADIUS: f32 = 13.0;
    /// The crop margin around the dock: blur radius plus refraction reach.
    pub const MARGIN: f64 = 32.0;
}

/// The most tile rects the shader takes; more are ignored (the dock has ≤ 11 tiles).
pub const MAX_TILES: usize = 16;

/// The glass colour: tint, saturation, rim light and top highlight (v2 spec §5.1 step 4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tint {
    /// 0..1 sRGB.
    pub rgb: [f32; 3],
    /// How much of `rgb` covers the blurred backdrop.
    pub alpha: f32,
    pub saturation: f32,
    /// The 1.5 px rim line, lit from the top-left.
    pub rim: f32,
    /// The soft inner highlight along the top edge.
    pub highlight: f32,
}

impl Tint {
    /// The Glass style: the v1 tint colour `rgb(14 28 32)` (`--dock-bg`), as the spike tuned it.
    pub const GLASS: Tint =
        Tint { rgb: [14.0 / 255.0, 28.0 / 255.0, 32.0 / 255.0], alpha: 0.42, saturation: 1.15, rim: 0.16, highlight: 0.032 };
}

/// The dock's shape and edge, as the glass draws them (v2 spec §5.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlassShape {
    pub shape: DockShape,
    pub edge: DockEdge,
}

/// The glass outline for the shader (physical px): the rounded rect is the dock window grown by
/// `grow_top` / `grow_bottom` past those sides, and `inner` says which side faces the screen
/// (-1 the top, +1 the bottom): the rim is lit from that side and the soft highlight runs along it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Outline {
    pub radius: f32,
    pub grow_top: f32,
    pub grow_bottom: f32,
    pub inner: f32,
}

/// The outline for `shape` at the knob scale `k` (the dock's height / [`KNOB_HEIGHT`]).
/// - Pill: the dock rect with four rounded corners, the rim all round, lit from the top-left, and
///   the highlight along the top (v1 and the spike, whatever the edge).
/// - Full width: the bar is flush with the screen edge (final review I-1). The rect grows past the
///   edge side by the radius plus the bevel, so the edge-side corners, rim and refraction band all
///   fall outside the window: square corners there, the glass fills the bar to the screen edge,
///   and only the inner side keeps its rounded corners, rim and highlight (the top for a bottom
///   dock, the bottom for a top dock), as the CSS draws it (`appearance.css`).
pub fn outline(shape: GlassShape, k: f32) -> Outline {
    let radius = knob::RADIUS * k;
    let past_edge = (knob::RADIUS + knob::BEVEL) * k;
    match (shape.shape, shape.edge) {
        (DockShape::Pill, _) => Outline { radius, grow_top: 0.0, grow_bottom: 0.0, inner: -1.0 },
        (DockShape::FullWidth, DockEdge::Bottom) => Outline { radius, grow_top: 0.0, grow_bottom: past_edge, inner: -1.0 },
        (DockShape::FullWidth, DockEdge::Top) => Outline { radius, grow_top: past_edge, grow_bottom: 0.0, inner: 1.0 },
    }
}

/// Where the dock and its crop sit in the capture (monitor-relative physical px).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    /// The dock window rect.
    pub dock: Rect,
    /// The dock grown by `margin`: the crop the shader samples (may stick out of the monitor).
    pub want: Rect,
    /// `want` clipped to the monitor: the part the capture can fill.
    pub clip: Rect,
    pub margin: i32,
    /// The capture's size: the monitor's.
    pub monitor_size: (i32, i32),
}

impl Geometry {
    /// For the dock window at `dock` and its monitor at `monitor` (both screen px). `None` when
    /// the dock is empty or off the monitor.
    pub fn new(dock: Rect, monitor: Rect) -> Option<Geometry> {
        let rel = Rect {
            left: dock.left - monitor.left,
            top: dock.top - monitor.top,
            right: dock.right - monitor.left,
            bottom: dock.bottom - monitor.top,
        };
        let size = (monitor.width(), monitor.height());
        if rel.width() <= 0 || rel.height() <= 0 || rel.right <= 0 || rel.bottom <= 0 || rel.left >= size.0 || rel.top >= size.1 {
            return None;
        }
        let margin = (knob::MARGIN * f64::from(rel.height()) / KNOB_HEIGHT).round() as i32;
        let want = Rect { left: rel.left - margin, top: rel.top - margin, right: rel.right + margin, bottom: rel.bottom + margin };
        let clip = Rect {
            left: want.left.max(0),
            top: want.top.max(0),
            right: want.right.min(size.0),
            bottom: want.bottom.min(size.1),
        };
        Some(Geometry { dock: rel, want, clip, margin, monitor_size: size })
    }

    fn crop_size(&self) -> (u32, u32) {
        (self.want.width() as u32, self.want.height() as u32)
    }

    fn dock_size(&self) -> (u32, u32) {
        (self.dock.width() as u32, self.dock.height() as u32)
    }
}

/// The swap chain's buffer size for `geom`: the monitor's width (no dock can be wider) and twice
/// the dock's height, so width changes, and most size changes, never resize the buffers. A
/// resize would leave the visual with no defined content until the next `Present` (≈ 50 ms).
pub fn swap_alloc(geom: &Geometry) -> (u32, u32) {
    let (w, h) = geom.dock_size();
    ((geom.monitor_size.0.max(1) as u32).max(w), h.max(1) * 2)
}

/// The new buffer size if a dock at `geom` no longer fits buffers of `alloc`, else `None`.
pub fn needs_buffer_resize(alloc: (u32, u32), geom: &Geometry) -> Option<(u32, u32)> {
    let (w, h) = geom.dock_size();
    (w > alloc.0 || h > alloc.1).then(|| swap_alloc(geom))
}

/// Where the dock's (0, 0) falls in a crop taken for `crop` (crop px), for a dock now at `geom`.
/// Equal geometries give the margin; after a resize the last crop still maps onto the new dock
/// (re-centred), and the shader clamps whatever it doesn't cover.
pub fn crop_offset(geom: &Geometry, crop: &Geometry) -> [f32; 2] {
    [(geom.dock.left - crop.want.left) as f32, (geom.dock.top - crop.want.top) as f32]
}

/// Whether `e` means the GPU went away (driver update, reset, TDR): rebuild everything.
pub fn is_device_lost(e: &anyhow::Error) -> bool {
    e.downcast_ref::<windows::core::Error>()
        .is_some_and(|w| w.code() == DXGI_ERROR_DEVICE_REMOVED || w.code() == DXGI_ERROR_DEVICE_RESET)
}

/// The adapter that drives the monitor at `monitor` (screen px), found by its DXGI output.
fn adapter_for(monitor: Rect) -> anyhow::Result<IDXGIAdapter1> {
    let want = RECT::from(monitor);
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            let mut j = 0;
            while let Ok(output) = adapter.EnumOutputs(j) {
                if output.GetDesc()?.DesktopCoordinates == want {
                    return Ok(adapter);
                }
                j += 1;
            }
            i += 1;
        }
    }
    Err(anyhow!("no DXGI output for monitor {monitor:?}"))
}

/// A D3D11 device on the adapter of the monitor at `monitor`, multithread-protected.
pub fn create_device(monitor: Rect) -> anyhow::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let adapter: IDXGIAdapter = adapter_for(monitor)?.cast()?;
    let (mut dev, mut ctx) = (None, None);
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .context("D3D11CreateDevice")?;
    }
    let (dev, ctx) = (dev.context("no device")?, ctx.context("no context")?);
    let mt: ID3D11Multithread = ctx.cast()?;
    let _ = unsafe { mt.SetMultithreadProtected(true) };
    Ok((dev, ctx))
}

fn compile(entry: &str, target: &str) -> anyhow::Result<Vec<u8>> {
    let e = std::ffi::CString::new(entry)?;
    let t = std::ffi::CString::new(target)?;
    let (mut code, mut err): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
    let blob_bytes = |b: &ID3DBlob| unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec() };
    let r = unsafe {
        D3DCompile(
            HLSL.as_ptr() as _,
            HLSL.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(e.as_ptr() as _),
            PCSTR(t.as_ptr() as _),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut err),
        )
    };
    if let Err(x) = r {
        let msg = err.map(|b| String::from_utf8_lossy(&blob_bytes(&b)).into_owned()).unwrap_or_default();
        return Err(anyhow!("compiling {entry}: {x} {msg}"));
    }
    Ok(blob_bytes(&code.context("no shader code")?))
}

/// The compiled shaders. They don't depend on the device, so every rebuild reuses them (≈ 30 ms of
/// CPU saved per rebuild). A compile error is permanent (the source is fixed), so it is cached too.
struct ShaderCode {
    vs: Vec<u8>,
    blur: Vec<u8>,
    fin: Vec<u8>,
}

fn shader_code() -> anyhow::Result<&'static ShaderCode> {
    static CODE: OnceLock<Result<ShaderCode, String>> = OnceLock::new();
    CODE.get_or_init(|| {
        let c = |entry, target| compile(entry, target).map_err(|e| format!("{e:#}"));
        Ok(ShaderCode { vs: c("vs_main", "vs_5_0")?, blur: c("ps_blur", "ps_5_0")?, fin: c("ps_final", "ps_5_0")? })
    })
    .as_ref()
    .map_err(|e| anyhow!("{e}"))
}

/// The shader's constants (`cbuffer P` in shader.hlsl; 16-byte rows).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    src_size: [f32; 2],
    dock_size: [f32; 2],
    margin: [f32; 2],
    dir: [f32; 2],
    valid: [f32; 4],
    tint: [f32; 4],
    radius: f32,
    bevel: f32,
    refract: f32,
    sigma: f32,
    rim: f32,
    sat: f32,
    edge: f32,
    tile_radius: f32,
    highlight: f32,
    tile_count: f32,
    grow_top: f32,
    grow_bottom: f32,
    inner: f32,
    _pad: [f32; 3],
    tiles: [[f32; 4]; MAX_TILES],
}

/// The knobs' scale for a dock at `geom`: its height / [`KNOB_HEIGHT`].
fn knob_scale(geom: &Geometry) -> f32 {
    (f64::from(geom.dock.height()) / KNOB_HEIGHT) as f32
}

/// The shader's constants for one frame of the dock at `geom`, sampling a crop taken for `crop`,
/// with `tint`, the `tiles` (dock-relative physical px, at most [`MAX_TILES`]) and `shape`'s
/// outline. `sigma` and `dir` are set per blur pass.
fn frame_params(geom: &Geometry, crop: &Geometry, tint: &Tint, tiles: &[Rect], shape: GlassShape) -> Params {
    let (sw, sh) = crop.crop_size();
    let (dw, dh) = geom.dock_size();
    let k = knob_scale(geom);
    let o = outline(shape, k);
    let (c, w) = (crop.clip, crop.want);
    let mut p = Params {
        src_size: [sw as f32, sh as f32],
        dock_size: [dw as f32, dh as f32],
        margin: crop_offset(geom, crop),
        valid: [(c.left - w.left) as f32, (c.top - w.top) as f32, (c.right - w.left) as f32, (c.bottom - w.top) as f32],
        tint: [tint.rgb[0], tint.rgb[1], tint.rgb[2], tint.alpha],
        radius: o.radius,
        bevel: knob::BEVEL * k,
        refract: knob::REFRACT * k,
        rim: tint.rim,
        sat: tint.saturation,
        edge: knob::EDGE_SHARP,
        tile_radius: knob::TILE_RADIUS * k,
        highlight: tint.highlight,
        grow_top: o.grow_top,
        grow_bottom: o.grow_bottom,
        inner: o.inner,
        ..Default::default()
    };
    for (slot, t) in p.tiles.iter_mut().zip(tiles.iter().take(MAX_TILES)) {
        *slot = [t.left as f32, t.top as f32, t.right as f32, t.bottom as f32];
    }
    p.tile_count = tiles.len().min(MAX_TILES) as f32;
    p
}

struct Tex {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    rtv: Option<ID3D11RenderTargetView>,
}

fn make_tex(dev: &ID3D11Device, (w, h): (u32, u32), render_target: bool) -> anyhow::Result<Tex> {
    let bind = D3D11_BIND_SHADER_RESOURCE.0 | if render_target { D3D11_BIND_RENDER_TARGET.0 } else { 0 };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    unsafe {
        let mut tex = None;
        dev.CreateTexture2D(&desc, None, Some(&mut tex))?;
        let tex = tex.context("no texture")?;
        let mut srv = None;
        dev.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
        let rtv = if render_target {
            let mut rtv = None;
            dev.CreateRenderTargetView(&tex, None, Some(&mut rtv))?;
            rtv
        } else {
            None
        };
        Ok(Tex { tex, srv: srv.context("no SRV")?, rtv })
    }
}

/// The crop-sized textures: the copied crop and the two blur chains.
struct CropTextures {
    src: Tex,
    tmp: Tex,
    blur_a: Tex,
    blur_b: Tex,
}

impl CropTextures {
    fn new(dev: &ID3D11Device, size: (u32, u32)) -> anyhow::Result<Self> {
        Ok(CropTextures {
            src: make_tex(dev, size, false)?,
            tmp: make_tex(dev, size, true)?,
            blur_a: make_tex(dev, size, true)?,
            blur_b: make_tex(dev, size, true)?,
        })
    }
}

pub struct Renderer {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps_blur: ID3D11PixelShader,
    ps_final: ID3D11PixelShader,
    samp: ID3D11SamplerState,
    cb: ID3D11Buffer,
    crop: CropTextures,
    swap: IDXGISwapChain1,
    back_rtv: Option<ID3D11RenderTargetView>,
    dcomp: IDCompositionDevice,
    target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    /// The dock's current place.
    geom: Geometry,
    /// The place the crop in `crop` was taken for; after a resize it differs from `geom` until the
    /// next copy, and `render` maps it onto the new dock ([`crop_offset`]).
    crop_geom: Geometry,
    /// The swap chain's buffer size ([`swap_alloc`]).
    alloc: (u32, u32),
    /// A crop has been copied since the build.
    have_src: bool,
    /// The build this renderer belongs to: a capture callback of an older build must not touch it.
    generation: u64,
}

// SAFETY: the renderer moves between threads only inside the glass module's mutex. Every DComp and
// swap-chain call (`new`, `resize`, `render`, `drop`) runs on the glass worker thread; the capture
// thread only calls `copy_crop`, which uses the immediate context (multithread-protected) and may
// create crop textures on the device (free-threaded).
unsafe impl Send for Renderer {}

impl Renderer {
    /// Builds the device-side objects and attaches an (empty, transparent) glass visual to `dock`.
    /// `generation` identifies the build.
    pub fn new(dev: ID3D11Device, ctx: ID3D11DeviceContext, dock: HWND, geom: Geometry, generation: u64) -> anyhow::Result<Renderer> {
        let code = shader_code()?;
        unsafe {
            let (mut vs, mut ps_blur, mut ps_final) = (None, None, None);
            dev.CreateVertexShader(&code.vs, None, Some(&mut vs))?;
            dev.CreatePixelShader(&code.blur, None, Some(&mut ps_blur))?;
            dev.CreatePixelShader(&code.fin, None, Some(&mut ps_final))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: f32::MAX,
            };
            let mut samp = None;
            dev.CreateSamplerState(&sd, Some(&mut samp))?;
            let bd = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<Params>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cb = None;
            dev.CreateBuffer(&bd, None, Some(&mut cb))?;
            let crop = CropTextures::new(&dev, geom.crop_size())?;

            let alloc = swap_alloc(&geom);
            let (w, h) = alloc;
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let swap = factory.CreateSwapChainForComposition(&dev, &desc, None).context("CreateSwapChainForComposition")?;
            let dxgi: IDXGIDevice = dev.cast()?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi).context("DCompositionCreateDevice")?;
            // Below the window's children (the WebView2), above its own (transparent) surface.
            let target = dcomp.CreateTargetForHwnd(dock, false).context("CreateTargetForHwnd")?;
            let visual = dcomp.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;
            let mut r = Renderer {
                dev,
                ctx,
                vs: vs.context("no VS")?,
                ps_blur: ps_blur.context("no blur PS")?,
                ps_final: ps_final.context("no final PS")?,
                samp: samp.context("no sampler")?,
                cb: cb.context("no constant buffer")?,
                crop,
                swap,
                back_rtv: None,
                dcomp,
                target,
                _visual: visual,
                geom,
                crop_geom: geom,
                alloc,
                have_src: false,
                generation,
            };
            r.back_rtv = Some(r.make_back_rtv()?);
            Ok(r)
        }
    }

    fn make_back_rtv(&self) -> anyhow::Result<ID3D11RenderTargetView> {
        unsafe {
            let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let mut rtv = None;
            self.dev.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
            rtv.context("no back-buffer RTV")
        }
    }

    pub fn geometry(&self) -> Geometry {
        self.geom
    }

    /// Whether a crop has been copied since the build: the glass can render.
    pub fn has_crop(&self) -> bool {
        self.have_src
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Follows the dock to `geom` (fix round 1, I5). The swap chain's buffers are monitor-wide
    /// ([`swap_alloc`]), so a width change keeps them and whatever they show; only a dock that
    /// outgrows them reallocates. The last crop stays usable: the next `render` maps it onto the
    /// new place, so a resize can re-render at once, before a fresh crop arrives.
    pub fn resize(&mut self, geom: Geometry) -> anyhow::Result<()> {
        if geom == self.geom {
            return Ok(());
        }
        if let Some((w, h)) = needs_buffer_resize(self.alloc, &geom) {
            self.back_rtv = None;
            unsafe {
                self.ctx.OMSetRenderTargets(None, None);
                self.ctx.Flush();
                self.swap.ResizeBuffers(2, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0)).context("ResizeBuffers")?;
            }
            self.alloc = (w, h);
            self.back_rtv = Some(self.make_back_rtv()?);
        }
        self.geom = geom;
        Ok(())
    }

    /// Copies the dock's margin crop out of a capture frame (`frame`, monitor-sized). Called on
    /// the capture callback thread; queues GPU work only, except after a resize that changed the
    /// crop's size, when it recreates the crop textures first.
    pub fn copy_crop(&mut self, frame: &ID3D11Texture2D) -> anyhow::Result<()> {
        if self.crop_geom.crop_size() != self.geom.crop_size() {
            self.crop = CropTextures::new(&self.dev, self.geom.crop_size())?;
        }
        let (c, w) = (self.geom.clip, self.geom.want);
        let b = D3D11_BOX { left: c.left as u32, top: c.top as u32, front: 0, right: c.right as u32, bottom: c.bottom as u32, back: 1 };
        unsafe {
            self.ctx.CopySubresourceRegion(
                &self.crop.src.tex,
                0,
                (c.left - w.left) as u32,
                (c.top - w.top) as u32,
                0,
                frame,
                0,
                Some(&b),
            );
        }
        self.crop_geom = self.geom;
        self.have_src = true;
        Ok(())
    }

    /// Renders the latest crop with `tint`, the `tiles` (dock-relative physical px) and the
    /// dock's `shape`, and presents it. Blocks ≈ 50 ms in `Present` while a capture session runs
    /// (Task B1).
    pub fn render(&mut self, tint: &Tint, tiles: &[Rect], shape: GlassShape) -> anyhow::Result<()> {
        // The crop may predate a resize: sample it where it was taken (the shader clamps the rest).
        let cg = self.crop_geom;
        let (sw, sh) = cg.crop_size();
        let (dw, dh) = self.geom.dock_size();
        let k = knob_scale(&self.geom);
        let mut p = frame_params(&self.geom, &cg, tint, tiles, shape);
        let viewport = |w: u32, h: u32| D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: w as f32,
            Height: h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let ctx = &self.ctx;
        let t = &self.crop;
        unsafe {
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetSamplers(0, Some(&[Some(self.samp.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetShader(&self.ps_blur, None);
            ctx.RSSetViewports(Some(&[viewport(sw, sh)]));
            // Passes 1-4: two separable blurs of the crop, src -> tmp -> out.
            for (sigma, out) in [(knob::SIGMA, &t.blur_a), (knob::SIGMA_TILES, &t.blur_b)] {
                p.sigma = sigma * k;
                for (dir, input, output) in [([1.0, 0.0], &t.src, &t.tmp), ([0.0, 1.0], &t.tmp, out)] {
                    p.dir = dir;
                    ctx.UpdateSubresource(&self.cb, 0, None, &p as *const Params as _, 0, 0);
                    ctx.PSSetShaderResources(0, Some(&[None]));
                    ctx.OMSetRenderTargets(Some(&[output.rtv.clone()]), None);
                    ctx.PSSetShaderResources(0, Some(&[Some(input.srv.clone())]));
                    ctx.Draw(3, 0);
                }
            }
            // Pass 5: the glass, at dock size, into the (monitor-wide) back buffer, cleared first so
            // everything past the dock stays transparent.
            ctx.PSSetShaderResources(0, Some(&[None]));
            if let Some(rtv) = &self.back_rtv {
                ctx.ClearRenderTargetView(rtv, &[0.0; 4]);
            }
            ctx.OMSetRenderTargets(Some(&[self.back_rtv.clone()]), None);
            ctx.RSSetViewports(Some(&[viewport(dw, dh)]));
            ctx.PSSetShaderResources(0, Some(&[Some(t.blur_a.srv.clone()), Some(t.src.srv.clone()), Some(t.blur_b.srv.clone())]));
            ctx.PSSetShader(&self.ps_final, None);
            ctx.Draw(3, 0);
            ctx.PSSetShaderResources(0, Some(&[None, None, None]));
            ctx.OMSetRenderTargets(None, None);
            self.swap.Present(0, DXGI_PRESENT(0)).ok().context("Present")?;
        }
        Ok(())
    }
}

impl Drop for Renderer {
    /// Detaches the glass from the dock, so a fallback to the CSS tint never leaves a stale image
    /// under it.
    fn drop(&mut self) {
        unsafe {
            let _ = self.target.SetRoot(None);
            let _ = self.dcomp.Commit();
            self.ctx.ClearState();
            self.ctx.Flush();
        }
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    // windows-rs gates CreateEventW behind Win32_Security; this crate doesn't enable it.
    fn CreateEventW(attributes: *const c_void, manual_reset: BOOL, initial_state: BOOL, name: PCWSTR) -> HANDLE;
}

type OnRemoved = Box<dyn Fn() + Send + Sync>;

/// Pushes `on_removed` when the device is removed (a TDR, a driver update, a reset), whether or not
/// anything renders (fix round 1, I2): `ID3D11Device4::RegisterDeviceRemovedEvent` plus a
/// thread-pool wait on its event. No polling. Dropping it unregisters, waiting for a callback in
/// flight.
pub struct DeviceRemovedWatch {
    dev: ID3D11Device4,
    cookie: u32,
    event: HANDLE,
    wait: HANDLE,
    callback: *mut OnRemoved,
}

// SAFETY: the handles and the boxed callback are owned by the watch; the thread-pool callback only
// reads the box, which outlives it (Drop waits for it to finish before freeing).
unsafe impl Send for DeviceRemovedWatch {}

unsafe extern "system" fn on_device_removed(context: *mut c_void, _timed_out: bool) {
    // SAFETY: `context` is the watch's boxed callback, alive until UnregisterWaitEx has returned.
    let f = unsafe { &*(context as *const OnRemoved) };
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        tracing::error!("glass: the device-removed callback panicked");
    }
}

impl DeviceRemovedWatch {
    pub fn new(dev: &ID3D11Device, on_removed: OnRemoved) -> anyhow::Result<DeviceRemovedWatch> {
        let dev: ID3D11Device4 = dev.cast().context("no ID3D11Device4")?;
        // SAFETY: plain Win32 calls; every failure path releases what was created before it.
        unsafe {
            let event = CreateEventW(std::ptr::null(), false.into(), false.into(), PCWSTR::null());
            if event.is_invalid() {
                return Err(anyhow!("CreateEventW: {}", windows::core::Error::from_thread()));
            }
            let cookie = match dev.RegisterDeviceRemovedEvent(event) {
                Ok(c) => c,
                Err(e) => {
                    let _ = CloseHandle(event);
                    return Err(anyhow!(e).context("RegisterDeviceRemovedEvent"));
                }
            };
            let callback = Box::into_raw(Box::new(on_removed));
            let mut wait = HANDLE::default();
            let registered = RegisterWaitForSingleObject(
                &mut wait,
                event,
                Some(on_device_removed),
                Some(callback as *const c_void),
                INFINITE,
                WT_EXECUTEONLYONCE,
            );
            if let Err(e) = registered {
                dev.UnregisterDeviceRemoved(cookie);
                let _ = CloseHandle(event);
                drop(Box::from_raw(callback));
                return Err(anyhow!(e).context("RegisterWaitForSingleObject"));
            }
            Ok(DeviceRemovedWatch { dev, cookie, event, wait, callback })
        }
    }
}

impl Drop for DeviceRemovedWatch {
    fn drop(&mut self) {
        // SAFETY: INVALID_HANDLE_VALUE makes UnregisterWaitEx wait for a running callback, so the
        // box is freed only once nothing can read it.
        unsafe {
            let _ = UnregisterWaitEx(self.wait, Some(INVALID_HANDLE_VALUE));
            self.dev.UnregisterDeviceRemoved(self.cookie);
            let _ = CloseHandle(self.event);
            drop(Box::from_raw(self.callback));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITOR: Rect = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };

    #[test]
    fn geometry_grows_the_dock_by_the_margin_and_clips_to_the_monitor() {
        // The v1 dock at 100 %: 60 px tall, 6 px above the bottom edge.
        let g = Geometry::new(Rect { left: 260, top: 1014, right: 1660, bottom: 1074 }, MONITOR).unwrap();
        assert_eq!(g.margin, 32);
        assert_eq!(g.dock, Rect { left: 260, top: 1014, right: 1660, bottom: 1074 });
        assert_eq!(g.want, Rect { left: 228, top: 982, right: 1692, bottom: 1106 });
        assert_eq!(g.clip, Rect { left: 228, top: 982, right: 1692, bottom: 1080 });
        assert_eq!(g.monitor_size, (1920, 1080));
    }

    #[test]
    fn geometry_is_monitor_relative_and_scales_the_margin_with_the_dock() {
        // A 90 px (150 %) dock on a monitor at x = 1920.
        let monitor = Rect { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let g = Geometry::new(Rect { left: 2100, top: 981, right: 3600, bottom: 1071 }, monitor).unwrap();
        assert_eq!(g.margin, 48);
        assert_eq!(g.dock, Rect { left: 180, top: 981, right: 1680, bottom: 1071 });
        assert_eq!(g.clip.bottom, 1080);
    }

    #[test]
    fn geometry_refuses_an_empty_or_off_monitor_dock() {
        assert_eq!(Geometry::new(Rect { left: 10, top: 10, right: 10, bottom: 70 }, MONITOR), None);
        assert_eq!(Geometry::new(Rect { left: 2000, top: 10, right: 2100, bottom: 70 }, MONITOR), None);
    }

    #[test]
    fn the_glass_tint_is_the_v1_tint_colour() {
        let [r, g, b] = Tint::GLASS.rgb.map(|c| (c * 255.0).round() as u8);
        assert_eq!((r, g, b), (14, 28, 32));
    }

    #[test]
    fn the_constants_match_the_shader_layout() {
        // 8 rows of 16 bytes, then 16 tile rects, in the order of `cbuffer P`.
        assert_eq!(size_of::<Params>(), 8 * 16 + MAX_TILES * 16);
        assert_eq!(std::mem::offset_of!(Params, margin), 16);
        assert_eq!(std::mem::offset_of!(Params, valid), 32);
        assert_eq!(std::mem::offset_of!(Params, tint), 48);
        assert_eq!(std::mem::offset_of!(Params, radius), 64);
        assert_eq!(std::mem::offset_of!(Params, rim), 80);
        assert_eq!(std::mem::offset_of!(Params, highlight), 96);
        assert_eq!(std::mem::offset_of!(Params, grow_top), 104);
        assert_eq!(std::mem::offset_of!(Params, grow_bottom), 108);
        assert_eq!(std::mem::offset_of!(Params, inner), 112);
        assert_eq!(std::mem::offset_of!(Params, tiles), 128);
    }

    /// The app can't be run to see a shader error: D3DCompile needs no GPU, so compile here.
    #[test]
    fn the_shader_compiles() {
        for (entry, target) in [("vs_main", "vs_5_0"), ("ps_blur", "ps_5_0"), ("ps_final", "ps_5_0")] {
            if let Err(e) = compile(entry, target) {
                panic!("{e:#}");
            }
        }
    }

    /// `ps_final`'s outline distance (shader.hlsl): negative inside, its magnitude the depth from
    /// the nearest edge, for the pixel centre `p` of a dock of `dock` px.
    fn sd_outline(p: [f32; 2], dock: [f32; 2], o: &Outline) -> f32 {
        let lo = [0.0, -o.grow_top];
        let hb = [(dock[0] - lo[0]) * 0.5, (dock[1] + o.grow_bottom - lo[1]) * 0.5];
        let lp = [p[0] - (lo[0] + hb[0]), p[1] - (lo[1] + hb[1])];
        let q = [lp[0].abs() - hb[0] + o.radius, lp[1].abs() - hb[1] + o.radius];
        (q[0].max(0.0).powi(2) + q[1].max(0.0).powi(2)).sqrt() + q[0].max(q[1]).min(0.0) - o.radius
    }

    /// The shader's coverage of a pixel at distance `d` (`saturate(0.5 - d)`).
    fn coverage(d: f32) -> f32 {
        (0.5 - d).clamp(0.0, 1.0)
    }

    // Final review I-1: the full-width bar is flush with the screen edge.
    #[test]
    fn full_width_glass_squares_the_edge_side() {
        // A 60 px bar across a 1920 px monitor (k = 1), at the bottom and at the top.
        let dock = [1920.0, 60.0];
        let cases = [
            (DockEdge::Bottom, Rect { left: 0, top: 1020, right: 1920, bottom: 1080 }, 59.5, 0.5, -1.0),
            (DockEdge::Top, Rect { left: 0, top: 0, right: 1920, bottom: 60 }, 0.5, 59.5, 1.0),
        ];
        for (edge, rect, edge_row, inner_row, inner) in cases {
            let shape = GlassShape { shape: DockShape::FullWidth, edge };
            let o = outline(shape, 1.0);
            // The corner pixels on the screen-edge side are fully covered: square, no desktop.
            for x in [0.5, 1919.5] {
                assert_eq!(coverage(sd_outline([x, edge_row], dock, &o)), 1.0, "{edge:?} edge corner at x {x}");
            }
            // Along the screen edge the glass is deeper than the bevel: no lit rim (1.5 px), no
            // refraction band and no highlight (both fade out within the bevel).
            for x in [40.0, 960.0, 1880.0] {
                let depth = -sd_outline([x, edge_row], dock, &o);
                assert!(depth >= knob::BEVEL, "{edge:?}: depth {depth} at the screen edge, x {x}");
            }
            // The inner side keeps its rounded corners, and its rim sits on the edge pixel.
            assert_eq!(coverage(sd_outline([0.5, inner_row], dock, &o)), 0.0, "{edge:?} inner corner");
            assert_eq!(coverage(sd_outline([1919.5, inner_row], dock, &o)), 0.0, "{edge:?} inner corner");
            assert!((-sd_outline([960.0, inner_row], dock, &o) - 0.5).abs() < 1e-3, "{edge:?} inner rim");
            // The rim is lit from, and the highlight runs along, the inner side.
            assert_eq!(o.inner, inner, "{edge:?}");
            // The constants carry it (a 60 px dock: k = 1), and the outline scales with the dock.
            let geom = Geometry::new(rect, MONITOR).unwrap();
            let p = frame_params(&geom, &geom, &Tint::GLASS, &[], shape);
            assert_eq!((p.radius, p.inner), (knob::RADIUS, inner));
            let past = knob::RADIUS + knob::BEVEL;
            let grown = if edge == DockEdge::Bottom { (0.0, past) } else { (past, 0.0) };
            assert_eq!((p.grow_top, p.grow_bottom), grown, "{edge:?}");
            assert_eq!(outline(shape, 1.5).radius, knob::RADIUS * 1.5);
            assert!(outline(shape, 1.5).grow_top.max(outline(shape, 1.5).grow_bottom) >= (knob::RADIUS + knob::BEVEL) * 1.5);
        }
    }

    #[test]
    fn pill_glass_keeps_all_corners() {
        let dock = [1400.0, 60.0];
        for edge in [DockEdge::Bottom, DockEdge::Top] {
            let shape = GlassShape { shape: DockShape::Pill, edge };
            let o = outline(shape, 1.0);
            // v1 and the spike's look, whatever the edge: nothing grown, lit from the top-left.
            assert_eq!(o, Outline { radius: knob::RADIUS, grow_top: 0.0, grow_bottom: 0.0, inner: -1.0 });
            for corner in [[0.5, 0.5], [1399.5, 0.5], [0.5, 59.5], [1399.5, 59.5]] {
                assert_eq!(coverage(sd_outline(corner, dock, &o)), 0.0, "{edge:?} corner {corner:?}");
            }
            // The rim runs round all four sides.
            for side in [[700.0, 0.5], [700.0, 59.5], [0.5, 30.0], [1399.5, 30.0]] {
                assert!((-sd_outline(side, dock, &o) - 0.5).abs() < 1e-3, "{edge:?} side {side:?}");
            }
            let geom = dock_at(260, 1660);
            let p = frame_params(&geom, &geom, &Tint::GLASS, &[], shape);
            assert_eq!((p.radius, p.grow_top, p.grow_bottom, p.inner), (knob::RADIUS, 0.0, 0.0, -1.0));
        }
        assert_eq!(GlassShape::default(), GlassShape { shape: DockShape::Pill, edge: DockEdge::Bottom });
    }

    /// The v1 dock at 100 %, and the same dock 46 px wider (an app opened), re-centred.
    fn dock_at(left: i32, right: i32) -> Geometry {
        Geometry::new(Rect { left, top: 1014, right, bottom: 1074 }, MONITOR).unwrap()
    }

    #[test]
    fn a_width_change_keeps_the_swap_chain_buffers() {
        let before = dock_at(260, 1660);
        let alloc = swap_alloc(&before);
        assert_eq!(alloc, (1920, 120));
        // Wider, narrower, the widest a dock gets, and the S/L heights: no ResizeBuffers.
        for g in [dock_at(237, 1683), dock_at(400, 1520), dock_at(16, 1904)] {
            assert_eq!(needs_buffer_resize(alloc, &g), None);
        }
        let taller = Geometry::new(Rect { left: 260, top: 1004, right: 1660, bottom: 1074 }, MONITOR).unwrap();
        assert_eq!(needs_buffer_resize(alloc, &taller), None);
        // Only a dock more than twice as tall (a DPI jump without a rebuild) reallocates.
        let huge = Geometry::new(Rect { left: 260, top: 940, right: 1660, bottom: 1074 }, MONITOR).unwrap();
        assert_eq!(needs_buffer_resize(alloc, &huge), Some((1920, 268)));
    }

    #[test]
    fn the_last_crop_maps_onto_the_resized_dock() {
        let old = dock_at(260, 1660);
        assert_eq!(crop_offset(&old, &old), [32.0, 32.0]);
        // 46 px wider, re-centred 23 px to the left: the old crop starts 9 px left of it.
        assert_eq!(crop_offset(&dock_at(237, 1683), &old), [9.0, 32.0]);
        // Narrower: the old crop reaches further left.
        assert_eq!(crop_offset(&dock_at(400, 1520), &old), [172.0, 32.0]);
    }
}
