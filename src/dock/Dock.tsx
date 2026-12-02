import {
  type CSSProperties,
  type MouseEvent,
  type PointerEvent as ReactPointerEvent,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import { useAppearance } from '../lib/appearance';
import { cmd } from '../lib/ipc';
import { moveWidget, removeWidget } from '../lib/layout';
import { withMenu } from '../lib/menuLock';
import { useWidgetState } from '../lib/useWidgetState';
import { StartButton } from '../widgets/apps/Tile';
import { LiveTileScope } from '../widgets/live';
import { DEFAULT_LAYOUT, registry } from '../widgets/registry';
import type { WidgetDef } from '../widgets/types';
import styles from './Dock.module.css';
import { useEdgeDrag } from './useEdgeDrag';
import { useReorder } from './useReorder';
import { useGlassTiles } from './useGlassTiles';

/** `DOCK_SIDE_MARGIN_DIP` in `src-tauri/src/shell/geometry.rs`: Rust never makes the dock window
 * wider than the monitor minus this on each side. */
const DOCK_SIDE_MARGIN = 16;

/** The widest the dock may get, in CSS px; undefined when the screen size is unknown. */
function dockMaxWidth(): number | undefined {
  const w = window.screen?.width ?? 0;
  return w > 2 * DOCK_SIDE_MARGIN ? w - 2 * DOCK_SIDE_MARGIN : undefined;
}

interface DockProps {
  /**
   * Ordered widget ids; ids with no registered widget are skipped. Omitted: the layout from Rust
   * (`dock:layout`, else `get_layout`: the list it starts services from, `config.layout`'s known
   * ids or the default layout), or the default layout if that can't be read, names no known
   * widget, or in mock mode.
   */
  layout?: readonly string[];
  /** Dev-only mock payloads keyed by widget id; replaces IPC for every tile. */
  mockData?: Record<string, unknown>;
}

/** Rust's ordered widget ids (`Vec<String>`), with a snapshot; emitted when the layout changes. */
const LAYOUT_EVENT = 'dock:layout';

const known = (id: string) => Object.prototype.hasOwnProperty.call(registry, id);

/** Edit mode (`dock:edit`): the widget picker is open, so tiles can be removed and reordered. */
const EDIT_EVENT = 'dock:edit';

/** The widget that can be neither removed nor dragged: Start, the running apps, the minimize target. */
const FIXED_ID = 'apps';

/** Edit mode's own elements in a slot (the − badge, the empty-tile chip), which aren't the tile. */
const isEditChrome = (c: Element) => c.hasAttribute('data-edit-badge') || c.hasAttribute('data-edit-chip');

/**
 * Whether the dock has tile slots and every one of them rendered nothing (a hidden battery). Edit
 * mode's remove badges are not tile content.
 */
function noTileRendered(dock: Element): boolean {
  const slots = [...dock.children].filter((c) => c.hasAttribute('data-widget'));
  return slots.length > 0 && slots.every((slot) => [...slot.children].every(isEditChrome));
}

/**
 * `ids` from Rust, or the default layout when they aren't a list or name no known widget: a dock
 * with no tile never reports its width, which would leave an empty glass strip.
 */
function usableLayout(ids: unknown): readonly string[] {
  if (!Array.isArray(ids)) return DEFAULT_LAYOUT;
  if (ids.some(known)) return ids;
  console.warn('config.layout names no known widget; showing the default layout', ids);
  return DEFAULT_LAYOUT;
}

/**
 * `fixed` if given, else the layout from Rust ([`usableLayout`]): `dock:layout` (its snapshot,
 * then each runtime change), falling back to `get_layout`, then to the default layout if that
 * fails. `null` until known.
 */
function useLayout(fixed: readonly string[] | undefined): readonly string[] | null {
  const [loaded, setLoaded] = useState<readonly string[] | null>(null);
  const skip = fixed !== undefined;
  const live = useWidgetState<string[]>(skip ? '' : LAYOUT_EVENT);
  useEffect(() => {
    if (skip) return;
    let active = true;
    cmd.getLayout().then(
      (ids) => {
        if (active) setLoaded(usableLayout(ids));
      },
      (err) => {
        console.warn('get_layout failed; showing the default layout', err);
        if (active) setLoaded(DEFAULT_LAYOUT);
      },
    );
    return () => {
      active = false;
    };
  }, [skip]);
  const followed = useMemo(() => (live === undefined ? null : usableLayout(live)), [live]);
  return fixed ?? followed ?? loaded;
}

export function Dock({ layout: fixed, mockData }: DockProps) {
  const ref = useRef<HTMLDivElement>(null);
  const [maxWidth, setMaxWidth] = useState(dockMaxWidth);
  const layout = useLayout(fixed ?? (mockData ? DEFAULT_LAYOUT : undefined));
  // Mock mode makes no IPC at all (an empty event subscribes to nothing).
  const editing = useWidgetState<{ on: boolean }>(mockData ? '' : EDIT_EVENT)?.on === true;
  // Every tile rendered nothing: show a Start button rather than an empty glass strip, so the
  // dock keeps Start and a target for its right-click menu (Restore taskbar & quit).
  const [bare, setBare] = useState(false);
  useGlassTiles(ref, layout, fixed === undefined);

  // Tiles that render nothing from the start don't resize the dock, so check once laid out too.
  useLayoutEffect(() => {
    if (layout && ref.current) setBare(noTileRendered(ref.current));
  }, [layout]);

  // DPI changes resize the window; Chromium also fires `change` on the screen itself.
  useEffect(() => {
    const update = () => setMaxWidth(dockMaxWidth());
    const screen = window.screen as Screen & Partial<EventTarget>;
    window.addEventListener('resize', update);
    screen.addEventListener?.('change', update);
    return () => {
      window.removeEventListener('resize', update);
      screen.removeEventListener?.('change', update);
    };
  }, []);

  // Rust sizes and centers the dock window to the content's border-box width.
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    let last = 0;
    const ro = new ResizeObserver((entries) => {
      // Still waiting for the layout: don't shrink the window to the empty dock first.
      if (el.childElementCount === 0) return;
      // A tile appearing or disappearing resizes the dock.
      const empty = noTileRendered(el);
      setBare(empty);
      // Nothing rendered yet: wait for the Start fallback rather than size to the bare padding.
      if (empty && !el.querySelector('[data-dock-fallback]')) return;
      const box = entries[entries.length - 1]?.borderBoxSize?.[0];
      const width = Math.ceil(box ? box.inlineSize : el.getBoundingClientRect().width);
      if (width <= 0 || width === last) return;
      last = width;
      cmd.setDockContentWidth(width).catch((err) => console.warn('set_dock_content_width failed', err));
    });
    ro.observe(el, { box: 'border-box' });
    return () => ro.disconnect();
  }, []);

  const defs = (layout ?? []).filter(known).map((id) => registry[id]);

  const saveLayout = (ids: string[]) =>
    cmd.setLayout(ids).catch((err) => console.warn('set_layout failed', err));
  // The dragged slot's index is among the rendered tiles; `layout` may also hold ids this build
  // doesn't render, which keep their places.
  const reorder = useReorder({
    enabled: editing,
    rootRef: ref,
    canDrag: (id) => id !== FIXED_ID,
    onMove: (from, to) => {
      const full = layout ?? [];
      const next = moveWidget(full, full.indexOf(defs[from]?.id), full.indexOf(defs[to]?.id));
      if (next.some((id, i) => id !== full[i])) void saveLayout(next);
    },
  });

  // Edit mode: a press on a tile reorders it. Otherwise a press on the background drags the dock
  // to the other edge.
  const edge = useAppearance()?.edge ?? 'bottom';
  const edgeDrag = useEdgeDrag({ enabled: !editing, rootRef: ref, edge });

  return (
    <div
      ref={ref}
      className={styles.dock}
      data-dock-root=""
      data-edit={editing ? '' : undefined}
      style={maxWidth ? ({ '--dock-max-width': `${maxWidth}px` } as CSSProperties) : undefined}
      onPointerDown={(e) => {
        closePopoverUnlessOnPopoverTile(e);
        reorder.handlers.onPointerDown(e);
        edgeDrag.handlers.onPointerDown(e);
      }}
      onPointerMove={(e) => {
        reorder.handlers.onPointerMove(e);
        edgeDrag.handlers.onPointerMove(e);
      }}
      onPointerUp={(e) => {
        reorder.handlers.onPointerUp(e);
        edgeDrag.handlers.onPointerUp(e);
      }}
      onPointerCancel={() => {
        reorder.handlers.onPointerCancel();
        edgeDrag.handlers.onPointerCancel();
      }}
      onLostPointerCapture={() => {
        reorder.handlers.onLostPointerCapture();
        edgeDrag.handlers.onLostPointerCapture();
      }}
      onContextMenu={(e) => {
        // The right press that cancelled an edge drag must not also pop the dock menu.
        reorder.handlers.onPointerCancel(); // a context menu mid-drag cancels a reorder too
        if (!edgeDrag.swallowContextMenu(e)) onContextMenu(e);
      }}
    >
      {defs.map((def) => (
        <TileSlot
          key={def.id}
          def={def}
          mockData={mockData}
          editing={editing}
          onRemove={def.id === FIXED_ID ? undefined : () => void saveLayout(removeWidget(layout ?? [], def.id))}
        />
      ))}
      {reorder.drag && (
        <div
          className={styles.dropMarker}
          data-drop-marker=""
          style={{ transform: `translateX(${reorder.drag.marker}px)` }}
        />
      )}
      {bare && (
        <div className={styles.fallback} data-dock-fallback="">
          <StartButton />
        </div>
      )}
    </div>
  );
}

/**
 * The dock never takes focus, so pressing it doesn't blur (close) the popover: close it here,
 * except on a popover tile, whose click opens, switches or toggles the popover itself.
 */
function closePopoverUnlessOnPopoverTile(e: ReactPointerEvent) {
  if ((e.target as Element).closest('[data-popover]')) return;
  cmd.hidePopover().catch((err) => console.warn('hide_popover failed', err));
}

/** Opens `def`'s popover above the tile (the slot's rendered element). */
function openPopover(def: WidgetDef, slot: HTMLElement) {
  const r = (slot.firstElementChild ?? slot).getBoundingClientRect();
  const anchor = { x: r.left, y: r.top, width: r.width, height: r.height };
  cmd.showPopover(def.id, anchor).catch((err) => console.warn('show_popover failed', err));
}

/** Edit mode: a click on a tile goes no further; the − badge is not the tile. */
function stopTileClick(e: MouseEvent) {
  if (!(e.target as Element).closest('[data-edit-badge]')) e.stopPropagation();
}

/**
 * One tile. `display: contents`, so a tile that renders nothing leaves no gap. A widget with a
 * Popover opens it on click. In edit mode the slot gets a box for the − badge and the drag, and
 * the tile and its popover go dead: clicks are stopped before they reach the tile.
 */
function TileSlot({
  def,
  mockData,
  editing,
  onRemove,
}: {
  def: WidgetDef;
  mockData?: Record<string, unknown>;
  editing: boolean;
  onRemove?: () => void;
}) {
  const popover = def.Popover !== undefined;
  const ref = useRef<HTMLDivElement>(null);
  // In edit mode, a tile that renders nothing (a battery on a desktop PC) gets a chip with its
  // name, so there is still a box to carry its − badge.
  const [empty, setEmpty] = useState(false);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!editing || !el) {
      setEmpty(false);
      return;
    }
    const check = () => setEmpty([...el.children].every(isEditChrome));
    check();
    const observer = new MutationObserver(check);
    observer.observe(el, { childList: true });
    return () => observer.disconnect();
  }, [editing]);
  return (
    <div
      ref={ref}
      className={styles.slot}
      data-widget={def.id}
      data-popover={popover && !editing ? '' : undefined}
      onClickCapture={editing ? stopTileClick : undefined}
      onClick={popover && !editing ? (e) => openPopover(def, e.currentTarget) : undefined}
    >
      {editing && onRemove && (
        <button
          type="button"
          className={styles.badge}
          data-edit-badge=""
          aria-label={`Remove ${def.name}`}
          onClick={onRemove}
        >
          {'−'}
        </button>
      )}
      {editing && empty && (
        <span className={styles.chip} data-edit-chip="">
          {def.name}
        </span>
      )}
      {mockData ? (
        <def.Tile data={mockData[def.id]} />
      ) : def.event ? (
        <LiveTile def={def} />
      ) : (
        <LiveTileScope>
          <def.Tile data={undefined} />
        </LiveTileScope>
      )}
    </div>
  );
}

/**
 * Right-click outside tiles that own a menu (they call preventDefault) pops the native dock
 * menu, unless another menu is open ([`withMenu`]). `show_dock_menu` resolves once the menu has
 * closed; Rust hands the foreground back itself.
 */
function onContextMenu(e: MouseEvent) {
  if (e.defaultPrevented) return;
  e.preventDefault();
  withMenu(() => cmd.showDockMenu()).catch((err) => console.warn('show_dock_menu failed', err));
}

function LiveTile({ def }: { def: WidgetDef }) {
  const data = useWidgetState<unknown>(def.event);
  return (
    <LiveTileScope>
      <def.Tile data={data} />
    </LiveTileScope>
  );
}
