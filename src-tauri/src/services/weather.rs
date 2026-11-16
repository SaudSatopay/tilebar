//! Weather: current conditions from Open-Meteo (no API key). Hosts: `api.open-meteo.com`
//! (forecast) and `geocoding-api.open-meteo.com` (city search) only.
//!
//! Location order: configured city, then the Windows `Geolocator` (only when the user already
//! allows location for desktop apps: nothing here can raise a permission prompt), else
//! `NoLocation`.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};
use tauri::{Listener, Manager};
use ts_rs::TS;

use super::{Service, ServiceCtx};
use crate::config::{City, Config, TempUnit};
use crate::emit::ChangeEmitter;
use crate::shell::msgwindow::{self, ShellMsg};

const EVENT: &str = "widget:weather";
/// Time between refreshes while things work.
const REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// Waits after consecutive failures: 1 min, then 5 min, then 30 min (and 30 min from there on).
const BACKOFF: [Duration; 3] = [Duration::from_secs(60), Duration::from_secs(5 * 60), Duration::from_secs(30 * 60)];
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// `PBT_APMRESUMEAUTOMATIC`.
const PBT_APMRESUMEAUTOMATIC: u32 = 0x0012;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum WeatherStatus {
    Ok,
    NoLocation,
    Offline,
}

/// Payload of `widget:weather`. While `Offline` the last good `temp`/`code` are kept.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[ts(export)]
pub struct WeatherState {
    pub status: WeatherStatus,
    pub temp: Option<f32>,
    pub unit: TempUnit,
    /// WMO weather code.
    pub code: Option<u8>,
    pub is_day: bool,
}

impl WeatherState {
    fn empty(status: WeatherStatus, unit: TempUnit) -> Self {
        WeatherState { status, temp: None, unit, code: None, is_day: true }
    }
}

/// The unit the user's region defaults to; Settings shows it while none is chosen.
pub fn region_default_unit() -> TempUnit {
    default_unit(&platform::region())
}

/// Fahrenheit for the US, Liberia and Myanmar; Celsius everywhere else.
pub fn default_unit(locale_region: &str) -> TempUnit {
    match locale_region.to_ascii_uppercase().as_str() {
        "US" | "LR" | "MM" => TempUnit::F,
        _ => TempUnit::C,
    }
}

/// `(temperature, WMO code, is_day)` from an Open-Meteo `current=` forecast response.
pub fn parse_forecast(json: &str) -> anyhow::Result<(f32, u8, bool)> {
    #[derive(Deserialize)]
    struct Resp {
        current: Current,
    }
    #[derive(Deserialize)]
    struct Current {
        temperature_2m: f32,
        weather_code: u8,
        is_day: u8,
    }
    let r: Resp = serde_json::from_str(json).context("forecast response not understood")?;
    Ok((r.current.temperature_2m, r.current.weather_code, r.current.is_day != 0))
}

/// Cities from an Open-Meteo geocoding response ("Riyadh, Saudi Arabia"). No results is `[]`.
pub fn parse_cities(json: &str) -> anyhow::Result<Vec<City>> {
    #[derive(Deserialize)]
    struct Resp {
        #[serde(default)]
        results: Vec<Hit>,
    }
    #[derive(Deserialize)]
    struct Hit {
        name: String,
        latitude: f64,
        longitude: f64,
        country: Option<String>,
    }
    let r: Resp = serde_json::from_str(json).context("geocoding response not understood")?;
    Ok(r.results
        .into_iter()
        .map(|h| City {
            name: match h.country {
                Some(c) if !c.is_empty() => format!("{}, {c}", h.name),
                _ => h.name,
            },
            lat: h.latitude,
            lon: h.longitude,
        })
        .collect())
}

fn forecast_url(lat: f64, lon: f64, unit: TempUnit) -> String {
    let u = match unit {
        TempUnit::C => "celsius",
        TempUnit::F => "fahrenheit",
    };
    format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}&current=temperature_2m,weather_code,is_day&temperature_unit={u}"
    )
}

fn geocoding_url(q: &str) -> String {
    let mut enc = String::new();
    for b in q.trim().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => enc.push(b as char),
            _ => enc.push_str(&format!("%{b:02X}")),
        }
    }
    format!("https://geocoding-api.open-meteo.com/v1/search?name={enc}&count=5")
}

/// HTTP GET of a URL, injected so tests never touch the network.
pub trait Fetcher: Send + Sync {
    /// The response body of a 2xx answer; any failure is `Err(reason)`.
    fn get(&self, url: &str) -> Result<String, String>;
}

pub struct HttpFetcher;

impl Fetcher for HttpFetcher {
    fn get(&self, url: &str) -> Result<String, String> {
        let client = reqwest::blocking::Client::builder().timeout(HTTP_TIMEOUT).build().map_err(|e| e.to_string())?;
        let resp = client.get(url).send().map_err(|e| e.without_url().to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.text().map_err(|e| e.without_url().to_string())
    }
}

/// Where to ask about: the configured city first, else whatever `geolocate` finds, rounded to
/// 2 decimals (~1 km, plenty for the weather) so the device's precise position never leaves
/// the PC.
pub fn resolve_location(city: Option<&City>, geolocate: impl FnOnce() -> Option<(f64, f64)>) -> Option<(f64, f64)> {
    let coarse = |v: f64| (v * 100.0).round() / 100.0;
    city.map(|c| (c.lat, c.lon)).or_else(|| geolocate().map(|(lat, lon)| (coarse(lat), coarse(lon))))
}

/// Backoff bookkeeping plus the state machine for one refresh.
#[derive(Default)]
pub struct Refresher {
    failures: usize,
}

impl Refresher {
    /// One refresh: the state to publish and how long to wait before the next one.
    /// `prev` supplies the last good values to keep while offline.
    pub fn refresh(
        &mut self,
        location: Option<(f64, f64)>,
        unit: TempUnit,
        fetcher: &dyn Fetcher,
        prev: &WeatherState,
    ) -> (WeatherState, Duration) {
        let Some((lat, lon)) = location else {
            self.failures = 0;
            return (WeatherState::empty(WeatherStatus::NoLocation, unit), REFRESH_INTERVAL);
        };
        let result = fetcher
            .get(&forecast_url(lat, lon, unit))
            .map_err(|e| anyhow!(e))
            .and_then(|body| parse_forecast(&body));
        match result {
            Ok((temp, code, is_day)) => {
                self.failures = 0;
                (
                    WeatherState { status: WeatherStatus::Ok, temp: Some(temp), unit, code: Some(code), is_day },
                    REFRESH_INTERVAL,
                )
            }
            Err(e) => {
                tracing::warn!("weather refresh failed: {e:#}");
                let wait = BACKOFF[self.failures.min(BACKOFF.len() - 1)];
                self.failures += 1;
                // Last values only count if they are in the unit now asked for.
                let keep = prev.unit == unit;
                let state = WeatherState {
                    status: WeatherStatus::Offline,
                    temp: if keep { prev.temp } else { None },
                    unit,
                    code: if keep { prev.code } else { None },
                    is_day: prev.is_day,
                };
                (state, wait)
            }
        }
    }
}

/// Cities matching `q` (at most 5), via the injected fetcher.
pub fn search_city_with(fetcher: &dyn Fetcher, q: &str) -> anyhow::Result<Vec<City>> {
    if q.trim().is_empty() {
        return Ok(Vec::new());
    }
    let body = fetcher.get(&geocoding_url(q)).map_err(|e| anyhow!("city search failed: {e}"))?;
    parse_cities(&body)
}

/// City search for Settings. Blocking HTTP, so it runs off the main thread (async command).
#[tauri::command]
pub async fn search_city(q: String) -> Result<Vec<City>, String> {
    tauri::async_runtime::spawn_blocking(move || search_city_with(&HttpFetcher, &q))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

// `Stop` is only sent from `Service::stop`, which nothing calls yet (no shutdown path exists).
#[allow(dead_code)]
enum Msg {
    /// Refresh even if not due (sleep resume). Held until it can run (not while paused).
    Refresh,
    /// Something may have changed (settings, unpause): re-check; refreshes only if due or the
    /// inputs differ.
    Wake,
    Stop,
}

#[derive(Default)]
pub struct WeatherService {
    tx: Mutex<Option<Sender<Msg>>>,
}

impl WeatherService {
    /// Asks the loop to re-check now. Settings calls this after updating the managed config;
    /// the loop only goes to the network if the city or unit really changed.
    pub fn notify(&self) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = tx.send(Msg::Wake);
        }
    }
}

impl Service for WeatherService {
    // The weather lives on the date/time tile, so it runs whenever that tile does.
    fn widget_id(&self) -> &'static str {
        "clock-weather"
    }

    fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel();
        // Wake for sleep resume. The forwarder ends when the loop's receiver is gone.
        let power = msgwindow::subscribe();
        let fwd = tx.clone();
        std::thread::Builder::new().name("weather-power".into()).spawn(move || {
            while let Ok(m) = power.recv() {
                if matches!(m, ShellMsg::Power(PBT_APMRESUMEAUTOMATIC)) && fwd.send(Msg::Refresh).is_err() {
                    return;
                }
            }
        })?;
        // The fullscreen watcher emits "dock:state" right after it flips `paused`, so a refresh
        // that came due (or a change made) while paused runs as soon as the dock is back.
        let wake = tx.clone();
        ctx.app.listen("dock:state", move |_| {
            let _ = wake.send(Msg::Wake);
        });
        std::thread::Builder::new().name("weather".into()).spawn(move || run_loop(ctx, rx))?;
        *self.tx.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
        Ok(())
    }

    fn stop(&self) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = tx.send(Msg::Stop);
        }
    }
}

/// The inputs that decide what to ask: a change here refreshes at once.
#[derive(PartialEq, Clone)]
struct Inputs {
    city: Option<City>,
    unit: TempUnit,
}

fn current_inputs(ctx: &ServiceCtx, region_unit: TempUnit) -> Inputs {
    let cfg = ctx.app.state::<Mutex<Config>>();
    let cfg = cfg.lock().unwrap_or_else(PoisonError::into_inner);
    Inputs { city: cfg.weather.city.clone(), unit: cfg.weather.unit.unwrap_or(region_unit) }
}

/// Whether a refresh runs now. Nothing at all runs while paused (no geolocation, no HTTP);
/// otherwise a forced one, a changed input or a due timer does.
fn should_refresh(paused: bool, forced: bool, changed: bool, due: bool) -> bool {
    !paused && (forced || changed || due)
}

fn run_loop(ctx: ServiceCtx, rx: Receiver<Msg>) {
    platform::init_thread();
    let region_unit = default_unit(&platform::region());
    let emitter = ChangeEmitter::new(ctx.app.clone(), EVENT, ctx.snapshots.clone());
    let mut state = WeatherState::empty(WeatherStatus::NoLocation, region_unit);
    let mut refresher = Refresher::default();
    // Set only when a refresh ran, so a change made while paused still counts as one later.
    let mut last_inputs: Option<Inputs> = None;
    let mut due = Instant::now();
    let mut forced = false;
    loop {
        let paused = ctx.paused.load(Ordering::Acquire);
        if !paused {
            let inputs = current_inputs(&ctx, region_unit);
            let changed = last_inputs.as_ref() != Some(&inputs);
            if should_refresh(paused, forced, changed, Instant::now() >= due) {
                let location = resolve_location(inputs.city.as_ref(), platform::geolocate);
                let (next, wait) = refresher.refresh(location, inputs.unit, &HttpFetcher, &state);
                state = next;
                emitter.emit(state.clone());
                last_inputs = Some(inputs);
                due = Instant::now() + wait;
                forced = false;
            }
        }
        // Paused: nothing is due, so block until a message (unpause, settings, resume).
        let msg = if paused {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(due.saturating_duration_since(Instant::now()))
        };
        match msg {
            Ok(Msg::Refresh) => forced = true,
            Ok(Msg::Wake) | Err(RecvTimeoutError::Timeout) => {}
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(windows)]
mod platform {
    use windows::Devices::Geolocation::Geolocator;
    use windows::Foundation::TimeSpan;
    use windows::Win32::Globalization::GetUserDefaultLocaleName;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    pub fn init_thread() {
        // Needed for the WinRT calls below; failure only means geolocation stays unavailable.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    }

    /// Region of the user's locale: "en-US" gives "US".
    pub fn region() -> String {
        let mut buf = [0u16; 85];
        let n = unsafe { GetUserDefaultLocaleName(&mut buf) };
        if n <= 0 {
            return String::new();
        }
        let name = String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1)]);
        name.rsplit('-').next().filter(|r| r.len() == 2).unwrap_or("").to_string()
    }

    /// The device position, only if Windows already lets desktop apps read it. For unpackaged
    /// apps `GetGeoposition...` never prompts: when access is off it just fails.
    pub fn geolocate() -> Option<(f64, f64)> {
        let secs = |s: i64| TimeSpan { Duration: s * 10_000_000 };
        let g = Geolocator::new().ok()?;
        let pos = g.GetGeopositionAsyncWithAgeAndTimeout(secs(3600), secs(10)).ok()?.join().ok()?;
        let p = pos.Coordinate().ok()?.Point().ok()?.Position().ok()?;
        Some((p.Latitude, p.Longitude))
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn init_thread() {}
    pub fn region() -> String {
        String::new()
    }
    pub fn geolocate() -> Option<(f64, f64)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Saved Open-Meteo response (the usual metadata plus the `current` block).
    const FORECAST: &str = r#"{
        "latitude": 24.6875, "longitude": 46.6875, "generationtime_ms": 0.05,
        "utc_offset_seconds": 0, "timezone": "GMT", "timezone_abbreviation": "GMT", "elevation": 612.0,
        "current_units": {"time": "iso8601", "interval": "seconds", "temperature_2m": "°C", "weather_code": "wmo code", "is_day": ""},
        "current": {"time": "2026-10-11T20:15", "interval": 900, "temperature_2m": 18.0, "weather_code": 2, "is_day": 1}
    }"#;

    const GEOCODING: &str = r#"{"results":[
        {"id":108410,"name":"Riyadh","latitude":24.68773,"longitude":46.72185,"country":"Saudi Arabia","admin1":"Riyadh"},
        {"id":1,"name":"Nowhere","latitude":1.5,"longitude":2.5}
    ],"generationtime_ms":0.9}"#;

    struct Script(Mutex<Vec<Result<String, String>>>);
    impl Script {
        fn new(mut steps: Vec<Result<String, String>>) -> Self {
            steps.reverse();
            Script(Mutex::new(steps))
        }
    }
    impl Fetcher for Script {
        fn get(&self, _url: &str) -> Result<String, String> {
            self.0.lock().unwrap().pop().expect("unexpected extra request")
        }
    }

    fn fail() -> Result<String, String> {
        Err("connection refused".into())
    }
    fn good() -> Result<String, String> {
        Ok(FORECAST.into())
    }
    fn blank() -> WeatherState {
        WeatherState::empty(WeatherStatus::NoLocation, TempUnit::C)
    }
    const HERE: Option<(f64, f64)> = Some((24.7, 46.7));

    #[test]
    fn parses_the_saved_forecast() {
        assert_eq!(parse_forecast(FORECAST).unwrap(), (18.0, 2, true));
    }

    #[test]
    fn night_is_not_day() {
        let j = FORECAST.replace(r#""is_day": 1}"#, r#""is_day": 0}"#);
        assert!(!parse_forecast(&j).unwrap().2);
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert!(parse_forecast("not json").is_err());
        assert!(parse_forecast(r#"{"current":{"temperature_2m":1.0}}"#).is_err());
        assert!(parse_forecast("{}").is_err());
    }

    #[test]
    fn default_unit_by_region() {
        assert_eq!(default_unit("US"), TempUnit::F);
        assert_eq!(default_unit("LR"), TempUnit::F);
        assert_eq!(default_unit("MM"), TempUnit::F);
        assert_eq!(default_unit("SA"), TempUnit::C);
        assert_eq!(default_unit(""), TempUnit::C);
    }

    #[test]
    fn offline_then_recovers() {
        let f = Script::new(vec![fail(), fail(), fail(), fail(), good()]);
        let mut r = Refresher::default();
        let mut prev = blank();
        let mut waits = Vec::new();
        let mut statuses = Vec::new();
        for _ in 0..5 {
            let (s, w) = r.refresh(HERE, TempUnit::C, &f, &prev);
            statuses.push(s.status);
            waits.push(w);
            prev = s;
        }
        use WeatherStatus::*;
        assert_eq!(statuses, vec![Offline, Offline, Offline, Offline, Ok]);
        let m = |n: u64| Duration::from_secs(60 * n);
        assert_eq!(waits, vec![m(1), m(5), m(30), m(30), m(30)]);
        assert_eq!((prev.temp, prev.code, prev.is_day), (Some(18.0), Some(2), true));
    }

    #[test]
    fn backoff_restarts_after_a_success() {
        let f = Script::new(vec![fail(), good(), fail()]);
        let mut r = Refresher::default();
        let p = blank();
        assert_eq!(r.refresh(HERE, TempUnit::C, &f, &p).1, Duration::from_secs(60));
        r.refresh(HERE, TempUnit::C, &f, &p);
        assert_eq!(r.refresh(HERE, TempUnit::C, &f, &p).1, Duration::from_secs(60));
    }

    #[test]
    fn offline_keeps_the_last_good_values() {
        let f = Script::new(vec![good(), fail()]);
        let mut r = Refresher::default();
        let (ok, _) = r.refresh(HERE, TempUnit::C, &f, &blank());
        let (off, _) = r.refresh(HERE, TempUnit::C, &f, &ok);
        assert_eq!(off, WeatherState { status: WeatherStatus::Offline, ..ok });
    }

    #[test]
    fn offline_drops_values_in_another_unit() {
        let f = Script::new(vec![good(), fail()]);
        let mut r = Refresher::default();
        let (ok, _) = r.refresh(HERE, TempUnit::C, &f, &blank());
        let (off, _) = r.refresh(HERE, TempUnit::F, &f, &ok);
        assert_eq!((off.temp, off.code, off.unit), (None, None, TempUnit::F));
    }

    #[test]
    fn unparseable_body_counts_as_a_failure() {
        let f = Script::new(vec![Ok("{}".into())]);
        let (s, w) = Refresher::default().refresh(HERE, TempUnit::C, &f, &blank());
        assert_eq!((s.status, w), (WeatherStatus::Offline, Duration::from_secs(60)));
    }

    #[test]
    fn no_location_makes_no_request() {
        let f = Script::new(vec![]);
        let (s, w) = Refresher::default().refresh(None, TempUnit::F, &f, &blank());
        assert_eq!(s, WeatherState::empty(WeatherStatus::NoLocation, TempUnit::F));
        assert_eq!(w, REFRESH_INTERVAL);
    }

    #[test]
    fn configured_city_beats_geolocation_which_beats_nothing() {
        let city = City { name: "Riyadh".into(), lat: 1.0, lon: 2.0 };
        let never = || -> Option<(f64, f64)> { panic!("geolocator must not be asked") };
        assert_eq!(resolve_location(Some(&city), never), Some((1.0, 2.0)));
        assert_eq!(resolve_location(None, || Some((3.0, 4.0))), Some((3.0, 4.0)));
        assert_eq!(resolve_location(None, || None), None);
    }

    // Final review P1: the device position leaves the PC only to ~1 km.
    #[test]
    fn geolocated_coordinates_are_rounded_to_two_decimals() {
        assert_eq!(resolve_location(None, || Some((24.687731, 46.721852))), Some((24.69, 46.72)));
        assert_eq!(resolve_location(None, || Some((-33.868820, -151.209296))), Some((-33.87, -151.21)));
        let url = forecast_url(24.69, 46.72, TempUnit::C);
        assert!(url.contains("latitude=24.69&longitude=46.72&"), "{url}");
        // A chosen city is a public place: used as given.
        let city = City { name: "Riyadh".into(), lat: 24.68773, lon: 46.72185 };
        assert_eq!(resolve_location(Some(&city), || None), Some((24.68773, 46.72185)));
    }

    #[test]
    fn urls_use_the_two_open_meteo_hosts() {
        let u = forecast_url(24.5, -46.25, TempUnit::F);
        assert_eq!(
            u,
            "https://api.open-meteo.com/v1/forecast?latitude=24.5&longitude=-46.25&current=temperature_2m,weather_code,is_day&temperature_unit=fahrenheit"
        );
        assert!(forecast_url(0.0, 0.0, TempUnit::C).ends_with("temperature_unit=celsius"));
        assert_eq!(
            geocoding_url(" São Paulo "),
            "https://geocoding-api.open-meteo.com/v1/search?name=S%C3%A3o%20Paulo&count=5"
        );
    }

    #[test]
    fn parses_cities_with_country() {
        let c = parse_cities(GEOCODING).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0], City { name: "Riyadh, Saudi Arabia".into(), lat: 24.68773, lon: 46.72185 });
        assert_eq!(c[1].name, "Nowhere");
        assert_eq!(parse_cities(r#"{"generationtime_ms":0.1}"#).unwrap(), vec![]);
        assert!(parse_cities("nope").is_err());
    }

    #[test]
    fn search_city_uses_the_fetcher_and_skips_blank_queries() {
        let f = Script::new(vec![Ok(GEOCODING.into()), fail()]);
        assert_eq!(search_city_with(&f, "riy").unwrap().len(), 2);
        assert!(search_city_with(&f, "   ").unwrap().is_empty());
        assert!(search_city_with(&f, "x").is_err());
    }

    #[test]
    fn refresh_decision() {
        // Paused blocks everything, however much is pending.
        assert!(!should_refresh(true, true, true, true));
        assert!(!should_refresh(true, false, true, false));
        assert!(!should_refresh(true, true, false, false));
        // Unpaused: any one reason is enough, none is not.
        assert!(should_refresh(false, true, false, false));
        assert!(should_refresh(false, false, true, false));
        assert!(should_refresh(false, false, false, true));
        assert!(!should_refresh(false, false, false, false));
    }

    #[test]
    fn payload_wire_format() {
        let j = serde_json::to_value(WeatherState {
            status: WeatherStatus::NoLocation,
            temp: Some(18.0),
            unit: TempUnit::C,
            code: Some(2),
            is_day: true,
        })
        .unwrap();
        assert_eq!(j["status"], "no_location");
        assert_eq!(j["unit"], "c");
        assert_eq!(j["is_day"], true);
        assert_eq!(serde_json::to_value(WeatherStatus::Offline).unwrap(), "offline");
    }
}
