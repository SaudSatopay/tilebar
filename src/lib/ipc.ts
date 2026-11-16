import { invoke } from '@tauri-apps/api/core';
import type { RadioKind } from './bindings/RadioKind';

/** Latest published payload for an event, or null if nothing has been emitted yet. */
export function snapshot<T>(event: string): Promise<T | null> {
  return invoke<T | null>('snapshot', { event });
}

/** Reports the dock content's width in CSS px; Rust re-centers the dock window to it. */
export function setDockContentWidth(width: number): Promise<void> {
  return invoke<void>('set_dock_content_width', { width });
}

/** Restores the Windows taskbar exactly as it was, then quits the app. */
export function quitAndRestore(): Promise<void> {
  return invoke<void>('quit_and_restore');
}

/** Opens a Windows Settings page; Rust accepts only `ms-settings:` URIs. */
export function openSettings(uri: string): Promise<void> {
  return invoke<void>('open_settings', { uri });
}

/** Sets the default output's volume, 0..=1 (Rust clamps). */
export function setVolume(level: number): Promise<void> {
  return invoke<void>('set_volume', { level });
}

/** Mutes or unmutes the default output. */
export function toggleMute(): Promise<void> {
  return invoke<void>('toggle_mute');
}

/** Changes the default output's volume by `delta` (e.g. ±0.02). */
export function nudgeVolume(delta: number): Promise<void> {
  return invoke<void>('nudge_volume', { delta });
}

/** Turns a radio on or off; the new state arrives on `widget:quick-toggles`. */
export function setRadio(kind: RadioKind, on: boolean): Promise<void> {
  return invoke<void>('set_radio', { kind, on });
}

/** Opens the Windows notification center (Win+N). */
export function notificationCenter(): Promise<void> {
  return invoke<void>('notification_center');
}

/** Typed command wrappers; later tasks add entries here. */
export const cmd = {
  snapshot,
  setDockContentWidth,
  quitAndRestore,
  openSettings,
  setVolume,
  toggleMute,
  nudgeVolume,
  setRadio,
  notificationCenter,
};
