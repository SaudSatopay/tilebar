import type { CSSProperties } from 'react';
import { Volume, Volume1, Volume2, VolumeX } from 'lucide-react';
import t from '../tile.module.css';
import s from './Tile.module.css';
import type { AudioState } from './types';

function speakerIcon(volume: number, muted: boolean) {
  if (muted || volume <= 0) return VolumeX;
  if (volume < 0.34) return Volume;
  if (volume < 0.67) return Volume1;
  return Volume2;
}

export function Tile({ data }: { data: AudioState | undefined }) {
  if (!data) {
    return (
      <div className={`${t.tile} ${s.audio}`} data-state="placeholder">
        <div className={s.top}>
          <span className={s.icon}>
            <Volume size={10} strokeWidth={2.4} />
          </span>
          <span className={s.name}>Audio</span>
        </div>
        <div className={s.track} />
      </div>
    );
  }
  const level = Math.min(1, Math.max(0, data.volume));
  const pct = Math.round(level * 100);
  const Icon = speakerIcon(level, data.muted);
  return (
    <div className={`${t.tile} ${s.audio} ${data.muted ? s.muted : ''}`}>
      <div className={s.top}>
        <span className={s.icon}>
          <Icon size={10} strokeWidth={2.4} role="img" aria-label={data.muted ? 'Muted' : 'Volume'} />
        </span>
        <span className={s.name} title={data.device_name}>
          {data.device_name}
        </span>
        <span className={s.pct}>{pct}%</span>
      </div>
      <div
        className={s.track}
        role="slider"
        aria-label="Volume"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={pct}
        style={{ '--level': level } as CSSProperties}
      >
        <span className={s.fill} />
        <span className={s.knob} />
      </div>
    </div>
  );
}
