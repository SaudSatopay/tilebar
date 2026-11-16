import { expect, test } from 'vitest';
import { wheelSteps, wheelUnits } from './wheel';

/** Feeds deltas through the accumulator; returns the steps of each event and the final remainder. */
function run(deltas: number[]) {
  let acc = 0;
  const steps: number[] = [];
  for (const d of deltas) {
    const r = wheelSteps(acc, d);
    acc = r.acc;
    steps.push(r.steps);
  }
  return { steps, acc };
}

test('a mouse notch (100 units) is exactly one step', () => {
  expect(run([-100])).toEqual({ steps: [-1], acc: 0 });
  expect(run([100, 100])).toEqual({ steps: [1, 1], acc: 0 });
});

test('small touchpad deltas add up to one step per 100 units', () => {
  // A precision-touchpad swipe up: 12 events of 15 units = 180 units → 1 step, 80 left over.
  const { steps, acc } = run(Array(12).fill(-15));
  expect(steps.filter((s) => s !== 0)).toEqual([-1]);
  expect(steps.indexOf(-1)).toBe(6); // the 7th event crosses -100
  expect(acc).toBe(-80);
});

test('a long fast swipe steps proportionally, not to the end', () => {
  // 1000 units in 40 events → 10 steps (20%), never more.
  const { steps } = run(Array(40).fill(25));
  expect(steps.reduce((a, b) => a + b, 0)).toBe(10);
});

test('one large event can carry several steps', () => {
  expect(run([-250])).toEqual({ steps: [-2], acc: -50 });
});

test('changing direction discards the leftover from the other direction', () => {
  // 80 units down, then 30 up: the 80 is dropped, so the up swipe needs its own 100.
  expect(run([80, -30, -30, -40])).toEqual({ steps: [0, 0, 0, -1], acc: 0 });
});

test('a zero delta (horizontal scroll) changes nothing', () => {
  expect(run([60, 0, 40])).toEqual({ steps: [0, 0, 1], acc: 0 });
});

test('a mouse notch is 100 units whatever the "lines per notch" setting', () => {
  // WebView2's deltaY scales with the Windows setting (100 px per notch at 3 lines, 333 at 10);
  // wheelDeltaY is the raw Win32 delta, 120 per notch.
  expect(wheelUnits(333.33, -120)).toBe(100);
  expect(wheelUnits(-333.33, 120)).toBe(-100);
  expect(wheelUnits(100, -120)).toBe(100);
  expect(wheelUnits(-666.67, 240)).toBe(-200);
});

test('a touchpad fraction of a notch scales the same way', () => {
  expect(wheelUnits(41.67, -15)).toBe(12.5);
});

test('without a wheelDeltaY the deltaY is used as it is', () => {
  expect(wheelUnits(100, undefined)).toBe(100);
  expect(wheelUnits(-12, 0)).toBe(-12);
  expect(wheelUnits(0, 0)).toBe(0);
});
