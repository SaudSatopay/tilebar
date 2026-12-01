import { type PointerEvent as ReactPointerEvent, type RefObject, useCallback, useEffect, useRef } from 'react';
import type { DockEdge } from '../lib/bindings/DockEdge';
import { cmd } from '../lib/ipc';

/** Pointer travel (CSS px) before a press on the dock's background becomes a drag. */
export const EDGE_DRAG_THRESHOLD = 12;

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
  /** Past the threshold: the window is following the pointer. */
  active: boolean;
  /** The offset to send on the next animation frame, if one is waiting. */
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
 * Drag the dock to the other edge: press on its background (not on a tile) and drag. Past
 * [`EDGE_DRAG_THRESHOLD`] the window follows the pointer vertically (`set_dock_drag_offset`, once
 * per animation frame; its content doesn't re-render). On release the offset goes back to 0 and,
 * if the pointer ended in the other half of the monitor, `set_edge` docks it there. Esc, or a
 * cancelled pointer, only resets the offset. Spread the handlers onto the dock element.
 */
export function useEdgeDrag({ enabled, rootRef, edge, monitor = primaryMonitor }: Options) {
  const press = useRef<Press | null>(null);
  const edgeRef = useRef(edge);
  edgeRef.current = edge;
  const monitorRef = useRef(monitor);
  monitorRef.current = monitor;

  const finish = useCallback(
    (releasedAt: number | null) => {
      const p = press.current;
      press.current = null;
      if (!p) return;
      if (p.frame !== null) cancelAnimationFrame(p.frame);
      try {
        rootRef.current?.releasePointerCapture?.(p.pointerId);
      } catch {
        // already released
      }
      if (!p.active) return; // never left the threshold: nothing was moved
      const reset = cmd.setDockDragOffset(0);
      if (releasedAt === null) {
        reset.catch(warn('set_dock_drag_offset'));
        return;
      }
      const m = monitorRef.current();
      const target = edgeForRelease(releasedAt, m.top, m.height);
      reset
        .then(() => (target !== edgeRef.current ? cmd.setEdge(target) : undefined))
        .catch(warn('set_edge'));
    },
    [rootRef],
  );

  // Esc cancels. Edit mode starting or the dock going away mid-drag cancels too.
  useEffect(() => {
    if (!enabled) return;
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && finish(null);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      finish(null);
    };
  }, [enabled, finish]);

  const onPointerDown = useCallback(
    (e: ReactPointerEvent<HTMLElement>) => {
      const root = rootRef.current;
      if (!enabled || !root || e.button !== 0 || press.current) return;
      // Only the background starts it: a tile's own clicks and drags are its own.
      if ((e.target as Element).closest('[data-widget]')) return;
      press.current = { pointerId: e.pointerId, startScreenY: e.screenY, active: false, frame: null, dy: 0 };
      root.setPointerCapture?.(e.pointerId);
    },
    [enabled, rootRef],
  );

  const onPointerMove = useCallback((e: ReactPointerEvent<HTMLElement>) => {
    const p = press.current;
    if (!p || e.pointerId !== p.pointerId) return;
    // Screen coordinates: the window moves under the pointer, so client coordinates drift.
    const dy = e.screenY - p.startScreenY;
    if (!p.active && Math.abs(dy) < EDGE_DRAG_THRESHOLD) return;
    p.active = true;
    p.dy = dy;
    if (p.frame !== null) return;
    p.frame = requestAnimationFrame(() => {
      p.frame = null;
      cmd.setDockDragOffset(p.dy).catch(warn('set_dock_drag_offset'));
    });
  }, []);

  const onPointerUp = useCallback(
    (e: ReactPointerEvent<HTMLElement>) => {
      if (press.current && e.pointerId === press.current.pointerId) finish(e.screenY);
    },
    [finish],
  );

  const onPointerCancel = useCallback(() => finish(null), [finish]);

  return { handlers: { onPointerDown, onPointerMove, onPointerUp, onPointerCancel } };
}
