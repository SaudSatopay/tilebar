import { formatDuration } from '../../lib/format';
import { useMinute } from '../../lib/ticker';
import t from '../tile.module.css';
import s from './Tile.module.css';
import type { ScreenTimeToday } from './types';

const HOURS = Array.from({ length: 24 }, (_, h) => h);
// Bars scale to the day's busiest hour, but never below 20 minutes, so a quiet day stays low.
const MIN_SCALE_SECS = 1200;

export function Tile({ data }: { data: ScreenTimeToday | undefined }) {
  const hour = useMinute().getHours();
  const hourly = data?.hourly ?? [];
  const scale = Math.max(MIN_SCALE_SECS, ...hourly);
  return (
    <div className={`${t.tile} ${s.screen}`} data-state={data ? undefined : 'placeholder'}>
      <Watch />
      <div className={s.text}>
        <span className={s.label}>Screen Time</span>
        <span className={s.value}>{data ? formatDuration(data.total_secs) : '–'}</span>
      </div>
      <div className={s.bars} aria-hidden="true">
        {HOURS.map((h) => {
          const secs = hourly[h] ?? 0;
          return (
            <span
              key={h}
              className={s.bar}
              data-hour={h}
              data-current={h === hour ? 'true' : undefined}
              style={{ height: secs > 0 ? `max(1px, ${Math.min(1, secs / scale) * 100}%)` : 0 }}
            />
          );
        })}
      </div>
    </div>
  );
}

/** Watch glyph (original drawing). */
function Watch() {
  return (
    <svg className={s.watch} viewBox="0 0 19 26" aria-hidden="true">
      <rect x="4.2" y="0" width="10.6" height="7" rx="2.2" fill="#1667d6" />
      <rect x="4.2" y="19" width="10.6" height="7" rx="2.2" fill="#1667d6" />
      <rect x="0.6" y="3.6" width="17.2" height="18.8" rx="5.6" fill="var(--watch-blue)" />
      <rect x="18" y="10" width="1" height="4" rx="0.5" fill="#1667d6" />
      <rect x="2.7" y="5.7" width="13" height="14.6" rx="4" fill="#1a6fe0" />
      <path
        d="M9.2 9v4.2l2.6 1.6"
        fill="none"
        stroke="#0c3f8c"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}
