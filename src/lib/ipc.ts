import { invoke } from '@tauri-apps/api/core';
import type { City } from './bindings/City';
import type { SettingsPatch } from './bindings/SettingsPatch';
import type { SettingsView } from './bindings/SettingsView';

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

/** Polls Claude plan usage now, even when idle (the Claude popover's Refresh button). */
export function refreshClaude(): Promise<void> {
  return invoke<void>('refresh_claude');
}

/** Cities matching a name (at most 5), for the Settings city picker. */
export function searchCity(q: string): Promise<City[]> {
  return invoke<City[]>('search_city', { q });
}

/** Current settings, for the Settings window. */
export function getSettings(): Promise<SettingsView> {
  return invoke<SettingsView>('get_settings');
}

/** Applies the changed fields and returns the settings as they now are. Rejects with a message. */
export function updateSettings(patch: SettingsPatch): Promise<SettingsView> {
  return invoke<SettingsView>('update_settings', { patch });
}

/** Shows the Settings window (created on first use). */
export function openSettings(): Promise<void> {
  return invoke<void>('open_settings');
}

/** Pops the dock's native right-click menu at the cursor. */
export function showDockMenu(): Promise<void> {
  return invoke<void>('show_dock_menu');
}

/** Typed command wrappers; later tasks add entries here. */
export const cmd = {
  snapshot,
  setDockContentWidth,
  quitAndRestore,
  refreshClaude,
  searchCity,
  getSettings,
  updateSettings,
  openSettings,
  showDockMenu,
};
