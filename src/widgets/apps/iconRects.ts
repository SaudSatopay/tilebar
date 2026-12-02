import { type RefObject, useLayoutEffect } from 'react';
import type { AnchorRect } from '../../lib/bindings/AnchorRect';
import { cmd } from '../../lib/ipc';

/** The key under which the visible apps area (the scroller) is reported, before the icons. */
export const APPS_AREA_KEY = '';

const nextFrame: (cb: () => void) => number =
  typeof requestAnimationFrame === 'function' ? (cb) => requestAnimationFrame(cb) : (cb) => window.setTimeout(cb, 16);
const cancelFrame: (id: number) => void =
  typeof cancelAnimationFrame === 'function' ? (id) => cancelAnimationFrame(id) : (id) => window.clearTimeout(id);

function rectOf(el: Element): AnchorRect {
  const r = el.getBoundingClientRect();
  return { x: r.left, y: r.top, width: r.width, height: r.height };
}

/**
 * Reports where each app icon is (v2 spec §5.7) so Rust can fly a minimized window into it:
 * `['', apps area]` then `[key, icon rect]` for every app button, in dock-window CSS px. Sent on
 * layout, on scroll, and when the dock window resizes (a tile changing width, an edge or size
 * change), only when something moved. The first report goes from the layout effect, without
 * waiting for an animation frame; scrolling is coalesced to one report per frame. Icons scrolled
 * out of view are reported where they are; Rust maps them onto the area's nearest edge. Does
 * nothing unless `live` (the dock's real tile, not a static preview or mock mode).
 */
export function useIconRects(scroller: RefObject<HTMLElement | null>, layoutKey: string, live: boolean) {
  useLayoutEffect(() => {
    if (!live) return;
    const el = scroller.current;
    if (!el) return;
    let frame = 0;
    let last = '';
    const report = () => {
      frame = 0;
      const rects: Array<[string, AnchorRect]> = [[APPS_AREA_KEY, rectOf(el)]];
      el.querySelectorAll<HTMLElement>('[data-app-key]').forEach((b) => rects.push([b.dataset.appKey ?? '', rectOf(b)]));
      const sig = JSON.stringify(rects);
      if (sig === last) return;
      last = sig;
      cmd.setAppIconRects(rects).catch((err) => console.warn('set_app_icon_rects failed', err));
    };
    const schedule = () => {
      if (!frame) frame = nextFrame(report);
    };
    report();
    el.addEventListener('scroll', schedule, { passive: true });
    window.addEventListener('resize', schedule);
    const ro = typeof ResizeObserver === 'undefined' ? undefined : new ResizeObserver(report);
    ro?.observe(el);
    return () => {
      if (frame) cancelFrame(frame);
      el.removeEventListener('scroll', schedule);
      window.removeEventListener('resize', schedule);
      ro?.disconnect();
    };
  }, [scroller, layoutKey, live]);
}
