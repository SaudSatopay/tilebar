import t from '../tile.module.css';
import s from './Tile.module.css';
import type { MediaState } from './types';

export function Tile({ data }: { data: MediaState | undefined }) {
  const art = data?.has_session ? data.art : null;
  if (!data || !art) {
    return (
      <div className={`${t.tile} ${s.media}`} data-state="placeholder">
        <span className={`${s.round} ${s.disc}`} aria-hidden="true" />
      </div>
    );
  }
  const label = `${data.title} — ${data.artist}`;
  return (
    <div className={`${t.tile} ${s.media}`} title={label}>
      <img className={s.round} src={art} alt={label} draggable={false} />
    </div>
  );
}
