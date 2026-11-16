import { invoke } from '@tauri-apps/api/core';
import type { AnchorRect } from './bindings/AnchorRect';
import type { City } from './bindings/City';
import type { MediaCmd } from './bindings/MediaCmd';
import type { RadioKind } from './bindings/RadioKind';
import type { SettingsPatch } from './bindings/SettingsPatch';
import type { SettingsView } from './bindings/SettingsView';
import type { AppAction } from './bindings/AppAction';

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

/**
 * Opens `widget`'s popover above `anchor` (the tile's rect in dock-window CSS px), or closes it
 * when it is already open for that widget.
 */
export function showPopover(widget: string, anchor: AnchorRect): Promise<void> {
  return invoke<void>('show_popover', { widget, anchor });
}

/** Closes the popover (a no-op when it is closed). */
export function hidePopover(): Promise<void> {
  return invoke<void>('hide_popover');
}

/** The popover's content size in CSS px; Rust fits the window to it and shows it after a show. */
export function setPopoverContentSize(widget: string, width: number, height: number): Promise<void> {
  return invoke<void>('set_popover_content_size', { widget, width, height });
}

/** Previous / play-pause / next in the current media session. */
export function mediaCommand(cmd: MediaCmd): Promise<void> {
  return invoke<void>('media_command', { cmd });
}

/**
 * Polls Claude plan usage now, even when idle (the Claude popover's Refresh button). Rust skips it
 * when the last successful poll is under 10 s old; opening the popover polls by itself.
 */
export function refreshClaude(): Promise<void> {
  return invoke<void>('refresh_claude');
}

/** Cities matching a name (at most 5), for the Settings city picker. */
export function searchCity(q: string): Promise<City[]> {
  return invoke<City[]>('search_city', { q });
}

/** `config.layout`: the ordered widget ids the dock renders (Rust starts services from it too). */
export function getLayout(): Promise<string[]> {
  return invoke<string[]>('get_layout');
}

/** Current settings, for the Settings window. */
export function getSettings(): Promise<SettingsView> {
  return invoke<SettingsView>('get_settings');
}

/** Applies the changed fields and returns the settings as they now are. Rejects with a message. */
export function updateSettings(patch: SettingsPatch): Promise<SettingsView> {
  return invoke<SettingsView>('update_settings', { patch });
}

/** Shows the app's Settings window (created on first use). */
export function openSettingsWindow(): Promise<void> {
  return invoke<void>('open_settings_window');
}

/** Pops the dock's native right-click menu at the cursor. */
export function showDockMenu(): Promise<void> {
  return invoke<void>('show_dock_menu');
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

/** Left click on an app item: launch, bring to front, minimize, or cycle its windows. */
export function appClick(key: string): Promise<void> {
  return invoke<void>('app_click', { key });
}

/** A right-click menu choice on an app item. */
export function appAction(key: string, action: AppAction): Promise<void> {
  return invoke<void>('app_action', { key, action });
}

/** An app item's popup menu has closed: Rust hands the foreground back from the dock. */
export function appMenuClosed(): Promise<void> {
  return invoke<void>('app_menu_closed');
}

/** Toggles the Windows Start menu. */
export function startMenu(): Promise<void> {
  return invoke<void>('start_menu');
}

/** Typed command wrappers; later tasks add entries here. */
export const cmd = {
  snapshot,
  setDockContentWidth,
  quitAndRestore,
  showPopover,
  hidePopover,
  setPopoverContentSize,
  mediaCommand,
  refreshClaude,
  searchCity,
  getLayout,
  getSettings,
  updateSettings,
  openSettingsWindow,
  showDockMenu,
  openSettings,
  setVolume,
  toggleMute,
  nudgeVolume,
  setRadio,
  notificationCenter,
  appClick,
  appAction,
  appMenuClosed,
  startMenu,
};
