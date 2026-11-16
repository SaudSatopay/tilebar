/** Payload of `widget:screen-time` — Rust `ScreenTimeToday` (Task 13 replaces this with its ts-rs binding). */
export interface ScreenTimeToday {
  total_secs: number;
  /** 24 entries: active seconds per local hour of today. */
  hourly: number[];
  top_apps: AppUsage[];
}

/** Rust `AppUsage`. */
export interface AppUsage {
  name: string;
  secs: number;
}
