// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    // `tilebar.exe --watchdog <pid>` (and its launcher) never start Tauri.
    // Lossy: `std::env::args()` would panic on a non-Unicode argument.
    let args = std::env::args_os().map(|a| a.to_string_lossy().into_owned());
    if let Some(role) = tilebar_lib::watchdog_role(args) {
        return tilebar_lib::run_watchdog(role);
    }
    tilebar_lib::run();
    ExitCode::SUCCESS
}
