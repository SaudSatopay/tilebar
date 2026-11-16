import { formatCountdown, formatResetDay, formatTokens } from '../../lib/format';
import { useMinute } from '../../lib/ticker';
import t from '../tile.module.css';
import s from './Tile.module.css';
import type { ClaudeUsage, Limit } from './types';

/** Session and weekly plan limits plus the week's most-used model. Status variants: Task 15. */
export function Tile({ data }: { data: ClaudeUsage | undefined }) {
  const now = useMinute().getTime();
  const session = data?.session ?? null;
  const weekly = data?.weekly ?? null;
  const top = data?.top_model ?? null;
  return (
    <div className={`${t.tile} ${s.claude}`} data-state={data ? undefined : 'placeholder'}>
      <span className={s.glyph}>
        <Sparkle />
      </span>
      <div className={s.grid}>
        <span className={s.label}>Session</span>
        <Bar label="Session" limit={session} />
        <span className={s.meta}>{session ? formatCountdown(session.resets_at, now) : ''}</span>
        <span className={s.value}>{percent(session)}</span>

        <span className={s.label}>Weekly</span>
        <Bar label="Weekly" limit={weekly} />
        <span className={s.meta}>{weekly ? formatResetDay(weekly.resets_at) : ''}</span>
        <span className={s.value}>{percent(weekly)}</span>

        <span className={s.label}>{top ? top.model : '–'}</span>
        <span className={`${s.meta} ${s.wide}`}>most used</span>
        <span className={s.value}>{top ? formatTokens(top.tokens) : '–'}</span>
      </div>
    </div>
  );
}

function percent(limit: Limit | null): string {
  return limit ? `${Math.round(limit.percent)}%` : '–';
}

function Bar({ label, limit }: { label: string; limit: Limit | null }) {
  const pct = limit ? Math.min(100, Math.max(0, Math.round(limit.percent))) : 0;
  return (
    <span
      className={s.bar}
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={pct}
    >
      <span className={s.barFill} style={{ width: `${pct}%` }} />
    </span>
  );
}

// Original sparkle: twelve evenly spaced, round-capped rays of three lengths around a solid core.
const RAYS = Array.from({ length: 12 }, (_, i) => {
  const a = (i * 30 - 90) * (Math.PI / 180);
  const r = [13, 10.6, 11.8][i % 3];
  const p = (v: number) => Math.round(v * 100) / 100;
  return { x1: p(Math.cos(a) * 5), y1: p(Math.sin(a) * 5), x2: p(Math.cos(a) * r), y2: p(Math.sin(a) * r) };
});

function Sparkle() {
  return (
    <svg className={s.sparkle} viewBox="-15 -15 30 30" aria-hidden="true">
      <g stroke="currentColor" strokeWidth="2.5" strokeLinecap="round">
        {RAYS.map((l, i) => (
          <line key={i} {...l} />
        ))}
      </g>
      <circle r="4.6" fill="currentColor" />
    </svg>
  );
}
