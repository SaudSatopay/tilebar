import { Bluetooth, ChevronRight, Wifi, type LucideIcon } from 'lucide-react';
import type { RadioKind } from '../../lib/bindings/RadioKind';
import { cmd } from '../../lib/ipc';
import t from '../tile.module.css';
import s from './Tile.module.css';
import type { RadiosState } from './types';

const WIFI_SETTINGS = 'ms-settings:network-wifi';
const BLUETOOTH_SETTINGS = 'ms-settings:bluetooth';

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
      {data.wifi !== null && (
        <Pill kind="wifi" label="Wi-Fi" Icon={Wifi} on={data.wifi} settingsUri={WIFI_SETTINGS} />
      )}
      {data.bluetooth !== null && (
        <Pill kind="bluetooth" label="Bluetooth" Icon={Bluetooth} on={data.bluetooth} settingsUri={BLUETOOTH_SETTINGS} />
      )}
    </div>
  );
}

/** Pill body toggles the radio; the chevron opens its Windows settings page. */
function Pill({
  kind,
  label,
  Icon,
  on,
  settingsUri,
}: {
  kind: RadioKind;
  label: string;
  Icon: LucideIcon;
  on: boolean;
  settingsUri: string;
}) {
  return (
    <span className={`${s.pill} ${on ? s.on : ''}`}>
      <button
        type="button"
        className={`${t.bare} ${s.half}`}
        aria-label={label}
        aria-pressed={on}
        onClick={() => cmd.setRadio(kind, !on).catch((err) => console.warn('set_radio failed', err))}
      >
        <Icon size={14} strokeWidth={2.2} />
      </button>
      <span className={s.divider} aria-hidden="true" />
      <button
        type="button"
        className={`${t.bare} ${s.half}`}
        aria-label={`${label} settings`}
        onClick={() => cmd.openSettings(settingsUri).catch((err) => console.warn('open_settings failed', err))}
      >
        <ChevronRight size={14} strokeWidth={2.2} />
      </button>
    </span>
  );
}
