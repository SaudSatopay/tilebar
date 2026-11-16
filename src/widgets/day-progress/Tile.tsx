import { DAY_DOTS, dayProgress, formatDate } from '../../lib/format';
import { useMinute } from '../../lib/ticker';
import t from '../tile.module.css';
import s from './Tile.module.css';

const DOTS = Array.from({ length: DAY_DOTS }, (_, i) => i);

/** Frontend-only: runs on the shared minute ticker, so it never receives data. */
export function Tile(_props: { data: undefined }) {
  const now = useMinute();
  const { percent, filledDots } = dayProgress(now);
  return (
    <div className={`${t.tile} ${s.day}`} title={`${percent}% of the day`}>
      <div className={s.grid} aria-hidden="true">
        {DOTS.map((i) => (
          <span key={i} className={s.dot} data-dot={i < filledDots ? 'on' : 'off'} />
        ))}
      </div>
      <div className={s.foot}>
        <span className={s.date}>{formatDate(now).date}</span>
        <span className={s.pct}>{percent}%</span>
      </div>
    </div>
  );
}
