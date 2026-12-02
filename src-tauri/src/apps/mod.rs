//! The apps section (spec §5.4): pinned apps, open taskbar-eligible windows grouped per app,
//! and their icons.
//!
//! [`AppsService`] keeps the tracked windows and the last foreground window that isn't ours,
//! and emits `widget:apps` on change. Shell-hook messages drive it (registered on the shell
//! message window by `shell::msgwindow`); there is no polling.

pub mod actions;
pub mod eligibility;
pub mod enumerate;
pub mod grouping;
pub mod icons;
pub mod pinned;

use std::collections::HashMap;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Manager};
use ts_rs::TS;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, HSHELL_HIGHBIT, HSHELL_MONITORCHANGED, HSHELL_REDRAW, HSHELL_WINDOWACTIVATED,
    HSHELL_WINDOWCREATED, HSHELL_WINDOWDESTROYED, HSHELL_WINDOWREPLACED,
};

use crate::config::{self, Config, LaunchTarget, PinnedApp};
use crate::emit::ChangeEmitter;
use crate::popover::AnchorRect;
use crate::services::{Service, ServiceCtx};
use crate::shell::msgwindow::{self, ShellMsg};

pub use grouping::{build_items, group_windows};
pub use icons::icon_png;
pub use pinned::seed_pinned;

pub const EVENT: &str = "widget:apps";

/// Payload of `widget:apps`.
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq, TS)]
#[ts(export)]
pub struct AppsState {
    pub items: Vec<AppItem>,
}

/// One dock button: a pinned app and/or a running app's windows.
#[derive(Serialize, Clone, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct AppItem {
    /// Stable id: the pin's `id` for pinned apps, else the windows' `app_key`. Commands take it.
    pub key: String,
    pub name: String,
    /// `http://dockimg.localhost/icon/<hash>.png`, or empty if no icon could be extracted.
    pub icon: String,
    pub pinned: bool,
    pub running: bool,
    /// Holds the last foreground window that isn't ours.
    pub active: bool,
    pub window_count: u32,
}

/// A taskbar-eligible top-level window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackedWindow {
    pub hwnd: isize,
    /// AUMID if present, else the lowercase exe path.
    pub app_key: String,
    /// As of the last enumeration or probe (eligibility needs a title); not shown, so title
    /// changes are not followed.
    pub title: String,
    pub exe_path: Option<String>,
    /// As of the last enumeration; [`AppsService::windows_for`] reads it live.
    pub minimized: bool,
}

/// Icons are drawn at 32 CSS px (`src/widgets/apps/Tile.module.css`, `.icon`).
const ICON_DIP: f64 = 32.0;
/// Not in the `windows` crate: activation of a fullscreen app, and a window flashing.
const HSHELL_RUDEAPPACTIVATED: u32 = HSHELL_WINDOWACTIVATED | HSHELL_HIGHBIT;
const HSHELL_FLASH: u32 = HSHELL_REDRAW | HSHELL_HIGHBIT;
/// How long the worker waits for a burst of shell messages to end before acting on it.
const SETTLE: Duration = Duration::from_millis(40);

/// Window tracking, pins, grouping and icons behind the apps tile.
#[derive(Default)]
pub struct AppsService {
    /// Taskbar-eligible windows in first-seen order.
    windows: Arc<Mutex<Vec<TrackedWindow>>>,
    /// The last foreground window that isn't ours or shell UI (the Start menu); 0 = none.
    /// Raw: an owned dialog stays itself here; [`foreground_of`] resolves it when read.
    foreground: Arc<AtomicIsize>,
    /// The items last published.
    items: Arc<Mutex<Vec<AppItem>>>,
    worker: Mutex<Option<Sender<Event>>>,
    app: Mutex<Option<AppHandle>>,
    /// Where the dock's app icons are, by item key, in dock-window CSS px (`set_app_icon_rects`);
    /// the key `""` is the visible apps area. For the minimize animation (v2 spec §5.7).
    icon_rects: Mutex<HashMap<String, AnchorRect>>,
}

impl AppsService {
    pub fn new() -> Self {
        Self::default()
    }

    /// The last foreground window that isn't ours or the Start menu, counted as the tracked
    /// window it belongs to: an owned dialog counts as its owner ([`foreground_of`]).
    pub fn last_foreground(&self) -> Option<isize> {
        let windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        foreground_of(self.foreground.load(Ordering::Acquire), &windows)
    }

    /// The last published item with this key.
    pub fn item(&self, key: &str) -> Option<AppItem> {
        self.items.lock().unwrap_or_else(PoisonError::into_inner).iter().find(|i| i.key == key).cloned()
    }

    /// A copy of the tracked windows, in first-seen order.
    pub fn tracked(&self) -> Vec<TrackedWindow> {
        self.windows.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The windows of the item with this key, in first-seen order, each with whether it is
    /// minimized right now.
    pub fn windows_for(&self, key: &str) -> Vec<(isize, bool)> {
        let pins = self.app.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(current_pins).unwrap_or_default();
        let windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        group_windows(&pins, &windows, key).iter().map(|w| (w.hwnd, enumerate::is_minimized(w.hwnd))).collect()
    }

    /// Replaces the icon rects with the apps tile's latest report.
    pub fn set_icon_rects(&self, rects: Vec<(String, AnchorRect)>) {
        *self.icon_rects.lock().unwrap_or_else(PoisonError::into_inner) = rects.into_iter().collect();
    }

    /// A copy of the icon rects, or `None` while another thread holds them: the minimize
    /// animation decides inside another app's blocking call and never waits.
    pub fn try_icon_rects(&self) -> Option<HashMap<String, AnchorRect>> {
        self.icon_rects.try_lock().ok().map(|r| r.clone())
    }

    /// The key of the item (dock icon) holding window `hwnd`, or `None` if it isn't tracked or a
    /// lock it needs is busy: like [`Self::try_icon_rects`], it never waits.
    pub fn try_item_key_of(&self, hwnd: isize) -> Option<String> {
        let app = self.app.try_lock().ok()?.clone()?;
        let pins = app.state::<Mutex<Config>>().try_lock().ok()?.pinned.clone();
        let windows = self.windows.try_lock().ok()?;
        grouping::item_key_of(&pins, &windows, hwnd)
    }

    /// Rebuilds and emits the items, e.g. after `config.pinned` changed. Returns at once.
    pub fn refresh(&self) {
        if let Some(tx) = self.worker.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = tx.send(Event::Refresh);
        }
    }
}

impl Service for AppsService {
    fn widget_id(&self) -> &'static str {
        "apps"
    }

    fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()> {
        let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
        if worker.is_some() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        // Shell messages reach the worker through its own channel, which also carries Refresh
        // and Stop; only those it uses are forwarded (see `wakes_worker`). The forwarder ends
        // at the first forwarded message after the worker is gone.
        let shell = msgwindow::subscribe();
        let forward = tx.clone();
        let windows = self.windows.clone();
        std::thread::Builder::new().name("apps-shell".into()).spawn(move || {
            let tracked =
                |h: isize| windows.lock().unwrap_or_else(PoisonError::into_inner).iter().any(|w| w.hwnd == h);
            for msg in shell {
                if wakes_worker(&msg, tracked) && forward.send(Event::Shell(msg)).is_err() {
                    break;
                }
            }
        })?;
        let w = Worker {
            emitter: ChangeEmitter::new(ctx.app.clone(), EVENT, ctx.snapshots.clone()),
            app: ctx.app.clone(),
            windows: self.windows.clone(),
            foreground: self.foreground.clone(),
            items: self.items.clone(),
            icons: HashMap::new(),
            names: HashMap::new(),
            px: 0,
            last_logged: None,
        };
        std::thread::Builder::new().name("apps".into()).spawn(move || w.run(rx))?;
        *worker = Some(tx);
        *self.app.lock().unwrap_or_else(PoisonError::into_inner) = Some(ctx.app);
        Ok(())
    }

    fn stop(&self) {
        if let Some(tx) = self.worker.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = tx.send(Event::Stop);
        }
    }
}

/// The apps tile's icon rects (see [`AppsService::set_icon_rects`]): `["", apps area]` then
/// `[item key, icon rect]`, in dock-window CSS px. Sent at most once per animation frame.
#[tauri::command]
pub fn set_app_icon_rects(app: AppHandle, rects: Vec<(String, AnchorRect)>) {
    if let Some(apps) = app.try_state::<Arc<AppsService>>() {
        apps.set_icon_rects(rects);
    }
}

enum Event {
    Shell(ShellMsg),
    Refresh,
    Stop,
}

/// Whether a shell message is one the worker acts on. Titles aren't shown, so a tracked
/// window's title change (`HSHELL_REDRAW`) or flash never wakes it: browsers and music players
/// retitle constantly. An untracked window's still does, since it may just have become
/// eligible (e.g. got its first title). Messages the apps never use are dropped too.
fn wakes_worker(msg: &ShellMsg, tracked: impl Fn(isize) -> bool) -> bool {
    match *msg {
        ShellMsg::ShellHook(code, hwnd) => match code {
            HSHELL_WINDOWCREATED | HSHELL_WINDOWDESTROYED | HSHELL_WINDOWACTIVATED | HSHELL_RUDEAPPACTIVATED
            | HSHELL_WINDOWREPLACED | HSHELL_MONITORCHANGED => true,
            HSHELL_REDRAW | HSHELL_FLASH => !tracked(hwnd),
            _ => false,
        },
        ShellMsg::Foreground(_) | ShellMsg::DisplayChanged | ShellMsg::IconSizeChanged | ShellMsg::TaskbarCreated => true,
        _ => false,
    }
}

/// What one burst of events asks for.
#[derive(Default)]
struct Batch {
    /// Re-enumerate every window (created, destroyed, activated, replaced, display changes).
    enumerate: bool,
    /// Untracked windows that redrew or flashed: probe just those for eligibility.
    redraw: Vec<isize>,
    /// Foreground changes, in order.
    foreground: Vec<isize>,
    /// Icon size may have changed (a display change, or the dock's S / M / L size).
    display: bool,
    /// Rebuild and emit (pins changed).
    publish: bool,
}

impl Batch {
    /// Nothing to do: only messages the apps don't use (location changes while a window is
    /// dragged, power, session).
    fn is_empty(&self) -> bool {
        !self.enumerate && self.redraw.is_empty() && self.foreground.is_empty() && !self.display && !self.publish
    }

    /// Adds `e`; false for Stop.
    fn add(&mut self, e: Event) -> bool {
        match e {
            Event::Stop => return false,
            Event::Refresh => self.publish = true,
            Event::Shell(ShellMsg::ShellHook(code, hwnd)) => match code {
                HSHELL_WINDOWCREATED | HSHELL_WINDOWDESTROYED | HSHELL_WINDOWACTIVATED | HSHELL_RUDEAPPACTIVATED
                | HSHELL_WINDOWREPLACED | HSHELL_MONITORCHANGED => self.enumerate = true,
                HSHELL_REDRAW | HSHELL_FLASH => self.redraw.push(hwnd),
                _ => {}
            },
            Event::Shell(ShellMsg::Foreground(hwnd)) => self.foreground.push(hwnd),
            Event::Shell(ShellMsg::DisplayChanged) => {
                self.display = true;
                self.enumerate = true;
            }
            // S / M / L: the same windows, icons at a new pixel size.
            Event::Shell(ShellMsg::IconSizeChanged) => self.display = true,
            // A new Explorer means new shell windows.
            Event::Shell(ShellMsg::TaskbarCreated) => self.enumerate = true,
            Event::Shell(_) => {}
        }
        true
    }
}

struct Worker {
    app: AppHandle,
    emitter: ChangeEmitter<AppsState>,
    windows: Arc<Mutex<Vec<TrackedWindow>>>,
    foreground: Arc<AtomicIsize>,
    items: Arc<Mutex<Vec<AppItem>>>,
    /// Icon URL (empty: extraction failed) per source and size.
    icons: HashMap<String, String>,
    /// Display name per unpinned app key.
    names: HashMap<String, String>,
    px: u32,
    /// The items last written to the debug log.
    last_logged: Option<Vec<AppItem>>,
}

impl Worker {
    fn run(mut self, rx: Receiver<Event>) {
        let _com = ComGuard::new();
        seed_pins_on_first_run(&self.app);
        self.px = icon_px();
        let fg = unsafe { GetForegroundWindow() }.0 as isize;
        self.note_foreground(&[fg]);
        self.enumerate();
        // Windows count as tracked from now on: the minimize animation caches the one in front.
        crate::shell::minanim::apps_ready();
        self.publish();
        while let Ok(first) = rx.recv() {
            let mut batch = Batch::default();
            if !batch.add(first) {
                return;
            }
            let until = Instant::now() + SETTLE;
            loop {
                match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                    Ok(e) => {
                        if !batch.add(e) {
                            return;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            if !batch.is_empty() {
                self.apply(batch);
            }
        }
    }

    fn apply(&mut self, b: Batch) {
        if b.display {
            let px = icon_px();
            if px != self.px {
                self.px = px;
                self.icons.clear();
            }
        }
        self.note_foreground(&b.foreground);
        if b.enumerate {
            self.enumerate();
        } else {
            self.update_some(b.redraw.iter().chain(&b.foreground).copied());
        }
        self.publish();
    }

    /// Remembers the latest of `hwnds` that isn't ours or shell UI.
    fn note_foreground(&self, hwnds: &[isize]) {
        if let Some(&h) = hwnds
            .iter()
            .rev()
            .find(|&&h| h != 0 && !enumerate::is_ours(h) && !enumerate::is_shell_ui_window(h))
        {
            self.foreground.store(h, Ordering::Release);
        }
    }

    fn enumerate(&self) {
        let fresh = enumerate::enumerate();
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        *windows = enumerate::merge_windows(&windows, fresh);
    }

    /// Adds the untracked windows among `hwnds` that are eligible, without a full enumeration.
    /// Tracked ones are left as they are (titles aren't shown, so they aren't refreshed).
    fn update_some(&self, hwnds: impl Iterator<Item = isize>) {
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        for h in hwnds {
            if !windows.iter().any(|w| w.hwnd == h) {
                windows.extend(enumerate::probe(h));
            }
        }
    }

    fn publish(&mut self) {
        let pins = current_pins(&self.app);
        let windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let fg = foreground_of(self.foreground.load(Ordering::Acquire), &windows);
        let mut items = build_items(&pins, &windows, fg);
        for item in &mut items {
            if item.pinned {
                if let Some(pin) = pins.iter().find(|p| p.id == item.key) {
                    item.icon = self.icon(&[pin.target.clone()]);
                }
                continue;
            }
            let exe = windows.iter().find(|w| w.app_key.eq_ignore_ascii_case(&item.key)).and_then(|w| w.exe_path.clone());
            let mut sources = Vec::new();
            if !item.key.contains('\\') && !item.key.starts_with("hwnd:") {
                sources.push(LaunchTarget::Aumid(item.key.clone()));
            }
            sources.extend(exe.map(LaunchTarget::Path));
            item.icon = self.icon(&sources);
            if let Some(name) = self.name(&item.key, &sources) {
                item.name = name;
            }
        }
        if tracing::enabled!(tracing::Level::DEBUG) && self.last_logged.as_ref() != Some(&items) {
            // Names and flags only; never window titles.
            let summary: Vec<String> = items
                .iter()
                .map(|i| {
                    let flags = [(i.pinned, "pinned"), (i.running, "running"), (i.active, "active"), (i.icon.is_empty(), "no-icon")];
                    let on: Vec<&str> = flags.iter().filter(|f| f.0).map(|f| f.1).collect();
                    format!("{} [{} x{}]", i.name, on.join(","), i.window_count)
                })
                .collect();
            tracing::debug!("widget:apps {} items: {}", items.len(), summary.join("; "));
            self.last_logged = Some(items.clone());
        }
        items.clone_into(&mut self.items.lock().unwrap_or_else(PoisonError::into_inner));
        self.emitter.emit(AppsState { items });
    }

    /// The first icon that extracts among `sources`, or empty.
    fn icon(&mut self, sources: &[LaunchTarget]) -> String {
        for s in sources {
            let key = format!("{s:?}|{}", self.px);
            let px = self.px;
            let url = self.icons.entry(key).or_insert_with(|| match icon_png(s, px) {
                Ok(file) => icons::icon_url(&file),
                Err(e) => {
                    tracing::warn!("{e:#}");
                    String::new()
                }
            });
            if !url.is_empty() {
                return url.clone();
            }
        }
        String::new()
    }

    fn name(&mut self, key: &str, sources: &[LaunchTarget]) -> Option<String> {
        if !self.names.contains_key(key) {
            let name = sources.iter().find_map(icons::display_name).unwrap_or_default();
            self.names.insert(key.to_owned(), name);
        }
        self.names.get(key).filter(|n| !n.is_empty()).cloned()
    }
}

/// `raw` (the stored last foreground, 0 = none) as the dock counts it: a tracked window stays
/// itself, anything else (an owned dialog) counts as its root owner.
fn foreground_of(raw: isize, windows: &[TrackedWindow]) -> Option<isize> {
    actions::effective_foreground(
        Some(raw).filter(|&h| h != 0),
        |h| windows.iter().any(|w| w.hwnd == h),
        enumerate::root_owner,
    )
}

fn current_pins(app: &AppHandle) -> Vec<PinnedApp> {
    app.state::<Mutex<Config>>().lock().unwrap_or_else(PoisonError::into_inner).pinned.clone()
}

/// First run only: copy Windows' taskbar pins into our config.
fn seed_pins_on_first_run(app: &AppHandle) {
    let state = app.state::<Mutex<Config>>();
    let mut cfg = state.lock().unwrap_or_else(PoisonError::into_inner);
    if cfg.pins_seeded {
        return;
    }
    if cfg.pinned.is_empty() {
        cfg.pinned = seed_pinned();
    }
    cfg.pins_seeded = true;
    if let Err(e) = cfg.save(&config::data_dir()) {
        tracing::error!("saving seeded pins failed: {e:#}");
    }
}

/// The icon size in physical pixels for the dock's current DPI and size (S / M / L).
fn icon_px() -> u32 {
    let dock = crate::shell::dock_window::hwnd();
    let dpi = if dock.is_invalid() { 0 } else { unsafe { GetDpiForWindow(dock) } };
    let scale = if dpi == 0 { 1.0 } else { f64::from(dpi) / 96.0 };
    icon_px_for(scale, crate::shell::appbar::APPBAR.size_factor())
}

/// `ICON_DIP` at `scale` and the dock's zoom `factor`, rounded up. Rounded to 1/1000 px first so
/// float noise (56.00000000000001) can't add a pixel.
fn icon_px_for(scale: f64, factor: f64) -> u32 {
    let px = ICON_DIP * scale * factor;
    ((px * 1000.0).round() / 1000.0).ceil() as u32
}

/// Initializes COM (STA) for its lifetime if this thread hasn't already; harmless if it has.
pub(crate) struct ComGuard(bool);

impl ComGuard {
    pub(crate) fn new() -> Self {
        // S_OK and S_FALSE both need a matching CoUninitialize; RPC_E_CHANGED_MODE (already
        // MTA) does not.
        ComGuard(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// A string property from a property store; `None` if missing or empty.
pub(crate) fn prop_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let mut pv = store.GetValue(key).ok()?;
        let s = PropVariantToStringAlloc(&pv).ok().map(|p| {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        });
        let _ = PropVariantClear(&mut pv);
        s.filter(|s| !s.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_px_ignores_float_noise_and_rounds_up() {
        assert_eq!(icon_px_for(1.5, 7.0 / 6.0), 56); // 32 * 1.5 * 7/6 = 56.00000000000001
        assert_eq!(icon_px_for(1.0, 1.0), 32);
        assert_eq!(icon_px_for(1.0, 1.167), 38); // 37.344
        assert_eq!(icon_px_for(1.0, 0.867), 28); // 27.744
    }

    fn batch(events: Vec<Event>) -> (Batch, bool) {
        let mut b = Batch::default();
        let alive = events.into_iter().all(|e| b.add(e));
        (b, alive)
    }

    #[test]
    fn window_lifecycle_hooks_re_enumerate_and_redraws_stay_targeted() {
        for code in [HSHELL_WINDOWCREATED, HSHELL_WINDOWDESTROYED, HSHELL_WINDOWACTIVATED, HSHELL_RUDEAPPACTIVATED, HSHELL_WINDOWREPLACED] {
            let (b, _) = batch(vec![Event::Shell(ShellMsg::ShellHook(code, 7))]);
            assert!(b.enumerate, "code {code:#x}");
        }
        let (b, _) = batch(vec![
            Event::Shell(ShellMsg::ShellHook(HSHELL_REDRAW, 7)),
            Event::Shell(ShellMsg::ShellHook(HSHELL_FLASH, 8)),
        ]);
        assert!(!b.enumerate);
        assert_eq!(b.redraw, vec![7, 8]);
    }

    #[test]
    fn foreground_display_refresh_and_stop() {
        let (b, alive) = batch(vec![
            Event::Shell(ShellMsg::Foreground(1)),
            Event::Shell(ShellMsg::Foreground(2)),
            Event::Shell(ShellMsg::DisplayChanged),
            Event::Refresh,
        ]);
        assert!(alive);
        assert_eq!(b.foreground, vec![1, 2]);
        assert!(b.display && b.enumerate && b.publish);
        assert!(!batch(vec![Event::Refresh, Event::Stop]).1);
    }

    // Final review P2: titles aren't shown, so title churn must not wake the worker.
    #[test]
    fn a_tracked_windows_title_change_or_flash_never_reaches_the_worker() {
        let tracked = |h: isize| h == 7;
        assert!(!wakes_worker(&ShellMsg::ShellHook(HSHELL_REDRAW, 7), tracked));
        assert!(!wakes_worker(&ShellMsg::ShellHook(HSHELL_FLASH, 7), tracked));
        // An untracked window may just have become eligible (e.g. got its first title).
        assert!(wakes_worker(&ShellMsg::ShellHook(HSHELL_REDRAW, 8), tracked));
        assert!(wakes_worker(&ShellMsg::ShellHook(HSHELL_FLASH, 8), tracked));
    }

    #[test]
    fn only_messages_the_apps_use_reach_the_worker() {
        let tracked = |h: isize| h == 7;
        for code in [HSHELL_WINDOWCREATED, HSHELL_WINDOWDESTROYED, HSHELL_WINDOWACTIVATED, HSHELL_RUDEAPPACTIVATED, HSHELL_WINDOWREPLACED, HSHELL_MONITORCHANGED] {
            assert!(wakes_worker(&ShellMsg::ShellHook(code, 7), tracked), "code {code:#x}");
        }
        assert!(wakes_worker(&ShellMsg::Foreground(7), tracked));
        assert!(wakes_worker(&ShellMsg::DisplayChanged, tracked));
        assert!(wakes_worker(&ShellMsg::TaskbarCreated, tracked));
        for msg in [
            ShellMsg::LocationChange(7),
            ShellMsg::Power(4),
            ShellMsg::Session(7),
            ShellMsg::AppBarPosChanged,
            ShellMsg::EndSession,
            ShellMsg::ShellHook(8, 0), // HSHELL_LANGUAGE
        ] {
            assert!(!wakes_worker(&msg, tracked), "{msg:?}");
        }
    }

    // Final review m-2: S / M / L must not rebuild the glass (a ~0.5 s tint blink) or
    // re-enumerate every window; only the icons are re-extracted at the new pixel size.
    #[test]
    fn size_change_does_not_rebuild_glass_or_reenumerate() {
        let msg = crate::shell::after_size_factor_change(1.0, 1.167).expect("a size change broadcasts");
        assert!(matches!(msg, ShellMsg::IconSizeChanged), "{msg:?}");
        assert!(crate::shell::after_size_factor_change(1.0, 1.0).is_none(), "same size: nothing");
        // The glass ignores it: it follows the resized window, no device rebuild.
        assert_eq!(crate::shell::glass::shell_effect(&msg), None);
        // The apps re-extract icons without re-enumerating.
        assert!(wakes_worker(&msg, |_| false));
        let (b, alive) = batch(vec![Event::Shell(msg)]);
        assert!(alive);
        assert!(b.display, "icons at the new pixel size");
        assert!(!b.enumerate, "no window re-enumeration");
        assert!(b.foreground.is_empty() && b.redraw.is_empty() && !b.publish);
        assert!(!b.is_empty());
        // A real display change still does both.
        let (b, _) = batch(vec![Event::Shell(ShellMsg::DisplayChanged)]);
        assert!(b.display && b.enumerate);
    }

    #[test]
    fn unused_messages_make_an_empty_batch() {
        let (b, _) = batch(vec![
            Event::Shell(ShellMsg::LocationChange(1)),
            Event::Shell(ShellMsg::Power(4)),
            Event::Shell(ShellMsg::ShellHook(8, 0)), // HSHELL_LANGUAGE
        ]);
        assert!(b.is_empty());
        assert!(!batch(vec![Event::Refresh]).0.is_empty());
    }
}
