import { invoke } from '@tauri-apps/api/core';
import type { City } from './bindings/City';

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

/** Typed command wrappers; later tasks add entries here. */
export const cmd = {
  snapshot,
  setDockContentWidth,
  quitAndRestore,
  refreshClaude,
  searchCity,
};
