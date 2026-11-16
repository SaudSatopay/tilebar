import { useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { listen } from '@tauri-apps/api/event';
import type { PopoverShow } from '../lib/bindings/PopoverShow';
import { cmd, snapshot } from '../lib/ipc';
import { useWidgetState } from '../lib/useWidgetState';
import { registry } from '../widgets/registry';
import type { WidgetDef } from '../widgets/types';
import styles from './PopoverRoot.module.css';

const SHOW_EVENT = 'popover:show';

/** The widget to show; `seq` changes on every show, even of the same widget. */
interface Shown {
  widget: string;
  seq: number;
}

/** Each `popover:show`, or the last one's snapshot if it fired before this window loaded. */
function useShown(): Shown | null {
  const [shown, setShown] = useState<Shown | null>(null);

  useEffect(() => {
    let active = true;
    let gotEvent = false;
    let seq = 0;
    let unlisten: (() => void) | undefined;
    const take = (p: PopoverShow) => setShown({ widget: p.widget, seq: ++seq });

    // Subscribe first, then fetch the snapshot, as in useWidgetState.
    listen<PopoverShow>(SHOW_EVENT, (e) => {
      if (!active) return;
      gotEvent = true;
      take(e.payload);
    })
      .then((fn) => {
        if (!active) {
          fn();
          return;
        }
        unlisten = fn;
        return snapshot<PopoverShow>(SHOW_EVENT).then((s) => {
          if (active && !gotEvent && s) take(s);
        });
      })
      .catch((err) => console.error('popover: listening for popover:show failed', err));

    return () => {
      active = false;
      unlisten?.();
    };
  }, []);

  return shown;
}

/**
 * The popover window. Renders `widgets[widget].Popover` with that widget's `useWidgetState`, for
 * any widget that defines a Popover. Every such widget stays subscribed while the window lives,
 * so a popover opens with current data instead of a loading state.
 */
export function PopoverRoot({ widgets = registry }: { widgets?: Record<string, WidgetDef> }) {
  const shown = useShown();
  const defs = useMemo(() => Object.values(widgets).filter((d) => d.Popover), [widgets]);
  const known = shown !== null && defs.some((d) => d.id === shown.widget);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') cmd.hidePopover().catch((err) => console.warn('hide_popover failed', err));
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  // Nothing to show for this widget: let Rust drop the pending popover.
  useEffect(() => {
    if (shown && !known) cmd.hidePopover().catch((err) => console.warn('hide_popover failed', err));
  }, [shown, known]);

  return (
    <>
      {defs.map((def) => (
        <Slot key={def.id} def={def} seq={shown?.widget === def.id ? shown.seq : null} />
      ))}
    </>
  );
}

/** One popover-capable widget: subscribed always, rendered only while shown (`seq` set). */
function Slot({ def, seq }: { def: WidgetDef; seq: number | null }) {
  return def.event ? <LiveSlot def={def} seq={seq} /> : <Content def={def} data={undefined} seq={seq} />;
}

function LiveSlot({ def, seq }: { def: WidgetDef; seq: number | null }) {
  const data = useWidgetState<unknown>(def.event);
  return <Content def={def} data={data} seq={seq} />;
}

function Content({ def, data, seq }: { def: WidgetDef; data: unknown; seq: number | null }) {
  if (seq === null || !def.Popover) return null;
  return (
    <Panel widget={def.id} seq={seq}>
      <def.Popover data={data} />
    </Panel>
  );
}

/** Reports the panel's size (CSS px, rounded up); 0 × 0 (not laid out) is not reported. */
function report(el: HTMLElement, widget: string): string | null {
  const r = el.getBoundingClientRect();
  const width = Math.ceil(r.width);
  const height = Math.ceil(r.height);
  if (width <= 0 || height <= 0) return null;
  cmd.setPopoverContentSize(widget, width, height).catch((err) => console.warn('set_popover_content_size failed', err));
  return `${width}x${height}`;
}

/**
 * The glass panel the window is sized to. It reports its size synchronously after every show
 * (a layout effect works in the hidden window, where no frames run; Rust shows the window on
 * that report) and again whenever its content resizes while shown.
 */
function Panel({ widget, seq, children }: { widget: string; seq: number; children: ReactNode }) {
  const ref = useRef<HTMLDivElement>(null);
  const last = useRef<string | null>(null);

  useLayoutEffect(() => {
    if (ref.current) last.current = report(ref.current, widget);
  }, [widget, seq]);

  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const ro = new ResizeObserver(() => {
      const r = el.getBoundingClientRect();
      if (`${Math.ceil(r.width)}x${Math.ceil(r.height)}` !== last.current) last.current = report(el, widget);
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [widget]);

  return (
    <div ref={ref} className={styles.panel}>
      {children}
    </div>
  );
}
