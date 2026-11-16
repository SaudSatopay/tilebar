/** Payload of `widget:battery` — Rust `BatteryState` (Task 10 replaces this with its ts-rs binding). */
export interface BatteryState {
  present: boolean;
  percent: number;
  charging: boolean;
}
