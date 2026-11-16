import { useSyncExternalStore } from 'react';

// The app's only JS timer: one module-level setTimeout aligned to the next minute boundary,
// shared by every subscriber, and stopped when the last one unmounts.

const listeners = new Set<() => void>();
let current = new Date();
let frozen: Date | null = null;
let timer: ReturnType<typeof setTimeout> | undefined;

// A little past the boundary, so a timer that fires early still lands in the new minute.
const SLACK_MS = 20;

function schedule(): void {
  timer = setTimeout(tick, 60_000 - (Date.now() % 60_000) + SLACK_MS);
}

function tick(): void {
  current = new Date();
  listeners.forEach((l) => l());
  if (listeners.size > 0 && frozen === null) schedule();
  else timer = undefined;
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  if (timer === undefined && frozen === null) {
    current = new Date();
    schedule();
  }
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0 && timer !== undefined) {
      clearTimeout(timer);
      timer = undefined;
    }
  };
}

function getSnapshot(): Date {
  if (frozen !== null) return frozen;
  // With no timer running, `current` may be stale; refresh it once per minute so the value stays
  // stable between calls, as useSyncExternalStore requires.
  if (timer === undefined && Math.floor(Date.now() / 60_000) !== Math.floor(current.getTime() / 60_000)) {
    current = new Date();
  }
  return current;
}

/** The current time, re-rendering at each minute boundary. */
export function useMinute(): Date {
  return useSyncExternalStore(subscribe, getSnapshot);
}

/** The current hour (0-23): re-renders only when the hour changes, not at every minute. */
export function useHour(): number {
  return useSyncExternalStore(subscribe, () => getSnapshot().getHours());
}

/** Dev and test only: pin the clock to `at` (null resumes the live clock). */
export function freezeMinute(at: Date | null): void {
  frozen = at;
  if (timer !== undefined) {
    clearTimeout(timer);
    timer = undefined;
  }
  if (frozen === null && listeners.size > 0) {
    current = new Date();
    schedule();
  }
  listeners.forEach((l) => l());
}
