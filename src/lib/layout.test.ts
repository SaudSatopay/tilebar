import { expect, test } from 'vitest';
import { addWidget, moveWidget, removeWidget } from './layout';

const DEFAULT = ['battery', 'now-playing', 'apps', 'screen-time', 'clock-weather', 'tray'];

test('add_left_group_goes_before_apps', () => {
  expect(addWidget(['apps', 'clock-weather'], 'battery', DEFAULT)).toEqual(['battery', 'apps', 'clock-weather']);
});

test('add_right_group_appends', () => {
  expect(addWidget(['apps', 'clock-weather'], 'screen-time', DEFAULT)).toEqual(['apps', 'clock-weather', 'screen-time']);
  // An id the default layout doesn't know has no natural side: the end.
  expect(addWidget(['apps'], 'mystery', DEFAULT)).toEqual(['apps', 'mystery']);
});

test('add_present_is_noop', () => {
  const layout = ['battery', 'apps'];
  const out = addWidget(layout, 'battery', DEFAULT);
  expect(out).toEqual(layout);
  expect(out).not.toBe(layout);
});

test('add_left_group_without_apps_appends', () => {
  expect(addWidget(['clock-weather'], 'battery', DEFAULT)).toEqual(['clock-weather', 'battery']);
});

test('remove_removes_one', () => {
  expect(removeWidget(['battery', 'apps', 'tray'], 'battery')).toEqual(['apps', 'tray']);
});

test('remove_apps_is_noop', () => {
  expect(removeWidget(['battery', 'apps'], 'apps')).toEqual(['battery', 'apps']);
});

test('move_apps_is_refused', () => {
  expect(moveWidget(['battery', 'apps', 'tray'], 1, 0)).toEqual(['battery', 'apps', 'tray']);
});

test('move_reorders', () => {
  expect(moveWidget(['a', 'b', 'c', 'd'], 0, 2)).toEqual(['b', 'c', 'a', 'd']);
  expect(moveWidget(['a', 'b', 'c', 'd'], 3, 1)).toEqual(['a', 'd', 'b', 'c']);
});

test('move_out_of_range_or_in_place_is_noop', () => {
  expect(moveWidget(['a', 'b'], 1, 1)).toEqual(['a', 'b']);
  expect(moveWidget(['a', 'b'], 5, 0)).toEqual(['a', 'b']);
  expect(moveWidget(['a', 'b'], 0, 9)).toEqual(['a', 'b']);
});
