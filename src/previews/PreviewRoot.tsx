import { emit } from '@tauri-apps/api/event';
import { type RefObject, useLayoutEffect, useRef, useState } from 'react';
import type { AnchorRect } from '../lib/bindings/AnchorRect';
import type { PreviewWindow } from '../lib/bindings/PreviewWindow';
import type { PreviewWindows } from '../lib/bindings/PreviewWindows';
import { cmd } from '../lib/ipc';
import { useWidgetState } from '../lib/useWidgetState';
import s from './Preview.module.css';

/** Rust `previews::EVENT`: what the preview window shows, with a snapshot. */
export const PREVIEW_EVENT = 'preview:windows';
/** `{ over: boolean }`: the pointer entered or left the preview window (the dock listens). */
export const HOVER_EVENT = 'preview:hover';
/** Rust `previews::MAX_CARDS`. */
const MAX_CARDS = 6;

const warn = (what: string) => (err: unknown) => console.warn(`${what} failed`, err);

/**
 * The hover preview window (v2 spec §5.8): one card per window of the hovered app (at most six,
 * then "+N"), each with its title, a × and an empty box that Rust fills with the window's live DWM
 * thumbnail. Rust sizes and places the window; it never takes focus.
 */
export function PreviewRoot() {
  const data = useWidgetState<PreviewWindows>(PREVIEW_EVENT);
  // After a card click the cards go at once; Rust hides the window and the next show brings new ones.
  const [dismissed, setDismissed] = useState<PreviewWindows | null>(null);
  const shown = data && data !== dismissed && data.windows.length > 0 ? data : undefined;
  const root = useRef<HTMLDivElement>(null);
  useSlotReports(root, shown);

  const windows = shown?.windows ?? [];
  const cards = windows.slice(0, MAX_CARDS);
  const more = windows.length - cards.length;
  const hover = (over: boolean) => () => {
    emit(HOVER_EVENT, { over }).catch(warn('preview:hover'));
  };

  return (
    <div
      ref={root}
      className={s.root}
      data-preview-root=""
      data-state={shown ? undefined : 'empty'}
      onPointerEnter={hover(true)}
      onPointerLeave={hover(false)}
    >
      {cards.map((w) => (
        <Card
          key={w.hwnd}
          w={w}
          onActivate={() => {
            setDismissed(data ?? null);
            cmd.previewActivate(w.hwnd).catch(warn('preview_activate'));
          }}
        />
      ))}
      {more > 0 && (
        <div className={s.more} aria-label={`${more} more windows`}>
          +{more}
        </div>
      )}
    </div>
  );
}

function Card({ w, onActivate }: { w: PreviewWindow; onActivate: () => void }) {
  const title = w.title || 'Untitled window';
  return (
    <div className={s.card} data-minimized={w.minimized ? '' : undefined}>
      <button type="button" className={`${s.bare} ${s.activate}`} aria-label={`Switch to ${title}`} onClick={onActivate}>
        <span className={s.title}>{title}</span>
        <span className={s.thumb} data-preview-slot={String(w.hwnd)} />
      </button>
      <button
        type="button"
        className={`${s.bare} ${s.close}`}
        aria-label={`Close ${title}`}
        title="Close window"
        onClick={() => cmd.previewClose(w.hwnd).catch(warn('preview_close'))}
      >
        <svg viewBox="0 0 10 10" aria-hidden="true">
          <path d="M2 2l6 6M8 2l-6 6" />
        </svg>
      </button>
    </div>
  );
}

const nextFrame: (cb: () => void) => number =
  typeof requestAnimationFrame === 'function' ? (cb) => requestAnimationFrame(cb) : (cb) => window.setTimeout(cb, 16);
const cancelFrame: (id: number) => void =
  typeof cancelAnimationFrame === 'function' ? (id) => cancelAnimationFrame(id) : (id) => window.clearTimeout(id);

/**
 * Reports every thumbnail box (`[data-preview-slot]`) to Rust after each render of new cards and
 * whenever the window is resized, at most once per animation frame.
 */
function useSlotReports(root: RefObject<HTMLDivElement | null>, shown: PreviewWindows | undefined) {
  useLayoutEffect(() => {
    const el = root.current;
    if (!el || !shown) return;
    let frame = 0;
    const report = () => {
      frame = 0;
      const slots: Array<[number, AnchorRect]> = [...el.querySelectorAll<HTMLElement>('[data-preview-slot]')].map((n) => {
        const r = n.getBoundingClientRect();
        return [Number(n.dataset.previewSlot), { x: r.left, y: r.top, width: r.width, height: r.height }];
      });
      cmd.setPreviewSlots(slots).catch(warn('set_preview_slots'));
    };
    const schedule = () => {
      if (!frame) frame = nextFrame(report);
    };
    schedule();
    const ro = typeof ResizeObserver === 'undefined' ? undefined : new ResizeObserver(schedule);
    ro?.observe(el);
    return () => {
      if (frame) cancelFrame(frame);
      ro?.disconnect();
    };
  }, [root, shown]);
}
