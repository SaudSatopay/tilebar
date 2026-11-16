import { mockIPC, clearMocks } from '@tauri-apps/api/mocks';
import { afterEach, expect, test } from 'vitest';
import { cmd } from './ipc';

afterEach(() => clearMocks());

test('setDockContentWidth invokes set_dock_content_width with the width', async () => {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  await cmd.setDockContentWidth(1234.5);
  expect(calls).toEqual([['set_dock_content_width', { width: 1234.5 }]]);
});

test('quitAndRestore invokes quit_and_restore with no args', async () => {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  await cmd.quitAndRestore();
  expect(calls).toEqual([['quit_and_restore', {}]]);
});

test('refreshClaude invokes refresh_claude with no args', async () => {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  await cmd.refreshClaude();
  expect(calls).toEqual([['refresh_claude', {}]]);
});

test('searchCity invokes search_city with the query and returns the cities', async () => {
  const calls: Array<[string, unknown]> = [];
  const city = { name: 'Riyadh, Saudi Arabia', lat: 24.7, lon: 46.7 };
  mockIPC((name, args) => {
    calls.push([name, args]);
    return [city];
  });
  expect(await cmd.searchCity('riy')).toEqual([city]);
  expect(calls).toEqual([['search_city', { q: 'riy' }]]);
});
