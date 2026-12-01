import { listen } from '@tauri-apps/api/event';
import { type MouseEvent, type PointerEvent as ReactPointerEvent, type RefObject, useCallback, useEffect, useRef } from 'react';
import type { DockEdge } from '../lib/bindings/DockEdge';
import { cmd } from '../lib/ipc';

/** Pointer travel (CSS px) before a press on the dock's background becomes a drag. */
export const EDGE_DRAG_THRESHOLD = 12;

/** Rust's `DRAG_CANCEL_EVENT`: plain Esc was pressed during the drag (the dock has no key focus). */
export const DRAG_CANCEL_EVENT = 'dock:drag-cancel';

/** The edge a release at `screenY` docks to: the top half of the monitor is `'top'`. */
export function edgeForRelease(screenY: number, monitorTop: number, monitorHeight: number): DockEdge {
  return screenY - monitorTop < monitorHeight / 2 ? 'top' : 'bottom';
}

const warn = (what: string) => (err: unknown) => console.warn(`${what} failed`, err);

/** The dock lives on the primary monitor, so its screen coordinates start at 0. */
const primaryMonitor = () => ({ top: 0, height: window.screen?.height ?? 0 });

interface Press {
  pointerId: number;
  startScreenY: number;
  /** Past the threshold: the window is following the pointer and the pointer is captured. */
  active: boolean;
  /** The animation frame waiting to send the offset, if any. */
  frame: number | null;
  dy: number;
}

interface Options {
  /** Off in edit mode: there a press on a tile reorders it instead. */
  enabled: boolean;
  /** The dock element, which holds the pointer capture. */
  rootRef: RefObject<HTMLElement | null>;
  /** The edge the dock is on now. */
  edge: DockEdge;
  /** The monitor the dock is on, in screen CSS px. */
  monitor?: () => { top: number; height: number };
}

/**
 * Drag the dock to the other edge: press on its background (not on a tile or a button) and drag.
 * Past [`EDGE_DRAG_THRESHOLD`] the pointer is captured and the window follows it vertically
 * (`set_dock_drag_offset`, once per animation frame; its content doesn't re-render). On release
 * the offset goes back to 0 and, if the pointer ended in the other half of the monitor,
 * `set_edge` docks it there.
 *
 * Cancels, which reset the offset and dock nowhere: Esc (a `keydown`, and Rust's
 * `dock:drag-cancel` hotkey event, since the dock is never focused), a right-button press, a
 * cancelled pointer, lost pointer capture, a move with no button down, edit mode starting, and
 * unmount. Every exit releases the Esc hotkey. Spread the handlers onto the dock element.
 */
export function useEdgeDrag({ enabled, rootRef, edge, monitor = primaryMonitor }: Options) {
  const press = useRef<Press | null>(null);
  const edgeRef = useRef(edge);
  edgeRef.current = edge;
  const monitorRef = useRef(monitor);
  monitorRef.current = monitor;
  /** A right-button press just cancelled a drag: its context menu must not open. */
  const swallowMenu = useRef(false);

  const finish = useCallback(
    (releasedAt: number | null) => {
      const p = press.current;
      press.current = null;
      if (!p) return;
      if (p.frame !== null) cancelAnimationFrame(p.frame);
      if (!p.active) return; // never left the threshold: nothing was captured or moved
      try {
        rootRef.current?.releasePointerCapture?.(p.pointerId);
      } catch {
        // already released
      }
      cmd.setDragEscape(false).catch(warn('set_drag_escape'));
      const reset = cmd.setDockDragOffset(0);
      if (releasedAt === null) {
        reset.catch(warn('set_dock_drag_offset'));
        return;
      }
      const m = monitorRef.current();
      const target = edgeForRelease(releasedAt, m.top, m.height);
      reset.then(
        () => (target !== edgeRef.current ? cmd.setEdge(target).catch(warn('set_edge')) : undefined),
        (err) => {
          warn('set_dock_drag_offset')(err);
          // The move is still wanted even if putting the window back failed.
          if (target !== edgeRef.current) cmd.setEdge(target).catch(warn('set_edge'));
        },
      );
    },
    [rootRef],
  );

  // Esc cancels, by key (when the page has focus) or by Rust's hotkey event (when it doesn't).
  // Edit mode starting or the dock going away mid-drag cancels too.
  useEffect(() => {
    if (!enabled) return;
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && finish(null);
    window.addEventListener('keydown', onKey);
    let unlisten: (() => void) | undefined;
    let live = true;
    listen(DRAG_CANCEL_EVENT, () => finish(null)).then(
      (fn) => (live ? (unlisten = fn) : fn()),
      warn('listen dock:drag-cancel'),
    );
    return () => {
      live = false;
      window.removeEventListener('keydown', onKey);
      unlisten?.();
      finish(null);
    };
  }, [enabled, finish]);

  const onPointerDown = useCallback(
    (e: ReactPointerEvent<HTMLElement>) => {
      if (!enabled || !rootRef.current) return;
      if (press.current) {
        // A second button during a drag cancels it (the keyboard may not reach the dock).
        if (e.button !== 0) {
          swallowMenu.current = press.current.active;
          finish(null);
        }
        return;
      }
      if (e.button !== 0) return;
      swallowMenu.current = false;
      // Only the background starts it: a tile's clicks and drags are its own, and a button
      // (the bare dock's Start) must still get its click.
      if ((e.target as Element).closest('[data-widget], button, [data-dock-fallback]')) return;
      press.current = { pointerId: e.pointerId, startScreenY: e.screenY, active: false, frame: null, dy: 0 };
    },
    [enabled, rootRef, finish],
  );

  const onPointerMove = useCallback(
    (e: ReactPointerEvent<HTMLElement>) => {
      const p = press.current;
      if (!p || e.pointerId !== p.pointerId) return;
      if (e.buttons === 0) return finish(null); // the release was missed
      if (e.buttons & 2) {
        // Browsers report a right button pressed during a captured drag as a move, not a second
        // pointerdown.
        swallowMenu.current = p.active;
        return finish(null);
      }
      // Screen coordinates: the window moves under the pointer, so client coordinates drift.
      const dy = e.screenY - p.startScreenY;
      if (!p.active) {
        if (Math.abs(dy) < EDGE_DRAG_THRESHOLD) return;
        p.active = true;
        // Captured only now, so a plain click on the background still reaches its target.
        rootRef.current?.setPointerCapture?.(p.pointerId);
        cmd.setDragEscape(true).catch(warn('set_drag_escape'));
      }
      p.dy = dy;
      if (p.frame !== null) return;
      p.frame = requestAnimationFrame(() => {
        p.frame = null;
        cmd.setDockDragOffset(p.dy).catch(warn('set_dock_drag_offset'));
      });
    },
    [rootRef, finish],
  );

  const onPointerUp = useCallback(
    (e: ReactPointerEvent<HTMLElement>) => {
      if (press.current && e.pointerId === press.current.pointerId) finish(e.screenY);
    },
    [finish],
  );

  const onPointerCancel = useCallback(() => finish(null), [finish]);
  const onLostPointerCapture = useCallback(() => finish(null), [finish]);

  /** True (after preventing it) for the context menu of the right press that cancelled a drag. */
  const swallowContextMenu = useCallback((e: MouseEvent) => {
    const dragging = press.current?.active === true;
    const swallow = swallowMenu.current || dragging;
    swallowMenu.current = false;
    if (swallow) e.preventDefault();
    if (dragging) finish(null); // a context menu during a drag is a cancel
    return swallow;
  }, [finish]);

  return {
    handlers: { onPointerDown, onPointerMove, onPointerUp, onPointerCancel, onLostPointerCapture },
    swallowContextMenu,
  };
}
