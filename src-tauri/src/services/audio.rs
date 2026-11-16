//! Audio Output tile data and controls: Core Audio default render endpoint (spec §5.5).
//!
//! All COM objects live on one dedicated MTA thread. The OS callbacks (volume/mute changes on
//! the endpoint, default-device changes) only post a message to that thread, which re-reads and
//! publishes; the tile's commands post messages the same way. No polling.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;

use serde::Serialize;
use ts_rs::TS;
use windows::core::{implement, HRESULT, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::{PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName};
use windows::Win32::Foundation::{ERROR_NOT_FOUND, PROPERTYKEY};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    eConsole, eRender, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};

use super::{Service, ServiceCtx};
use crate::emit::ChangeEmitter;

pub const EVENT: &str = "widget:audio-output";

/// Shown when Windows has no output device at all.
const NO_DEVICE_NAME: &str = "No output device";
/// Shown when the device has neither a readable description nor a friendly name.
const UNNAMED_DEVICE: &str = "Audio output";

/// Payload of `widget:audio-output`.
#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[ts(export)]
pub struct AudioState {
    pub device_name: String,
    /// Master volume scalar, 0..=1.
    pub volume: f32,
    pub muted: bool,
}

impl AudioState {
    fn no_device() -> Self {
        AudioState { device_name: NO_DEVICE_NAME.into(), volume: 0.0, muted: true }
    }
}

/// A volume scalar limited to 0..=1 (NaN → 0).
pub fn clamp_volume(level: f32) -> f32 {
    if level.is_nan() { 0.0 } else { level.clamp(0.0, 1.0) }
}

/// The tile's device name: the endpoint description ("Speakers", as in the reference), else
/// its friendly name ("Speakers (Realtek(R) Audio)"), else a generic label. Blank counts as missing.
fn device_label(desc: Option<&str>, friendly: Option<&str>) -> String {
    fn usable(name: Option<&str>) -> Option<&str> {
        name.map(str::trim).filter(|n| !n.is_empty())
    }
    usable(desc).or(usable(friendly)).unwrap_or(UNNAMED_DEVICE).to_string()
}

/// What a volume change writes to the endpoint: the clamped level, and whether to unmute
/// (changing the volume while muted unmutes, as the Windows flyout and volume keys do).
#[derive(Debug, PartialEq)]
struct VolumeWrite {
    level: f32,
    unmute: bool,
}

fn volume_write(target: f32, muted: bool) -> VolumeWrite {
    VolumeWrite { level: clamp_volume(target), unmute: muted }
}

/// `current + delta`, snapped to a whole percent (as the Windows flyout does) and clamped.
pub fn nudged(current: f32, delta: f32) -> f32 {
    clamp_volume(((current + delta) * 100.0).round() / 100.0)
}

enum Msg {
    /// Re-read and publish the current endpoint's state.
    Refresh,
    /// The default device (or its name) changed: drop the endpoint and bind the new default.
    Rebind,
    SetVolume(f32),
    Nudge(f32),
    ToggleMute,
    Stop,
}

struct Worker {
    tx: Sender<Msg>,
    thread: JoinHandle<()>,
}

/// The running audio thread; commands reach it through `send`.
static WORKER: Mutex<Option<Worker>> = Mutex::new(None);

fn send(msg: Msg) {
    if let Some(w) = WORKER.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
        let _ = w.tx.send(msg);
    }
}

/// Sets the default output's volume (clamped to 0..=1).
#[tauri::command]
pub fn set_volume(level: f32) {
    send(Msg::SetVolume(clamp_volume(level)));
}

/// Mutes or unmutes the default output.
#[tauri::command]
pub fn toggle_mute() {
    send(Msg::ToggleMute);
}

/// Changes the default output's volume by `delta` (e.g. ±0.02 per wheel notch).
#[tauri::command]
pub fn nudge_volume(delta: f32) {
    if delta.is_finite() {
        send(Msg::Nudge(delta));
    }
}

#[derive(Default)]
pub struct AudioService;

impl Service for AudioService {
    fn widget_id(&self) -> &'static str {
        "audio-output"
    }

    fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()> {
        let mut worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
        if worker.is_some() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        let emitter = ChangeEmitter::new(ctx.app, EVENT, ctx.snapshots);
        let callbacks_tx = tx.clone();
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || run(rx, callbacks_tx, emitter))?;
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

/// The audio thread: joins the MTA, serves messages until `Stop`, then leaves it.
fn run(rx: Receiver<Msg>, tx: Sender<Msg>, emitter: ChangeEmitter<AudioState>) {
    // SAFETY: plain COM initialization for this thread, balanced by `CoUninitialize` below.
    if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
        tracing::error!("audio: CoInitializeEx failed: {e}");
        emitter.emit(AudioState::no_device());
        return;
    }
    if let Err(e) = serve(&rx, &tx, &emitter) {
        tracing::error!("audio: Core Audio unavailable: {e}");
        emitter.emit(AudioState::no_device());
    }
    // SAFETY: every COM object `serve` created has been dropped by now.
    unsafe { CoUninitialize() };
}

fn serve(rx: &Receiver<Msg>, tx: &Sender<Msg>, emitter: &ChangeEmitter<AudioState>) -> windows::core::Result<()> {
    // SAFETY: COM is initialized on this thread (`run`); the objects never leave it.
    let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let devices: IMMNotificationClient = DeviceEvents { tx: tx.clone() }.into();
    unsafe { enumerator.RegisterEndpointNotificationCallback(&devices)? };
    let volume_events: IAudioEndpointVolumeCallback = VolumeEvents { tx: tx.clone() }.into();

    let mut endpoint = Endpoint::bind_default(&enumerator, &volume_events);
    publish(emitter, endpoint.as_ref());
    for msg in rx.iter() {
        match msg {
            Msg::Stop => break,
            Msg::Refresh => {}
            Msg::Rebind => {
                // Unregister from the old endpoint before binding the new one.
                drop(endpoint.take());
                endpoint = Endpoint::bind_default(&enumerator, &volume_events);
            }
            Msg::SetVolume(level) => {
                if let Some(ep) = &endpoint {
                    ep.set_volume(level);
                }
            }
            Msg::Nudge(delta) => {
                if let Some(ep) = &endpoint {
                    if let Ok(current) = ep.volume() {
                        ep.set_volume(nudged(current, delta));
                    }
                }
            }
            Msg::ToggleMute => {
                if let Some(ep) = &endpoint {
                    ep.toggle_mute();
                }
            }
        }
        publish(emitter, endpoint.as_ref());
    }
    drop(endpoint);
    let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&devices) };
    Ok(())
}

/// Publishes the endpoint's state; a failed read (device going away) publishes nothing, since
/// the device change that follows triggers a rebind.
fn publish(emitter: &ChangeEmitter<AudioState>, endpoint: Option<&Endpoint>) {
    match endpoint {
        None => emitter.emit(AudioState::no_device()),
        Some(ep) => match ep.state() {
            Ok(state) => emitter.emit(state),
            Err(e) => tracing::debug!("audio: endpoint read failed: {e}"),
        },
    }
}

/// The bound default render endpoint, with our volume callback registered on it.
struct Endpoint {
    name: String,
    volume: IAudioEndpointVolume,
    callback: IAudioEndpointVolumeCallback,
}

impl Endpoint {
    /// Binds the default render endpoint; `None` when Windows has no output device.
    fn bind_default(enumerator: &IMMDeviceEnumerator, callback: &IAudioEndpointVolumeCallback) -> Option<Endpoint> {
        let bind = || -> windows::core::Result<Endpoint> {
            // SAFETY: called on the audio thread, inside its COM apartment.
            unsafe {
                let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
                volume.RegisterControlChangeNotify(callback)?;
                Ok(Endpoint { name: device_name(&device), volume, callback: callback.clone() })
            }
        };
        match bind() {
            Ok(ep) => {
                tracing::info!("audio: bound default output \"{}\"", ep.name);
                Some(ep)
            }
            Err(e) if e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => {
                tracing::info!("audio: no output device");
                None
            }
            Err(e) => {
                tracing::warn!("audio: binding the default output failed: {e}");
                None
            }
        }
    }

    fn volume(&self) -> windows::core::Result<f32> {
        // SAFETY: audio thread, COM initialized.
        unsafe { self.volume.GetMasterVolumeLevelScalar() }
    }

    fn state(&self) -> windows::core::Result<AudioState> {
        // SAFETY: audio thread, COM initialized.
        let muted = unsafe { self.volume.GetMute()? }.as_bool();
        Ok(AudioState { device_name: self.name.clone(), volume: clamp_volume(self.volume()?), muted })
    }

    /// Sets the volume, then unmutes if it was muted (`volume_write`). An unreadable mute state
    /// is treated as unmuted, so the volume still changes.
    fn set_volume(&self, level: f32) {
        // SAFETY: audio thread, COM initialized; a null event context is allowed.
        unsafe {
            let muted = self.volume.GetMute().map(|m| m.as_bool()).unwrap_or(false);
            let write = volume_write(level, muted);
            // Level first, then unmute: never a moment of sound at the old (maybe loud) level.
            if let Err(e) = self.volume.SetMasterVolumeLevelScalar(write.level, std::ptr::null()) {
                tracing::warn!("audio: set volume failed: {e}");
            }
            if write.unmute {
                if let Err(e) = self.volume.SetMute(false, std::ptr::null()) {
                    tracing::warn!("audio: unmute failed: {e}");
                }
            }
        }
    }

    fn toggle_mute(&self) {
        // SAFETY: audio thread, COM initialized; a null event context is allowed.
        let result = unsafe {
            self.volume
                .GetMute()
                .and_then(|m| self.volume.SetMute(!m.as_bool(), std::ptr::null()))
        };
        if let Err(e) = result {
            tracing::warn!("audio: toggle mute failed: {e}");
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // SAFETY: audio thread, COM initialized; unregisters the callback registered in `bind_default`.
        let _ = unsafe { self.volume.UnregisterControlChangeNotify(&self.callback) };
    }
}

/// The device's display name (`device_label`): `PKEY_Device_DeviceDesc` ("Speakers"), falling
/// back to `PKEY_Device_FriendlyName` ("Speakers (Realtek(R) Audio)").
fn device_name(device: &IMMDevice) -> String {
    // SAFETY: audio thread, COM initialized; each PROPVARIANT clears itself on drop.
    let store = match unsafe { device.OpenPropertyStore(STGM_READ) } {
        Ok(store) => store,
        Err(e) => {
            tracing::warn!("audio: opening the device properties failed: {e}");
            return device_label(None, None);
        }
    };
    let read = |key: &PROPERTYKEY, what: &str| match unsafe { store.GetValue(key) } {
        // A missing property reads as VT_EMPTY, i.e. "".
        Ok(value) => Some(value.to_string()),
        Err(e) => {
            tracing::debug!("audio: reading the device {what} failed: {e}");
            None
        }
    };
    let desc = read(&PKEY_Device_DeviceDesc, "description");
    let friendly = read(&PKEY_Device_FriendlyName, "friendly name");
    device_label(desc.as_deref(), friendly.as_deref())
}

/// Volume/mute changes on the bound endpoint (from any source: keys, flyout, other apps).
/// Runs on a Core Audio thread: only posts a message.
#[implement(IAudioEndpointVolumeCallback)]
struct VolumeEvents {
    tx: Sender<Msg>,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeEvents_Impl {
    fn OnNotify(&self, _data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        let _ = self.tx.send(Msg::Refresh);
        Ok(())
    }
}

/// Device notifications. Runs on a Core Audio thread: only posts a message, and must not
/// (un)register callbacks from here.
#[implement(IMMNotificationClient)]
struct DeviceEvents {
    tx: Sender<Msg>,
}

impl IMMNotificationClient_Impl for DeviceEvents_Impl {
    fn OnDeviceStateChanged(&self, _id: &PCWSTR, _state: DEVICE_STATE) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _id: &PCWSTR) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            let _ = self.tx.send(Msg::Rebind);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _id: &PCWSTR, key: &PROPERTYKEY) -> windows::core::Result<()> {
        // A renamed device: rebinding re-reads the name (rare, and cheap).
        if *key == PKEY_Device_DeviceDesc || *key == PKEY_Device_FriendlyName {
            let _ = self.tx.send(Msg::Rebind);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_volume_limits_to_0_1() {
        assert_eq!(clamp_volume(1.3), 1.0);
        assert_eq!(clamp_volume(-0.2), 0.0);
        assert_eq!(clamp_volume(0.42), 0.42);
        assert_eq!(clamp_volume(f32::NAN), 0.0);
    }

    #[test]
    fn nudge_snaps_to_whole_percent() {
        // The endpoint reports e.g. 0.0799 for 8%; two wheel notches up land on 10%, not 9.99%.
        assert_eq!(nudged(0.0799, 0.02), 0.10);
        assert_eq!(nudged(0.5, -0.02), 0.48);
    }

    #[test]
    fn nudge_stays_within_0_1() {
        assert_eq!(nudged(0.99, 0.02), 1.0);
        assert_eq!(nudged(0.01, -0.02), 0.0);
    }

    #[test]
    fn device_label_prefers_the_short_description() {
        assert_eq!(device_label(Some("Speakers"), Some("Speakers (Realtek(R) Audio)")), "Speakers");
        assert_eq!(device_label(Some(" Headphones "), None), "Headphones");
    }

    #[test]
    fn device_label_falls_back_to_the_friendly_name() {
        assert_eq!(device_label(None, Some("Speakers (Realtek(R) Audio)")), "Speakers (Realtek(R) Audio)");
        assert_eq!(device_label(Some("  "), Some("LG HDR 4K (NVIDIA)")), "LG HDR 4K (NVIDIA)");
    }

    #[test]
    fn device_label_without_either_name_is_generic() {
        assert_eq!(device_label(None, None), UNNAMED_DEVICE);
        assert_eq!(device_label(Some(""), Some(" ")), UNNAMED_DEVICE);
    }

    #[test]
    fn changing_the_volume_while_muted_unmutes() {
        assert_eq!(volume_write(0.3, true), VolumeWrite { level: 0.3, unmute: true });
        assert_eq!(volume_write(0.3, false), VolumeWrite { level: 0.3, unmute: false });
    }

    #[test]
    fn volume_write_clamps_the_level() {
        assert_eq!(volume_write(1.4, false).level, 1.0);
        assert_eq!(volume_write(-0.1, true), VolumeWrite { level: 0.0, unmute: true });
    }

    #[test]
    fn no_device_state_reads_as_muted_at_zero() {
        let s = AudioState::no_device();
        assert_eq!((s.volume, s.muted), (0.0, true));
        assert_eq!(s.device_name, NO_DEVICE_NAME);
    }
}
