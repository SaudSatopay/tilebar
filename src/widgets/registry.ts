import apps from './apps';
import audioOutput from './audio-output';
import battery from './battery';
import claudeUsage from './claude-usage';
import clockWeather from './clock-weather';
import dayProgress from './day-progress';
import nowPlaying from './now-playing';
import quickToggles from './quick-toggles';
import screenTime from './screen-time';
import tray from './tray';
import type { WidgetDef } from './types';

// Each def is typed by its own payload; the registry stores them erased to `unknown`.
const all = [
  battery,
  nowPlaying,
  audioOutput,
  quickToggles,
  dayProgress,
  apps,
  screenTime,
  claudeUsage,
  clockWeather,
  tray,
] as WidgetDef[];

export const registry: Record<string, WidgetDef> = Object.fromEntries(all.map((w) => [w.id, w]));

/**
 * Mirrors Rust `Config::default_layout()`. The dock renders the layout from Rust (`dock:layout`,
 * `get_layout`); this is only its fallback when that can't be read, and the mock-mode layout.
 * Ids with no registered widget are skipped.
 */
export const DEFAULT_LAYOUT: readonly string[] = [
  'battery',
  'now-playing',
  'audio-output',
  'quick-toggles',
  'day-progress',
  'apps',
  'screen-time',
  'claude-usage',
  'clock-weather',
  'tray',
];
