import { type PointerEvent as ReactPointerEvent, type RefObject, useCallback, useEffect, useRef, useState } from 'react';

/** Pointer travel (CSS px) before a press on a tile becomes a drag. */
const DRAG_THRESHOLD = 4;

/**
 * Where a dragged slot lands: the index it ends up at once taken out of `slotCenters` (the
 * x centres of every slot, the dragged one included) and put back under `pointerX`. The slot
 * stays at `from` until the pointer has passed a neighbour's centre.
 */
export function dropIndex(pointerX: number, slotCenters: readonly number[], from: number): number {
  let landed = 0;
  slotCenters.forEach((center, i) => {
    if (i !== from && center < pointerX) landed++;
  });
  return landed;
}

export interface ReorderDrag {
  /** The dragged slot's index among the dock's slots. */
  from: number;
  /** The index it will land on. */
  to: number;
  /** The drop marker's x, in px from the dock's left edge. */
  marker: number;
}

interface Press {
  pointerId: number;
  startX: number;
  from: number;
  slot: HTMLElement;
  rects: DOMRect[];
  /** The root's CSS zoom: pointer and rect coordinates are visual px, a child's transform is not. */
  zoom: number;
  active: boolean;
}

/** The x of the gap the dragged slot would drop into, from the other slots' rects. */
function markerX(rects: readonly DOMRect[], from: number, to: number, rootLeft: number): number {
  const others = rects.filter((_, i) => i !== from);
  const x =
    to <= 0
      ? others[0].left - 3
      : to >= others.length
        ? others[others.length - 1].right + 3
        : (others[to - 1].right + others[to].left) / 2;
  return x - rootLeft - 1; // centred on the 2 px marker
}

/** The root's effective CSS `zoom` (the dock's size S / M / L), 1 when there is none. */
function zoomOf(root: HTMLElement): number {
  const z = parseFloat(getComputedStyle(root).zoom);
  return Number.isFinite(z) && z > 0 ? z : 1;
}

interface Options {
  enabled: boolean;
  /** The dock element; its direct `[data-widget]` children are the slots, in order. */
  rootRef: RefObject<HTMLElement | null>;
  /** Whether the slot with this widget id may be dragged. */
  canDrag: (id: string) => boolean;
  /** Called on release when the slot landed somewhere else. */
  onMove: (from: number, to: number) => void;
}

/**
 * Pointer drag-to-reorder for the dock's slots in edit mode. The dragged slot follows the pointer
 * with a CSS transform (set on the element, no re-render per move) and `drag` says where the drop
 * marker goes. The pointer is captured on the dock element once the drag starts (so a plain click
 * still clicks). Anything that ends the pointer's grip (cancel, lost capture, a move with no
 * button down, a right-button press, Esc, edit mode ending) drops the drag. Spread the handlers
 * onto the dock element.
 */
export function useReorder({ enabled, rootRef, canDrag, onMove }: Options) {
  const press = useRef<Press | null>(null);
  const [drag, setDrag] = useState<ReorderDrag | null>(null);
  const onMoveRef = useRef(onMove);
  onMoveRef.current = onMove;

  const finish = useCallback(
    (commit: boolean, to?: number) => {
      const p = press.current;
      press.current = null;
      if (!p) return;
      p.slot.style.transform = '';
      p.slot.removeAttribute('data-dragging');
      try {
        rootRef.current?.releasePointerCapture?.(p.pointerId);
      } catch {
        // already released
      }
      setDrag(null);
      if (commit && p.active && to !== undefined && to !== p.from) onMoveRef.current(p.from, to);
    },
    [rootRef],
  );

  // Edit mode ending (the picker closed) mid-drag drops the drag; Esc cancels it.
  useEffect(() => {
    if (!enabled) return;
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && finish(false);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      finish(false);
    };
  }, [enabled, finish]);

  const onPointerDown = useCallback(
    (e: ReactPointerEvent<HTMLElement>) => {
      const root = rootRef.current;
      if (!enabled || !root) return;
      if (press.current) {
        if (e.button !== 0) finish(false); // a second button cancels
        return;
      }
      if (e.button !== 0) return;
      const target = e.target as Element;
      if (target.closest('[data-edit-badge]')) return;
      const slot = target.closest<HTMLElement>('[data-widget]');
      if (!slot || slot.parentElement !== root || !canDrag(slot.dataset.widget ?? '')) return;
      const slots = [...root.children].filter((c) => c.hasAttribute('data-widget'));
      press.current = {
        pointerId: e.pointerId,
        startX: e.clientX,
        from: slots.indexOf(slot),
        slot,
        rects: slots.map((s) => s.getBoundingClientRect()),
        zoom: zoomOf(root),
        active: false,
      };
    },
    [enabled, rootRef, canDrag],
  );

  const onPointerMove = useCallback(
    (e: ReactPointerEvent<HTMLElement>) => {
      const p = press.current;
      const root = rootRef.current;
      if (!p || !root || e.pointerId !== p.pointerId) return;
      if (e.buttons === 0) return finish(false); // the release was missed
      if (e.buttons & 2) return finish(false); // a right button pressed mid-drag arrives as a move
      const dx = e.clientX - p.startX;
      if (!p.active) {
        if (Math.abs(dx) < DRAG_THRESHOLD) return;
        p.active = true;
        root.setPointerCapture?.(p.pointerId);
      }
      p.slot.setAttribute('data-dragging', '');
      p.slot.style.transform = `translateX(${dx / p.zoom}px)`;
      const to = dropIndex(
        e.clientX,
        p.rects.map((r) => r.left + r.width / 2),
        p.from,
      );
      const marker = markerX(p.rects, p.from, to, root.getBoundingClientRect().left) / p.zoom;
      setDrag((d) => (d && d.from === p.from && d.to === to && d.marker === marker ? d : { from: p.from, to, marker }));
    },
    [rootRef],
  );

  const onPointerUp = useCallback(
    (e: ReactPointerEvent<HTMLElement>) => {
      const p = press.current;
      if (!p || e.pointerId !== p.pointerId) return;
      const to = dropIndex(
        e.clientX,
        p.rects.map((r) => r.left + r.width / 2),
        p.from,
      );
      finish(true, to);
    },
    [finish],
  );

  const onPointerCancel = useCallback(() => finish(false), [finish]);

  return { drag, handlers: { onPointerDown, onPointerMove, onPointerUp, onPointerCancel, onLostPointerCapture: onPointerCancel } };
}
