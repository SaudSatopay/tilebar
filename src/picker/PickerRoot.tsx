import { Component, type ReactNode, useEffect, useMemo, useState } from 'react';
import { addWidget } from '../lib/layout';
import { cmd } from '../lib/ipc';
import { useWidgetState } from '../lib/useWidgetState';
import { mockData } from '../test/fixtures';
import { DEFAULT_LAYOUT, registry } from '../widgets/registry';
import type { WidgetDef } from '../widgets/types';
import s from './Picker.module.css';

/** Rust's ordered widget ids; emitted when the layout changes. */
const LAYOUT_EVENT = 'dock:layout';

const matches = (def: WidgetDef, q: string) =>
  [def.id, def.name, def.description, def.group].some((t) => t.toLowerCase().includes(q));

/** Widgets by `group`, in registry order. */
function groups(defs: readonly WidgetDef[]): Array<[string, WidgetDef[]]> {
  const by = new Map<string, WidgetDef[]>();
  for (const def of defs) by.set(def.group, [...(by.get(def.group) ?? []), def]);
  return [...by];
}

/**
 * The widget picker window (label `picker`): a search box and a card per widget, by group. While
 * it is open Rust has the dock in edit mode (`dock:edit`).
 */
export function PickerRoot() {
  const live = useWidgetState<string[]>(LAYOUT_EVENT);
  const [loaded, setLoaded] = useState<readonly string[] | null>(null);
  const [query, setQuery] = useState('');
  const [error, setError] = useState<string | null>(null);

  // `dock:layout` replays its snapshot on mount; this covers a window opened before the first emit.
  useEffect(() => {
    let active = true;
    cmd.getLayout().then(
      (ids) => active && setLoaded(ids),
      (err) => console.warn('get_layout failed', err),
    );
    return () => {
      active = false;
    };
  }, []);
  const layout: readonly string[] = live ?? loaded ?? [];

  const q = query.trim().toLowerCase();
  const sections = useMemo(
    () => groups(Object.values(registry).filter((def) => !q || matches(def, q))),
    [q],
  );

  const add = (id: string) => {
    setError(null);
    cmd.setLayout(addWidget(layout, id, DEFAULT_LAYOUT)).then(setLoaded, (err) => {
      console.warn('set_layout failed', err);
      setError(String(err));
    });
  };

  return (
    <main className={s.page}>
      <h1 className={s.title}>Widgets</h1>
      <p className={s.hint}>Add widgets here. On the dock, drag a tile to move it, or press − to remove it.</p>
      <input
        type="search"
        className={s.search}
        aria-label="Search widgets"
        placeholder="Search widgets"
        value={query}
        onChange={(e) => setQuery(e.target.value)}
      />
      {error && (
        <p className={s.error} role="alert">
          {error}
        </p>
      )}
      {sections.map(([group, defs]) => (
        <section key={group} className={s.section} aria-labelledby={`group-${group}`}>
          <h2 id={`group-${group}`} className={s.heading}>
            {group}
          </h2>
          <ul className={s.cards}>
            {defs.map((def) => (
              <Card key={def.id} def={def} added={layout.includes(def.id)} onAdd={() => add(def.id)} />
            ))}
          </ul>
        </section>
      ))}
      {sections.length === 0 && <p className={s.empty}>No widgets match "{query.trim()}".</p>}
    </main>
  );
}

function Card({ def, added, onAdd }: { def: WidgetDef; added: boolean; onAdd: () => void }) {
  const data = def.previewData ?? mockData[def.id];
  return (
    <li className={s.card} data-widget-card={def.id}>
      {/* A static drawing of the tile: inert, so nothing in it is clickable, focusable or read out. */}
      <div className={s.preview} aria-hidden="true" inert>
        <PreviewBoundary>
          <def.Tile data={data} />
        </PreviewBoundary>
      </div>
      <div className={s.text}>
        <span className={s.name}>{def.name}</span>
        <span className={s.desc}>{def.description}</span>
      </div>
      <button
        type="button"
        className={s.add}
        disabled={added}
        aria-label={`${added ? 'Added' : 'Add'} ${def.name}`}
        onClick={onAdd}
      >
        {added ? 'Added' : 'Add'}
      </button>
    </li>
  );
}

/** A tile that throws while drawing its preview must not blank the picker. */
class PreviewBoundary extends Component<{ children: ReactNode }, { failed: boolean }> {
  state = { failed: false };
  static getDerivedStateFromError() {
    return { failed: true };
  }
  componentDidCatch(err: unknown) {
    console.warn('picker preview failed', err);
  }
  render() {
    return this.state.failed ? null : this.props.children;
  }
}
