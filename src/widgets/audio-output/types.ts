/** Payload of `widget:audio-output` — Rust `AudioState` (Task 10 replaces this with its ts-rs binding). */
export interface AudioState {
  device_name: string;
  /** 0..=1 */
  volume: number;
  muted: boolean;
}
