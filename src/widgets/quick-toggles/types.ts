/** Payload of `widget:quick-toggles` — Rust `RadiosState` (Task 11). null = radio absent (pill hidden). */
export interface RadiosState {
  wifi: boolean | null;
  bluetooth: boolean | null;
}
