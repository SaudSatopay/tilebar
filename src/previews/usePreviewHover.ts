import { listen } from '@tauri-apps/api/event';
import { useEffect, useRef } from 'react';
import type { AnchorRect } from '../lib/bindings/AnchorRect';
import type { DockEdit } from '../lib/bindings/DockEdit';
import type { DockState } from '../lib/bindings/DockState';
import type { PreviewWindows } from '../lib/bindings/PreviewWindows';
import { cmd } from '../lib/ipc';
import type { AppItem } from '../widgets/apps/types';
import { createPreviewHover, type PreviewHover } from './hover';
import { HOVER_EVENT, PREVIEW_EVENT } from './PreviewRoot';

const warn = (what: string) => (err: unknown) => console.warn(`${what} failed`, err);

/** An element's rect in this window's CSS px. */
export function anchorOf(el: Element): AnchorRect {
  const r = el.getBoundingClientRect();
  return { x: r.left, y: r.top, width: r.width, height: r.height };
}

/** The app button for `key` (`data-app-key`), if rendered. */
function appButton(key: string): Element | undefined {
  return [...document.querySelectorAll<HTMLElement>('[data-app-key]')].find((el) => el.dataset.appKey === key);
}

/**
 * The dock's hover-preview controller ([`createPreviewHover`]), wired to Rust: it follows what
 * the preview shows (`preview:windows`) and whether the pointer is in it (`preview:hover`), and
 * closes the previews on any press on the dock (a click, a drag, a popover opening), in edit mode
 * and when the dock hides for a fullscreen app. Inert unless `live` (the dock's real tile). When the open app's window count changes, its
 * previews are shown again, or closed once it has none.
 */
export function usePreviewHover(items: readonly AppItem[], live: boolean): PreviewHover {
  const ref = useRef<PreviewHover | null>(null);
  const liveRef = useRef(live);
  liveRef.current = live;
  ref.current ??= createPreviewHover({
    show: (key, anchor) => {
      if (!liveRef.current) return;
      cmd.showPreviews(key, anchor).catch(warn('show_previews'));
    },
    hide: () => {
      if (!liveRef.current) return;
      cmd.hidePreviews().catch(warn('hide_previews'));
    },
  });
  const hover = ref.current;

  useEffect(() => {
    if (!live) return;
    let active = true;
    const stops: Array<() => void> = [];
    const on = <T,>(event: string, fn: (payload: T) => void) => {
      listen<T>(event, (e) => {
        if (active) fn(e.payload);
      })
        .then((stop) => (active ? stops.push(stop) : stop()))
        .catch(warn(`listen ${event}`));
    };
    on<PreviewWindows>(PREVIEW_EVENT, (p) => hover.shown(p.key));
    on<{ over: boolean }>(HOVER_EVENT, (p) => hover.overPreview(p.over));
    on<DockEdit>('dock:edit', (p) => p.on && hover.closeNow());
    on<DockState>('dock:state', (p) => p.hidden_for_fullscreen && hover.closeNow());
    const press = () => hover.closeNow();
    document.addEventListener('pointerdown', press, true);
    return () => {
      active = false;
      stops.forEach((stop) => stop());
      document.removeEventListener('pointerdown', press, true);
      hover.dispose();
    };
  }, [hover, live]);

  const counts = useRef(new Map<string, number>());
  useEffect(() => {
    if (!live) return;
    const before = counts.current;
    counts.current = new Map(items.map((i) => [i.key, i.window_count]));
    const open = hover.openKey();
    if (open === null) return;
    const now = counts.current.get(open) ?? 0;
    if (now === 0) {
      hover.closeNow();
    } else if (before.get(open) !== now) {
      const el = appButton(open);
      if (el) hover.refresh(open, anchorOf(el));
    }
  }, [items, hover, live]);

  return hover;
}
