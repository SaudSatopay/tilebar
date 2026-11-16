import { type MouseEvent, useLayoutEffect, useRef } from 'react';
import { cmd } from '../lib/ipc';
import { useWidgetState } from '../lib/useWidgetState';
import { DEFAULT_LAYOUT, registry } from '../widgets/registry';
import type { WidgetDef } from '../widgets/types';
import styles from './Dock.module.css';

interface DockProps {
  /** Ordered widget ids; unknown ids are skipped. */
  layout?: readonly string[];
  /** Dev-only mock payloads keyed by widget id; replaces IPC for every tile. */
  mockData?: Record<string, unknown>;
}

export function Dock({ layout = DEFAULT_LAYOUT, mockData }: DockProps) {
  const ref = useRef<HTMLDivElement>(null);

  // Rust sizes and centers the dock window to the content's border-box width.
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    let last = 0;
    const ro = new ResizeObserver((entries) => {
      const box = entries[entries.length - 1]?.borderBoxSize?.[0];
      const width = Math.ceil(box ? box.inlineSize : el.getBoundingClientRect().width);
      if (width <= 0 || width === last) return;
      last = width;
      cmd.setDockContentWidth(width).catch((err) => console.warn('set_dock_content_width failed', err));
    });
    ro.observe(el, { box: 'border-box' });
    return () => ro.disconnect();
  }, []);

  const defs = layout.map((id) => registry[id]).filter((d): d is WidgetDef => d !== undefined);

  return (
    <div ref={ref} className={styles.dock} onContextMenu={onContextMenu}>
      {defs.map((def) => (
        <TileSlot key={def.id} def={def} mockData={mockData} />
      ))}
    </div>
  );
}

/** One tile. `display: contents`, so a tile that renders nothing leaves no gap. */
function TileSlot({ def, mockData }: { def: WidgetDef; mockData?: Record<string, unknown> }) {
  return (
    <div className={styles.slot} data-widget={def.id}>
      {mockData ? (
        <def.Tile data={mockData[def.id]} />
      ) : def.event ? (
        <LiveTile def={def} />
      ) : (
        <def.Tile data={undefined} />
      )}
    </div>
  );
}

/** Right-click outside tiles that own a menu (they call preventDefault) pops the native dock menu. */
function onContextMenu(e: MouseEvent) {
  if (e.defaultPrevented) return;
  e.preventDefault();
  cmd.showDockMenu().catch((err) => console.warn('show_dock_menu failed', err));
}

function LiveTile({ def }: { def: WidgetDef }) {
  const data = useWidgetState<unknown>(def.event);
  return <def.Tile data={data} />;
}
