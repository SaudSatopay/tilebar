//! Opening Windows Settings pages (`ms-settings:` URIs) from tiles.

const SCHEME: &str = "ms-settings:";
/// Longer than any real Settings page id.
const MAX_LEN: usize = 128;

/// Whether `uri` is a plain Windows Settings page URI, e.g. `ms-settings:batterysaver`: the
/// `ms-settings:` scheme (any case) followed by a page id of ASCII letters, digits, `-`, `_`
/// or `.` (possibly empty, which opens Settings' home page). Everything else is rejected, so
/// the webview cannot launch arbitrary URIs or programs through this command.
pub fn is_allowed_settings_uri(uri: &str) -> bool {
    if uri.len() > MAX_LEN {
        return false;
    }
    match (uri.get(..SCHEME.len()), uri.get(SCHEME.len()..)) {
        (Some(scheme), Some(page)) => {
            scheme.eq_ignore_ascii_case(SCHEME)
                && page.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        }
        _ => false,
    }
}

/// Opens a Windows Settings page. Only `ms-settings:` URIs are accepted
/// (`is_allowed_settings_uri`). Synchronous, so it runs on the main thread, whose COM
/// apartment `ShellExecuteExW` needs.
#[tauri::command]
pub fn open_settings(uri: String) -> Result<(), String> {
    if !is_allowed_settings_uri(&uri) {
        tracing::warn!("open_settings: rejected {uri:?}");
        return Err(format!("not an ms-settings: URI: {uri:?}"));
    }
    tauri_plugin_opener::open_url(&uri, None::<&str>).map_err(|e| {
        tracing::warn!("open_settings: opening {uri} failed: {e}");
        e.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_pages_are_allowed() {
        for uri in ["ms-settings:batterysaver", "ms-settings:network-wifi", "ms-settings:bluetooth", "MS-Settings:sound", "ms-settings:"] {
            assert!(is_allowed_settings_uri(uri), "{uri}");
        }
    }

    #[test]
    fn other_uris_are_rejected() {
        for uri in [
            "https://x",
            "file:///C:/Windows/System32/calc.exe",
            "C:\\Windows\\System32\\calc.exe",
            "ms-settingsx:bluetooth",
            "ms-setting:bluetooth",
            " ms-settings:bluetooth",
            "ms-settings:bluetooth ",
            "ms-settings:blue tooth",
            "ms-settings:bluetooth\"&calc",
            "ms-settings:bluetooth?x=1",
            "ms-settings:../x",
            "",
        ] {
            assert!(!is_allowed_settings_uri(uri), "{uri:?}");
        }
        assert!(!is_allowed_settings_uri(&format!("ms-settings:{}", "a".repeat(200))));
    }

    #[test]
    fn open_settings_rejects_a_non_settings_uri() {
        assert!(open_settings("https://x".into()).is_err());
    }
}
