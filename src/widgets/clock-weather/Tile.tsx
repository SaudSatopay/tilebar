import { useAppearance } from '../../lib/appearance';
import { formatDate, formatTime } from '../../lib/format';
import { cmd } from '../../lib/ipc';
import { useMinute } from '../../lib/ticker';
import t from '../tile.module.css';
import s from './Tile.module.css';
import { openSettings } from './openSettings';
import type { WeatherState } from './types';
import { weatherIcon } from './weatherIcon';

/**
 * Date and time from the minute ticker (click or Enter/Space opens the notification center);
 * weather from `widget:weather` (Task 14), whose "Set city" button opens Settings instead.
 */
export function Tile({ data }: { data: WeatherState | undefined }) {
  const now = useMinute();
  const { weekday, date } = formatDate(now);
  // 12-hour until the appearance is known (and in mock mode, as in the reference).
  const { time, meridiem } = formatTime(now, useAppearance()?.clock_24h ?? false);
  // Offline keeps the last good value, dimmed; with none yet it shows nothing.
  const showWeather = (data?.status === 'ok' || data?.status === 'offline') && data.temp !== null;
  const dimmed = data?.status === 'offline';
  const noLocation = data?.status === 'no_location';
  const Icon = data && data.code !== null ? weatherIcon(data.code, data.is_day) : null;
  return (
    <div
      className={`${t.tile} ${s.clock}`}
      data-state={data ? undefined : 'placeholder'}
      role="button"
      tabIndex={0}
      aria-label={`Notification center, ${weekday} ${date} ${time}${meridiem ? ` ${meridiem}` : ''}`}
      onClick={openNotificationCenter}
      onKeyDown={(e) => {
        // Only the tile itself: Enter/Space on the nested "Set city" button is that button's.
        if (e.target === e.currentTarget && (e.key === 'Enter' || e.key === ' ')) {
          e.preventDefault();
          openNotificationCenter();
        }
      }}
    >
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
        <span className={s.weather} data-dimmed={dimmed ? '' : undefined}>
          {noLocation && (
            <button
              type="button"
              className={s.setCity}
              onClick={(e) => {
                // The tile's own click opens the notification center; this one opens Settings only.
                e.stopPropagation();
                openSettings();
              }}
            >
              Set city
            </button>
          )}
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

function openNotificationCenter(): void {
  cmd.notificationCenter().catch((err) => console.warn('notification_center failed', err));
}
