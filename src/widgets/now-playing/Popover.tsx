import { Pause, Play, SkipBack, SkipForward } from 'lucide-react';
import { cmd } from '../../lib/ipc';
import t from '../tile.module.css';
import s from './Popover.module.css';
import type { MediaCmd, MediaState } from './types';

function send(command: MediaCmd) {
  cmd.mediaCommand(command).catch((err) => console.warn('media_command failed', err));
}

/**
 * Cover, title, artist and transport controls. The card is the same size with or without a
 * session, so the popover window never resizes as data arrives.
 */
export function Popover({ data }: { data: MediaState | undefined }) {
  const live = data?.has_session ? data : null;
  const playing = live?.playing ?? false;
  return (
    <div className={s.card}>
      {live?.art ? (
        <img className={s.art} src={live.art} alt={live.title ? `Cover of ${live.title}` : 'Cover art'} draggable={false} />
      ) : (
        <span className={`${s.art} ${s.disc}`} data-art="placeholder" aria-hidden="true" />
      )}
      <div className={s.body}>
        <div className={s.title} title={live?.title}>
          {live ? live.title : 'Nothing playing'}
        </div>
        <div className={s.artist} title={live?.artist}>
          {live?.artist}
        </div>
        <div className={s.controls}>
          <button
            type="button"
            className={`${t.bare} ${s.button}`}
            aria-label="Previous"
            disabled={!live}
            onClick={() => send('prev')}
          >
            <SkipBack size={18} fill="currentColor" strokeWidth={2} />
          </button>
          <button
            type="button"
            className={`${t.bare} ${s.button} ${s.play}`}
            aria-label={playing ? 'Pause' : 'Play'}
            disabled={!live}
            onClick={() => send('play_pause')}
          >
            {playing ? (
              <Pause size={18} fill="currentColor" strokeWidth={2} />
            ) : (
              <Play size={18} fill="currentColor" strokeWidth={2} className={s.playGlyph} />
            )}
          </button>
          <button
            type="button"
            className={`${t.bare} ${s.button}`}
            aria-label="Next"
            disabled={!live}
            onClick={() => send('next')}
          >
            <SkipForward size={18} fill="currentColor" strokeWidth={2} />
          </button>
        </div>
      </div>
    </div>
  );
}
