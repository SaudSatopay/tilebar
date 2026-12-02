//! The backdrop capture: a Windows.Graphics.Capture session on the dock's monitor (v2 spec §5.1
//! step 2). Each frame's dirty rects decide whether it changed what is behind the dock
//! ([`frame_touches_dock`]); only those frames are copied (the margin crop) and passed on. The
//! `FrameArrived` callback never renders or presents and allocates nothing once warm.

use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Context;
use windows::core::Interface;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureDirtyRegionMode, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use super::super::geometry::Rect;

/// Whether a capture frame with these `dirty` rects (monitor-relative physical px) changed what is
/// behind the dock (`dock`, its window rect in the same space). False when every rect lies inside
/// `dock` (the dock's own presents and WebView2 repaints, which DWM still reports although the
/// capture excludes the window; the spike's feedback loop) or misses `dock` grown by `margin` (the
/// blur radius plus the refraction reach). An empty list is false too.
pub fn frame_touches_dock(dirty: &[Rect], dock: Rect, margin: i32) -> bool {
    let near = Rect { left: dock.left - margin, top: dock.top - margin, right: dock.right + margin, bottom: dock.bottom + margin };
    dirty.iter().any(|r| !inside(r, &dock) && intersects(r, &near))
}

/// The capture can't report dirty regions on this Windows build (fix round 1, I3). Without them
/// every frame would count as a change and the dock's own presents would feed a render loop, so
/// the glass doesn't run: the worker falls back to the tint for good.
#[derive(Debug)]
pub struct NoDirtyRegions;

impl std::fmt::Display for NoDirtyRegions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the capture can't report dirty regions on this Windows build")
    }
}

impl std::error::Error for NoDirtyRegions {}

/// The result of asking the session for dirty regions (`SetDirtyRegionMode(ReportOnly)`).
pub fn require_dirty_regions(set: windows::core::Result<()>) -> Result<(), NoDirtyRegions> {
    set.map_err(|_| NoDirtyRegions)
}

fn inside(r: &Rect, outer: &Rect) -> bool {
    r.left >= outer.left && r.top >= outer.top && r.right <= outer.right && r.bottom <= outer.bottom
}

fn intersects(a: &Rect, b: &Rect) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// A running capture of one monitor. Dropping it stops the session.
pub struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    token: i64,
}

// SAFETY: WinRT capture objects are agile; the glass thread owns this and only starts/stops it.
unsafe impl Send for Capture {}

/// What the `FrameArrived` callback hands on: the monitor-sized frame texture, the frame's content
/// size, and its dirty rects (monitor-relative). A frame whose dirty rects can't be read is
/// dropped; a session that can't report them never starts ([`NoDirtyRegions`]).
pub type OnFrame = dyn Fn(&ID3D11Texture2D, (i32, i32), &[Rect]) + Send + Sync;

impl Capture {
    /// Starts capturing `monitor` with frames on `dev`: 2 free-threaded buffers, no cursor, no
    /// yellow border, dirty regions reported (v2 spec §5.1 step 2). `on_frame` runs on a capture
    /// thread for every frame.
    pub fn start(dev: &ID3D11Device, monitor: HMONITOR, on_frame: Arc<OnFrame>) -> anyhow::Result<Capture> {
        unsafe {
            let dxgi: IDXGIDevice = dev.cast()?;
            let d3d: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForMonitor(monitor).context("CreateForMonitor")?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
            let session = pool.CreateCaptureSession(&item)?;
            if let Err(e) = session.SetIsCursorCaptureEnabled(false) {
                tracing::warn!("glass: IsCursorCaptureEnabled(false) failed: {e}");
            }
            // Otherwise a yellow border would sit round the monitor for as long as the glass runs.
            session.SetIsBorderRequired(false).context("the capture border can't be turned off")?;
            // Newer WGC (Insider 26300 has it). Without dirty regions the dock's own presents would
            // count as changes and feed a render loop: no glass at all (fix round 1, I3).
            require_dirty_regions(session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly))?;
            // Reused for every frame, so the callback allocates nothing once warm.
            let rects: Mutex<Vec<Rect>> = Mutex::new(Vec::with_capacity(32));
            let token = pool.FrameArrived(&TypedEventHandler::new(
                move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
                    let pool = pool.ok()?;
                    let frame = pool.TryGetNextFrame()?;
                    let content = frame.ContentSize()?;
                    let tex: ID3D11Texture2D = frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
                    let mut buf = rects.lock().unwrap_or_else(PoisonError::into_inner);
                    buf.clear();
                    // A frame whose rects can't be read is dropped (the `?`), never counted as a change.
                    let regions = frame.DirtyRegions()?;
                    for i in 0..regions.Size()? {
                        let r = regions.GetAt(i)?;
                        buf.push(Rect { left: r.X, top: r.Y, right: r.X + r.Width, bottom: r.Y + r.Height });
                    }
                    on_frame(&tex, (content.Width, content.Height), &buf);
                    drop(buf);
                    frame.Close()?;
                    Ok(())
                },
            ))?;
            session.StartCapture().context("StartCapture")?;
            Ok(Capture { pool, session, token })
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spike's dock, monitor-relative.
    const DOCK: Rect = Rect { left: 260, top: 850, right: 1660, bottom: 910 };
    const MARGIN: i32 = 32;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect { left, top, right, bottom }
    }

    #[test]
    fn self_dirty_only_is_dropped() {
        assert!(!frame_touches_dock(&[DOCK], DOCK, MARGIN));
    }

    #[test]
    fn dirty_inside_dock_is_dropped() {
        // A caret blinking in a tile, and a WebView2 repaint of part of the dock.
        assert!(!frame_touches_dock(&[r(1500, 860, 1502, 874), r(300, 853, 900, 907)], DOCK, MARGIN));
    }

    #[test]
    fn dirty_overlapping_margin_touches() {
        // A window moving just above the dock: inside the margin, not the dock itself.
        assert!(frame_touches_dock(&[r(400, 700, 760, 830)], DOCK, MARGIN));
        // A rect straddling the dock's edge is real backdrop change, not self-dirty.
        assert!(frame_touches_dock(&[r(200, 840, 560, 940)], DOCK, MARGIN));
        // One real rect among self-dirty ones is enough.
        assert!(frame_touches_dock(&[DOCK, r(1650, 900, 1700, 950)], DOCK, MARGIN));
    }

    #[test]
    fn dirty_far_away_is_dropped() {
        assert!(!frame_touches_dock(&[r(40, 140, 240, 240)], DOCK, MARGIN));
        // Just past the margin above the dock (rects are half-open).
        assert!(!frame_touches_dock(&[r(400, 700, 760, 818)], DOCK, MARGIN));
    }

    #[test]
    fn empty_dirty_list_is_dropped() {
        assert!(!frame_touches_dock(&[], DOCK, MARGIN));
    }
}
