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
#[ts(export)]
pub struct WeatherSettings {
    #[serde(default)]
    pub city: Option<City>,
    #[serde(default)]
    pub unit: Option<TempUnit>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct SavedTaskbar {
    pub was_autohide: bool,
    pub hidden_by_us: bool,
    pub clean_shutdown: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[ts(export)]
pub struct Config {
    pub version: u32,
    pub layout: Vec<String>,
    pub pinned: Vec<PinnedApp>,
    pub taskbar_mode: TaskbarMode,
    pub weather: WeatherSettings,
    pub launch_at_login: bool,
    pub saved_taskbar: Option<SavedTaskbar>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            version: 1,
            layout: Config::default_layout(),
            pinned: Vec::new(),
            taskbar_mode: TaskbarMode::default(),
            weather: WeatherSettings::default(),
            launch_at_login: false,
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

    /// Loads `config.json` from `dir`. Missing file -> defaults. Unparseable file ->
    /// defaults, with the bad file preserved as `config.json.bad`.
    pub fn load(dir: &Path) -> Config {
        let path = dir.join("config.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => return Config::default(),
        };
        match serde_json::from_str::<Config>(&text) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("config.json unreadable ({e}); using defaults");
                let _ = std::fs::rename(&path, dir.join("config.json.bad"));
                Config::default()
            }
        }
    }

    /// Atomic save: write `config.json.tmp`, then rename over `config.json`.
    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("config.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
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
        c.saved_taskbar = Some(SavedTaskbar { was_autohide: true, hidden_by_us: true, clean_shutdown: false });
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
}
