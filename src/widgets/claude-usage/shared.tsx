import s from './Tile.module.css';
import type { ClaudeStatus, Limit } from './types';

/** What replaces the numbers when there are none to show; null when the numbers are shown. */
export function statusMessage(status: ClaudeStatus): string | null {
  if (status === 'signed_out') return 'Sign in to Claude Code';
  // expired: nothing the dock can renew with. renew_failed: it tried and is backing off.
  if (status === 'expired' || status === 'renew_failed') return 'Open Claude Code to refresh';
  // The refresh token was rejected: only a new sign-in helps.
  if (status === 'sign_in_again') return 'Open Claude Code to sign in again';
  return null;
}

export function percent(limit: Limit | null): string {
  return limit ? `${Math.round(limit.percent)}%` : '–';
}

/** `css` supplies the `bar` and `barFill` classes, so the popover can size the bar its own way. */
export function Bar({
  label,
  limit,
  css = s,
}: {
  label: string;
  limit: Limit | null;
  css?: Record<string, string>;
}) {
  const pct = limit ? Math.min(100, Math.max(0, Math.round(limit.percent))) : 0;
  return (
    <span
      className={css.bar}
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={pct}
    >
      <span className={css.barFill} style={{ width: `${pct}%` }} />
    </span>
  );
}
