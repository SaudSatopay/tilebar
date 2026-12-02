//! Settings (spec §5.7): the `get_settings` / `update_settings` commands, the dock's native
//! right-click menu, the on-demand Settings and widget picker windows, the runtime layout
//! (`set_layout`, `dock:layout`), edit mode (`dock:edit`), and launch-at-login.
//!
//! The decisions (which fields changed, in what order, what to persist on failure) are pure
//! functions over an [`Effects`] seam, so tests never touch the real taskbar or the registry.

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_autostart::ManagerExt;
use ts_rs::TS;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_NULL};

use crate::appearance;
use crate::apps;
use crate::config::{self, City, Config, DockEdge, DockShape, DockSize, DockStyle, SavedTaskbar, TaskbarMode, TempUnit};
use crate::emit::{ChangeEmitter, SnapshotStore};
use crate::services::weather::{self, WeatherService};
use crate::services::{self, ServiceCtx, ServiceRegistry};
use crate::shell::{minanim, taskbar};

const SETTINGS_LABEL: &str = "settings";
const PICKER_LABEL: &str = "picker";
const MENU_WIDGETS: &str = "dock-widgets";
const MENU_SETTINGS: &str = "dock-settings";
const MENU_QUIT: &str = "dock-quit";
/// The ordered widget ids the dock renders (`Vec<String>`), with a snapshot.
const LAYOUT_EVENT: &str = "dock:layout";
/// [`DockEdit`]: whether the dock is in edit mode (the widget picker is open), with a snapshot.
const EDIT_EVENT: &str = "dock:edit";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[ts(export)]
pub struct SettingsView {
    pub taskbar_mode: TaskbarMode,
    pub city: Option<City>,
    /// The chosen unit, or the region's default while none is chosen.
    pub unit: TempUnit,
    pub launch_at_login: bool,
    pub edge: DockEdge,
    pub size: DockSize,
    pub shape: DockShape,
    pub style: DockStyle,
    /// `None`: Windows' short-time format.
    pub clock_24h: Option<bool>,
    pub previews: bool,
    pub minimize_animation: bool,
    /// Whether the minimize animation can run in this build (`minanim::GATE_GO`, the D3 gate).
    /// While it can't, Settings shows its switch disabled and `update_settings` ignores it.
    pub minimize_animation_available: bool,
    pub claude_auto_renew: bool,
    pub glass_in_screenshots: bool,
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
    pub edge: Option<DockEdge>,
    pub size: Option<DockSize>,
    pub shape: Option<DockShape>,
    pub style: Option<DockStyle>,
    /// `null` sets the clock to follow Windows again; a missing field leaves it alone.
    #[serde(with = "null_is_a_value")]
    #[ts(optional, type = "boolean | null")]
    pub clock_24h: Option<Option<bool>>,
    pub previews: Option<bool>,
    pub minimize_animation: Option<bool>,
    pub claude_auto_renew: Option<bool>,
    pub glass_in_screenshots: Option<bool>,
}

/// A patch field whose value may be `null`: present, `null` included, is `Some(..)`; the
/// struct's `#[serde(default)]` makes a missing one `None`.
mod null_is_a_value {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<Option<bool>>, s: S) -> Result<S::Ok, S::Error> {
        value.flatten().serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<bool>>, D::Error> {
        Option::<bool>::deserialize(d).map(Some)
    }
}

/// What `apply_patch` changed, for the caller's follow-ups.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub weather_changed: bool,
    /// Edge, size, shape, style or clock: `dock:appearance` is due.
    pub appearance_changed: bool,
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

/// `label` as native menu text, shown as written: Win32 menus take a single `&` as the mnemonic
/// marker, so a literal one is doubled.
pub fn menu_text(label: &str) -> String {
    label.replace('&', "&&")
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
        edge: cfg.edge,
        size: cfg.size,
        shape: cfg.shape,
        style: cfg.style,
        clock_24h: cfg.clock_24h,
        previews: cfg.previews,
        minimize_animation: cfg.minimize_animation,
        minimize_animation_available: minanim::GATE_GO,
        claude_auto_renew: cfg.claude_auto_renew,
        glass_in_screenshots: cfg.glass_in_screenshots,
    }
}

/// [`set`] for the minimize animation switch: only while the animation can run (`available`,
/// the D3 gate). Before that a Settings save can't change the stored value, so the switch never
/// claims an animation that doesn't run (final review m-4).
fn set_minimize_animation(field: &mut bool, value: Option<bool>, available: bool) -> bool {
    available && set(field, value)
}

/// Sets `*field` to `value` if given and different; returns whether it changed.
fn set<T: PartialEq>(field: &mut T, value: Option<T>) -> bool {
    match value {
        Some(v) if *field != v => {
            *field = v;
            true
        }
        _ => false,
    }
}

/// Switches the hidden taskbar to `new`: restore, persist the fresh state, hide. On failure
/// the old mode is re-applied, and if even that fails the config says nothing is hidden.
/// `cfg.taskbar_mode` is the caller's to set on success.
///
/// If this process isn't hiding the taskbar, the switch only records the mode for the next
/// start: nothing is read, saved or hidden. Startup didn't hide it (no taskbar windows, or the
/// watchdog didn't start), so a restore of the last run may still be owed; or a failed switch
/// couldn't hide it again. Saving the live `ABM_GETSTATE` could then keep our own auto-hide as
/// the user's, and a hide after a failed startup would have no watchdog behind it.
fn switch_taskbar(cfg: &mut Config, new: TaskbarMode, fx: &dyn Effects, dir: &Path) -> anyhow::Result<()> {
    let old = cfg.taskbar_mode;
    let old_saved = cfg.saved_taskbar.clone();
    let was_hidden = fx.taskbar_hidden();
    if fx.quitting() {
        anyhow::bail!("the app is quitting");
    }
    if !was_hidden {
        tracing::info!("settings: the taskbar isn't hidden this run; {new:?} applies from the next start");
        return Ok(());
    }
    // Without saved state, restoring would put back nothing known; use the present state.
    let saved = old_saved.clone().unwrap_or_else(|| fx.current_state());
    if let Err(e) = fx.restore(&saved) {
        // Every step ran, but the result check or the StuckRects3 fix failed: the live
        // auto-hide may still be ours. Go on; the new hide keeps the saved `was_autohide`.
        tracing::error!("settings: taskbar restore before the mode switch: {e:#}");
    }
    // Persist the state before hiding anything, with the saved `was_autohide`: the live one may
    // be ours.
    let source = taskbar::was_autohide_source(taskbar::Before::ModeSwitch { hidden_with: old_saved.as_ref() });
    let mut state = fx.current_state();
    // Known, or Live only when hidden without saved state (only startup ever says "don't hide").
    if let taskbar::WasAutohide::Known(saved) = source {
        state.was_autohide = saved;
    }
    let was_autohide = state.was_autohide;
    cfg.saved_taskbar = Some(state);
    if let Err(e) = cfg.save(dir) {
        cfg.saved_taskbar = old_saved;
        reapply(cfg, old, was_autohide, fx, dir);
        return Err(e.context("saving the taskbar state"));
    }
    match fx.apply_hide(new, was_autohide) {
        Ok(()) => Ok(()),
        Err(e) => {
            reapply(cfg, old, was_autohide, fx, dir);
            Err(e.context(format!("hiding the taskbar ({new:?})")))
        }
    }
}

/// After a failed switch (which only runs while the taskbar is hidden): hide in the old mode
/// again. If that fails, record that nothing is hidden so a later start or the watchdog never
/// "restores" a state that was never changed.
fn reapply(cfg: &mut Config, old: TaskbarMode, was_autohide: bool, fx: &dyn Effects, dir: &Path) {
    match fx.apply_hide(old, was_autohide) {
        Ok(()) => return,
        Err(e) => tracing::error!("settings: re-applying {old:?} failed: {e:#}"),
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
    // Every one is applied: `|` doesn't short-circuit.
    applied.appearance_changed = set(&mut cfg.edge, patch.edge)
        | set(&mut cfg.size, patch.size)
        | set(&mut cfg.shape, patch.shape)
        | set(&mut cfg.style, patch.style)
        | set(&mut cfg.clock_24h, patch.clock_24h);
    set(&mut cfg.previews, patch.previews);
    set_minimize_animation(&mut cfg.minimize_animation, patch.minimize_animation, minanim::GATE_GO);
    set(&mut cfg.claude_auto_renew, patch.claude_auto_renew);
    set(&mut cfg.glass_in_screenshots, patch.glass_in_screenshots);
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

/// The ordered widget ids the dock renders: [`Config::effective_layout`], i.e. `config.layout`'s
/// known ids or the default layout. The same list decides which services run
/// (`services::apply_layout`), so the two can't drift (spec §8), fallback included. The dock
/// follows `dock:layout` and falls back to this.
#[tauri::command]
pub fn get_layout(cfg: tauri::State<'_, Mutex<Config>>) -> Vec<String> {
    cfg.lock().unwrap_or_else(std::sync::PoisonError::into_inner).effective_layout()
}

/// Created by the first [`publish_layout`] (at startup).
static LAYOUT: OnceLock<ChangeEmitter<Vec<String>>> = OnceLock::new();

/// Emits `dock:layout` (with its snapshot) if `layout` differs from the last one.
pub fn publish_layout(app: &AppHandle, layout: Vec<String>) {
    LAYOUT
        .get_or_init(|| ChangeEmitter::new(app.clone(), LAYOUT_EVENT, app.state::<SnapshotStore>().inner().clone()))
        .emit(layout);
}

/// Validates `ids` ([`Config::validate_layout`]) into `cfg.layout` and saves it. Returns the
/// effective layout before and the new layout; on any error `cfg` is left as it was.
fn change_layout(cfg: &mut Config, ids: &[String], dir: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let new = Config::validate_layout(ids).map_err(|e| e.to_string())?;
    let old = cfg.effective_layout();
    let previous = std::mem::replace(&mut cfg.layout, new.clone());
    if let Err(e) = cfg.save(dir) {
        cfg.layout = previous;
        return Err(format!("saving the layout: {e:#}"));
    }
    Ok((old, new))
}

/// Held for a whole [`set_layout`], so concurrent calls save, move the services and emit in turn.
static CHANGING_LAYOUT: Mutex<()> = Mutex::new(());

/// Sets the dock's widgets (the picker's add, remove and reorder): validate, save, stop the
/// services whose widget left and start those that joined, then emit `dock:layout`. Returns the
/// layout as saved (unknown and repeated ids dropped).
#[tauri::command]
pub async fn set_layout(app: AppHandle, ids: Vec<String>) -> Result<Vec<String>, String> {
    // Stopping a service may wait on its thread: off the runtime.
    tauri::async_runtime::spawn_blocking(move || {
        let _one_at_a_time = CHANGING_LAYOUT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (old, new) = {
            let state = app.state::<Mutex<Config>>();
            let mut cfg = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            change_layout(&mut cfg, &ids, &config::data_dir())?
        };
        // Without the config lock: a starting service may read the config (weather does).
        services::apply_layout(&old, &new, &app.state::<ServiceRegistry>(), &app.state::<ServiceCtx>());
        tracing::info!("layout: {new:?}");
        publish_layout(&app, new.clone());
        Ok(new)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Applies `patch` and returns the settings as they now are (also after a failure the UI can
/// call `get_settings` to resync).
#[tauri::command]
pub async fn update_settings(app: AppHandle, patch: SettingsPatch) -> Result<SettingsView, String> {
    // Taskbar switching waits on Explorer and the message thread, so keep it off the runtime.
    tauri::async_runtime::spawn_blocking(move || {
        let (result, view) = {
            let state = app.state::<Mutex<Config>>();
            let mut cfg = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let result = apply_patch(&mut cfg, &patch, &RealEffects(&app), &config::data_dir());
            (result, view_of(&cfg, weather::region_default_unit()))
        };
        // Weather reads the managed config, so wake it whenever it may have changed.
        if matches!(&result, Ok(a) if a.weather_changed) || patch.city.is_some() || patch.unit.is_some() {
            app.state::<std::sync::Arc<WeatherService>>().notify();
        }
        // After an error the appearance may have changed too (a failed autostart change comes
        // last); publishing emits only a change. It reads the config, so it runs unlocked.
        if result.as_ref().map_or(true, |a| a.appearance_changed) {
            appearance::publish(&app);
        }
        // The glass can't run while the dock must show in screenshots; it reads the config.
        if patch.glass_in_screenshots.is_some() {
            crate::shell::glass::config_changed(&app);
        }
        result.map(|_| view).map_err(|e| format!("{e:#}"))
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

fn focus_window(w: &WebviewWindow) -> tauri::Result<()> {
    let _ = w.unminimize();
    let _ = w.show();
    w.set_focus()
}

/// Held while finding or building the Settings window ([`find_or_build`]).
static OPENING: Mutex<()> = Mutex::new(());
/// The same for the widget picker.
static PICKER_OPENING: Mutex<()> = Mutex::new(());

/// `find()`, else `build()`, one caller at a time, so concurrent callers share one result. Tauri
/// checks a new window's label only against windows already registered, and registers one only
/// once it is built: unserialized, concurrent opens each built a window of their own.
fn find_or_build<W, E>(lock: &Mutex<()>, find: impl Fn() -> Option<W>, build: impl FnOnce() -> Result<W, E>) -> Result<W, E> {
    let _one_at_a_time = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match find() {
        Some(w) => Ok(w),
        None => build(),
    }
}

/// Shows and focuses the Settings window, creating it on first use. Never call it from the main
/// thread: building waits on the main thread while holding [`OPENING`].
fn show_settings(app: &AppHandle) -> tauri::Result<()> {
    let w = find_or_build(
        &OPENING,
        || app.get_webview_window(SETTINGS_LABEL),
        || {
            WebviewWindowBuilder::new(app, SETTINGS_LABEL, WebviewUrl::App("index.html".into()))
                .title(format!("{} Settings", config::APP_NAME))
                .inner_size(420.0, 640.0)
                .resizable(false)
                .maximizable(false)
                .build()
        },
    )?;
    // Focus also a window just built: opened from the dock menu, the foreground may already be
    // back with the previous app (the menu hands it back), and a plain show opens it behind that.
    focus_window(&w)
}

/// Payload of `dock:edit`: the dock is in edit mode while the widget picker is open.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct DockEdit {
    pub on: bool,
}

/// Created by the first use (startup's [`publish_edit_mode_off`]).
static EDIT: OnceLock<ChangeEmitter<DockEdit>> = OnceLock::new();

fn edit_emitter(app: &AppHandle) -> &'static ChangeEmitter<DockEdit> {
    EDIT.get_or_init(|| ChangeEmitter::new(app.clone(), EDIT_EVENT, app.state::<SnapshotStore>().inner().clone()))
}

/// At startup: edit mode is off, so `dock:edit` has a snapshot from the first frame. Not logged;
/// the log shows only the picker's on and off.
pub fn publish_edit_mode_off(app: &AppHandle) {
    edit_emitter(app).emit(DockEdit { on: false });
}

/// Emits `dock:edit` (with its snapshot) when edit mode changes.
fn set_edit_mode(app: &AppHandle, on: bool) {
    if edit_emitter(app).emit_changed(DockEdit { on }) {
        tracing::info!("dock edit mode {}", if on { "on" } else { "off" });
    }
}

/// Opens the widget picker (*Widgets…*), which puts the dock in edit mode until it closes.
#[tauri::command]
pub async fn open_widget_picker(app: AppHandle) -> Result<(), String> {
    show_picker(&app).map_err(|e| e.to_string())
}

/// Shows and focuses the widget picker, creating it on first use. Edit mode is on from its
/// creation to its destruction: turned on once per window, so a window found while it is being
/// destroyed can't turn it back on after its `Destroyed`. Never call it from the main thread (see
/// [`show_settings`]).
fn show_picker(app: &AppHandle) -> tauri::Result<()> {
    let w = find_or_build(
        &PICKER_OPENING,
        || app.get_webview_window(PICKER_LABEL),
        || {
            let w = WebviewWindowBuilder::new(app, PICKER_LABEL, WebviewUrl::App("index.html".into()))
                .title(format!("{} Widgets", config::APP_NAME))
                .inner_size(520.0, 600.0)
                .build()?;
            let handle = app.clone();
            w.on_window_event(move |event| {
                if let WindowEvent::Destroyed = event {
                    set_edit_mode(&handle, false);
                }
            });
            set_edit_mode(app, true);
            Ok::<_, tauri::Error>(w)
        },
    )?;
    focus_window(&w)
}

/// The dock's right-click menu (outside tiles that own a menu): a native popup. Returns once the
/// menu has closed; the frontend shows one menu at a time (`withMenu`), app menus included.
///
/// - Async: the menu then runs from the event loop, as Tauri's JS `popup()` does, not nested in
///   the webview's IPC handler on the main thread, and it takes no webview resource lock.
/// - Outside-click dismissal from the non-activating dock: muda calls `SetForegroundWindow(dock)`
///   before `TrackPopupMenu`; the `WM_NULL` posted afterwards is the other half of that rule.
/// - The dock is then the foreground window, so the foreground goes back to the previous app as
///   after an app menu, unless something else took it meanwhile (the Settings window the menu
///   opened).
#[tauri::command(async)]
pub fn show_dock_menu(window: WebviewWindow) -> Result<(), String> {
    let app = window.app_handle();
    let build = || -> tauri::Result<Menu<tauri::Wry>> {
        let widgets = MenuItem::with_id(app, MENU_WIDGETS, menu_text("Widgets…"), true, None::<&str>)?;
        let settings = MenuItem::with_id(app, MENU_SETTINGS, menu_text("Settings…"), true, None::<&str>)?;
        let sep = PredefinedMenuItem::separator(app)?;
        let quit = MenuItem::with_id(app, MENU_QUIT, menu_text("Restore taskbar & quit"), true, None::<&str>)?;
        Menu::with_items(app, &[&widgets, &settings, &sep, &quit])
    };
    let menu = build().map_err(|e| e.to_string())?;
    let dock = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    let shown = window.popup_menu(&menu);
    // SAFETY: posting a no-op message; a stale HWND only makes the call fail.
    if let Err(e) = unsafe { PostMessageW(Some(HWND(dock as _)), WM_NULL, WPARAM(0), LPARAM(0)) } {
        tracing::debug!("dock menu: posting WM_NULL failed: {e}");
    }
    apps::actions::hand_back_foreground(app, move |fg| fg == dock);
    shown.map_err(|e| e.to_string())
}

/// Menu clicks (app-wide: popup menus report here).
pub fn on_menu_event(app: &AppHandle, id: &str) {
    match id {
        // Window creation from the event-loop thread can deadlock on Windows; hop off it.
        MENU_WIDGETS => {
            let app = app.clone();
            std::thread::spawn(move || {
                if let Err(e) = show_picker(&app) {
                    tracing::error!("widget picker window: {e}");
                }
            });
        }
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
    fn concurrent_opens_build_one_window() {
        // Tauri registers a window's label only once it is built, so concurrent opens (a
        // double-clicked "Set city") each built a Settings window: three of them, seen live.
        use std::sync::atomic::{AtomicU32, Ordering};
        let lock = Mutex::new(());
        let registry: Mutex<Option<u32>> = Mutex::new(None);
        let builds = AtomicU32::new(0);
        let results: Vec<Result<u32, ()>> = std::thread::scope(|s| {
            let open = || {
                find_or_build(
                    &lock,
                    || *registry.lock().unwrap(),
                    || {
                        let id = 100 + builds.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(30));
                        *registry.lock().unwrap() = Some(id);
                        Ok(id)
                    },
                )
            };
            let handles: Vec<_> = (0..4).map(|_| s.spawn(open)).collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(builds.load(Ordering::SeqCst), 1, "one build, the others find it");
        assert_eq!(results, vec![Ok(100); 4]);
    }

    #[test]
    fn menu_labels_show_a_literal_ampersand() {
        // Win32 menus read a single `&` as the mnemonic marker: "taskbar & quit" showed as
        // "taskbar  quit" with an underlined space.
        assert_eq!(menu_text("Restore taskbar & quit"), "Restore taskbar && quit");
        assert_eq!(menu_text("Settings…"), "Settings…");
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
    fn patch_clock_tells_a_missing_field_from_null() {
        let p: SettingsPatch = serde_json::from_str(r#"{"previews":false}"#).unwrap();
        assert_eq!(p.clock_24h, None, "missing: left alone");
        let p: SettingsPatch = serde_json::from_str(r#"{"clock_24h":null}"#).unwrap();
        assert_eq!(p.clock_24h, Some(None), "null: follow Windows");
        let p: SettingsPatch = serde_json::from_str(r#"{"clock_24h":true,"edge":"top","shape":"full_width"}"#).unwrap();
        assert_eq!(p.clock_24h, Some(Some(true)));
        assert_eq!(p.edge, Some(DockEdge::Top));
        assert_eq!(p.shape, Some(DockShape::FullWidth));
    }

    #[test]
    fn appearance_fields_are_saved_and_flagged() {
        let d = tempdir().unwrap();
        let fx = Fake::default();
        let mut c = Config::default();
        let patch = SettingsPatch {
            edge: Some(DockEdge::Top),
            size: Some(DockSize::L),
            shape: Some(DockShape::FullWidth),
            style: Some(DockStyle::SolidBlack),
            clock_24h: Some(Some(true)),
            ..Default::default()
        };
        let out = apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert!(out.appearance_changed);
        assert!(!out.weather_changed);
        let v = view_of(&Config::load(d.path()), TempUnit::C);
        assert_eq!((v.edge, v.size, v.shape, v.style, v.clock_24h), (DockEdge::Top, DockSize::L, DockShape::FullWidth, DockStyle::SolidBlack, Some(true)));
        // The same patch again changes nothing.
        assert!(!apply_patch(&mut c, &patch, &fx, d.path()).unwrap().appearance_changed);
        // Each field alone counts, `null` clock included.
        for patch in [
            SettingsPatch { edge: Some(DockEdge::Bottom), ..Default::default() },
            SettingsPatch { size: Some(DockSize::S), ..Default::default() },
            SettingsPatch { shape: Some(DockShape::Pill), ..Default::default() },
            SettingsPatch { style: Some(DockStyle::Glass), ..Default::default() },
            SettingsPatch { clock_24h: Some(None), ..Default::default() },
        ] {
            assert!(apply_patch(&mut c, &patch, &fx, d.path()).unwrap().appearance_changed, "{patch:?}");
        }
        assert_eq!(Config::load(d.path()).clock_24h, None);
        assert!(fx.log().is_empty(), "no taskbar or autostart work: {:?}", fx.log());
    }

    #[test]
    fn switches_are_saved_without_an_appearance_change() {
        let d = tempdir().unwrap();
        let mut c = Config::default();
        let patch = SettingsPatch {
            previews: Some(false),
            minimize_animation: Some(false),
            claude_auto_renew: Some(false),
            glass_in_screenshots: Some(true),
            ..Default::default()
        };
        assert_eq!(apply_patch(&mut c, &patch, &Fake::default(), d.path()).unwrap(), Applied::default());
        let v = view_of(&Config::load(d.path()), TempUnit::C);
        assert_eq!((v.previews, v.minimize_animation, v.claude_auto_renew, v.glass_in_screenshots), (false, false, false, true));
    }

    // Final review m-4 (lane D O3): until the D3 gate passes, the switch can't turn the
    // animation on, and the view says it isn't available.
    #[test]
    fn minimize_animation_patch_is_ignored_while_the_gate_is_off() {
        let mut on = false;
        assert!(!set_minimize_animation(&mut on, Some(true), false), "gate off: ignored");
        assert!(!on);
        let mut off = true;
        assert!(!set_minimize_animation(&mut off, Some(false), false), "gate off: ignored either way");
        assert!(off);
        assert!(set_minimize_animation(&mut on, Some(true), true), "gate passed: applied");
        assert!(on);
        // Through a real save, with the shipped gate: the stored value only moves once it is Go.
        let d = tempdir().unwrap();
        let mut c = Config::default();
        let before = c.minimize_animation;
        apply_patch(&mut c, &SettingsPatch { minimize_animation: Some(!before), ..Default::default() }, &Fake::default(), d.path()).unwrap();
        let want = if crate::shell::minanim::GATE_GO { !before } else { before };
        assert_eq!(c.minimize_animation, want);
        assert_eq!(Config::load(d.path()).minimize_animation, want);
        // The one constant drives the switch's availability.
        assert_eq!(view_of(&c, TempUnit::C).minimize_animation_available, crate::shell::minanim::GATE_GO);
    }

    #[test]
    fn change_layout_saves_the_validated_layout_and_returns_the_old_one() {
        let d = tempdir().unwrap();
        let mut c = Config::default();
        let ids: Vec<String> = ["apps", "nope", "battery", "apps"].iter().map(|s| s.to_string()).collect();
        let (old, new) = change_layout(&mut c, &ids, d.path()).unwrap();
        assert_eq!(old, Config::default_layout());
        assert_eq!(new, vec!["apps", "battery"]);
        assert_eq!(Config::load(d.path()).layout, new);
    }

    #[test]
    fn change_layout_refuses_a_layout_without_apps_and_changes_nothing() {
        let d = tempdir().unwrap();
        let mut c = Config::default();
        let before = c.clone();
        assert!(change_layout(&mut c, &["battery".to_string()], d.path()).is_err());
        assert!(change_layout(&mut c, &[], d.path()).is_err());
        assert_eq!(c, before);
        assert!(!d.path().join("config.json").exists(), "nothing saved");
    }

    #[test]
    fn change_layout_keeps_the_old_layout_when_saving_fails() {
        let d = tempdir().unwrap();
        // A file where the config folder should be: saving fails.
        let dir = d.path().join("not-a-dir");
        std::fs::write(&dir, "x").unwrap();
        let mut c = Config::default();
        assert!(change_layout(&mut c, &["apps".to_string()], &dir).unwrap_err().starts_with("saving the layout"));
        assert_eq!(c.layout, Config::default_layout());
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

    // Controller ruling on C1: not hidden at entry means startup bailed (no trays, or no
    // watchdog), so a switch only records the mode for the next start.
    #[test]
    fn mode_switch_while_not_hidden_only_records_the_mode() {
        let d = tempdir().unwrap();
        let fx = Fake { live_autohide: true, ..Fake::default() };
        let mut c = Config {
            saved_taskbar: Some(SavedTaskbar { was_autohide: false, hidden_by_us: false, clean_shutdown: true, pid: 1 }),
            ..Config::default()
        };
        let before = c.saved_taskbar.clone();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert!(fx.log().is_empty(), "no live read, no restore, no hide: {:?}", fx.log());
        assert_eq!(c.saved_taskbar, before);
        assert_eq!(c.taskbar_mode, TaskbarMode::AutoHide);
        let on_disk = Config::load(d.path());
        assert_eq!(on_disk.taskbar_mode, TaskbarMode::AutoHide, "the next start hides in the new mode");
        assert_eq!(on_disk.saved_taskbar, before);
    }

    #[test]
    fn mode_switch_while_not_hidden_with_a_restore_owed_keeps_the_saved_state_and_hides_nothing() {
        let d = tempdir().unwrap();
        // Startup bailed with the last run's restore still owed (its restore failed, then no
        // trays or no watchdog): the live auto-hide may be ours, and a hide now has no watchdog.
        let fx = Fake { live_autohide: true, ..Fake::default() };
        let mut c = cfg_hidden();
        c.saved_taskbar.as_mut().unwrap().was_autohide = false;
        let owed = c.saved_taskbar.clone();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert!(fx.log().is_empty(), "no live read, no restore, no hide: {:?}", fx.log());
        assert!(fx.hidden_with.borrow().is_empty());
        assert_eq!(c.saved_taskbar, owed, "the owed restore keeps the user's auto-hide, not ours");
        assert_eq!(c.taskbar_mode, TaskbarMode::AutoHide);
        let on_disk = Config::load(d.path());
        assert_eq!(on_disk.saved_taskbar, owed);
        assert_eq!(on_disk.taskbar_mode, TaskbarMode::AutoHide);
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
    fn unhidden_taskbar_is_neither_restored_nor_hidden_by_a_switch() {
        let d = tempdir().unwrap();
        let fx = Fake::default();
        // Hiding would fail too, but no hide is attempted, so the switch can't fail on it.
        fx.fail_hide.borrow_mut().push(TaskbarMode::AutoHide);
        let mut c = Config::default();
        let patch = SettingsPatch { taskbar_mode: Some(TaskbarMode::AutoHide), ..Default::default() };
        apply_patch(&mut c, &patch, &fx, d.path()).unwrap();
        assert!(fx.log().is_empty(), "{:?}", fx.log());
        assert_eq!(c.saved_taskbar, None);
        assert_eq!(Config::load(d.path()).taskbar_mode, TaskbarMode::AutoHide);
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
}
