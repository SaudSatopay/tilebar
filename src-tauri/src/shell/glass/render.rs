//! The glass renderer (v2 spec §5.1 steps 1 and 4), ported from the glass spike: a D3D11 device on
//! the dock monitor's adapter, a DirectComposition target on the dock HWND *below* the WebView2
//! (`topmost = FALSE`), a premultiplied composition swap chain as its content, and the 5-pass
//! shader in `shader.hlsl`. Task B1 found the `IDCompositionSurface` no cheaper than the swap
//! chain while a capture runs, so the spike's swap chain stays.
//!
//! Not thread-safe by itself: the glass module keeps it behind a mutex. The device is
//! multithread-protected because the capture callback copies crops on another thread.

use anyhow::{anyhow, Context};
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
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
    _pad: [f32; 2],
    tiles: [[f32; 4]; MAX_TILES],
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
    geom: Geometry,
    /// A crop has been copied since the last (re)size.
    have_src: bool,
}

// SAFETY: the COM objects are free-threaded (the device is multithread-protected, DComp and DXGI
// objects are agile), and the glass module only touches the renderer under its mutex.
unsafe impl Send for Renderer {}

impl Renderer {
    /// Builds the device-side objects and attaches an (empty, transparent) glass visual to `dock`.
    pub fn new(dev: ID3D11Device, ctx: ID3D11DeviceContext, dock: HWND, geom: Geometry) -> anyhow::Result<Renderer> {
        unsafe {
            let vs_code = compile("vs_main", "vs_5_0")?;
            let blur_code = compile("ps_blur", "ps_5_0")?;
            let final_code = compile("ps_final", "ps_5_0")?;
            let (mut vs, mut ps_blur, mut ps_final) = (None, None, None);
            dev.CreateVertexShader(&vs_code, None, Some(&mut vs))?;
            dev.CreatePixelShader(&blur_code, None, Some(&mut ps_blur))?;
            dev.CreatePixelShader(&final_code, None, Some(&mut ps_final))?;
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

            let (w, h) = geom.dock_size();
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
                have_src: false,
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

    /// Whether a crop has been copied since the last (re)size: the glass can render.
    pub fn has_crop(&self) -> bool {
        self.have_src
    }

    /// Follows the dock to `geom`. A new size resizes the swap chain and the crop textures, and
    /// needs a fresh crop before the next render.
    pub fn resize(&mut self, geom: Geometry) -> anyhow::Result<()> {
        if geom == self.geom {
            return Ok(());
        }
        if geom.crop_size() != self.geom.crop_size() {
            self.crop = CropTextures::new(&self.dev, geom.crop_size())?;
        }
        if geom.dock_size() != self.geom.dock_size() {
            let (w, h) = geom.dock_size();
            self.back_rtv = None;
            unsafe {
                self.ctx.OMSetRenderTargets(None, None);
                self.ctx.Flush();
                self.swap.ResizeBuffers(2, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0)).context("ResizeBuffers")?;
            }
            self.back_rtv = Some(self.make_back_rtv()?);
        }
        self.geom = geom;
        self.have_src = false;
        Ok(())
    }

    /// Copies the dock's margin crop out of a capture frame (`frame`, monitor-sized). Called on
    /// the capture callback thread; queues GPU work only.
    pub fn copy_crop(&mut self, frame: &ID3D11Texture2D) {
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
        self.have_src = true;
    }

    /// Renders the latest crop with `tint` and the `tiles` (dock-relative physical px) and
    /// presents it. Blocks ≈ 50 ms in `Present` while a capture session runs (Task B1).
    pub fn render(&mut self, tint: &Tint, tiles: &[Rect]) -> anyhow::Result<()> {
        let (sw, sh) = self.geom.crop_size();
        let (dw, dh) = self.geom.dock_size();
        let k = (f64::from(dh) / KNOB_HEIGHT) as f32;
        let (c, w) = (self.geom.clip, self.geom.want);
        let mut p = Params {
            src_size: [sw as f32, sh as f32],
            dock_size: [dw as f32, dh as f32],
            margin: [self.geom.margin as f32; 2],
            valid: [(c.left - w.left) as f32, (c.top - w.top) as f32, (c.right - w.left) as f32, (c.bottom - w.top) as f32],
            tint: [tint.rgb[0], tint.rgb[1], tint.rgb[2], tint.alpha],
            radius: knob::RADIUS * k,
            bevel: knob::BEVEL * k,
            refract: knob::REFRACT * k,
            rim: tint.rim,
            sat: tint.saturation,
            edge: knob::EDGE_SHARP,
            tile_radius: knob::TILE_RADIUS * k,
            highlight: tint.highlight,
            ..Default::default()
        };
        for (slot, t) in p.tiles.iter_mut().zip(tiles.iter().take(MAX_TILES)) {
            *slot = [t.left as f32, t.top as f32, t.right as f32, t.bottom as f32];
        }
        p.tile_count = tiles.len().min(MAX_TILES) as f32;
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
            // Pass 5: the glass, at dock size, into the back buffer.
            ctx.PSSetShaderResources(0, Some(&[None]));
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
        // 7 rows of 16 bytes, then 16 tile rects.
        assert_eq!(size_of::<Params>(), 7 * 16 + MAX_TILES * 16);
    }
}
