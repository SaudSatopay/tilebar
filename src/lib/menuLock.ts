/**
 * One native popup menu at a time across the whole dock: an app item's menu (Tauri's JS
 * `Menu`) and the dock's own right-click menu (`show_dock_menu` in Rust).
 *
 * Tauri's JS `popup()` holds the webview's resource-table lock until its menu closes, while the
 * main thread runs the menu; the dock menu runs on that same main thread. A second menu, or any
 * menu or resource call while one is open, could block the main thread for good.
 */
let open = false;

/**
 * Runs `show`, which must resolve only once its menu has closed. While a menu is being created
 * or is open, it does nothing and resolves `false`.
 */
export async function withMenu(show: () => Promise<void>): Promise<boolean> {
  if (open) return false;
  open = true;
  try {
    await show();
    return true;
  } finally {
    open = false;
  }
}
