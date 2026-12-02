use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use ts_rs::TS;

pub const APP_NAME: &str = "Tilebar";

/// The config format [`Config::load`] migrates to. 2 added the v2 fields and the `tray` widget.
pub const CONFIG_VERSION: u32 = 2;

/// Every widget id the dock knows (the frontend registry's), in the default layout's order.
pub const ALL_WIDGETS: &[&str] = &[
    "battery",
    "now-playing",
    "audio-output",
    "quick-toggles",
    "day-progress",
    "apps",
    "screen-time",
    "claude-usage",
    "clock-weather",
    "tray",
];

/// The widget every layout keeps: it holds Start, the running apps and the minimize target, and
/// new widgets are placed relative to it.
const APPS_WIDGET: &str = "apps";

/// Why [`Config::validate_layout`] refused a layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// The layout has no `apps` widget.
    MissingApps,
    /// The layout names no known widget.
    Empty,
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LayoutError::MissingApps => "the layout must keep the apps widget",
            LayoutError::Empty => "the layout names no known widget",
        })
    }
}

/// The monitor edge the dock sits on.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum DockEdge {
    #[default]
    Bottom,
    Top,
}

/// Dock size: 52 / 60 / 70 DIP tall. M is v1's size, hence the default.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum DockSize {
    S,
    #[default]
    M,
    L,
}

/// A compact pill (v1), or a bar spanning the monitor's width, flush with its edge.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum DockShape {
    #[default]
    Pill,
    FullWidth,
}

/// The dock's material: glass, or an opaque near-black or near-white.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum DockStyle {
    #[default]
    Glass,
    SolidBlack,
    SolidWhite,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum TaskbarMode {
    #[default]
    HideCompletely,
    AutoHide,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum LaunchTarget {
    Path(String),
    Aumid(String),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct PinnedApp {
    pub id: String,
    pub name: String,
    pub target: LaunchTarget,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[ts(export)]
pub struct City {
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum TempUnit {
    C,
    F,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, TS)]
#[serde(default)]
#[ts(export)]
pub struct WeatherSettings {
    pub city: Option<City>,
    pub unit: Option<TempUnit>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct SavedTaskbar {
    pub was_autohide: bool,
    pub hidden_by_us: bool,
    pub clean_shutdown: bool,
    /// The process that saved this state; the watchdog's `watchdog-restored-<pid>` marker
    /// names it. 0 in configs written before the field existed.
    #[serde(default)]
    pub pid: u32,
}

/// What a side-effect-free read of `config.json` found (see [`Config::read`]).
#[derive(Debug)]
pub enum ConfigRead {
    Missing,
    Loaded(Config),
    /// Unreadable or unparseable; the reason.
    Unreadable(String),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[serde(default)]
#[ts(export)]
pub struct Config {
    /// A file without it predates v2 (every v1 save wrote `1`), so it reads as 1 and migrates.
    #[serde(default = "version_1")]
    pub version: u32,
    pub layout: Vec<String>,
    pub pinned: Vec<PinnedApp>,
    /// Whether `pinned` was ever seeded from Windows' taskbar pins (first run only), so an
    /// emptied list stays empty.
    pub pins_seeded: bool,
    pub taskbar_mode: TaskbarMode,
    pub weather: WeatherSettings,
    pub launch_at_login: bool,
    /// Launch-at-login was switched on once by the first successful run; after that only the
    /// user changes it, so turning it off stays off.
    pub launch_at_login_initialized: bool,
    pub saved_taskbar: Option<SavedTaskbar>,
    pub edge: DockEdge,
    pub size: DockSize,
    pub shape: DockShape,
    pub style: DockStyle,
    /// The clock's hour cycle; `None` follows Windows' short-time format.
    pub clock_24h: Option<bool>,
    /// Hover window previews over app icons.
    pub previews: bool,
    /// The dock draws minimize / restore into and out of app icons.
    pub minimize_animation: bool,
    /// The dock renews an expired Claude Code sign-in.
    pub claude_auto_renew: bool,
    /// Leaves the dock in screenshots and recordings; the glass then falls back to the CSS tint.
    pub glass_in_screenshots: bool,
}

fn version_1() -> u32 {
    1
}

impl Default for Config {
    fn default() -> Self {
        Config {
            version: CONFIG_VERSION,
            layout: Config::default_layout(),
            pinned: Vec::new(),
            pins_seeded: false,
            taskbar_mode: TaskbarMode::default(),
            weather: WeatherSettings::default(),
            launch_at_login: false,
            launch_at_login_initialized: false,
            saved_taskbar: None,
            edge: DockEdge::default(),
            size: DockSize::default(),
            shape: DockShape::default(),
            style: DockStyle::default(),
            clock_24h: None,
            previews: true,
            // gate pending: off until the D3 gate passes (`spike-minrect.md`); it follows the same
            // switch as the animation itself, so the Settings toggle never claims what doesn't run.
            minimize_animation: crate::shell::minanim::GATE_GO,
            claude_auto_renew: true,
            glass_in_screenshots: false,
        }
    }
}

impl Config {
    /// Every widget, in [`ALL_WIDGETS`] order (v1's nine, then the tray).
    pub fn default_layout() -> Vec<String> {
        ALL_WIDGETS.iter().map(|s| s.to_string()).collect()
    }

    /// The known widget ids of `ids` ([`ALL_WIDGETS`]), in order, each once.
    fn known_ids(ids: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for id in ids {
            if ALL_WIDGETS.contains(&id.as_str()) && !out.contains(id) {
                out.push(id.clone());
            }
        }
        out
    }

    /// The known widget ids of `ids` ([`ALL_WIDGETS`]), in order, each once. Refused if that
    /// leaves nothing, or no `apps`.
    pub fn validate_layout(ids: &[String]) -> Result<Vec<String>, LayoutError> {
        let out = Config::known_ids(ids);
        if out.is_empty() {
            Err(LayoutError::Empty)
        } else if !out.iter().any(|id| id == APPS_WIDGET) {
            Err(LayoutError::MissingApps)
        } else {
            Ok(out)
        }
    }

    /// The layout the dock renders and services start from: `layout` as
    /// [`validate_layout`](Self::validate_layout) keeps it. A hand-edited layout without `apps`
    /// gets it back ([`with_apps`]) and keeps everything else, removals included; only a layout
    /// with no known widget at all falls back to the default layout.
    pub fn effective_layout(&self) -> Vec<String> {
        match Config::validate_layout(&self.layout) {
            Ok(ids) => ids,
            Err(LayoutError::MissingApps) => {
                tracing::warn!("config.layout {:?} has no apps widget; adding it", self.layout);
                with_apps(Config::known_ids(&self.layout))
            }
            Err(LayoutError::Empty) => {
                tracing::warn!("config.layout {:?} names no known widget; using the default layout", self.layout);
                Config::default_layout()
            }
        }
    }

    /// Brings a config from an older version up to [`CONFIG_VERSION`]. Returns whether it
    /// changed anything.
    fn migrate(&mut self) -> bool {
        if self.version >= CONFIG_VERSION {
            return false;
        }
        // 1 → 2: the tray is a widget the user never saw, so it joins the layout once. Other
        // removed widgets stay removed. A layout naming no known widget showed the default
        // layout, which now has the tray: it stays as it is.
        let names_a_widget = !Config::known_ids(&self.layout).is_empty();
        if names_a_widget && !self.layout.iter().any(|id| id == "tray") {
            self.layout.push("tray".into());
        }
        self.version = CONFIG_VERSION;
        true
    }

    /// Loads `config.json` from `dir`. A missing file gives defaults silently. Any
    /// other failure (unreadable or unparseable) is logged and the file is moved to
    /// `config.json.bad` so the next `save` can never destroy it; defaults are used.
    /// A config from an older version is migrated and saved once.
    pub fn load(dir: &Path) -> Config {
        let path = dir.join("config.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Config::default(),
            Err(e) => {
                tracing::error!("config.json unreadable ({e}); using defaults");
                Self::set_aside(dir);
                return Config::default();
            }
        };
        let mut cfg = match Self::parse(&text) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("config.json invalid ({e}); using defaults");
                Self::set_aside(dir);
                return Config::default();
            }
        };
        let from = cfg.version;
        if cfg.migrate() {
            tracing::info!("config.json migrated from version {from} to {CONFIG_VERSION}");
            // Not saved: the next load migrates again, the same way.
            if let Err(e) = cfg.save(dir) {
                tracing::error!("saving the migrated config.json: {e:#}");
            }
        }
        cfg
    }

    /// Reads `config.json` from `dir` with no side effects: unlike [`load`](Self::load) it
    /// never moves a bad file aside and never substitutes defaults. For the watchdog, which
    /// must not mistake an unreadable config for "nothing to restore".
    pub fn read(dir: &Path) -> ConfigRead {
        match std::fs::read_to_string(dir.join("config.json")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ConfigRead::Missing,
            Err(e) => ConfigRead::Unreadable(format!("read: {e}")),
            Ok(text) => match Self::parse(&text) {
                Ok(c) => ConfigRead::Loaded(c),
                Err(e) => ConfigRead::Unreadable(format!("parse: {e}")),
            },
        }
    }

    /// Parses `config.json`'s text, ignoring a leading UTF-8 BOM: Notepad saves one, and a config
    /// set aside for it would lose the user's pins and settings.
    fn parse(text: &str) -> serde_json::Result<Config> {
        serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(text))
    }

    fn set_aside(dir: &Path) {
        let bad = dir.join("config.json.bad");
        if let Err(e) = std::fs::rename(dir.join("config.json"), &bad) {
            tracing::error!("could not back up config.json to {}: {e}", bad.display());
        }
    }
    /// Atomic, durable save: write `config.json.tmp`, flush it to disk, then rename it over
    /// `config.json`. Without the flush a power cut soon after a save can leave the renamed
    /// file empty or garbage, and `load` would then set it aside (pins, settings and the saved
    /// taskbar state lost).
    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        use std::io::Write;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("config.json.tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, dir.join("config.json"))?;
        Ok(())
    }
}

/// `ids` (known, without `apps`) with `apps` at its default-layout position: just after the last
/// id that comes before it in [`ALL_WIDGETS`], else first.
fn with_apps(mut ids: Vec<String>) -> Vec<String> {
    let rank = |id: &str| ALL_WIDGETS.iter().position(|w| *w == id);
    let apps = rank(APPS_WIDGET);
    let at = ids.iter().rposition(|id| rank(id) < apps).map_or(0, |i| i + 1);
    ids.insert(at, APPS_WIDGET.to_string());
    ids
}

/// `%APPDATA%\Tilebar`
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(APP_NAME)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn default_layout_matches_spec() {
        assert_eq!(
            Config::default_layout(),
            vec!["battery", "now-playing", "audio-output", "quick-toggles", "day-progress", "apps", "screen-time", "claude-usage", "clock-weather", "tray"]
        );
    }
    // Task 17c F2: get_layout and start_for_layout share one layout, so the dock's fallback has
    // live services behind it.
    fn with_layout(ids: &[&str]) -> Config {
        Config { layout: ids.iter().map(|s| s.to_string()).collect(), ..Config::default() }
    }
    #[test]
    fn effective_layout_keeps_the_known_ids_in_order() {
        assert_eq!(with_layout(&["clock-weather", "apps", "battery"]).effective_layout(), vec!["clock-weather", "apps", "battery"]);
        assert_eq!(Config::default().effective_layout(), Config::default_layout());
    }
    #[test]
    fn effective_layout_drops_unknown_and_repeated_ids() {
        assert_eq!(
            with_layout(&["apps", "no-such-widget", "toString", "apps", "clock-weather"]).effective_layout(),
            vec!["apps", "clock-weather"]
        );
    }
    #[test]
    fn a_layout_with_no_known_widget_falls_back_to_the_default() {
        for ids in [&[][..], &["no-such-widget"][..], &["Apps", " apps"][..]] {
            assert_eq!(with_layout(ids).effective_layout(), Config::default_layout(), "{ids:?}");
        }
    }
    #[test]
    fn load_missing_file_gives_defaults() {
        let d = tempdir().unwrap();
        assert_eq!(Config::load(d.path()).layout, Config::default_layout());
    }
    #[test]
    fn load_corrupt_file_gives_defaults_and_keeps_backup() {
        let d = tempdir().unwrap();
        fs::write(d.path().join("config.json"), "{nope").unwrap();
        let c = Config::load(d.path());
        assert_eq!(c.taskbar_mode, TaskbarMode::HideCompletely);
        assert!(d.path().join("config.json.bad").exists());
    }
    #[test]
    fn save_then_load_round_trips() {
        let d = tempdir().unwrap();
        let mut c = Config::default();
        c.weather.city = Some(City { name: "Oslo".into(), lat: 59.9, lon: 10.7 });
        c.weather.unit = Some(TempUnit::F);
        c.pinned.push(PinnedApp { id: "a".into(), name: "A".into(), target: LaunchTarget::Aumid("x!y".into()) });
        c.pins_seeded = true;
        c.saved_taskbar = Some(SavedTaskbar { was_autohide: true, hidden_by_us: true, clean_shutdown: false, pid: 4242 });
        c.save(d.path()).unwrap();
        assert!(!d.path().join("config.json.tmp").exists());
        assert_eq!(Config::load(d.path()), c);
    }
    #[test]
    fn save_replaces_an_existing_config_and_leaves_no_tmp_file() {
        let d = tempdir().unwrap();
        let mut c = Config::default();
        c.save(d.path()).unwrap();
        c.taskbar_mode = TaskbarMode::AutoHide;
        c.layout = vec!["apps".into()];
        c.save(d.path()).unwrap();
        assert!(!d.path().join("config.json.tmp").exists());
        assert_eq!(Config::load(d.path()), c);
        // A tmp file left by an interrupted save is simply overwritten.
        fs::write(d.path().join("config.json.tmp"), "garbage").unwrap();
        c.save(d.path()).unwrap();
        assert!(!d.path().join("config.json.tmp").exists());
        assert_eq!(Config::load(d.path()), c);
    }
    #[test]
    fn wire_format_is_snake_case() {
        let v = serde_json::to_value(TaskbarMode::HideCompletely).unwrap();
        assert_eq!(v, "hide_completely");
        let v = serde_json::to_value(LaunchTarget::Path("C:\\a".into())).unwrap();
        assert_eq!(v, serde_json::json!({"path": "C:\\a"}));
        assert!(serde_json::to_value(Config::default()).unwrap().get("taskbar_mode").is_some());
    }
    #[test]
    fn missing_newer_field_is_defaulted_and_others_kept() {
        let d = tempdir().unwrap();
        fs::write(
            d.path().join("config.json"),
            r#"{"version":1,"layout":["battery"],"launch_at_login":true}"#,
        )
        .unwrap();
        let c = Config::load(d.path());
        assert_eq!(c.layout, vec!["battery", "tray"], "kept, plus the tray the v2 migration adds");
        assert!(c.launch_at_login);
        assert_eq!(c.taskbar_mode, TaskbarMode::HideCompletely);
        assert!(c.pinned.is_empty());
        assert!(!c.pins_seeded);
        assert!(!d.path().join("config.json.bad").exists());
    }
    #[test]
    fn unreadable_file_is_preserved_not_overwritten_by_next_save() {
        let d = tempdir().unwrap();
        // A directory at config.json makes read_to_string fail with a non-NotFound error.
        fs::create_dir(d.path().join("config.json")).unwrap();
        fs::write(d.path().join("config.json").join("marker"), "x").unwrap();
        let c = Config::load(d.path());
        assert_eq!(c, Config::default());
        assert!(d.path().join("config.json.bad").join("marker").exists());
        c.save(d.path()).unwrap();
        assert!(d.path().join("config.json.bad").join("marker").exists());
    }
    #[test]
    fn saved_taskbar_without_pid_still_loads() {
        let d = tempdir().unwrap();
        fs::write(
            d.path().join("config.json"),
            r#"{"saved_taskbar":{"was_autohide":true,"hidden_by_us":true,"clean_shutdown":false}}"#,
        )
        .unwrap();
        let c = Config::load(d.path());
        assert_eq!(
            c.saved_taskbar,
            Some(SavedTaskbar { was_autohide: true, hidden_by_us: true, clean_shutdown: false, pid: 0 })
        );
        assert!(!d.path().join("config.json.bad").exists());
    }
    // Task 17c F3: Notepad (and PowerShell 5.1's `Set-Content -Encoding utf8`) save UTF-8 with a
    // BOM. Treating that as invalid reset the user's config to defaults (pins lost, and the
    // first-run launch-at-login registered again).
    #[test]
    fn a_config_saved_with_a_utf8_bom_loads_with_its_values() {
        let d = tempdir().unwrap();
        let mut c = Config::default();
        c.pinned.push(PinnedApp { id: "a".into(), name: "A".into(), target: LaunchTarget::Path(r"C:\A.exe".into()) });
        c.pins_seeded = true;
        c.launch_at_login_initialized = true;
        c.taskbar_mode = TaskbarMode::AutoHide;
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend(serde_json::to_vec_pretty(&c).unwrap());
        fs::write(d.path().join("config.json"), &bytes).unwrap();
        assert_eq!(Config::load(d.path()), c);
        assert!(!d.path().join("config.json.bad").exists());
        assert!(matches!(Config::read(d.path()), ConfigRead::Loaded(r) if r == c), "the watchdog reads it too");
    }
    const V1_DEFAULT_LAYOUT: [&str; 9] =
        ["battery", "now-playing", "audio-output", "quick-toggles", "day-progress", "apps", "screen-time", "claude-usage", "clock-weather"];

    #[test]
    fn load_v1_config_migrates_once() {
        let d = tempdir().unwrap();
        let v1 = serde_json::json!({ "version": 1, "layout": V1_DEFAULT_LAYOUT, "pins_seeded": true });
        fs::write(d.path().join("config.json"), v1.to_string()).unwrap();
        let c = Config::load(d.path());
        assert_eq!(c.layout.last().map(String::as_str), Some("tray"));
        assert_eq!(c.layout[..9], V1_DEFAULT_LAYOUT);
        assert_eq!(c.version, 2);
        assert!(c.pins_seeded, "the rest of the config is kept");
        // Saved as version 2, so the next load changes nothing, on disk or in memory.
        let saved = fs::read(d.path().join("config.json")).unwrap();
        assert_eq!(Config::load(d.path()), c);
        assert_eq!(fs::read(d.path().join("config.json")).unwrap(), saved);
        assert_eq!(c.layout.iter().filter(|id| *id == "tray").count(), 1);
    }
    #[test]
    fn load_v1_config_that_has_the_tray_does_not_add_it_twice() {
        let d = tempdir().unwrap();
        fs::write(d.path().join("config.json"), r#"{"version":1,"layout":["apps","tray","battery"]}"#).unwrap();
        let c = Config::load(d.path());
        assert_eq!(c.layout, vec!["apps", "tray", "battery"]);
        assert_eq!(c.version, 2);
    }
    #[test]
    fn load_v1_config_without_v2_fields_uses_defaults() {
        let d = tempdir().unwrap();
        fs::write(d.path().join("config.json"), r#"{"version":1,"layout":["apps"],"launch_at_login":true}"#).unwrap();
        let c = Config::load(d.path());
        assert_eq!(c.edge, DockEdge::Bottom);
        assert_eq!(c.size, DockSize::M);
        assert_eq!(c.shape, DockShape::Pill);
        assert_eq!(c.style, DockStyle::Glass);
        assert_eq!(c.clock_24h, None);
        assert!(c.previews);
        // gate pending: the default follows the D3 gate (off until it passes).
        assert_eq!(c.minimize_animation, crate::shell::minanim::GATE_GO);
        assert!(c.claude_auto_renew);
        assert!(!c.glass_in_screenshots);
        assert!(c.launch_at_login);
        assert!(!d.path().join("config.json.bad").exists());
    }
    #[test]
    fn v2_fields_round_trip_in_snake_case() {
        let d = tempdir().unwrap();
        let c = Config {
            edge: DockEdge::Top,
            size: DockSize::L,
            shape: DockShape::FullWidth,
            style: DockStyle::SolidWhite,
            clock_24h: Some(true),
            previews: false,
            minimize_animation: false,
            claude_auto_renew: false,
            glass_in_screenshots: true,
            ..Config::default()
        };
        c.save(d.path()).unwrap();
        assert_eq!(Config::load(d.path()), c);
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["edge"], "top");
        assert_eq!(v["size"], "l");
        assert_eq!(v["shape"], "full_width");
        assert_eq!(v["style"], "solid_white");
        assert_eq!(serde_json::to_value(DockStyle::SolidBlack).unwrap(), "solid_black");
    }
    #[test]
    fn a_new_config_is_version_2_with_the_tray_at_the_end() {
        let c = Config::default();
        assert_eq!(c.version, 2);
        assert_eq!(c.layout.last().map(String::as_str), Some("tray"));
        let all: Vec<&str> = ALL_WIDGETS.to_vec();
        assert_eq!(all[..9], V1_DEFAULT_LAYOUT);
        assert_eq!(all[9..], ["tray"]);
    }
    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn validate_layout_keeps_known_in_order_once() {
        assert_eq!(Config::validate_layout(&ids(&["clock-weather", "x", "apps", "apps"])), Ok(ids(&["clock-weather", "apps"])));
        assert_eq!(Config::validate_layout(&ids(&["tray", "apps"])), Ok(ids(&["tray", "apps"])));
    }
    #[test]
    fn validate_layout_requires_apps() {
        assert_eq!(Config::validate_layout(&ids(&["battery", "clock-weather"])), Err(LayoutError::MissingApps));
        assert_eq!(Config::validate_layout(&ids(&["Apps", "tray"])), Err(LayoutError::MissingApps));
    }
    #[test]
    fn validate_layout_empty_is_error() {
        assert_eq!(Config::validate_layout(&[]), Err(LayoutError::Empty));
        assert_eq!(Config::validate_layout(&ids(&["no-such-widget", "toString"])), Err(LayoutError::Empty));
    }
    #[test]
    fn layout_missing_apps_gets_apps_inserted_keeping_removals() {
        // A hand-edited config: the dock keeps Start and the running apps (and the picker can save
        // edits, which must contain `apps`), and the widgets the user removed stay removed.
        // `apps` goes just after the last present id that precedes it in the default layout...
        assert_eq!(with_layout(&["battery", "clock-weather"]).effective_layout(), vec!["battery", "apps", "clock-weather"]);
        assert_eq!(
            with_layout(&["clock-weather", "battery", "x", "screen-time", "battery"]).effective_layout(),
            vec!["clock-weather", "battery", "apps", "screen-time"]
        );
        // ...else first.
        assert_eq!(with_layout(&["clock-weather", "tray"]).effective_layout(), vec!["apps", "clock-weather", "tray"]);
        // Only a layout with no known id at all gets the whole default.
        assert_eq!(with_layout(&["no-such-widget"]).effective_layout(), Config::default_layout());
    }
    #[test]
    fn load_config_without_version_migrates() {
        // Every file v1 saved says "version": 1; one without the key (hand-written) predates v2 too.
        let d = tempdir().unwrap();
        fs::write(d.path().join("config.json"), r#"{"layout":["apps","battery"]}"#).unwrap();
        let c = Config::load(d.path());
        assert_eq!(c.layout, vec!["apps", "battery", "tray"]);
        assert_eq!(c.version, 2);
        let saved = fs::read(d.path().join("config.json")).unwrap();
        assert_eq!(Config::load(d.path()), c, "migrated once");
        assert_eq!(fs::read(d.path().join("config.json")).unwrap(), saved);
        // A file with no fields at all migrates harmlessly: the default layout has the tray.
        fs::write(d.path().join("config.json"), "{}").unwrap();
        assert_eq!(Config::load(d.path()), Config::default());
    }
    #[test]
    fn load_v1_config_naming_no_known_widget_keeps_the_default_layout() {
        // v1 showed the default layout for it; the tray is already in v2's, so none is appended
        // (which would leave only the tray known, and apps + tray on the dock).
        let d = tempdir().unwrap();
        fs::write(d.path().join("config.json"), r#"{"version":1,"layout":["no-such-widget"]}"#).unwrap();
        let c = Config::load(d.path());
        assert_eq!(c.layout, vec!["no-such-widget"]);
        assert_eq!(c.version, 2);
        assert_eq!(c.effective_layout(), Config::default_layout());
    }
    #[test]
    fn removed_widget_stays_removed() {
        let d = tempdir().unwrap();
        let without: Vec<String> = Config::default_layout().into_iter().filter(|id| id != "battery").collect();
        with_layout(&without.iter().map(String::as_str).collect::<Vec<_>>()).save(d.path()).unwrap();
        let c = Config::load(d.path());
        assert_eq!(c.layout, without);
        assert!(!c.effective_layout().contains(&"battery".to_string()));
        // A v1 config without it keeps it out too: the migration adds only the tray.
        let v1 = serde_json::json!({ "version": 1, "layout": ["apps", "clock-weather"] });
        fs::write(d.path().join("config.json"), v1.to_string()).unwrap();
        assert_eq!(Config::load(d.path()).effective_layout(), vec!["apps", "clock-weather", "tray"]);
    }
    #[test]
    fn read_reports_missing_loaded_and_unreadable_without_side_effects() {
        let d = tempdir().unwrap();
        assert!(matches!(Config::read(d.path()), ConfigRead::Missing));
        Config::default().save(d.path()).unwrap();
        assert!(matches!(Config::read(d.path()), ConfigRead::Loaded(c) if c == Config::default()));
        fs::write(d.path().join("config.json"), "{nope").unwrap();
        assert!(matches!(Config::read(d.path()), ConfigRead::Unreadable(why) if why.starts_with("parse")));
        // Unlike load(): the bad file stays where it is.
        assert_eq!(fs::read_to_string(d.path().join("config.json")).unwrap(), "{nope");
        assert!(!d.path().join("config.json.bad").exists());
    }
}