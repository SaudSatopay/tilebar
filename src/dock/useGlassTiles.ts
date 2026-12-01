import { type RefObject, useLayoutEffect, useRef } from 'react';
import type { AnchorRect } from '../lib/bindings/AnchorRect';
import { useGlassActive } from '../lib/appearance';
import { cmd } from '../lib/ipc';

/** The dock's tiles: each slot's rendered elements (slots are `display: contents`). */
function tileElements(dock: Element): Element[] {
  return [...dock.children].filter((c) => c.hasAttribute('data-widget')).flatMap((slot) => [...slot.children]);
}

/** The tiles' rects in dock-window CSS px, as `getBoundingClientRect()` reports them; empty ones skipped. */
function tileRects(dock: Element): AnchorRect[] {
  return tileElements(dock)
    .map((el) => el.getBoundingClientRect())
    .filter((r) => r.width > 0 && r.height > 0)
    .map((r) => ({ x: r.left, y: r.top, width: r.width, height: r.height }));
}

/**
 * The dock's part of the refracting glass (v2 spec §5.1):
 * - follows `dock:glass`, which swaps the CSS tint for the glass while it draws ([`useGlassActive`]);
 * - reports the tile rects to Rust (`set_glass_tiles`) once laid out and whenever the dock or a
 *   tile resizes or `layout` changes, so the glass blurs softer under the tiles. Only a change is
 *   sent; an empty dock sends nothing.
 *
 * `ref` is the dock's root element; `layout` its current widget ids (null while unknown). `live`
 * false (a dock given a fixed layout: tests, previews) does neither: those tiles aren't the dock
 * window's.
 */
export function useGlassTiles(ref: RefObject<HTMLElement | null>, layout: readonly string[] | null, live: boolean): void {
  useGlassActive(live);
  const last = useRef('');
  useLayoutEffect(() => {
    const dock = ref.current;
    if (!live || !dock || !layout) return;
    const report = () => {
      const rects = tileRects(dock);
      if (rects.length === 0) return;
      const key = JSON.stringify(rects);
      if (key === last.current) return;
      last.current = key;
      cmd.setGlassTiles(rects).catch((err) => console.warn('set_glass_tiles failed', err));
    };
    // The dock resizing moves tiles; a tile resizing at the dock's maximum width may not resize it.
    const ro = new ResizeObserver(report);
    ro.observe(dock, { box: 'border-box' });
    for (const tile of tileElements(dock)) ro.observe(tile);
    report();
    return () => ro.disconnect();
  }, [ref, layout, live]);
}
