import { formatDuration } from '../../lib/format';
import s from './Popover.module.css';
import type { ScreenTimeToday } from './types';

/**
 * Today's total and the busiest apps. The card reserves room for the full list, so the popover
 * window keeps its size as data arrives or the list grows.
 */
export function Popover({ data }: { data: ScreenTimeToday | undefined }) {
  const apps = data?.top_apps ?? [];
  const busiest = Math.max(1, ...apps.map((a) => a.secs));
  return (
    <div className={s.popover}>
      <div className={s.header}>
        <span className={s.title}>Screen Time</span>
        <span className={s.when}>Today</span>
        <span className={s.total}>{data ? formatDuration(data.total_secs) : '–'}</span>
      </div>
      <ul className={s.list}>
        {apps.map((app) => (
          <li key={app.name} className={s.row}>
            <span className={s.name} title={app.name}>
              {app.name}
            </span>
            <span className={s.time}>{formatDuration(app.secs)}</span>
            <span className={s.track} aria-hidden="true">
              <span className={s.fill} style={{ width: `${Math.max(2, (app.secs / busiest) * 100)}%` }} />
            </span>
          </li>
        ))}
      </ul>
      {data && apps.length === 0 && <div className={s.empty}>No activity yet today</div>}
    </div>
  );
}
