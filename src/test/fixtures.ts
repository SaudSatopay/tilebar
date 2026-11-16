// One mock payload per widget, reproducing docs/reference/dock-reference-*.png. Used by the tile
// tests and by the dev-only `?mock=1` / VITE_MOCK=1 mode (see src/main.tsx). Artwork is original.
import type { AppsState } from '../widgets/apps/types';
import type { AudioState } from '../widgets/audio-output/types';
import type { BatteryState } from '../widgets/battery/types';
import type { ClaudeUsage } from '../widgets/claude-usage/types';
import type { WeatherState } from '../widgets/clock-weather/types';
import type { MediaState } from '../widgets/now-playing/types';
import type { RadiosState } from '../widgets/quick-toggles/types';
import type { ScreenTimeToday } from '../widgets/screen-time/types';

/** The reference's clock: 11:21 PM, Sunday Oct 11 (2026). */
export const MOCK_NOW = new Date(2026, 9, 11, 23, 21);

const svg = (body: string, view = '0 0 32 32') =>
  `data:image/svg+xml,${encodeURIComponent(`<svg xmlns="http://www.w3.org/2000/svg" viewBox="${view}">${body}</svg>`)}`;

const ICON_BROWSER = svg(
  '<defs><linearGradient id="g" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#5fb4ff"/><stop offset="1" stop-color="#1f6fe0"/></linearGradient></defs>' +
    '<circle cx="16" cy="16" r="13" fill="url(#g)"/>' +
    '<g fill="none" stroke="#fff" stroke-opacity=".85" stroke-width="1.4"><ellipse cx="16" cy="16" rx="5.5" ry="13"/><path d="M3 16h26M5 9.5h22M5 22.5h22"/></g>',
);
const ICON_TERMINAL = svg(
  '<rect x="3" y="5" width="26" height="22" rx="3" fill="#2a2f37"/><rect x="3" y="5" width="26" height="4" rx="2" fill="#4a515c"/>' +
    '<path d="M8 14l4.5 3.5L8 21" fill="none" stroke="#d6dbe2" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>' +
    '<path d="M15 21.5h8" stroke="#d6dbe2" stroke-width="2" stroke-linecap="round"/>',
);
const ICON_RECORDER = svg(
  '<circle cx="16" cy="16" r="13" fill="#1c1d20"/><circle cx="16" cy="16" r="11.5" fill="none" stroke="#c9ccd1" stroke-width="1.6"/>' +
    '<circle cx="16" cy="16" r="5" fill="#e5484d"/>',
);
const ICON_FILES = svg(
  '<path d="M3 9a2 2 0 0 1 2-2h7l3 3h12a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" fill="#c9962e"/>' +
    '<rect x="3" y="12" width="26" height="15" rx="2" fill="#e8bb4f"/>',
);

/** Abstract cover art: warm dark gradient with white bars. */
const ART = svg(
  '<defs><radialGradient id="a" cx=".72" cy=".25" r=".95"><stop offset="0" stop-color="#8a5634"/><stop offset=".45" stop-color="#3b2418"/><stop offset="1" stop-color="#120b07"/></radialGradient></defs>' +
    '<rect width="64" height="64" fill="url(#a)"/>' +
    '<g fill="#f4efe9"><rect x="20" y="19" width="3.2" height="27" rx=".6"/><rect x="25.5" y="21" width="3.2" height="25" rx=".6"/><rect x="31" y="17" width="3.2" height="29" rx=".6"/><rect x="36.5" y="20" width="3.2" height="26" rx=".6"/><rect x="42" y="19" width="3.2" height="27" rx=".6"/></g>',
  '0 0 64 64',
);

const minute = 60_000;

export const battery = { present: true, percent: 99, charging: true } satisfies BatteryState;

export const nowPlaying = {
  has_session: true,
  title: 'Night Lines',
  artist: 'Mock Artist',
  playing: true,
  art: ART,
} satisfies MediaState;

export const audioOutput = { device_name: 'Speakers', volume: 0.08, muted: false } satisfies AudioState;

export const quickToggles = { wifi: true, bluetooth: false } satisfies RadiosState;

export const apps = {
  items: [
    { key: 'browser', name: 'Browser', icon: ICON_BROWSER, pinned: true, running: true, active: false, window_count: 1 },
    { key: 'terminal', name: 'Terminal', icon: ICON_TERMINAL, pinned: true, running: true, active: false, window_count: 2 },
    { key: 'recorder', name: 'Recorder', icon: ICON_RECORDER, pinned: true, running: true, active: false, window_count: 1 },
    { key: 'files', name: 'Files', icon: ICON_FILES, pinned: true, running: true, active: false, window_count: 1 },
  ],
} satisfies AppsState;

// 8640 s (2h 24m), shaped like the reference's bars: a peak at 8 AM, a hump 3–7 PM, a tail at night.
const hourly = new Array<number>(24).fill(0);
Object.assign(hourly, { 8: 2400, 9: 480, 15: 540, 16: 1080, 17: 1620, 18: 1320, 19: 780, 22: 240, 23: 180 });

export const screenTime = {
  total_secs: 8640,
  hourly,
  top_apps: [
    { name: 'Terminal', secs: 3900 },
    { name: 'Browser', secs: 2880 },
    { name: 'Files', secs: 1260 },
    { name: 'Recorder', secs: 600 },
  ],
} satisfies ScreenTimeToday;

export const claudeUsage = {
  status: 'ok',
  session: { percent: 34, resets_at: MOCK_NOW.getTime() + (2 * 60 + 59) * minute },
  weekly: { percent: 28, resets_at: new Date(2026, 9, 13, 9, 0).getTime() },
  top_model: { model: 'Opus 5.5', tokens: 48_100_000 },
  updated_at: MOCK_NOW.getTime() - minute,
} satisfies ClaudeUsage;

// The reference shows a sun-and-cloud icon, so the mock reports a daytime code-2 sky.
export const weather = { status: 'ok', temp: 18, unit: 'c', code: 2, is_day: true } satisfies WeatherState;

/** Mock payloads keyed by widget id (day-progress has none: it runs on the frozen clock). */
export const mockData: Record<string, unknown> = {
  battery,
  'now-playing': nowPlaying,
  'audio-output': audioOutput,
  'quick-toggles': quickToggles,
  apps,
  'screen-time': screenTime,
  'claude-usage': claudeUsage,
  'clock-weather': weather,
};
