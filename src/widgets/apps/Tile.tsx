import { useState, type WheelEvent } from 'react';
import { cmd } from '../../lib/ipc';
import t from '../tile.module.css';
import { showAppMenu } from './menu';
import s from './Tile.module.css';
import type { AppItem, AppsState } from './types';

/**
 * The Start button, then pinned apps and open windows (spec §5.4). When the dock runs out of
 * room the apps scroll sideways; the Start button stays put.
 */
export function Tile({ data }: { data: AppsState | undefined }) {
  const items = data?.items ?? [];
  return (
    <div className={s.apps} data-state={data ? undefined : 'placeholder'}>
      <StartButton />
      {items.length > 0 && (
        <div className={s.scroller} data-apps-scroll="" onWheel={scrollSideways}>
          {items.map((item) => (
            <AppButton key={item.key} item={item} />
          ))}
        </div>
      )}
    </div>
  );
}

/** Toggles the Start menu. Also the dock's fallback when no tile renders anything. */
export function StartButton() {
  return (
    <button
      type="button"
      className={`${t.bare} ${s.start}`}
      aria-label="Start"
      title="Start"
      onClick={() => cmd.startMenu().catch(warn('start_menu'))}
    >
      <StartGlyph />
    </button>
  );
}

function AppButton({ item }: { item: AppItem }) {
  return (
    <button
      type="button"
      className={`${t.bare} ${s.app}`}
      aria-label={item.name}
      title={item.name}
      data-active={item.active ? 'true' : undefined}
      onClick={() => cmd.appClick(item.key).catch(warn('app_click'))}
      onContextMenu={(e) => {
        e.preventDefault();
        showAppMenu(item).catch(warn('app menu'));
      }}
    >
      {/* Keyed by URL so a new icon gets a fresh load (and a fresh failure state). */}
      <AppIcon key={item.icon} src={item.icon} name={item.name} />
      {item.running && <span className={s.dot} data-running-dot="" />}
    </button>
  );
}

/** The app's icon; its first letter on a neutral square when it has none or it fails to load. */
function AppIcon({ src, name }: { src: string; name: string }) {
  const [failed, setFailed] = useState(false);
  if (src && !failed) {
    return <img className={s.icon} src={src} alt="" draggable={false} onError={() => setFailed(true)} />;
  }
  const letter = Array.from(name.trim())[0]?.toUpperCase();
  return (
    <span className={s.letter} data-icon-placeholder="" aria-hidden="true">
      {letter ?? <AppGlyph />}
    </span>
  );
}

/** Mouse wheels scroll vertically but the apps overflow sideways. Sideways gestures (touchpads,
 * tilt wheels) are left to the browser's own scrolling. */
function scrollSideways(e: WheelEvent<HTMLDivElement>) {
  if (Math.abs(e.deltaY) <= Math.abs(e.deltaX)) return;
  const el = e.currentTarget;
  const unit = e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? el.clientWidth : 1;
  el.scrollLeft += e.deltaY * unit;
}

const warn = (what: string) => (err: unknown) => console.warn(`${what} failed`, err);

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

/** A generic window outline, for an app with no name to take a letter from. */
function AppGlyph() {
  return (
    <svg className={s.appGlyph} viewBox="0 0 16 16" aria-hidden="true">
      <rect x="1.5" y="2.5" width="13" height="11" rx="2" fill="none" stroke="currentColor" />
      <path d="M1.5 5.5h13" stroke="currentColor" />
    </svg>
  );
}
