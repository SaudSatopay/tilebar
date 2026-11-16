import { formatDate, formatTime } from '../../lib/format';
import { useMinute } from '../../lib/ticker';
import t from '../tile.module.css';
import s from './Tile.module.css';
import type { WeatherState } from './types';
import { weatherIcon } from './weatherIcon';

/** Date and time from the minute ticker; weather from `widget:weather` (Task 14). */
export function Tile({ data }: { data: WeatherState | undefined }) {
  const now = useMinute();
  const { weekday, date } = formatDate(now);
  const { time, meridiem } = formatTime(now);
  const showWeather = data?.status === 'ok' && data.temp !== null;
  const Icon = data && data.code !== null ? weatherIcon(data.code, data.is_day) : null;
  return (
    <div className={`${t.tile} ${s.clock}`} data-state={data ? undefined : 'placeholder'}>
      <div className={s.left}>
        <span className={s.weekday}>{weekday}</span>
        <span className={s.date}>{date}</span>
      </div>
      <span className={s.divider} aria-hidden="true" />
      <div className={s.right}>
        <span className={s.timeRow}>
          <span className={s.time}>{time}</span>
          {meridiem && <span className={s.meridiem}>{meridiem}</span>}
        </span>
        <span className={s.weather}>
          {showWeather && (
            <>
              {Icon && <Icon className={s.weatherIcon} />}
              <span>{Math.round(data.temp as number)}°</span>
            </>
          )}
        </span>
      </div>
    </div>
  );
}
