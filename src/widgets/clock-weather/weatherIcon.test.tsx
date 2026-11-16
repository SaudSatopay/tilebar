import { expect, test } from 'vitest';
import { weatherIcon } from './weatherIcon';

const same = (a: number, b: number, day = true) => weatherIcon(a, day) === weatherIcon(b, day);

test('WMO groups map to one icon each', () => {
  expect(same(51, 57)).toBe(true); // drizzle
  expect(same(61, 67)).toBe(true); // rain
  expect(same(61, 80) && same(80, 82)).toBe(true); // showers look like rain
  expect(same(71, 77)).toBe(true); // snow
  expect(same(95, 99)).toBe(true); // thunder
  expect(same(45, 48)).toBe(true); // fog
});

test('groups differ from each other', () => {
  const icons = [0, 2, 3, 45, 51, 61, 71, 95].map((c) => weatherIcon(c, true));
  expect(new Set(icons).size).toBe(icons.length);
});

test('clear and partly cloudy differ by day and night', () => {
  expect(weatherIcon(0, true)).not.toBe(weatherIcon(0, false));
  expect(weatherIcon(1, true)).not.toBe(weatherIcon(1, false));
  expect(weatherIcon(3, true)).toBe(weatherIcon(3, false));
});
