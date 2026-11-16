//! Settings (spec §5.7): the `get_settings` / `update_settings` commands, the dock's native
//! right-click menu, the on-demand Settings window, and launch-at-login.
//!
//! The decisions (which fields changed, in what order, what to persist on failure) are pure
//! functions over an [`Effects`] seam, so tests never touch the real taskbar or the registry.

use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_autostart::ManagerExt;
use ts_rs::TS;

use crate::config::{self, City, Config, SavedTaskbar, TaskbarMode, TempUnit};
use crate::services::weather::{self, WeatherService};
use crate::shell::taskbar;

const SETTINGS_LABEL: &str = "settings";
const MENU_SETTINGS: &str = "dock-settings";
const MENU_QUIT: &str = "dock-quit";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[ts(export)]
pub struct SettingsView {
    pub taskbar_mode: TaskbarMode,
    pub city: Option<City>,
    /// The chosen unit, or the region's default while none is chosen.
    pub unit: TempUnit,
    pub launch_at_login: bool,
}

/// The fields to change; a missing field is left alone.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, TS)]
#[serde(default)]
#[ts(export, optional_fields)]
pub struct SettingsPatch {
    pub taskbar_mode: Option<TaskbarMode>,
    pub city: Option<City>,
    pub unit: Option<TempUnit>,
    pub launch_at_login: Option<bool>,
}

/// What `apply_patch` changed, for the caller's follow-ups.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub weather_changed: bool,
}

/// The side effects `apply_patch` needs; faked in tests.
pub trait Effects {
    /// Whether this process currently has the taskbar hidden.
    fn taskbar_hidden(&self) -> bool;
    /// Whether a quit has begun (`quit_and_restore` is the single exit path).
    fn quitting(&self) -> bool;
    /// The taskbar state now, `was_autohide` read live.
    fn current_state(&self) -> SavedTaskbar;
    fn restore(&self, saved: &SavedTaskbar) -> anyhow::Result<()>;
    /// Hides in `mode`; `was_autohide` is what this process's restores will put back.
    fn apply_hide(&self, mode: TaskbarMode, was_autohide: bool) -> anyhow::Result<()>;
    fn set_autostart(&self, enabled: bool) -> anyhow::Result<()>;
}

/// Whether the first successful run should switch launch-at-login on: only until it has
/// been done once, so a user who turns it off stays off.
pub fn should_init_launch_at_login(initialized: bool) -> bool {
    !initialized
}

pub fn view_of(cfg: &Config, region_unit: TempUnit) -> SettingsView {
    SettingsView {
        taskbar_mode: cfg.taskbar_mode,
        city: cfg.weather.city.clone(),
        unit: cfg.weather.unit.unwrap_or(region_unit),
        launch_at_login: cfg.launch_at_login,
    }
}

/// Switches the hidden taskbar to `new`: restore, persist the fresh state, hide. On failure
/// the old mode is re-applied, and if even that fails the config says nothing is hidden.
/// `cfg.taskbar_mode` is the caller's to set on success.
fn switch_taskbar(cfg: &mut Config, new: TaskbarMode, fx: &dyn Effects, dir: &Path) -> anyhow::Result<()> {
    let old = cfg.taskbar_mode;
    let old_saved = cfg.saved_taskbar.clone();
    let was_hidden = fx.taskbar_hidden();
    if fx.quitting() {
        anyhow::bail!("the app is quitting");
    }
    if was_hidden {
        // Without saved state, restoring would put back nothing known; use the present state.
        let saved = old_saved.clone().unwrap_or_else(|| fx.current_state());
        if let Err(e) = fx.restore(&saved) {
            // Every step ran, but the result check or the StuckRects3 fix failed: the live
            // auto-hide may still be ours. Go on; the new hide keeps the saved `was_autohide`.
            tracing::error!("settings: taskbar restore before the mode switch: {e:#}");
        }
    }
    // Persist the state before hiding anything: the saved `was_autohide` while we had the
    // taskbar hidden (the live one may be ours), else the live one (the user's own).
    let hidden_with = old_saved.as_ref().filter(|_| was_hidden);
    let source = taskbar::was_autohide_source(taskbar::Before::ModeSwitch { hidden_with });
    let mut state = fx.current_state();
    // A mode switch is either Known or Live (only startup ever says "don't hide").
    if let taskbar::WasAutohide::Known(saved) = source {
        state.was_autohide = saved;
    }
    let was_autohide = state.was_autohide;
    cfg.saved_taskbar = Some(state);
    if let Err(e) = cfg.save(dir) {
        cfg.saved_taskbar = old_saved;
        reapply(cfg, old, was_hidden, was_autohide, fx, dir);
        return Err(e.context("saving the taskbar state"));
    }
    match fx.apply_hide(new, was_autohide) {
        Ok(()) => Ok(()),
        Err(e) => {
            reapply(cfg, old, was_hidden, was_autohide, fx, dir);
            Err(e.context(format!("hiding the taskbar ({new:?})")))
        }
    }
}

/// After a failed switch: hide in the old mode again, but only if the taskbar was hidden when
/// the switch began. If it wasn't, or re-applying fails, record that nothing is hidden so a
/// later start or the watchdog never "restores" a state that was never changed.
fn reapply(cfg: &mut Config, old: TaskbarMode, was_hidden: bool, was_autohide: bool, fx: &dyn Effects, dir: &Path) {
    if was_hidden {
        match fx.apply_hide(old, was_autohide) {
            Ok(()) => return,
            Err(e) => tracing::error!("settings: re-applying {old:?} failed: {e:#}"),
        }
    }
    if let Some(s) = cfg.saved_taskbar.as_mut() {
        s.hidden_by_us = false;
    }
    if let Err(save) = cfg.save(dir) {
        tracing::error!("settings: saving the not-hidden state: {save:#}");
    }
}

/// Applies each changed field once and persists once. The taskbar goes first: if it can't be
/// switched nothing else is touched. A failed autostart change is reported after the rest has
/// been applied and saved, and `launch_at_login` keeps its old value.
pub fn apply_patch(cfg: &mut Config, patch: &SettingsPatch, fx: &dyn Effects, dir: &Path) -> anyhow::Result<Applied> {
    if let Some(mode) = patch.taskbar_mode.filter(|m| *m != cfg.taskbar_mode) {
        switch_taskbar(cfg, mode, fx, dir)?;
        cfg.taskbar_mode = mode;
    }
    let mut applied = Applied::default();
    if let Some(city) = patch.city.as_ref().filter(|c| cfg.weather.city.as_ref() != Some(*c)) {
        cfg.weather.city = Some(city.clone());
        applied.weather_changed = true;
    }
    if let Some(unit) = patch.unit.filter(|u| cfg.weather.unit != Some(*u)) {
        cfg.weather.unit = Some(unit);
        applied.weather_changed = true;
    }
    let mut autostart_err = None;
    if let Some(on) = patch.launch_at_login.filter(|on| *on != cfg.launch_at_login) {
        match fx.set_autostart(on) {
            Ok(()) => cfg.launch_at_login = on,
            Err(e) => autostart_err = Some(e.context("changing launch at login")),
        }
    }
    cfg.save(dir)?;
    match autostart_err {
        Some(e) => Err(e),
        None => Ok(applied),
    }
}

struct RealEffects<'a>(&'a AppHandle);

impl Effects for RealEffects<'_> {
    fn quitting(&self) -> bool {
        taskbar::quitting()
    }
    fn taskbar_hidden(&self) -> bool {
        taskbar::hidden_mode().is_some()
    }
    fn current_state(&self) -> SavedTaskbar {
        taskbar::current_state()
    }
    fn restore(&self, saved: &SavedTaskbar) -> anyhow::Result<()> {
        taskbar::restore(saved)
    }
    fn apply_hide(&self, mode: TaskbarMode, was_autohide: bool) -> anyhow::Result<()> {
        taskbar::apply_hide(mode, was_autohide)
    }
    fn set_autostart(&self, enabled: bool) -> anyhow::Result<()> {
        let manager = self.0.autolaunch();
        if enabled { manager.enable() } else { manager.disable() }.map_err(anyhow::Error::from)
    }
}

#[tauri::command]
pub fn get_settings(cfg: tauri::State<'_, Mutex<Config>>) -> SettingsView {
    let cfg = cfg.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    view_of(&cfg, weather::region_default_unit())
}

/// `config.layout`: the ordered widget ids the dock renders. The same list decides which
/// services run (`services::start_for_layout`), so the two can't drift (spec §8).
#[tauri::command]
pub fn get_layout(cfg: tauri::State<'_, Mutex<Config>>) -> Vec<String> {
    cfg.lock().unwrap_or_else(std::sync::PoisonError::into_inner).layout.clone()
}

/// Applies `patch` and returns the settings as they now are (also after a failure the UI can
/// call `get_settings` to resync).
#[tauri::command]
pub async fn update_settings(app: AppHandle, patch: SettingsPatch) -> Result<SettingsView, String> {
    // Taskbar switching waits on Explorer and the message thread, so keep it off the runtime.
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Mutex<Config>>();
        let mut cfg = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = apply_patch(&mut cfg, &patch, &RealEffects(&app), &config::data_dir());
        // Weather reads the managed config, so wake it whenever it may have changed.
        if matches!(&result, Ok(a) if a.weather_changed) || patch.city.is_some() || patch.unit.is_some() {
            app.state::<std::sync::Arc<WeatherService>>().notify();
        }
        result.map(|_| view_of(&cfg, weather::region_default_unit())).map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Enables launch-at-login once, on the first successful run, and records that in the config.
#[cfg_attr(debug_assertions, allow(dead_code))]
pub fn init_launch_at_login(app: &AppHandle) {
    let state = app.state::<Mutex<Config>>();
    let mut cfg = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !should_init_launch_at_login(cfg.launch_at_login_initialized) {
        return;
    }
    match RealEffects(app).set_autostart(true) {
        Ok(()) => {
            cfg.launch_at_login = true;
            cfg.launch_at_login_initialized = true;
            if let Err(e) = cfg.save(&config::data_dir()) {
                tracing::error!("launch at login: saving: {e:#}");
            }
        }
        // Not recorded, so the next run tries again.
        Err(e) => tracing::warn!("launch at login: could not enable on first run: {e:#}"),
    }
}

/// Shows the Settings window, creating it on first use.
#[tauri::command]
pub async fn open_settings_window(app: AppHandle) -> Result<(), String> {
    show_settings(&app).map_err(|e| e.to_string())
}

fn focus_settings(w: &WebviewWindow) -> tauri::Result<()> {
    let _ = w.unminimize();
    let _ = w.show();
    w.set_focus()
}

fn show_settings(app: &AppHandle) -> tauri::Result<()> {
    if let Some(w) = app.get_webview_window(SETTINGS_LABEL) {
        return focus_settings(&w);
    }
    let built = WebviewWindowBuilder::new(app, SETTINGS_LABEL, WebviewUrl::App("index.html".into()))
        .title(format!("{} Settings", config::APP_NAME))
        .inner_size(420.0, 360.0)
        .resizable(false)
        .maximizable(false)
        .build();
    match built {
        Ok(_) => Ok(()),
        // A concurrent open created it between our check and build (duplicate label): focus theirs.
        Err(e) => match app.get_webview_window(SETTINGS_LABEL) {
            Some(w) => focus_settings(&w),
            None => Err(e),
        },
    }
}

/// The dock's right-click menu (outside tiles that own a menu): a native popup.
#[tauri::command]
pub fn show_dock_menu(window: WebviewWindow) -> Result<(), String> {
    let app = window.app_handle();
    let build = || -> tauri::Result<Menu<tauri::Wry>> {
        let settings = MenuItem::with_id(app, MENU_SETTINGS, "Settings…", true, None::<&str>)?;
        let sep = PredefinedMenuItem::separator(app)?;
        let quit = MenuItem::with_id(app, MENU_QUIT, "Restore taskbar & quit", true, None::<&str>)?;
        Menu::with_items(app, &[&settings, &sep, &quit])
    };
    let menu = build().map_err(|e| e.to_string())?;
    window.popup_menu(&menu).map_err(|e| e.to_string())
}

/// Menu clicks (app-wide: popup menus report here).
pub fn on_menu_event(app: &AppHandle, id: &str) {
    match id {
        // Window creation from the event-loop thread can deadlock on Windows; hop off it.
        MENU_SETTINGS => {
            let app = app.clone();
            std::thread::spawn(move || {
                if let Err(e) = show_settings(&app) {
                    tracing::error!("settings window: {e}");
                }
            });
        }
        MENU_QUIT => taskbar::quit_and_restore(app),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use tempfile::tempdir;

    #[derive(Default)]
    struct Fake {
        hidden: RefCell<bool>,
        calls: RefCell<Vec<String>>,
        fail_hide: RefCell<Vec<TaskbarMode>>,
        fail_autostart: bool,
        quit: bool,
        fail_restore: bool,
        /// The auto-hide `current_state` reads live.
        live_autohide: bool,
        /// The `was_autohide` each `apply_hide` was given.
        hidden_with: RefCell<Vec<bool>>,
    }
    impl Fake {
        fn hidden() -> Fake {
            let f = Fake::default();
            *f.hidden.borrow_mut() = true;
            f
        }
        fn log(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }
    impl Effects for Fake {
        fn quitting(&self) -> bool {
            self.quit
        }
        fn taskbar_hidden(&self) -> bool {
            *self.hidden.borrow()
        }
        fn current_state(&self) -> SavedTaskbar {
            self.calls.borrow_mut().push("state".into());
            SavedTaskbar { was_autohide: self.live_autohide, hidden_by_us: true, clean_shutdown: false, pid: 7 }
        }
        fn restore(&self, _: &SavedTaskbar) -> anyhow::Result<()> {
            self.calls.borrow_mut().push("restore".into());
            *self.hidden.borrow_mut() = false;
            if self.fail_restore {
                anyhow::bail!("taskbar not restored: auto-hide state wrong");
            }
            Ok(())
        }
        fn apply_hide(&self, mode: TaskbarMode, was_autohide: bool) -> anyhow::Result<()> {
            self.calls.borrow_mut().push(format!("hide {mode:?}"));
            self.hidden_with.borrow_mut().push(was_autohide);
            if self.fail_hide.borrow().contains(&mode) {
                anyhow::bail!("cannot hide {mode:?}");
            }
            *self.hidden.borrow_mut() = true;
            Ok(())
        }
        fn set_autostart(&self, enabled: bool) -> anyhow::Result<()> {
            self.calls.borrow_mut().push(format!("autostart {enabled}"));
            if self.fail_autostart {
                anyhow::bail!("registry");
            }
            Ok(())
        }
    }

    fn cfg_hidden() -> Config {
        Config {
            saved_taskbar: Some(SavedTaskbar { was_autohide: true, hidden_by_us: true, clean_shutdown: false, pid: 1 }),
            ..Config::default()
        }
    }
    fn oslo() -> City {
        City { name: "Oslo".into(), lat: 59.9, lon: 10.7 }
    }

    #[test]
    fn first_run_enables_autostart_only_once() {
        assert!(should_init_launch_at_login(false));
        assert!(!should_init_launch_at_login(true));
    }

    #[test]
    fn view_uses_the_region_unit_until_one_is_chosen() {
        let mut c = Config::default();
        assert_eq!(view_of(&c, TempUnit::F).unit, TempUnit::F);
        c.weather.unit = Some(TempUnit::C);
        assert_eq!(view_of(&c, TempUnit::F).unit, TempUnit::C);
    }

    #[test]
    fn patch_wire_format_omits_missing_fields() {
        let p: SettingsPatch = serde_json::from_str(r#"{"launch_at_login":false}"#).unwrap();
        assert_eq!(p, SettingsPatch { launch_at_login: Some(false), ..Default::default() });
        let p: SettingsPatch = serde_json::from_str(r#"{"taskbar_mode":"auto_hide","unit":"f"}"#).unwrap();
        assert_eq!(p.taskbar_mode, Some(TaskbarMode::AutoHide));
        assert_eq!(p.unit, Some(TempUnit::F));
    }

    #[test]
    fn mode_switch_restores_then_persists_state_then_hides() {
        let d = tempdir().unwrap();
        let fx = Fake::hidden();
        let mut c = cfg_hidden();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert_eq!(fx.log(), vec!["restore", "state", "hide AutoHide"]);
        assert_eq!(c.taskbar_mode, TaskbarMode::AutoHide);
        // The persisted state is the fresh one, written before hiding.
        let on_disk = Config::load(d.path());
        assert_eq!(on_disk.taskbar_mode, TaskbarMode::AutoHide);
        assert_eq!(on_disk.saved_taskbar.unwrap().pid, 7);
    }

    // Final review C1.
    #[test]
    fn mode_switch_saves_and_hides_with_the_saved_was_autohide_even_if_restore_fails() {
        let d = tempdir().unwrap();
        // The restore failed, so the live state still shows our auto-hide.
        let fx = Fake { fail_restore: true, live_autohide: true, ..Fake::hidden() };
        let mut c = cfg_hidden();
        c.saved_taskbar.as_mut().unwrap().was_autohide = false;
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert!(!c.saved_taskbar.as_ref().unwrap().was_autohide, "our auto-hide must not become the user's");
        assert!(!Config::load(d.path()).saved_taskbar.unwrap().was_autohide);
        assert_eq!(*fx.hidden_with.borrow(), vec![false], "apply_hide restores what was saved, not the live state");
    }

    #[test]
    fn mode_switch_while_not_hidden_saves_the_live_state() {
        let d = tempdir().unwrap();
        let fx = Fake { live_autohide: true, ..Fake::default() };
        let mut c = cfg_hidden();
        c.saved_taskbar.as_mut().unwrap().was_autohide = false;
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        // Nothing of ours is on screen, so the live state is the user's own (they may have changed it).
        assert!(c.saved_taskbar.as_ref().unwrap().was_autohide);
        assert_eq!(*fx.hidden_with.borrow(), vec![true]);
    }

    #[test]
    fn failed_switch_reapplies_the_old_mode_with_the_same_was_autohide() {
        let d = tempdir().unwrap();
        let fx = Fake { live_autohide: false, ..Fake::hidden() };
        fx.fail_hide.borrow_mut().push(TaskbarMode::AutoHide);
        let mut c = cfg_hidden();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        assert!(apply_patch(&mut c, &patch, &fx, d.path()).is_err());
        assert_eq!(*fx.hidden_with.borrow(), vec![true, true]);
    }

    #[test]
    fn same_mode_is_a_no_op() {
        let d = tempdir().unwrap();
        let fx = Fake::hidden();
        let mut c = cfg_hidden();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::HideCompletely), ..Default::default() };
        apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert!(fx.log().is_empty());
    }

    #[test]
    fn failed_hide_reapplies_the_old_mode_and_keeps_the_old_mode_in_config() {
        let d = tempdir().unwrap();
        let fx = Fake::hidden();
        fx.fail_hide.borrow_mut().push(TaskbarMode::AutoHide);
        let mut c = cfg_hidden();
        let patch = SettingsPatch {
            taskbar_mode: Some(TaskbarMode::AutoHide),
            unit: Some(TempUnit::F),
            ..Default::default()
        };
        assert!(apply_patch(&mut c, &patch, &fx, d.path()).is_err());
        assert_eq!(fx.log(), vec!["restore", "state", "hide AutoHide", "hide HideCompletely"]);
        assert_eq!(c.taskbar_mode, TaskbarMode::HideCompletely);
        assert_eq!(c.weather.unit, None, "nothing else is applied when the taskbar switch fails");
        assert!(c.saved_taskbar.as_ref().unwrap().hidden_by_us);
    }

    #[test]
    fn failed_hide_and_failed_fallback_never_claim_the_taskbar_is_hidden() {
        let d = tempdir().unwrap();
        let fx = Fake::hidden();
        fx.fail_hide.borrow_mut().extend([TaskbarMode::AutoHide, TaskbarMode::HideCompletely]);
        let mut c = cfg_hidden();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        assert!(apply_patch(&mut c, &patch, &fx, d.path()).is_err());
        assert_eq!(c.taskbar_mode, TaskbarMode::HideCompletely);
        assert!(!c.saved_taskbar.as_ref().unwrap().hidden_by_us);
        assert!(!Config::load(d.path()).saved_taskbar.unwrap().hidden_by_us);
    }

    #[test]
    fn unhidden_taskbar_is_not_restored_before_switching() {
        let d = tempdir().unwrap();
        let fx = Fake::default();
        let mut c = Config::default();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert_eq!(fx.log(), vec!["state", "hide AutoHide"]);
    }

    #[test]
    fn city_and_unit_are_applied_persisted_once_and_flagged() {
        let d = tempdir().unwrap();
        let fx = Fake::default();
        let mut c = Config::default();
        let patch = SettingsPatch { city: Some(oslo()), unit: Some(TempUnit::F), ..Default::default() };
        let out = apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert!(out.weather_changed);
        let on_disk = Config::load(d.path());
        assert_eq!(on_disk.weather.city, Some(oslo()));
        assert_eq!(on_disk.weather.unit, Some(TempUnit::F));
        // Re-applying the same patch changes nothing.
        let out = apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert!(!out.weather_changed);
        assert!(fx.log().is_empty());
    }

    #[test]
    fn autostart_is_toggled_only_when_it_differs() {
        let d = tempdir().unwrap();
        let fx = Fake::default();
        let mut c = Config { launch_at_login: true, ..Config::default() };
        let off = SettingsPatch { launch_at_login: Some(false), ..Default::default() };
        apply_patch(&mut c, &off, &fx, d.path()).unwrap();
        assert_eq!(fx.log(), vec!["autostart false"]);
        assert!(!Config::load(d.path()).launch_at_login);
        apply_patch(&mut c, &off, &fx, d.path()).unwrap();
        assert_eq!(fx.log(), vec!["autostart false"]);
    }

    #[test]
    fn failed_autostart_keeps_the_old_value_but_saves_the_rest() {
        let d = tempdir().unwrap();
        let fx = Fake { fail_autostart: true, ..Fake::default() };
        let mut c = Config::default();
        let patch = SettingsPatch { launch_at_login: Some(true), unit: Some(TempUnit::C), ..Default::default() };
        assert!(apply_patch(&mut c, &patch, &fx, d.path()).is_err());
        let on_disk = Config::load(d.path());
        assert!(!on_disk.launch_at_login);
        assert_eq!(on_disk.weather.unit, Some(TempUnit::C));
    }

    #[test]
    fn quit_requested_before_the_switch_never_hides_and_changes_nothing() {
        let d = tempdir().unwrap();
        let fx = Fake { quit: true, ..Fake::hidden() };
        let mut c = cfg_hidden();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        assert!(apply_patch(&mut c, &patch, &fx, d.path()).is_err());
        assert!(fx.log().is_empty(), "no restore, no hide: {:?}", fx.log());
        assert_eq!(c.taskbar_mode, TaskbarMode::HideCompletely);
    }

    #[test]
    fn failed_switch_does_not_rehide_when_the_taskbar_was_not_hidden_at_entry() {
        let d = tempdir().unwrap();
        let fx = Fake::default();
        fx.fail_hide.borrow_mut().push(TaskbarMode::AutoHide);
        let mut c = Config::default();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        assert!(apply_patch(&mut c, &patch, &fx, d.path()).is_err());
        assert_eq!(fx.log(), vec!["state", "hide AutoHide"], "no re-hide in the old mode");
        assert!(!c.saved_taskbar.as_ref().unwrap().hidden_by_us);
        assert!(!Config::load(d.path()).saved_taskbar.unwrap().hidden_by_us);
    }
}
