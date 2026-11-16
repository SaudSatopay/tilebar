//! How long the user has gone without keyboard or mouse input.

use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// Milliseconds since the last keyboard or mouse input, system-wide. 0 if Windows can't say.
pub fn idle_ms() -> u64 {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `info` is a valid LASTINPUTINFO with cbSize set.
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return 0;
    }
    // SAFETY: no arguments, no preconditions.
    idle_from_ticks(unsafe { GetTickCount() }, info.dwTime)
}

/// Both values are the 32-bit tick counter, which wraps every ~49.7 days; wrapping_sub keeps the
/// difference right across a wrap.
fn idle_from_ticks(now: u32, last_input: u32) -> u64 {
    u64::from(now.wrapping_sub(last_input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_difference() {
        assert_eq!(idle_from_ticks(5_000, 2_000), 3_000);
    }

    #[test]
    fn counter_wrap_still_gives_the_elapsed_time() {
        assert_eq!(idle_from_ticks(1_000, u32::MAX - 999), 2_000);
    }

    #[test]
    fn idle_ms_reads_without_panicking() {
        let _ = idle_ms();
    }
}
