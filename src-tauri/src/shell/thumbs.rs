//! Live DWM thumbnails of other apps' windows (v2 spec §5.7, §5.8): the hover previews and the
//! minimize animation both draw one window inside one of ours with `DwmRegisterThumbnail`. DWM
//! composes them; nothing of ours repaints while they show.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE,
    DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
};

use super::geometry::Rect;

/// `src` drawn by DWM inside `dest`, until dropped (RAII over `DwmRegisterThumbnail` /
/// `DwmUnregisterThumbnail`). It also vanishes on its own when either window is destroyed.
#[derive(Debug)]
pub struct Thumbnail {
    id: isize,
    src: isize,
}

/// What a thumbnail shows, and where: [`Thumbnail::set`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThumbProps {
    /// In `dest`'s client area, physical px.
    pub dest: Rect,
    /// The part of the source window to show (window coordinates, physical px); `None` for all of it.
    pub source: Option<Rect>,
    /// 255 = opaque.
    pub opacity: u8,
    pub visible: bool,
}

impl Thumbnail {
    /// Registers `src` as a thumbnail inside `dest` (one of our top-level windows). Fails for a
    /// window DWM won't thumbnail (gone, or not top-level).
    pub fn register(dest: HWND, src: HWND) -> windows::core::Result<Self> {
        let id = unsafe { DwmRegisterThumbnail(dest, src) }?;
        Ok(Thumbnail { id, src: src.0 as isize })
    }

    /// The window it shows.
    pub fn source(&self) -> isize {
        self.src
    }

    /// The source window's size as DWM sees it (physical px), or `None` if DWM can't tell.
    pub fn source_size(&self) -> Option<(i32, i32)> {
        let s = unsafe { DwmQueryThumbnailSourceSize(self.id) }.ok()?;
        (s.cx > 0 && s.cy > 0).then_some((s.cx, s.cy))
    }

    /// Shows it at `rect` (physical px, in the destination's client area), fully opaque, the
    /// whole source window, or hides it.
    pub fn set_dest(&self, rect: Rect, visible: bool) -> windows::core::Result<()> {
        self.set(ThumbProps { dest: rect, source: None, opacity: 255, visible })
    }

    /// Updates every property at once (one `DwmUpdateThumbnailProperties`).
    pub fn set(&self, p: ThumbProps) -> windows::core::Result<()> {
        let mut flags = DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_SOURCECLIENTAREAONLY;
        if p.source.is_some() {
            flags |= DWM_TNP_RECTSOURCE;
        }
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: flags,
            rcDestination: RECT::from(p.dest),
            rcSource: p.source.map(RECT::from).unwrap_or_default(),
            opacity: p.opacity,
            fVisible: p.visible.into(),
            fSourceClientAreaOnly: false.into(),
        };
        unsafe { DwmUpdateThumbnailProperties(self.id, &props) }
    }
}

impl Drop for Thumbnail {
    fn drop(&mut self) {
        // Fails only if DWM already dropped it (its window is gone): nothing left to free.
        let _ = unsafe { DwmUnregisterThumbnail(self.id) };
    }
}

/// The largest rect with `source`'s aspect ratio that fits in `slot`, centered in it. A source
/// size DWM couldn't give (`None`, or empty) fills the slot.
pub fn fit(source: Option<(i32, i32)>, slot: Rect) -> Rect {
    let Some((sw, sh)) = source.filter(|&(w, h)| w > 0 && h > 0) else { return slot };
    let (w, h) = (f64::from(slot.width()), f64::from(slot.height()));
    let ratio = f64::from(sw) / f64::from(sh);
    // Wider than the slot: limited by its width; taller: by its height.
    let (fw, fh) = if ratio >= w / h { (w, (w / ratio).round()) } else { ((h * ratio).round(), h) };
    let (fw, fh) = (fw as i32, fh as i32);
    let left = slot.left + (slot.width() - fw) / 2;
    let top = slot.top + (slot.height() - fh) / 2;
    Rect { left, top, right: left + fw, bottom: top + fh }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_the_aspect_ratio_and_centers() {
        let slot = Rect { left: 10, top: 20, right: 210, bottom: 144 }; // 200 x 124
        // A 16:9 window is limited by the slot's width: 200 x 112.5 -> 113, centered vertically.
        assert_eq!(fit(Some((1600, 900)), slot), Rect { left: 10, top: 25, right: 210, bottom: 138 });
        // A tall window is limited by its height: 62 x 124, centered horizontally.
        assert_eq!(fit(Some((500, 1000)), slot), Rect { left: 79, top: 20, right: 141, bottom: 144 });
        // Exactly the slot's ratio fills it.
        assert_eq!(fit(Some((400, 248)), slot), slot);
    }
    #[test]
    fn fit_without_a_source_size_fills_the_slot() {
        let slot = Rect { left: 0, top: 0, right: 200, bottom: 124 };
        assert_eq!(fit(None, slot), slot);
        assert_eq!(fit(Some((0, 300)), slot), slot);
    }
}
