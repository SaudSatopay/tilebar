import t from '../tile.module.css';
import s from './Tile.module.css';
import type { BatteryState } from './types';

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
  return (
    <div
      className={`${t.tile} ${s.battery} ${s.filled} ${data.charging ? s.charging : ''}`}
      title={`Battery ${data.percent}%${data.charging ? ', charging' : ''}`}
    >
      {data.charging && <Bolt />}
      <span className={s.value}>{data.percent}</span>
    </div>
  );
}

function Bolt() {
  return (
    <svg className={s.bolt} viewBox="0 0 10 14" role="img" aria-label="Charging">
      <path d="M6.2 0.4 1 7.6h3.3L3.6 13.6 9 6.1H5.6z" fill="currentColor" />
    </svg>
  );
}
