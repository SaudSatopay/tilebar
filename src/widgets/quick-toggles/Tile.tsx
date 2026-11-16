import { Bluetooth, ChevronRight, Wifi, type LucideIcon } from 'lucide-react';
import t from '../tile.module.css';
import s from './Tile.module.css';
import type { RadiosState } from './types';

export function Tile({ data }: { data: RadiosState | undefined }) {
  if (!data) {
    return (
      <div className={`${t.tile} ${s.toggles}`} data-state="placeholder">
        <span className={s.pill} />
        <span className={s.pill} />
      </div>
    );
  }
  if (data.wifi === null && data.bluetooth === null) return null;
  return (
    <div className={`${t.tile} ${s.toggles}`}>
      {data.wifi !== null && <Pill label="Wi-Fi" Icon={Wifi} on={data.wifi} />}
      {data.bluetooth !== null && <Pill label="Bluetooth" Icon={Bluetooth} on={data.bluetooth} />}
    </div>
  );
}

/** Pill body toggles the radio; the chevron opens its Windows settings page (wired in Task 11). */
function Pill({ label, Icon, on }: { label: string; Icon: LucideIcon; on: boolean }) {
  return (
    <span className={`${s.pill} ${on ? s.on : ''}`}>
      <button type="button" className={`${t.bare} ${s.half}`} aria-label={label} aria-pressed={on}>
        <Icon size={14} strokeWidth={2.2} />
      </button>
      <span className={s.divider} aria-hidden="true" />
      <button type="button" className={`${t.bare} ${s.half}`} aria-label={`${label} settings`}>
        <ChevronRight size={14} strokeWidth={2.2} />
      </button>
    </span>
  );
}
