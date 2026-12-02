import { formatCountdown, formatResetDay, formatTokens } from '../../lib/format';
import { cmd } from '../../lib/ipc';
import { useMinute } from '../../lib/ticker';
import t from '../tile.module.css';
import s from './Popover.module.css';
import { Bar, percent, statusMessage } from './shared';
import sparkleUrl from './sparkle.svg';
import type { ClaudeUsage, Limit } from './types';

/** "Updated just now" / "Updated 3 min ago". */
function updatedText(updatedAt: number | null, now: number): string {
  if (updatedAt === null) return 'Not updated yet';
  const mins = Math.max(0, Math.floor((now - updatedAt) / 60_000));
  return mins === 0 ? 'Updated just now' : `Updated ${mins} min ago`;
}

/** The tile's content, larger, with when it was last updated and a Refresh button. */
export function Popover({ data }: { data: ClaudeUsage | undefined }) {
  const now = useMinute().getTime();
  const message = data ? statusMessage(data.status) : null;
  const failed = data?.status === 'error';
  const top = data?.top_model ?? null;
  return (
    <div className={s.popover} data-state={data ? (failed ? 'error' : undefined) : 'placeholder'}>
      <div className={s.header}>
        <span className={s.glyph}>
          <img className={s.sparkle} src={sparkleUrl} alt="" />
        </span>
        <span className={s.title}>Claude Plan Usage</span>
        {failed && <span className={s.warn} role="img" aria-label="Couldn't refresh usage" />}
      </div>
      {message ? (
        <p className={s.message}>{message}</p>
      ) : (
        <div className={`${s.rows} ${failed ? s.dimmed : ''}`}>
          <LimitRow
            label="Session"
            limit={data?.session ?? null}
            meta={(l) => (l.resets_at == null ? '' : `Resets in ${formatCountdown(l.resets_at, now)}`)}
          />
          <LimitRow
            label="Weekly"
            limit={data?.weekly ?? null}
            meta={(l) => (l.resets_at == null ? '' : `Resets ${formatResetDay(l.resets_at)}`)}
          />
          <div className={s.row}>
            <span className={s.label}>{top ? top.model : '–'}</span>
            <span className={s.value}>{top ? formatTokens(top.tokens) : '–'}</span>
            <span className={s.meta}>most used this week</span>
          </div>
        </div>
      )}
      <div className={s.footer}>
        <span>{updatedText(data?.updated_at ?? null, now)}</span>
        <button type="button" className={`${t.bare} ${s.refresh}`} onClick={() => void cmd.refreshClaude()}>
          Refresh
        </button>
      </div>
    </div>
  );
}

function LimitRow({ label, limit, meta }: { label: string; limit: Limit | null; meta: (l: Limit) => string }) {
  return (
    <div className={s.row}>
      <span className={s.label}>{label}</span>
      <span className={s.value}>{percent(limit)}</span>
      <Bar label={label} limit={limit} css={s} />
      <span className={s.meta}>{limit ? meta(limit) : ''}</span>
    </div>
  );
}
