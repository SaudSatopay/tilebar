//! The watchdog (spec §5.3 item 3): a second `tilebar.exe` that waits for the main process to
//! exit and, unless it recorded a clean shutdown, restores the taskbar from the saved config.
//! It covers Task Manager kills and hard crashes, where no code of ours runs in the main
//! process. The guard hook dies with the main process, so [`run`] calls `taskbar::restore`,
//! which does the full restore without it.
//!
//! The watchdog must not be a descendant of the main process: Task Manager's "End task" on an
//! app and `taskkill /T` end a whole process tree, watchdog included. So [`spawn`] starts a
//! launcher (`--launch-watchdog <pid>`), which starts the watchdog (`--watchdog <pid>`) and
//! exits at once, leaving the watchdog with no live parent.

use std::os::windows::process::CommandExt;
use std::process::{Command, ExitCode, Stdio};

use anyhow::Context;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW, DETACHED_PROCESS, INFINITE, PROCESS_SYNCHRONIZE,
};

use super::taskbar;
use crate::config::{self, Config};

/// The command lines that make `tilebar.exe` something other than the app.
#[derive(Debug, PartialEq, Eq)]
pub enum Role {
    /// `--watchdog <pid>`: wait for `pid` to exit, then restore the taskbar unless it shut
    /// down cleanly.
    Watchdog(u32),
    /// `--launch-watchdog <pid>`: start `--watchdog <pid>` and exit at once.
    Launcher(u32),
}

const WATCHDOG_FLAG: &str = "--watchdog";
const LAUNCHER_FLAG: &str = "--launch-watchdog";

/// The role these process arguments (including argv\[0\]) ask for; `None` runs the app.
pub fn role(args: impl IntoIterator<Item = String>) -> Option<Role> {
    let mut args = args.into_iter().skip(1);
    let flag = args.next()?;
    let pid = args.next()?.parse().ok()?;
    match flag.as_str() {
        WATCHDOG_FLAG => Some(Role::Watchdog(pid)),
        LAUNCHER_FLAG => Some(Role::Launcher(pid)),
        _ => None,
    }
}

/// Runs a [`Role`] in place of the app.
pub fn run_role(role: Role) -> ExitCode {
    match role {
        Role::Watchdog(pid) => {
            run(pid);
            ExitCode::SUCCESS
        }
        Role::Launcher(pid) => match command(WATCHDOG_FLAG, pid).and_then(|mut c| Ok(c.spawn()?)) {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                tracing::error!("watchdog launcher: starting the watchdog for {pid}: {e:#}");
                ExitCode::FAILURE
            }
        },
    }
}

/// Starts the watchdog for this process (through the launcher). Returns once the launcher has
/// started it.
pub fn spawn() -> anyhow::Result<()> {
    let status = command(LAUNCHER_FLAG, std::process::id())?.status().context("running the watchdog launcher")?;
    anyhow::ensure!(status.success(), "the watchdog launcher failed ({status})");
    tracing::info!("watchdog started for process {}", std::process::id());
    Ok(())
}

/// `current_exe() <flag> <pid>`, detached, with no console window and no inherited stdio.
fn command(flag: &str, pid: u32) -> anyhow::Result<Command> {
    let exe = std::env::current_exe().context("locating tilebar.exe")?;
    let mut cmd = Command::new(exe);
    cmd.arg(flag)
        .arg(pid.to_string())
        .creation_flags((CREATE_NO_WINDOW | DETACHED_PROCESS).0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(cmd)
}

/// Waits for process `pid` to exit, then restores the taskbar if the config says it was left
/// hidden without a clean shutdown.
pub fn run(pid: u32) {
    tracing::info!("watchdog: watching process {pid}");
    match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(process) => unsafe {
            WaitForSingleObject(process, INFINITE);
            let _ = CloseHandle(process);
        },
        // Most likely it is already gone. Either way the config decides.
        Err(e) => tracing::warn!("watchdog: can't open process {pid} ({e}); treating it as exited"),
    }
    let cfg = Config::load(&config::data_dir());
    match cfg.saved_taskbar.as_ref() {
        Some(saved) if taskbar::watchdog_should_restore(Some(saved)) => {
            tracing::warn!("watchdog: process {pid} exited without a clean shutdown; restoring the taskbar ({saved:?})");
            if let Err(e) = taskbar::restore(saved) {
                tracing::error!("watchdog: restore: {e:#}");
            }
        }
        saved => tracing::info!("watchdog: process {pid} exited; nothing to restore ({saved:?})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn watchdog_and_launcher_roles_parse() {
        assert_eq!(role(args(&["tilebar.exe", "--watchdog", "1234"])), Some(Role::Watchdog(1234)));
        assert_eq!(role(args(&["tilebar.exe", "--launch-watchdog", "42"])), Some(Role::Launcher(42)));
    }

    #[test]
    fn anything_else_runs_the_app() {
        assert_eq!(role(args(&["tilebar.exe"])), None);
        assert_eq!(role(args(&["tilebar.exe", "--watchdog"])), None);
        assert_eq!(role(args(&["tilebar.exe", "--watchdog", "abc"])), None);
        assert_eq!(role(args(&["tilebar.exe", "--watchdog", "-1"])), None);
        assert_eq!(role(args(&["tilebar.exe", "--autostart", "1"])), None);
        assert_eq!(role(args(&["tilebar.exe", "1234", "--watchdog"])), None);
    }
}
