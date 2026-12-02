import type { MouseEvent } from 'react';
import { cmd } from '../../lib/ipc';
import t from '../tile.module.css';
import s from './Tile.module.css';

/**
 * The tray button (v2 spec §5.10): opens Windows' own hidden-icons panel next to this tile. Rust
 * places the panel above it (below it for a top dock); a second click closes it.
 */
export function Tile(_props: { data: undefined }) {
  return (
    <button
      type="button"
      className={`${t.tile} ${t.bare} ${s.tray}`}
      aria-label="Show hidden icons"
      title="Show hidden icons"
      onClick={onClick}
    >
      <svg className={s.glyph} viewBox="0 0 12 12" aria-hidden="true">
        <path d="M2.5 7.5 6 4l3.5 3.5" />
      </svg>
    </button>
  );
}

function onClick(e: MouseEvent<HTMLButtonElement>) {
  const r = e.currentTarget.getBoundingClientRect();
  const anchor = { x: r.left, y: r.top, width: r.width, height: r.height };
  cmd.trayClick(anchor).catch((err) => console.warn('tray_click failed', err));
}
