import { expect, test } from 'vitest';
import { dropIndex } from './useReorder';

// Three slots centred at 50, 150 and 250.
const centers = [50, 150, 250];

test('dropIndex: before the first slot', () => {
  expect(dropIndex(-10, centers, 2)).toBe(0);
  expect(dropIndex(20, centers, 1)).toBe(0);
});

test('dropIndex: between slots', () => {
  expect(dropIndex(100, centers, 0)).toBe(0); // 0 still before slot 1's centre: unchanged
  expect(dropIndex(160, centers, 0)).toBe(1);
  expect(dropIndex(100, centers, 2)).toBe(1);
});

test('dropIndex: after the last slot', () => {
  expect(dropIndex(900, centers, 0)).toBe(2);
  expect(dropIndex(300, centers, 1)).toBe(2);
});

test('dropIndex: unchanged within the own slot', () => {
  expect(dropIndex(150, centers, 1)).toBe(1);
  expect(dropIndex(101, centers, 1)).toBe(1);
  expect(dropIndex(249, centers, 1)).toBe(1);
  expect(dropIndex(50, centers, 0)).toBe(0);
  expect(dropIndex(250, centers, 2)).toBe(2);
});
