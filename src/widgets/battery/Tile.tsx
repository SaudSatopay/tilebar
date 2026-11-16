import { cmd } from '../../lib/ipc';
import t from '../tile.module.css';
import s from './Tile.module.css';
import type { BatteryState } from './types';

const BATTERY_SETTINGS = 'ms-settings:batterysaver';

export function Tile({ data }: { data: BatteryState | undefined }) {
  if (!data) {
    return (
      <div className={`${t.tile} ${s.battery}`} data-state="placeholder">
        <span className={s.value}>–</span>
      </div>
    );
  }
  // No battery (desktop PC): the tile hides itself.
  if (!data.present) return null;
  const label = `Battery ${data.percent}%${data.charging ? ', charging' : ''}`;
  return (
    <button
      type="button"
      className={`${t.tile} ${t.bare} ${s.battery} ${s.filled} ${data.charging ? s.charging : ''}`}
      title={label}
      aria-label={label}
      onClick={() => cmd.openSettings(BATTERY_SETTINGS).catch((err) => console.warn('open_settings failed', err))}
    >
      {data.charging && <Bolt />}
      <span className={s.value}>{data.percent}</span>
    </button>
  );
}

function Bolt() {
  return (
    <svg className={s.bolt} viewBox="0 0 10 14" role="img" aria-label="Charging">
      <path d="M6.2 0.4 1 7.6h3.3L3.6 13.6 9 6.1H5.6z" fill="currentColor" />
    </svg>
  );
}
