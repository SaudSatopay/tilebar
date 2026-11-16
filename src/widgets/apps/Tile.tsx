import t from '../tile.module.css';
import s from './Tile.module.css';
import type { AppsState } from './types';

/** Start button, pinned apps, then open windows; clicks and menus are wired in Task 9. */
export function Tile({ data }: { data: AppsState | undefined }) {
  return (
    <div className={s.apps} data-state={data ? undefined : 'placeholder'}>
      <button type="button" className={`${t.bare} ${s.start}`} aria-label="Start" title="Start">
        <StartGlyph />
      </button>
      {data?.items.map((item) => (
        <button
          key={item.key}
          type="button"
          className={`${t.bare} ${s.app}`}
          aria-label={item.name}
          title={item.name}
          data-active={item.active ? 'true' : undefined}
        >
          <img className={s.icon} src={item.icon} alt="" draggable={false} />
          {item.running && <span className={s.dot} data-running-dot="" />}
        </button>
      ))}
    </div>
  );
}

/** A generic four-squares glyph (original drawing). */
function StartGlyph() {
  return (
    <svg className={s.glyph} viewBox="0 0 20 20" aria-hidden="true">
      <defs>
        <linearGradient id="start-glyph" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0" stopColor="#fafafa" />
          <stop offset="1" stopColor="#d9d9dc" />
        </linearGradient>
      </defs>
      <g fill="url(#start-glyph)">
        <rect x="0" y="0" width="9.3" height="9.3" rx="1" />
        <rect x="10.7" y="0" width="9.3" height="9.3" rx="1" />
        <rect x="0" y="10.7" width="9.3" height="9.3" rx="1" />
        <rect x="10.7" y="10.7" width="9.3" height="9.3" rx="1" />
      </g>
    </svg>
  );
}
