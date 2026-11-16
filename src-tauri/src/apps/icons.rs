//! App icons (spec §5.4): extracted with `IShellItemImageFactory` (exes, `.lnk`, Store apps),
//! cached on disk as PNG and served to the webview by the `dockimg` URI scheme, so no image
//! bytes travel over IPC.
//!
//! URLs: `http://dockimg.localhost/icon/<hash>.png` (from `cache\icon`) and
//! `http://dockimg.localhost/art/<hash>.png` (from `cache\art`, written by Now Playing).

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context};
use tauri::http::{header, Response, StatusCode};
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::Storage::EnhancedStorage::PKEY_FileDescription;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    IShellItem, IShellItem2, IShellItemImageFactory, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY,
    SIIGBF_ICONONLY,
};

use super::ComGuard;
use crate::config::{data_dir, LaunchTarget};

/// The URI scheme; the webview reaches it as `http://dockimg.localhost/`.
pub const SCHEME: &str = "dockimg";
const ICON_URL: &str = "http://dockimg.localhost/icon/";

/// `%APPDATA%\Tilebar\cache`.
pub fn cache_dir() -> PathBuf {
    data_dir().join("cache")
}

/// The icon of `target` (`Path`: exe, `.lnk` or any file; `Aumid`: a Store or shell app) as a
/// `px`×`px` PNG in `cache\icon`, extracted on first use. Cache key: hash of the path (or
/// AUMID), its modified time and `px`. Initializes COM on the calling thread if needed.
pub fn icon_png(target: &LaunchTarget, px: u32) -> anyhow::Result<PathBuf> {
    let (source, stamp) = match target {
        LaunchTarget::Path(p) => (p.clone(), modified_secs(Path::new(p))),
        LaunchTarget::Aumid(a) => (apps_folder(a), 0),
    };
    let file = cache_dir().join("icon").join(cache_file_name(&source, stamp, px));
    if file.is_file() {
        return Ok(file);
    }
    let _com = ComGuard::new();
    let (w, h, rgba) = extract(&source, px).with_context(|| format!("icon for {target:?}"))?;
    write_png(&file, w, h, rgba)?;
    Ok(file)
}

/// The URL that serves a file `icon_png` returned.
pub fn icon_url(file: &Path) -> String {
    format!("{ICON_URL}{}", file.file_name().map(|f| f.to_string_lossy()).unwrap_or_default())
}

/// A display name for an app that isn't pinned: the Start menu name for an AUMID, the
/// exe's file description for a path. Initializes COM on the calling thread if needed.
pub fn display_name(target: &LaunchTarget) -> Option<String> {
    let _com = ComGuard::new();
    unsafe {
        let s = match target {
            LaunchTarget::Aumid(a) => {
                let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(apps_folder(a)), None).ok()?;
                take_pwstr(item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?)
            }
            LaunchTarget::Path(p) => {
                let item: IShellItem2 = SHCreateItemFromParsingName(&HSTRING::from(p.as_str()), None).ok()?;
                take_pwstr(item.GetString(&PKEY_FileDescription).ok()?)
            }
        };
        Some(s.trim().to_owned()).filter(|s| !s.is_empty())
    }
}

/// Cache file name: FNV-1a 64 of `source` (case-folded), `stamp` and `px`, as hex.
pub fn cache_file_name(source: &str, stamp: u64, px: u32) -> String {
    let key = format!("{}|{stamp}|{px}", source.to_lowercase());
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{hash:016x}.png")
}

/// The cache file a `dockimg` URL path names: `/icon/<name>.png` or `/art/<name>.png`, where
/// `<name>` is ASCII letters, digits, `-` or `_`. Anything else (`..`, other folders, other
/// extensions) is refused.
pub fn resolve_request(cache: &Path, url_path: &str) -> Option<PathBuf> {
    let (dir, file) = url_path.strip_prefix('/')?.split_once('/')?;
    if !matches!(dir, "icon" | "art") {
        return None;
    }
    let stem = file.strip_suffix(".png")?;
    let safe = !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    safe.then(|| cache.join(dir).join(file))
}

/// Registers the `dockimg` scheme on the Tauri builder.
pub fn register_protocol<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    builder.register_uri_scheme_protocol(SCHEME, |_ctx, request| serve(&cache_dir(), request.uri().path()))
}

fn serve(cache: &Path, url_path: &str) -> Response<Cow<'static, [u8]>> {
    let found = resolve_request(cache, url_path).and_then(|p| std::fs::read(p).ok());
    let builder = Response::builder();
    let response = match found {
        // Content-addressed: a changed icon gets a new name, so it can be cached forever.
        Some(bytes) => builder
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/png")
            .header(header::CACHE_CONTROL, "max-age=31536000, immutable")
            .body(Cow::Owned(bytes)),
        None => builder.status(StatusCode::NOT_FOUND).body(Cow::Borrowed(&[][..])),
    };
    response.unwrap_or_else(|e| {
        tracing::warn!("dockimg response: {e}");
        Response::new(Cow::Borrowed(&[][..]))
    })
}

/// The shell path that opens (or names) a Start-menu app by AUMID.
pub(crate) fn apps_folder(aumid: &str) -> String {
    format!(r"shell:AppsFolder\{aumid}")
}

/// Whether `shell:AppsFolder\<aumid>` names an app (a Start-menu entry or a packaged app), so
/// launching through it works. Initializes COM on the calling thread if needed.
pub fn apps_folder_resolves(aumid: &str) -> bool {
    let _com = ComGuard::new();
    unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(apps_folder(aumid)), None) }.is_ok()
}

fn modified_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Copies a COM-allocated string and frees it.
unsafe fn take_pwstr(p: PWSTR) -> String {
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

/// (width, height, straight-alpha RGBA) of the shell's icon for `source`, fitted to `px`.
fn extract(source: &str, px: u32) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(source), None)?;
        let size = SIZE { cx: px as i32, cy: px as i32 };
        // SIIGBF_RESIZETOFIT (0) | ICONONLY: the icon, never a content thumbnail.
        let hbm = factory.GetImage(size, SIIGBF_ICONONLY)?;
        let pixels = bitmap_bgra(hbm);
        let _ = DeleteObject(hbm.into());
        let (w, h, bgra) = pixels?;
        Ok((w, h, to_straight_rgba(bgra)))
    }
}

/// The bitmap's pixels as top-down 32-bit BGRA.
unsafe fn bitmap_bgra(hbm: HBITMAP) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let mut bm = BITMAP::default();
    if unsafe { GetObjectW(hbm.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut BITMAP as _)) } == 0 {
        bail!("GetObjectW failed");
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
    if w <= 0 || h <= 0 || w > 1024 || h > 1024 {
        bail!("unexpected icon size {w}x{h}");
    }
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let dc = unsafe { GetDC(None) };
    let lines = unsafe { GetDIBits(dc, hbm, 0, h as u32, Some(buf.as_mut_ptr() as _), &mut info, DIB_RGB_COLORS) };
    unsafe { ReleaseDC(None, dc) };
    if lines != h {
        bail!("GetDIBits copied {lines} of {h} lines");
    }
    Ok((w as u32, h as u32, buf))
}

/// BGRA (premultiplied, as the shell hands it out) → straight RGBA. An image with no alpha at
/// all is an old-style opaque icon; one where some colour exceeds its alpha was never
/// premultiplied and is kept as is.
pub fn to_straight_rgba(mut px: Vec<u8>) -> Vec<u8> {
    let has_alpha = px.chunks_exact(4).any(|p| p[3] != 0);
    let premultiplied = px.chunks_exact(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
    for p in px.chunks_exact_mut(4) {
        let (b, g, r, a) = (p[0], p[1], p[2], p[3]);
        let unmul = |c: u8| -> u8 {
            if premultiplied && a > 0 && a < 255 { ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8 } else { c }
        };
        p.copy_from_slice(&[unmul(r), unmul(g), unmul(b), if has_alpha { a } else { 255 }]);
    }
    px
}

/// Writes the PNG next to its final name, then renames it into place.
fn write_png(file: &Path, w: u32, h: u32, rgba: Vec<u8>) -> anyhow::Result<()> {
    use image::ImageEncoder;
    let dir = file.parent().context("icon path has no folder")?;
    std::fs::create_dir_all(dir)?;
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png).write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)?;
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, &png)?;
    if let Err(e) = std::fs::rename(&tmp, file) {
        let _ = std::fs::remove_file(&tmp);
        // Another thread may have written the same icon meanwhile.
        if !file.is_file() {
            return Err(e.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_name_depends_on_path_mtime_and_size_not_case() {
        let a = cache_file_name(r"C:\A\app.exe", 10, 32);
        assert_eq!(a, cache_file_name(r"c:\a\APP.EXE", 10, 32));
        assert_ne!(a, cache_file_name(r"C:\A\app.exe", 11, 32));
        assert_ne!(a, cache_file_name(r"C:\A\app.exe", 10, 48));
        assert_ne!(a, cache_file_name(r"C:\A\other.exe", 10, 32));
        assert!(a.len() == 20 && a.ends_with(".png"));
    }

    #[test]
    fn requests_resolve_only_to_icon_and_art_pngs() {
        let cache = Path::new(r"C:\cache");
        assert_eq!(resolve_request(cache, "/icon/0123abcd.png"), Some(cache.join("icon").join("0123abcd.png")));
        assert_eq!(resolve_request(cache, "/art/a-b_c.png"), Some(cache.join("art").join("a-b_c.png")));
        for bad in ["/icon/../config.json", "/icon/..%2Fx.png", "/logs/x.png", "/icon/x.txt", "/icon/.png", "/icon/a/b.png", "icon/x.png", "/icon/x.png/"] {
            assert_eq!(resolve_request(cache, bad), None, "{bad}");
        }
    }

    #[test]
    fn straight_alpha_conversion() {
        // Premultiplied half-transparent white → white at alpha 128; opaque and clear unchanged.
        let px = to_straight_rgba(vec![128, 128, 128, 128, 10, 20, 30, 255, 0, 0, 0, 0]);
        assert_eq!(px, vec![255, 255, 255, 128, 30, 20, 10, 255, 0, 0, 0, 0]);
        // No alpha anywhere: opaque.
        assert_eq!(to_straight_rgba(vec![1, 2, 3, 0]), vec![3, 2, 1, 255]);
        // Colour above alpha: not premultiplied, kept.
        assert_eq!(to_straight_rgba(vec![200, 0, 0, 100]), vec![0, 0, 200, 100]);
    }

    /// `TILEBAR_ICON_TEST=<path or aumid:ID> cargo test icon_from_env -- --ignored --nocapture`
    #[test]
    #[ignore = "extracts a given icon into the cache; run with --ignored"]
    fn icon_from_env() {
        let Ok(spec) = std::env::var("TILEBAR_ICON_TEST") else { return };
        let target = match spec.strip_prefix("aumid:") {
            Some(a) => LaunchTarget::Aumid(a.into()),
            None => LaunchTarget::Path(spec),
        };
        println!("icon: {}", icon_png(&target, 32).unwrap().display());
    }

    /// Extra AUMIDs to report on: `TILEBAR_AUMIDS=a;b cargo test apps_folder -- --ignored --nocapture`
    #[test]
    #[ignore = "queries this PC's Start menu; run with --ignored"]
    fn apps_folder_resolves_registered_apps_only() {
        assert!(apps_folder_resolves("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));
        assert!(apps_folder_resolves("Microsoft.Windows.Explorer"));
        assert!(!apps_folder_resolves("Tilebar.No.Such.App"));
        for a in std::env::var("TILEBAR_AUMIDS").unwrap_or_default().split(';').filter(|a| !a.is_empty()) {
            println!("{a}: {}", apps_folder_resolves(a));
        }
    }

    #[test]
    #[ignore = "extracts real icons into the cache; run with --ignored"]
    fn extracts_an_exe_icon() {
        let exe = std::env::var("SystemRoot").unwrap() + r"\explorer.exe";
        let png = icon_png(&LaunchTarget::Path(exe), 32).unwrap();
        assert!(png.is_file());
    }
}
