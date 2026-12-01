import type { AnchorRect } from '../lib/bindings/AnchorRect';

/** Hover this long on an app icon to open its previews (v2 spec §5.8). */
export const OPEN_DELAY_MS = 500;
/** The previews close this long after the pointer has left both the icon and the preview. */
export const CLOSE_DELAY_MS = 300;

/** What the controller asks Rust for. */
export interface PreviewIo {
  show(key: string, anchor: AnchorRect): void;
  hide(): void;
}

/**
 * When the dock's hover previews open, switch and close. One per dock. Timers run only while a
 * hover delay is pending: nothing is scheduled at rest.
 */
export interface PreviewHover {
  /** The pointer entered app `key`'s icon (`anchor`: its rect); `windows`: how many it has. */
  enterIcon(key: string, anchor: AnchorRect, windows: number): void;
  leaveIcon(): void;
  /** The preview window reports the pointer entering (true) or leaving (false) it. */
  overPreview(over: boolean): void;
  /** What Rust says the preview shows (`preview:windows`): an app key, or '' once it is hidden. */
  shown(key: string): void;
  /** Close now: a click or drag on the dock, edit mode, fullscreen. */
  closeNow(): void;
  /** The open app's windows changed: show its previews again (Rust re-reads them). */
  refresh(key: string, anchor: AnchorRect): void;
  /** The key whose previews are open (or opening), if any. */
  openKey(): string | null;
  dispose(): void;
}

export function createPreviewHover(io: PreviewIo): PreviewHover {
  let open: string | null = null;
  let onIcon: string | null = null;
  let onPreview = false;
  let openTimer: ReturnType<typeof setTimeout> | undefined;
  let closeTimer: ReturnType<typeof setTimeout> | undefined;

  const clearOpen = () => {
    clearTimeout(openTimer);
    openTimer = undefined;
  };
  const clearClose = () => {
    clearTimeout(closeTimer);
    closeTimer = undefined;
  };
  const show = (key: string, anchor: AnchorRect) => {
    open = key;
    io.show(key, anchor);
  };
  const hideNow = () => {
    clearOpen();
    clearClose();
    onPreview = false;
    if (open === null) return;
    open = null;
    io.hide();
  };
  const scheduleClose = () => {
    clearClose();
    if (open === null) return;
    closeTimer = setTimeout(() => {
      closeTimer = undefined;
      if (onIcon === null && !onPreview) hideNow();
    }, CLOSE_DELAY_MS);
  };

  return {
    enterIcon(key, anchor, windows) {
      clearOpen();
      clearClose();
      onIcon = key;
      if (windows <= 0) {
        // Moving onto an app with no windows switches to "no preview".
        hideNow();
        return;
      }
      if (open !== null) {
        if (open !== key) show(key, anchor);
        return;
      }
      openTimer = setTimeout(() => {
        openTimer = undefined;
        if (onIcon === key) show(key, anchor);
      }, OPEN_DELAY_MS);
    },
    leaveIcon() {
      onIcon = null;
      clearOpen();
      scheduleClose();
    },
    overPreview(over) {
      onPreview = over;
      if (over) clearClose();
      else scheduleClose();
    },
    shown(key) {
      if (key) {
        open = key;
        return;
      }
      // Rust hid it (a card was clicked, the last window closed, previews are off).
      open = null;
      onPreview = false;
      clearClose();
    },
    closeNow() {
      onIcon = null;
      hideNow();
    },
    refresh(key, anchor) {
      if (open === key) show(key, anchor);
    },
    openKey: () => open,
    dispose() {
      clearOpen();
      clearClose();
    },
  };
}
