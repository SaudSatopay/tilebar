import type { TempUnit } from '../../lib/bindings/TempUnit';

/** Payload of `widget:weather` — Rust `WeatherState` (Task 14 replaces this with its ts-rs binding). */
export interface WeatherState {
  status: WeatherStatus;
  temp: number | null;
  unit: TempUnit;
  /** WMO weather code */
  code: number | null;
  is_day: boolean;
}

/** Rust `WeatherStatus` (snake_case on the wire). */
export type WeatherStatus = 'ok' | 'no_location' | 'offline';
