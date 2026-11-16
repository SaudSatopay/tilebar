//! The watchdog (spec §5.3 item 3): a second `tilebar.exe` that waits for the main process to
//! exit and, unless it recorded a clean shutdown, restores the taskbar from the saved config.
//! It covers Task Manager kills and hard crashes, where no code of ours runs in the main
//! process. The guard hook dies with the main process, so [`run`] calls `taskbar::restore`,
//! which does the full restore without it.
//!
//! The watchdog must not be a descendant of the main process: Task Manager's "End task" on an
//! app and `taskkill /T` end a whole process tree, watchdog included. So [`spawn`] starts a
//! launcher (`--launch-watchdog <pid>`), which starts the watchdog (`--watchdog <pid>`) and
//! exits at once, leaving the watchdog with no live parent. The launcher also asks to break
//! away from any job object, since closing a kill-on-close job (cargo's, under `tauri dev`)
//! ends every process in it; a job that forbids breakaway keeps the watchdog in it.

use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use anyhow::Context;
use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW,
    DETACHED_PROCESS, INFINITE, PROCESS_CREATION_FLAGS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

use super::taskbar;
use crate::config::{self, Config, ConfigRead, SavedTaskbar};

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
/// Config reads that fail (I/O or parse) are retried this many times in all...
const READ_ATTEMPTS: u32 = 3;
/// ...this far apart (~1 s at worst before falling back).
const READ_RETRY_PAUSE: Duration = Duration::from_millis(400);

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

/// What the watchdog knows about the run it watched, from the config.
#[derive(Debug, PartialEq, Eq)]
pub enum SavedState {
    /// The config was read; this is its `saved_taskbar`.
    Saved(Option<SavedTaskbar>),
    /// No config, or it stayed unreadable.
    Unknown,
}

/// What the watchdog does once the main process is gone.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// The full restore from the saved state.
    Restore(SavedTaskbar),
    /// The saved state is unknown, so `ABM_SETSTATE` and StuckRects3 are left alone (the
    /// auto-hide to restore isn't known); but the trays are at least shown.
    ShowTrays,
}

/// Whether a saved state belongs to the run this watchdog watched (`watched_pid`). 0 is a
/// config written before the field existed, which can only be that run's.
fn owned_by(saved: &SavedTaskbar, watched_pid: u32) -> bool {
    saved.pid == watched_pid || saved.pid == 0
}

/// Decides the watchdog's action. A known unclean state is restored whatever the exit code;
/// a known clean one is left alone, and so is one another run saved (a newer run owns the
/// taskbar now; its own watchdog covers it). Without one, an unclean exit (non-zero or
/// unknown code) still gets its trays shown: a run that hid them may have died before anything
/// was read.
pub fn action(saved: SavedState, exit_code: Option<u32>, watched_pid: u32) -> Action {
    match saved {
        SavedState::Saved(Some(s)) if !owned_by(&s, watched_pid) => Action::Nothing,
        SavedState::Saved(Some(s)) if taskbar::watchdog_should_restore(Some(&s)) => Action::Restore(s),
        SavedState::Saved(Some(_)) => Action::Nothing,
        SavedState::Saved(None) | SavedState::Unknown if exit_code == Some(0) => Action::Nothing,
        SavedState::Saved(None) | SavedState::Unknown => Action::ShowTrays,
    }
}

/// Runs a [`Role`] in place of the app.
pub fn run_role(role: Role) -> ExitCode {
    match role {
        Role::Watchdog(pid) => {
            run(pid);
            ExitCode::SUCCESS
        }
        Role::Launcher(pid) => match launch(pid) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                tracing::error!("watchdog launcher: starting the watchdog for {pid}: {e:#}");
                ExitCode::FAILURE
            }
        },
    }
}

/// The launcher: starts the watchdog outside any job object if the job allows it.
fn launch(pid: u32) -> anyhow::Result<()> {
    match command(WATCHDOG_FLAG, pid, CREATE_BREAKAWAY_FROM_JOB)?.spawn() {
        Ok(_) => Ok(()),
        Err(e) if is_breakaway_refusal(&e) => {
            tracing::warn!(
                "watchdog launcher: the job object forbids breakaway; the watchdog for {pid} stays in it \
                 and dies if that job is closed"
            );
            command(WATCHDOG_FLAG, pid, PROCESS_CREATION_FLAGS(0))?.spawn().context("spawning the watchdog")?;
            Ok(())
        }
        Err(e) => Err(e).context("spawning the watchdog"),
    }
}

/// Starts the watchdog for this process (through the launcher). Returns once the launcher has
/// started it.
pub fn spawn() -> anyhow::Result<()> {
    let status = command(LAUNCHER_FLAG, std::process::id(), PROCESS_CREATION_FLAGS(0))?
        .status()
        .context("running the watchdog launcher")?;
    anyhow::ensure!(status.success(), "the watchdog launcher failed ({status})");
    tracing::info!("watchdog started for process {}", std::process::id());
    Ok(())
}

/// `current_exe() <flag> <pid>`, detached, with no console window, no inherited stdio, and
/// `extra` creation flags.
fn command(flag: &str, pid: u32, extra: PROCESS_CREATION_FLAGS) -> anyhow::Result<Command> {
    let exe = std::env::current_exe().context("locating tilebar.exe")?;
    let mut cmd = Command::new(exe);
    cmd.arg(flag)
        .arg(pid.to_string())
        .creation_flags((CREATE_NO_WINDOW | DETACHED_PROCESS | extra).0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(cmd)
}

/// Waits for process `pid` to exit, then acts per [`action`].
pub fn run(pid: u32) {
    tracing::info!("watchdog: watching process {pid}");
    // Kept open until the end (after the restored-marker is written), so `pid` can't be reused.
    let (exit_code, process) = wait_for_exit(pid);
    let dir = config::data_dir();
    let saved = read_saved(&dir);
    let action = action(saved, exit_code, pid);
    tracing::info!("watchdog: process {pid} exited (code {exit_code:X?}); {action:?}");
    match action {
        Action::Nothing => {}
        Action::Restore(saved) => match taskbar::restore(&saved) {
            Ok(()) => {
                // Tells the next start not to restore this state again (the user may change
                // the taskbar before then).
                let marker = taskbar::restored_marker(&dir, pid);
                if let Err(e) = std::fs::write(&marker, b"") {
                    tracing::error!("watchdog: writing {}: {e}", marker.display());
                }
            }
            Err(e) => tracing::error!("watchdog: restore: {e:#}"),
        },
        Action::ShowTrays => {
            let shown = taskbar::show_trays();
            tracing::error!(
                "watchdog: process {pid} exited uncleanly and its saved taskbar state is unknown; \
                 showed {shown} tray(s), left auto-hide and StuckRects3 alone"
            );
        }
    }
    drop(process);
}

/// An open process handle, closed on drop. While it is open Windows can't hand the process's
/// pid to a new process, so a new run can't save its state under the same pid before the
/// `watchdog-restored-<pid>` marker is written (the marker would then wrongly tell that run's
/// next start that the taskbar was already restored).
struct ProcessHandle(HANDLE);

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Waits for `pid` to exit. Returns its exit code, or `None` if it can't be had (then it is
/// treated as unclean), and the still-open handle (see [`ProcessHandle`]).
fn wait_for_exit(pid: u32) -> (Option<u32>, Option<ProcessHandle>) {
    let process = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(p) => ProcessHandle(p),
        Err(e) => {
            // Most likely it is already gone.
            tracing::warn!("watchdog: can't open process {pid} ({e}); treating it as exited");
            return (None, None);
        }
    };
    let mut code = 0u32;
    let got = unsafe {
        WaitForSingleObject(process.0, INFINITE);
        GetExitCodeProcess(process.0, &mut code)
    };
    match got {
        Ok(()) => (Some(code), Some(process)),
        Err(e) => {
            tracing::warn!("watchdog: no exit code for {pid} ({e})");
            (None, Some(process))
        }
    }
}

/// The saved taskbar state, read without side effects ([`Config::read`] never moves the file
/// aside or substitutes defaults). Failed reads are retried; a missing file is final.
fn read_saved(dir: &Path) -> SavedState {
    for attempt in 1..=READ_ATTEMPTS {
        match Config::read(dir) {
            ConfigRead::Loaded(cfg) => return SavedState::Saved(cfg.saved_taskbar),
            ConfigRead::Missing => {
                tracing::error!("watchdog: no config.json in {}", dir.display());
                return SavedState::Unknown;
            }
            ConfigRead::Unreadable(why) => {
                tracing::warn!("watchdog: config.json unreadable (attempt {attempt}/{READ_ATTEMPTS}): {why}");
                if attempt < READ_ATTEMPTS {
                    std::thread::sleep(READ_RETRY_PAUSE);
                }
            }
        }
    }
    SavedState::Unknown
}

/// Whether a spawn with `CREATE_BREAKAWAY_FROM_JOB` failed because the job forbids breakaway.
fn is_breakaway_refusal(e: &io::Error) -> bool {
    e.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    const WATCHED: u32 = 9;

    fn saved(hidden: bool, clean: bool) -> SavedTaskbar {
        SavedTaskbar { was_autohide: true, hidden_by_us: hidden, clean_shutdown: clean, pid: WATCHED }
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

    #[test]
    fn known_unclean_state_is_restored_whatever_the_exit_code() {
        for code in [Some(0), Some(1), Some(0xC000_013A), None] {
            assert_eq!(action(SavedState::Saved(Some(saved(true, false))), code, WATCHED), Action::Restore(saved(true, false)));
        }
    }

    #[test]
    fn known_clean_state_is_left_alone() {
        for code in [Some(0), Some(1), None] {
            assert_eq!(action(SavedState::Saved(Some(saved(false, true))), code, WATCHED), Action::Nothing);
            assert_eq!(action(SavedState::Saved(Some(saved(true, true))), code, WATCHED), Action::Nothing);
        }
    }

    #[test]
    fn unknown_state_shows_trays_only_after_an_unclean_exit() {
        // C1: an unreadable config must not mean "nothing to restore".
        assert_eq!(action(SavedState::Unknown, Some(1), WATCHED), Action::ShowTrays);
        assert_eq!(action(SavedState::Unknown, Some(0xFFFF_FFFF), WATCHED), Action::ShowTrays);
        assert_eq!(action(SavedState::Unknown, None, WATCHED), Action::ShowTrays);
        assert_eq!(action(SavedState::Unknown, Some(0), WATCHED), Action::Nothing);
        assert_eq!(action(SavedState::Saved(None), Some(1), WATCHED), Action::ShowTrays);
        assert_eq!(action(SavedState::Saved(None), Some(0), WATCHED), Action::Nothing);
    }

    // Final review W1: only the watched run's state (or a pre-pid one) is restored.
    #[test]
    fn a_state_saved_by_another_run_is_left_to_that_run() {
        let newer = SavedTaskbar { pid: WATCHED + 1, ..saved(true, false) };
        for code in [Some(0), Some(1), None] {
            assert_eq!(action(SavedState::Saved(Some(newer.clone())), code, WATCHED), Action::Nothing);
        }
    }

    #[test]
    fn a_state_without_a_pid_is_restored() {
        // Configs written before `pid` existed load with 0: restore as before.
        let legacy = SavedTaskbar { pid: 0, ..saved(true, false) };
        assert_eq!(action(SavedState::Saved(Some(legacy.clone())), Some(1), WATCHED), Action::Restore(legacy));
    }

    #[test]
    fn read_saved_never_moves_a_bad_config() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(read_saved(d.path()), SavedState::Unknown);
        std::fs::write(d.path().join("config.json"), "{nope").unwrap();
        assert_eq!(read_saved(d.path()), SavedState::Unknown);
        assert_eq!(std::fs::read_to_string(d.path().join("config.json")).unwrap(), "{nope");
        assert!(!d.path().join("config.json.bad").exists());
        let c = Config { saved_taskbar: Some(saved(true, false)), ..Config::default() };
        c.save(d.path()).unwrap();
        assert_eq!(read_saved(d.path()), SavedState::Saved(Some(saved(true, false))));
    }

    #[test]
    fn breakaway_refusal_is_access_denied() {
        assert!(is_breakaway_refusal(&io::Error::from_raw_os_error(5)));
        assert!(!is_breakaway_refusal(&io::Error::from_raw_os_error(2)));
    }
}
