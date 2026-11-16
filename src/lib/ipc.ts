import { invoke } from '@tauri-apps/api/core';
import type { AnchorRect } from './bindings/AnchorRect';
import type { MediaCmd } from './bindings/MediaCmd';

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

/** Typed command wrappers; later tasks add entries here. */
export const cmd = {
  snapshot,
  setDockContentWidth,
  quitAndRestore,
  showPopover,
  hidePopover,
  setPopoverContentSize,
  mediaCommand,
};
