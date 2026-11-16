//! The `dockimg` URI scheme: serves the cached PNGs under `%APPDATA%\Tilebar\cache` to the
//! webviews as `http://dockimg.localhost/<kind>/<name>.png`, with `<kind>` `icon` (app icons,
//! written by `apps::icons`) or `art` (album art, written by `services::media`). Files are
//! content-addressed (the name is a hash), so responses are cacheable forever and no image bytes
//! travel over IPC. This module is the scheme's only owner: `lib.rs` registers `handle` once.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use tauri::http::{header, Request, Response, StatusCode};
use tauri::{Runtime, UriSchemeContext, UriSchemeResponder};

use crate::config;

pub const SCHEME: &str = "dockimg";

/// Subfolders of the cache that the scheme serves.
const KINDS: [&str; 2] = ["icon", "art"];

/// `%APPDATA%\Tilebar\cache`, the root the scheme serves from.
fn cache_root() -> PathBuf {
    config::data_dir().join("cache")
}

/// `%APPDATA%\Tilebar\cache\<kind>`.
pub fn cache_dir(kind: &str) -> PathBuf {
    cache_root().join(kind)
}

/// The URL under which the webviews load `cache\<kind>\<file>`.
pub fn url(kind: &str, file: &str) -> String {
    format!("http://{SCHEME}.localhost/{kind}/{file}")
}

/// The cache file a request path names: `/<kind>/<name>.png` with a served `kind` and a name of
/// ASCII letters, digits, `-` and `_` only (no traversal, no subfolders).
pub fn resolve(cache_root: &Path, path: &str) -> Option<PathBuf> {
    let (kind, file) = path.strip_prefix('/')?.split_once('/')?;
    let name = file.strip_suffix(".png")?;
    let name_ok = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    (KINDS.contains(&kind) && name_ok).then(|| cache_root.join(kind).join(file))
}

fn respond(cache_root: &Path, path: &str) -> Response<Cow<'static, [u8]>> {
    let body = resolve(cache_root, path).and_then(|p| std::fs::read(p).ok());
    let builder = Response::builder();
    let response = match body {
        // Content-addressed: a changed image gets a new name, so it can be cached forever.
        Some(bytes) => builder
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/png")
            .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
            .body(Cow::Owned(bytes)),
        None => builder.status(StatusCode::NOT_FOUND).body(Cow::Borrowed(&[][..])),
    };
    response.unwrap_or_else(|e| {
        tracing::warn!("dockimg response: {e}");
        Response::new(Cow::Borrowed(&[][..]))
    })
}

/// The scheme's handler, for `Builder::register_asynchronous_uri_scheme_protocol(SCHEME, handle)`.
/// Reads the file on a blocking-pool thread, off the webview's thread.
pub fn handle<R: Runtime>(_ctx: UriSchemeContext<'_, R>, request: Request<Vec<u8>>, responder: UriSchemeResponder) {
    let path = request.uri().path().to_owned();
    tauri::async_runtime::spawn_blocking(move || {
        responder.respond(respond(&cache_root(), &path));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_icon_and_art_files() {
        let root = Path::new(r"C:\cache");
        assert_eq!(resolve(root, "/art/0f1e2d3c4b5a6978.png"), Some(root.join("art").join("0f1e2d3c4b5a6978.png")));
        assert_eq!(resolve(root, "/icon/app_icon-48.png"), Some(root.join("icon").join("app_icon-48.png")));
    }

    #[test]
    fn rejects_traversal_other_folders_and_other_types() {
        let root = Path::new(r"C:\cache");
        for bad in [
            "/art/../config.json",
            "/art/..%2fconfig.png",
            "/art/a/b.png",
            "/art/.png",
            "/art/a.jpg",
            "/logs/a.png",
            "/art",
            "art/a.png",
            "/art/a b.png",
        ] {
            assert_eq!(resolve(root, bad), None, "{bad}");
        }
    }

    /// Moved here with the protocol from `apps::icons` (Task 8).
    #[test]
    fn requests_resolve_only_to_icon_and_art_pngs() {
        let cache = Path::new(r"C:\cache");
        assert_eq!(resolve(cache, "/icon/0123abcd.png"), Some(cache.join("icon").join("0123abcd.png")));
        assert_eq!(resolve(cache, "/art/a-b_c.png"), Some(cache.join("art").join("a-b_c.png")));
        for bad in ["/icon/../config.json", "/icon/..%2Fx.png", "/logs/x.png", "/icon/x.txt", "/icon/.png", "/icon/a/b.png", "icon/x.png", "/icon/x.png/"] {
            assert_eq!(resolve(cache, bad), None, "{bad}");
        }
    }

    #[test]
    fn serves_a_cached_png_and_404s_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("art")).unwrap();
        std::fs::write(dir.path().join("art").join("abc.png"), b"png-bytes").unwrap();

        let ok = respond(dir.path(), "/art/abc.png");
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(ok.body().as_ref(), b"png-bytes");

        assert_eq!(respond(dir.path(), "/art/missing.png").status(), StatusCode::NOT_FOUND);
        assert_eq!(respond(dir.path(), "/art/../abc.png").status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn serves_icons_too() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("icon")).unwrap();
        std::fs::write(dir.path().join("icon").join("0123abcd.png"), b"icon-bytes").unwrap();

        let ok = respond(dir.path(), "/icon/0123abcd.png");
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.body().as_ref(), b"icon-bytes");
        assert_eq!(respond(dir.path(), "/icon/missing.png").status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn url_matches_the_windows_custom_protocol_origin() {
        assert_eq!(url("art", "abc.png"), "http://dockimg.localhost/art/abc.png");
        assert_eq!(url("icon", "0123abcd.png"), "http://dockimg.localhost/icon/0123abcd.png");
    }
}
