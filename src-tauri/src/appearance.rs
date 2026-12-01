//! The dock's appearance (v2 spec §5.0): edge, size, shape, style and clock, published as one
//! event, `dock:appearance`, with a snapshot. Every window mirrors it onto its root
//! (`src/lib/appearance.ts`), and Rust code that reacts to it (placement, glass, previews)
//! [`subscribe`]s. A change re-renders and re-places; nothing restarts.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock, PoisonError};

use serde::Serialize;
use tauri::{AppHandle, Manager};
use ts_rs::TS;

use crate::config::{Config, DockEdge, DockShape, DockSize, DockStyle};
use crate::emit::{ChangeEmitter, SnapshotStore};
use crate::shell::locale;

pub const EVENT: &str = "dock:appearance";

#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[ts(export)]
pub struct Appearance {
    pub edge: DockEdge,
    pub size: DockSize,
    pub shape: DockShape,
    pub style: DockStyle,
    /// The clock's hour cycle: the config's choice, else Windows' short-time format.
    pub clock_24h: bool,
    /// The dock's scale for `size`: S 0.867, M 1, L 1.167 (52 / 60 / 70 DIP tall).
    pub size_factor: f64,
}

/// [`Appearance::size_factor`] for `size`.
pub fn size_factor(size: DockSize) -> f64 {
    match size {
        DockSize::S => 0.867,
        DockSize::M => 1.0,
        DockSize::L => 1.167,
    }
}

/// The appearance `cfg` asks for; `system_24h` is Windows' clock format, used when the config
/// doesn't force one.
pub fn appearance_of(cfg: &Config, system_24h: bool) -> Appearance {
    Appearance {
        edge: cfg.edge,
        size: cfg.size,
        shape: cfg.shape,
        style: cfg.style,
        clock_24h: cfg.clock_24h.unwrap_or(system_24h),
        size_factor: size_factor(cfg.size),
    }
}

/// Created by the first [`publish`]. Its lock also serializes publishes, so the windows and the
/// subscribers see the changes in the same order.
static EMITTER: OnceLock<Mutex<ChangeEmitter<Appearance>>> = OnceLock::new();
static SUBSCRIBERS: Mutex<Vec<Sender<Appearance>>> = Mutex::new(Vec::new());

/// Publishes the appearance the managed config gives now. Only a change is emitted (with its
/// snapshot) and sent to the subscribers. Never call it while holding the config lock.
pub fn publish(app: &AppHandle) {
    let emitter = EMITTER
        .get_or_init(|| Mutex::new(ChangeEmitter::new(app.clone(), EVENT, app.state::<SnapshotStore>().inner().clone())))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let system_24h = locale::system_clock_24h();
    let appearance = {
        let cfg = app.state::<Mutex<Config>>();
        let cfg = cfg.lock().unwrap_or_else(PoisonError::into_inner);
        appearance_of(&cfg, system_24h)
    };
    if emitter.emit_changed(appearance.clone()) {
        tracing::info!("appearance: {appearance:?}");
        broadcast(appearance);
    }
}

/// A new receiver for every appearance change published from now on (not the current one: read
/// that with [`appearance_of`] from the config). Drain it: the channel is unbounded. Dropping the
/// receiver unsubscribes on the next change.
#[expect(dead_code, reason = "the shell, glass and previews (v2 lanes A, B, D) subscribe")]
pub fn subscribe() -> Receiver<Appearance> {
    let (tx, rx) = mpsc::channel();
    SUBSCRIBERS.lock().unwrap_or_else(PoisonError::into_inner).push(tx);
    rx
}

/// Sends `appearance` to every live subscriber.
fn broadcast(appearance: Appearance) {
    let mut subs = SUBSCRIBERS.lock().unwrap_or_else(PoisonError::into_inner);
    subs.retain(|tx| tx.send(appearance.clone()).is_ok());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_size_factors() {
        let of = |size| appearance_of(&Config { size, ..Config::default() }, false).size_factor;
        assert_eq!(of(DockSize::S), 0.867);
        assert_eq!(of(DockSize::M), 1.0);
        assert_eq!(of(DockSize::L), 1.167);
    }

    #[test]
    fn clock_follows_system_when_unset() {
        let with = |clock_24h| Config { clock_24h, ..Config::default() };
        assert!(appearance_of(&with(None), true).clock_24h);
        assert!(!appearance_of(&with(None), false).clock_24h);
        assert!(!appearance_of(&with(Some(false)), true).clock_24h);
        assert!(appearance_of(&with(Some(true)), false).clock_24h);
    }

    #[test]
    fn appearance_carries_the_configured_look_in_snake_case() {
        let cfg = Config {
            edge: DockEdge::Top,
            size: DockSize::L,
            shape: DockShape::FullWidth,
            style: DockStyle::SolidBlack,
            ..Config::default()
        };
        let a = appearance_of(&cfg, false);
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            serde_json::json!({
                "edge": "top", "size": "l", "shape": "full_width", "style": "solid_black",
                "clock_24h": false, "size_factor": 1.167
            })
        );
    }

    #[test]
    fn subscribers_get_every_broadcast_until_they_drop() {
        let a = appearance_of(&Config::default(), false);
        let b = Appearance { clock_24h: true, ..a.clone() };
        let first = subscribe();
        let second = subscribe();
        broadcast(a.clone());
        drop(second);
        broadcast(b.clone());
        assert_eq!(first.try_iter().collect::<Vec<_>>(), vec![a, b]);
    }
}
