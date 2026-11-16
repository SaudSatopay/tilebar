import { invoke } from '@tauri-apps/api/core';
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
  appClick,
  appAction,
  appMenuClosed,
  startMenu,
};
