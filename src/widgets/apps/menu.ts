import { Menu } from '@tauri-apps/api/menu';
import type { AppAction } from '../../lib/bindings/AppAction';
import { cmd } from '../../lib/ipc';
import type { AppItem } from './types';

export interface MenuEntry {
  text: string;
  action: () => void;
}

/**
 * An app item's right-click menu: Pin or Unpin, then Close. Pinning needs something to launch,
 * which a window known only by its HWND (`hwnd:` key, no exe) doesn't have.
 */
export function menuEntries(item: AppItem): MenuEntry[] {
  const act = (action: AppAction) => () => {
    cmd.appAction(item.key, action).catch((err) => console.warn(`app_action ${action} failed`, err));
  };
  const entries: MenuEntry[] = [];
  if (item.pinned) entries.push({ text: 'Unpin from dock', action: act('unpin') });
  else if (!item.key.startsWith('hwnd:')) entries.push({ text: 'Pin to dock', action: act('pin') });
  if (item.running) {
    entries.push({ text: item.window_count > 1 ? 'Close all windows' : 'Close window', action: act('close') });
  }
  return entries;
}

/**
 * The menu shown last. It is released before the next one is created, not when `popup()`
 * returns: Rust delivers the chosen entry's event after the menu closes, and releasing the
 * menu first would drop it.
 */
let shown: Menu | undefined;
/** A menu is being created or is open. */
let busy = false;

/**
 * Shows the item's menu at the cursor as a native popup menu; one at a time. `popup()`
 * resolves once the menu has closed; showing it made the dock the foreground window, so Rust
 * then hands the foreground back to the app that had it.
 *
 * Every menu resource call happens strictly before `popup()`: Tauri's popup command holds the
 * webview's resource-table lock until the menu closes, while the main thread runs the menu, so
 * a resource call meanwhile (such as `close()`) would block the main thread for good.
 */
export async function showAppMenu(item: AppItem): Promise<void> {
  const items = menuEntries(item);
  if (busy || items.length === 0) return;
  busy = true;
  try {
    const previous = shown;
    shown = undefined;
    await previous?.close().catch(() => {});
    const menu = await Menu.new({ items });
    shown = menu;
    try {
      await menu.popup();
    } finally {
      await cmd.appMenuClosed();
    }
  } finally {
    busy = false;
  }
}
