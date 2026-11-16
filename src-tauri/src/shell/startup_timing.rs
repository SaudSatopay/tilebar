//! Launch → visible timing (spec §7: under 1.5 s). Measured from the process creation time, so
//! it includes everything before `main()` (loader, runtime init), not just our own startup.

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

fn filetime_100ns(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

/// Milliseconds since this process was created, or `None` if the OS refuses.
pub fn since_process_start_ms() -> Option<u64> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    let now = unsafe { GetSystemTimeAsFileTime() };
    Some(filetime_100ns(now).saturating_sub(filetime_100ns(created)) / 10_000)
}

/// Logs the launch → visible time; call right after the dock's first show.
pub fn log_dock_shown() {
    match since_process_start_ms() {
        Some(ms) => tracing::info!("startup: dock shown {ms} ms after process start"),
        None => tracing::warn!("startup: process start time unavailable"),
    }
}
