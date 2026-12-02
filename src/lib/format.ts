// Pure formatters for tile text. Dates and times use Intl with the system locale; the test
// setup pins it to en-US through setFormatLocale.

let locale: string | undefined;
const cache = new Map<string, Intl.DateTimeFormat>();

/** Overrides the formatting locale (undefined = system). Tests pin en-US. */
export function setFormatLocale(next: string | undefined): void {
  locale = next;
  cache.clear();
}

function dtf(key: string, options: Intl.DateTimeFormatOptions): Intl.DateTimeFormat {
  let f = cache.get(key);
  if (!f) {
    f = new Intl.DateTimeFormat(locale, options);
    cache.set(key, f);
  }
  return f;
}

/** `8640` → `2h 24m`; under an hour → `45m`. Seconds are dropped. */
export function formatDuration(secs: number): string {
  const total = Number.isFinite(secs) && secs > 0 ? Math.floor(secs / 60) : 0;
  const h = Math.floor(total / 60);
  const m = total % 60;
  return h > 0 ? `${h}h ${m}m` : `${m}m`;
}

/** `950_000` → `950K`, `48_100_000` → `48.1M`, `1e9` → `1.0B`. */
export function formatTokens(n: number): string {
  if (!Number.isFinite(n) || n < 1000) return String(Math.max(0, Math.round(n || 0)));
  const k = Math.round(n / 1e3);
  if (k < 1000) return `${k}K`;
  const m = (n / 1e6).toFixed(1);
  if (Number(m) < 1000) return `${m}M`;
  return `${(n / 1e9).toFixed(1)}B`;
}

export const DAY_DOTS = 30;

/** Share of the local day elapsed, floored, and how many of the 30 dots that fills. */
export function dayProgress(d: Date): { percent: number; filledDots: number } {
  const minutes = d.getHours() * 60 + d.getMinutes();
  const percent = Math.floor((minutes * 100) / 1440);
  return { percent, filledDots: Math.floor((percent * DAY_DOTS) / 100) };
}

/** Time left until `resetsAt` (unix ms), e.g. `2h 59m`. */
export function formatCountdown(resetsAt: number, now: number): string {
  return formatDuration((resetsAt - now) / 1000);
}

/** `13 Tue`: day of month, then the short weekday. */
export function formatResetDay(resetsAt: number): string {
  const d = new Date(resetsAt);
  return `${d.getDate()} ${dtf('wd-short', { weekday: 'short' }).format(d)}`;
}

/** `{ time: '11:21', meridiem: 'PM' }`, or with `h24` `{ time: '23:21', meridiem: '' }`. */
export function formatTime(d: Date, h24: boolean): { time: string; meridiem: string } {
  const parts = dtf(h24 ? 'time-24' : 'time-12', {
    hour: h24 ? '2-digit' : 'numeric',
    minute: '2-digit',
    hourCycle: h24 ? 'h23' : 'h12',
  }).formatToParts(d);
  const meridiem = parts.find((p) => p.type === 'dayPeriod')?.value ?? '';
  const time = parts
    .filter((p) => p.type !== 'dayPeriod')
    .map((p) => p.value)
    .join('')
    .trim();
  return { time, meridiem };
}

/** `{ weekday: 'SUNDAY', date: 'Oct 11' }`. */
export function formatDate(d: Date): { weekday: string; date: string } {
  return {
    weekday: dtf('wd-long', { weekday: 'long' }).format(d).toLocaleUpperCase(locale),
    date: dtf('md', { month: 'short', day: 'numeric' }).format(d),
  };
}
