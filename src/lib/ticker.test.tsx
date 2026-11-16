import { act, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { freezeMinute, useMinute } from './ticker';

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(new Date(2026, 9, 11, 23, 21, 40));
});
afterEach(() => {
  freezeMinute(null);
  vi.useRealTimers();
});

test('all subscribers share one timer aligned to the next minute boundary', () => {
  const a = renderHook(() => useMinute());
  const b = renderHook(() => useMinute());
  expect(a.result.current.getMinutes()).toBe(21);
  expect(vi.getTimerCount()).toBe(1);

  act(() => vi.advanceTimersByTime(19_000)); // 23:21:59
  expect(a.result.current.getMinutes()).toBe(21);
  act(() => vi.advanceTimersByTime(1_100)); // past 23:22:00
  expect(a.result.current.getMinutes()).toBe(22);
  expect(b.result.current.getMinutes()).toBe(22);
  expect(vi.getTimerCount()).toBe(1);

  a.unmount();
  b.unmount();
  expect(vi.getTimerCount()).toBe(0);
});

test('a frozen minute is returned as-is and starts no timer', () => {
  const at = new Date(2026, 0, 1, 8, 0);
  freezeMinute(at);
  const { result } = renderHook(() => useMinute());
  expect(result.current).toBe(at);
  expect(vi.getTimerCount()).toBe(0);
});
