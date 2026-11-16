//! Battery tile data: WinRT `PowerManager` (spec §5.5), event-driven.

use std::sync::{Mutex, PoisonError};

use serde::Serialize;
use ts_rs::TS;
use windows::core::IInspectable;
use windows::Foundation::EventHandler;
use windows::System::Power::{BatteryStatus, PowerManager, PowerSupplyStatus};

use super::{Service, ServiceCtx};
use crate::emit::ChangeEmitter;

pub const EVENT: &str = "widget:battery";

/// Payload of `widget:battery`. `present: false` (desktop PC) hides the tile.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct BatteryState {
    pub present: bool,
    /// 0..=100
    pub percent: u8,
    /// Plugged in and charging, or plugged in and held full (the bolt shows).
    pub charging: bool,
}

/// The tile state for raw `PowerManager` readings.
pub fn battery_from(percent: i32, status: BatteryStatus, supply: PowerSupplyStatus) -> BatteryState {
    if status == BatteryStatus::NotPresent {
        return BatteryState { present: false, percent: 0, charging: false };
    }
    BatteryState {
        present: true,
        percent: percent.clamp(0, 100) as u8,
        charging: status == BatteryStatus::Charging
            || (status == BatteryStatus::Idle && supply == PowerSupplyStatus::Adequate),
    }
}

/// Event tokens of the three `PowerManager` subscriptions; dropping removes them.
#[derive(Default)]
struct Subscriptions {
    percent: Option<i64>,
    status: Option<i64>,
    supply: Option<i64>,
}

impl Subscriptions {
    fn register(handler: &EventHandler<IInspectable>) -> windows::core::Result<Self> {
        // On an early return the partly filled value drops and removes what was registered.
        let mut s = Subscriptions::default();
        s.percent = Some(PowerManager::RemainingChargePercentChanged(handler)?);
        s.status = Some(PowerManager::BatteryStatusChanged(handler)?);
        s.supply = Some(PowerManager::PowerSupplyStatusChanged(handler)?);
        Ok(s)
    }
}

impl Drop for Subscriptions {
    fn drop(&mut self) {
        if let Some(t) = self.percent.take() {
            let _ = PowerManager::RemoveRemainingChargePercentChanged(t);
        }
        if let Some(t) = self.status.take() {
            let _ = PowerManager::RemoveBatteryStatusChanged(t);
        }
        if let Some(t) = self.supply.take() {
            let _ = PowerManager::RemovePowerSupplyStatusChanged(t);
        }
    }
}

/// Current readings; a failed read reports no battery, so the tile hides instead of waiting.
fn read_state() -> BatteryState {
    let read = || -> windows::core::Result<BatteryState> {
        Ok(battery_from(
            PowerManager::RemainingChargePercent()?,
            PowerManager::BatteryStatus()?,
            PowerManager::PowerSupplyStatus()?,
        ))
    };
    read().unwrap_or_else(|e| {
        tracing::warn!("battery: PowerManager read failed: {e}");
        battery_from(0, BatteryStatus::NotPresent, PowerSupplyStatus::NotPresent)
    })
}

/// Publishes the battery state now and on every `PowerManager` change event. The handlers run
/// on WinRT thread-pool threads (the delegates are agile); there is no polling.
#[derive(Default)]
pub struct BatteryService {
    subscriptions: Mutex<Option<Subscriptions>>,
}

impl Service for BatteryService {
    fn widget_id(&self) -> &'static str {
        "battery"
    }

    fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()> {
        let mut subs = self.subscriptions.lock().unwrap_or_else(PoisonError::into_inner);
        if subs.is_some() {
            return Ok(());
        }
        // Read and publish under one lock: the events often fire together (plugging in changes
        // status and supply at once), and a slower handler must not publish an older reading last.
        let emitter = Mutex::new(ChangeEmitter::new(ctx.app, EVENT, ctx.snapshots));
        let publish = move || emitter.lock().unwrap_or_else(PoisonError::into_inner).emit(read_state());
        publish();
        let handler = EventHandler::<IInspectable>::new(move |_, _| {
            publish();
            Ok(())
        });
        *subs = Some(Subscriptions::register(&handler)?);
        Ok(())
    }

    fn stop(&self) {
        drop(self.subscriptions.lock().unwrap_or_else(PoisonError::into_inner).take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charging_battery() {
        assert_eq!(
            battery_from(99, BatteryStatus::Charging, PowerSupplyStatus::Adequate),
            BatteryState { present: true, percent: 99, charging: true }
        );
    }

    #[test]
    fn no_battery_is_not_present() {
        for supply in [PowerSupplyStatus::NotPresent, PowerSupplyStatus::Inadequate, PowerSupplyStatus::Adequate] {
            assert_eq!(
                battery_from(-1, BatteryStatus::NotPresent, supply),
                BatteryState { present: false, percent: 0, charging: false }
            );
        }
    }

    #[test]
    fn on_battery_is_not_charging() {
        assert_eq!(
            battery_from(57, BatteryStatus::Discharging, PowerSupplyStatus::NotPresent),
            BatteryState { present: true, percent: 57, charging: false }
        );
    }

    #[test]
    fn plugged_in_and_full_shows_the_bolt() {
        // Idle = neither charging nor discharging: on AC, held full (or at a charge limit).
        assert!(battery_from(100, BatteryStatus::Idle, PowerSupplyStatus::Adequate).charging);
        assert!(!battery_from(100, BatteryStatus::Idle, PowerSupplyStatus::NotPresent).charging);
    }

    #[test]
    fn weak_charger_that_cannot_keep_up_is_not_charging() {
        assert!(!battery_from(40, BatteryStatus::Discharging, PowerSupplyStatus::Inadequate).charging);
    }

    #[test]
    fn percent_is_clamped_to_0_100() {
        assert_eq!(battery_from(-5, BatteryStatus::Discharging, PowerSupplyStatus::NotPresent).percent, 0);
        assert_eq!(battery_from(140, BatteryStatus::Charging, PowerSupplyStatus::Adequate).percent, 100);
    }
}
