//! Quick Toggles tile data and controls: Wi-Fi and Bluetooth radios via WinRT
//! `Windows.Devices.Radios` (spec §5.5).
//!
//! Event-driven, no polling: `Radio.StateChanged` reports toggles from anywhere (Windows quick
//! settings, hardware switch, airplane mode), and a `DeviceWatcher` on the radio device selector
//! reports radios being added or removed (e.g. a USB Bluetooth dongle). The handlers only post a
//! message to one worker thread, which owns the `Radio` objects, re-reads and publishes.
//!
//! Access: `Radio::RequestAccessAsync` is called once at start. For a desktop app it is answered
//! without a prompt. If it is not `Allowed` (e.g. the radio privacy setting denies apps), no
//! radio can be controlled, so the service reports both radios absent and the tile hides.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};
use ts_rs::TS;
use windows::core::IInspectable;
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher};
use windows::Devices::Radios::{Radio, RadioAccessStatus, RadioKind as WinRadioKind, RadioState};
use windows::Foundation::TypedEventHandler;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use super::{Service, ServiceCtx};
use crate::emit::ChangeEmitter;

pub const EVENT: &str = "widget:quick-toggles";

/// The radios the tile controls (wire format `"wifi" | "bluetooth"`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum RadioKind {
    Wifi,
    Bluetooth,
}

/// Payload of `widget:quick-toggles`. `None` = no such radio on this PC (its pill is hidden).
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct RadiosState {
    pub wifi: Option<bool>,
    pub bluetooth: Option<bool>,
}

/// The tile state for the radios found. A kind with several radios reads as on if any is on;
/// every state other than `On` (off, disabled, unknown) reads as off.
pub fn radios_state(radios: &[(RadioKind, RadioState)]) -> RadiosState {
    let of = |kind: RadioKind| {
        let mut states = radios.iter().filter(|(k, _)| *k == kind).map(|(_, s)| *s == RadioState::On).peekable();
        states.peek()?;
        Some(states.any(|on| on))
    };
    RadiosState { wifi: of(RadioKind::Wifi), bluetooth: of(RadioKind::Bluetooth) }
}

fn kind_of(radio: &Radio) -> Option<RadioKind> {
    match radio.Kind().ok()? {
        WinRadioKind::WiFi => Some(RadioKind::Wifi),
        WinRadioKind::Bluetooth => Some(RadioKind::Bluetooth),
        _ => None,
    }
}

enum Msg {
    /// A radio's state changed: re-read and publish.
    Refresh,
    /// The set of radios changed: re-enumerate, re-subscribe, publish.
    Rescan,
    Set(RadioKind, bool),
    Stop,
}

struct Worker {
    tx: Sender<Msg>,
    thread: JoinHandle<()>,
}

/// The running radios thread; commands reach it through `send`.
static WORKER: Mutex<Option<Worker>> = Mutex::new(None);

fn send(msg: Msg) {
    if let Some(w) = WORKER.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
        let _ = w.tx.send(msg);
    }
}

/// Turns a radio on or off. The new state arrives through the usual `StateChanged` publish.
#[tauri::command]
pub fn set_radio(kind: RadioKind, on: bool) {
    send(Msg::Set(kind, on));
}

#[derive(Default)]
pub struct RadiosService;

impl Service for RadiosService {
    fn widget_id(&self) -> &'static str {
        "quick-toggles"
    }

    fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()> {
        let mut worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
        if worker.is_some() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        let emitter = ChangeEmitter::new(ctx.app, EVENT, ctx.snapshots);
        let handlers_tx = tx.clone();
        let thread = std::thread::Builder::new()
            .name("radios".into())
            .spawn(move || run(rx, handlers_tx, emitter))?;
        *worker = Some(Worker { tx, thread });
        Ok(())
    }

    fn stop(&self) {
        let worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(w) = worker {
            let _ = w.tx.send(Msg::Stop);
            let _ = w.thread.join();
        }
    }
}

const NO_RADIOS: RadiosState = RadiosState { wifi: None, bluetooth: None };

fn run(rx: Receiver<Msg>, tx: Sender<Msg>, emitter: ChangeEmitter<RadiosState>) {
    // SAFETY: plain COM initialization for this thread, balanced by `CoUninitialize` below.
    if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
        tracing::error!("radios: CoInitializeEx failed: {e}");
        emitter.emit(NO_RADIOS);
        return;
    }
    if let Err(e) = serve(&rx, &tx, &emitter) {
        tracing::error!("radios: Windows.Devices.Radios unavailable: {e}");
        emitter.emit(NO_RADIOS);
    }
    // SAFETY: every WinRT object `serve` created has been dropped by now.
    unsafe { CoUninitialize() };
}

fn serve(rx: &Receiver<Msg>, tx: &Sender<Msg>, emitter: &ChangeEmitter<RadiosState>) -> windows::core::Result<()> {
    let access = Radio::RequestAccessAsync()?.join()?;
    if access != RadioAccessStatus::Allowed {
        tracing::warn!("radios: access is {access:?}; hiding the toggles");
        emitter.emit(NO_RADIOS);
        return Ok(());
    }
    let _watcher = RadioWatcher::start(tx)?;
    let mut radios = Subscribed::new(tx.clone());
    radios.rescan();
    emitter.emit(radios.state());
    for msg in rx.iter() {
        match msg {
            Msg::Stop => break,
            Msg::Refresh => {}
            Msg::Rescan => radios.rescan(),
            Msg::Set(kind, on) => radios.set(kind, on),
        }
        emitter.emit(radios.state());
    }
    Ok(())
}

/// The radios found, each with our `StateChanged` subscription; dropping removes them.
struct Subscribed {
    tx: Sender<Msg>,
    radios: Vec<(RadioKind, Radio, i64)>,
}

impl Subscribed {
    fn new(tx: Sender<Msg>) -> Self {
        Subscribed { tx, radios: Vec::new() }
    }

    fn clear(&mut self) {
        for (_, radio, token) in self.radios.drain(..) {
            let _ = radio.RemoveStateChanged(token);
        }
    }

    /// Re-enumerates the radios. A failed enumeration keeps what was known.
    fn rescan(&mut self) {
        let found = match Radio::GetRadiosAsync().and_then(|op| op.join()) {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!("radios: enumerating failed: {e}");
                return;
            }
        };
        self.clear();
        for radio in &found {
            let Some(kind) = kind_of(&radio) else { continue };
            let tx = self.tx.clone();
            let handler = TypedEventHandler::<Radio, IInspectable>::new(move |_, _| {
                let _ = tx.send(Msg::Refresh);
                Ok(())
            });
            match radio.StateChanged(&handler) {
                Ok(token) => self.radios.push((kind, radio, token)),
                Err(e) => tracing::warn!("radios: subscribing to {kind:?} failed: {e}"),
            }
        }
    }

    fn state(&self) -> RadiosState {
        let states: Vec<_> = self
            .radios
            .iter()
            .filter_map(|(kind, radio, _)| Some((*kind, radio.State().ok()?)))
            .collect();
        radios_state(&states)
    }

    fn set(&self, kind: RadioKind, on: bool) {
        let target = if on { RadioState::On } else { RadioState::Off };
        for (_, radio, _) in self.radios.iter().filter(|(k, _, _)| *k == kind) {
            match radio.SetStateAsync(target).and_then(|op| op.join()) {
                Ok(RadioAccessStatus::Allowed) => {}
                Ok(denied) => tracing::warn!("radios: setting {kind:?} {target:?}: {denied:?}"),
                Err(e) => tracing::warn!("radios: setting {kind:?} {target:?} failed: {e}"),
            }
        }
    }
}

impl Drop for Subscribed {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Watches the radio devices so an added or removed adapter triggers a rescan.
struct RadioWatcher {
    watcher: DeviceWatcher,
    added: i64,
    removed: i64,
}

impl RadioWatcher {
    fn start(tx: &Sender<Msg>) -> windows::core::Result<Self> {
        let watcher = DeviceInformation::CreateWatcherAqsFilter(&Radio::GetDeviceSelector()?)?;
        let on_added = {
            let tx = tx.clone();
            TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(move |_, _| {
                let _ = tx.send(Msg::Rescan);
                Ok(())
            })
        };
        let on_removed = {
            let tx = tx.clone();
            TypedEventHandler::<DeviceWatcher, DeviceInformationUpdate>::new(move |_, _| {
                let _ = tx.send(Msg::Rescan);
                Ok(())
            })
        };
        let added = watcher.Added(&on_added)?;
        let removed = match watcher.Removed(&on_removed) {
            Ok(t) => t,
            Err(e) => {
                let _ = watcher.RemoveAdded(added);
                return Err(e);
            }
        };
        let this = RadioWatcher { watcher, added, removed };
        this.watcher.Start()?;
        Ok(this)
    }
}

impl Drop for RadioWatcher {
    fn drop(&mut self) {
        let _ = self.watcher.Stop();
        let _ = self.watcher.RemoveAdded(self.added);
        let _ = self.watcher.RemoveRemoved(self.removed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_and_off_radios_map_to_some() {
        assert_eq!(
            radios_state(&[(RadioKind::Wifi, RadioState::On), (RadioKind::Bluetooth, RadioState::Off)]),
            RadiosState { wifi: Some(true), bluetooth: Some(false) }
        );
    }

    #[test]
    fn no_radios_means_both_none() {
        assert_eq!(radios_state(&[]), RadiosState { wifi: None, bluetooth: None });
    }

    #[test]
    fn a_missing_kind_is_none() {
        assert_eq!(
            radios_state(&[(RadioKind::Bluetooth, RadioState::On)]),
            RadiosState { wifi: None, bluetooth: Some(true) }
        );
    }

    #[test]
    fn disabled_and_unknown_read_as_off() {
        assert_eq!(
            radios_state(&[(RadioKind::Wifi, RadioState::Disabled), (RadioKind::Bluetooth, RadioState::Unknown)]),
            RadiosState { wifi: Some(false), bluetooth: Some(false) }
        );
    }

    #[test]
    fn several_radios_of_a_kind_read_on_if_any_is_on() {
        assert_eq!(
            radios_state(&[(RadioKind::Bluetooth, RadioState::Off), (RadioKind::Bluetooth, RadioState::On)]),
            RadiosState { wifi: None, bluetooth: Some(true) }
        );
    }

    #[test]
    fn radio_kind_wire_format_is_snake_case() {
        assert_eq!(serde_json::to_string(&RadioKind::Wifi).unwrap(), "\"wifi\"");
        assert_eq!(serde_json::from_str::<RadioKind>("\"bluetooth\"").unwrap(), RadioKind::Bluetooth);
    }
}
