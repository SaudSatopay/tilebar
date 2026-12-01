//! Windows' clock format: the dock clock follows the user's short-time pattern unless the config
//! forces 12- or 24-hour (v2 spec §5.3).

use windows::core::PCWSTR;
use windows::Win32::Globalization::{GetLocaleInfoEx, LOCALE_SSHORTTIME};

/// Whether the user's short-time format is 24-hour (Region settings, "Short time"). 12-hour if it
/// can't be read.
pub fn system_clock_24h() -> bool {
    match short_time_pattern() {
        Some(p) => pattern_is_24h(&p),
        None => {
            tracing::warn!("locale: LOCALE_SSHORTTIME unreadable; assuming a 12-hour clock");
            false
        }
    }
}

/// `LOCALE_SSHORTTIME` of the user's default locale, e.g. `h:mm tt` or `HH:mm`.
fn short_time_pattern() -> Option<String> {
    // Patterns are at most 80 characters, terminator included.
    let mut buf = [0u16; 80];
    // A null name is LOCALE_NAME_USER_DEFAULT, with the user's own overrides.
    let n = unsafe { GetLocaleInfoEx(PCWSTR::null(), LOCALE_SSHORTTIME, Some(&mut buf)) };
    let len = usize::try_from(n).ok().filter(|&n| n > 0)? - 1;
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// A Windows time pattern shows 24-hour time when it has `H` (`HH:mm`, `H.mm`); `h` is 12-hour.
pub fn pattern_is_24h(pattern: &str) -> bool {
    pattern.contains('H')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_is_24h_reads_the_hour_letter() {
        assert!(pattern_is_24h("HH:mm"));
        assert!(!pattern_is_24h("h:mm tt"));
        assert!(pattern_is_24h("H.mm"));
    }

    #[test]
    fn the_users_short_time_pattern_is_read() {
        // Every short-time pattern shows minutes.
        let p = short_time_pattern().expect("GetLocaleInfoEx(LOCALE_SSHORTTIME)");
        assert!(p.contains('m'), "{p:?}");
    }
}
