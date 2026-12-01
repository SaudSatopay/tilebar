import { describe, expect, test } from 'vitest';
import {
  dayProgress,
  formatCountdown,
  formatDate,
  formatDuration,
  formatResetDay,
  formatTime,
  formatTokens,
} from './format';

// The test setup pins the formatting locale to en-US (src/test/setup.ts).

describe('formatDuration', () => {
  test('hours and minutes', () => {
    expect(formatDuration(8640)).toBe('2h 24m');
    expect(formatDuration(3600)).toBe('1h 0m');
  });
  test('under an hour shows minutes only, rounded down', () => {
    expect(formatDuration(59)).toBe('0m');
    expect(formatDuration(45 * 60 + 59)).toBe('45m');
  });
  test('negative or non-finite input reads as zero', () => {
    expect(formatDuration(-5)).toBe('0m');
    expect(formatDuration(Number.NaN)).toBe('0m');
  });
});

describe('formatTokens', () => {
  test('K, M and B steps', () => {
    expect(formatTokens(48_100_000)).toBe('48.1M');
    expect(formatTokens(950_000)).toBe('950K');
    expect(formatTokens(1_000_000_000)).toBe('1.0B');
  });
  test('small counts are shown as-is', () => {
    expect(formatTokens(0)).toBe('0');
    expect(formatTokens(999)).toBe('999');
  });
  test('rounding never shows 1000 of a unit', () => {
    expect(formatTokens(999_999)).toBe('1.0M');
    expect(formatTokens(999_960_000)).toBe('1.0B');
  });
});

describe('dayProgress', () => {
  test('11:21 PM is 97% with 29 of 30 dots', () => {
    expect(dayProgress(new Date(2026, 9, 11, 23, 21))).toEqual({ percent: 97, filledDots: 29 });
  });
  test('midnight is empty', () => {
    expect(dayProgress(new Date(2026, 9, 11, 0, 0))).toEqual({ percent: 0, filledDots: 0 });
  });
  test('noon is half', () => {
    expect(dayProgress(new Date(2026, 9, 11, 12, 0))).toEqual({ percent: 50, filledDots: 15 });
  });
});

describe('formatCountdown', () => {
  const now = new Date(2026, 9, 11, 23, 21).getTime();
  test('hours and minutes until reset', () => {
    expect(formatCountdown(now + (2 * 3600 + 59 * 60) * 1000, now)).toBe('2h 59m');
  });
  test('a reset in the past reads 0m', () => {
    expect(formatCountdown(now - 60_000, now)).toBe('0m');
  });
});

test('formatResetDay is day-of-month then short weekday', () => {
  expect(formatResetDay(new Date(2026, 9, 13, 9, 0).getTime())).toBe('13 Tue');
});

test('formatTime splits the time from the meridiem in 12-hour mode', () => {
  expect(formatTime(new Date(2026, 9, 11, 23, 21), false)).toEqual({ time: '11:21', meridiem: 'PM' });
  expect(formatTime(new Date(2026, 9, 11, 9, 5), false)).toEqual({ time: '9:05', meridiem: 'AM' });
});

test('formatTime in 24-hour mode has no meridiem', () => {
  expect(formatTime(new Date(2026, 9, 11, 23, 21), true)).toEqual({ time: '23:21', meridiem: '' });
  // Midnight is 00, never 24.
  expect(formatTime(new Date(2026, 9, 11, 0, 5), true)).toEqual({ time: '00:05', meridiem: '' });
});

test('formatDate gives an upper-case weekday and a short date', () => {
  expect(formatDate(new Date(2026, 9, 11))).toEqual({ weekday: 'SUNDAY', date: 'Oct 11' });
});
