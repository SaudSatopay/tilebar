import { act, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { freezeMinute, useHour, useMinute } from './ticker';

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

test('useHour re-renders only when the hour changes', () => {
  vi.setSystemTime(new Date(2026, 9, 11, 22, 58, 30));
  let renders = 0;
  const { result } = renderHook(() => {
    renders += 1;
    return useHour();
  });
  expect(result.current).toBe(22);
  const first = renders;

  act(() => vi.advanceTimersByTime(60_000)); // 22:59:30
  act(() => vi.advanceTimersByTime(60_000)); // 23:00:30
  expect(result.current).toBe(23);
  expect(renders).toBe(first + 1);
  expect(vi.getTimerCount()).toBe(1);
});
