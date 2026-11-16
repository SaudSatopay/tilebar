use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use ts_rs::TS;

pub const APP_NAME: &str = "Tilebar";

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
}

impl Default for Config {
    fn default() -> Self {
        Config {
            version: 1,
            layout: Config::default_layout(),
            pinned: Vec::new(),
            pins_seeded: false,
            taskbar_mode: TaskbarMode::default(),
            weather: WeatherSettings::default(),
            launch_at_login: false,
            launch_at_login_initialized: false,
            saved_taskbar: None,
        }
    }
}

impl Config {
    pub fn default_layout() -> Vec<String> {
        ["battery", "now-playing", "audio-output", "quick-toggles", "day-progress", "apps", "screen-time", "claude-usage", "clock-weather"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// The layout the dock renders and services start from: the known widget ids of `layout`
    /// (the default layout's), in order, each once; the default layout when it names none.
    pub fn effective_layout(&self) -> Vec<String> {
        let known = Config::default_layout();
        let mut out: Vec<String> = Vec::new();
        for id in &self.layout {
            if known.contains(id) && !out.contains(id) {
                out.push(id.clone());
            }
        }
        if out.is_empty() {
            tracing::warn!("config.layout {:?} names no known widget; using the default layout", self.layout);
            return known;
        }
        out
    }

    /// Loads `config.json` from `dir`. A missing file gives defaults silently. Any
    /// other failure (unreadable or unparseable) is logged and the file is moved to
    /// `config.json.bad` so the next `save` can never destroy it; defaults are used.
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
        match Self::parse(&text) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("config.json invalid ({e}); using defaults");
                Self::set_aside(dir);
                Config::default()
            }
        }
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
            vec!["battery", "now-playing", "audio-output", "quick-toggles", "day-progress", "apps", "screen-time", "claude-usage", "clock-weather"]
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
        assert_eq!(c.layout, vec!["battery"]);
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