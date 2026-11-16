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

test('battery and audio commands invoke Rust with snake_case names and their args', async () => {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  await cmd.openSettings('ms-settings:batterysaver');
  await cmd.setVolume(0.5);
  await cmd.toggleMute();
  await cmd.nudgeVolume(-0.02);
  expect(calls).toEqual([
    ['open_settings', { uri: 'ms-settings:batterysaver' }],
    ['set_volume', { level: 0.5 }],
    ['toggle_mute', {}],
    ['nudge_volume', { delta: -0.02 }],
  ]);
});
