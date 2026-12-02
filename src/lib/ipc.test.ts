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

async function recorded(call: () => Promise<unknown>): Promise<Array<[string, unknown]>> {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  await call();
  return calls;
}

test('popover commands pass the widget, anchor and content size through', async () => {
  const anchor = { x: 10, y: 3, width: 54, height: 54 };
  expect(await recorded(() => cmd.showPopover('now-playing', anchor))).toEqual([
    ['show_popover', { widget: 'now-playing', anchor }],
  ]);
  expect(await recorded(() => cmd.hidePopover())).toEqual([['hide_popover', {}]]);
  expect(await recorded(() => cmd.setPopoverContentSize('now-playing', 306, 112))).toEqual([
    ['set_popover_content_size', { widget: 'now-playing', width: 306, height: 112 }],
  ]);
});

test('mediaCommand invokes media_command with the command', async () => {
  expect(await recorded(() => cmd.mediaCommand('play_pause'))).toEqual([['media_command', { cmd: 'play_pause' }]]);
});

test('getLayout invokes get_layout and returns the ordered widget ids', async () => {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return ['apps', 'battery'];
  });
  expect(await cmd.getLayout()).toEqual(['apps', 'battery']);
  expect(calls).toEqual([['get_layout', {}]]);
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

test('openSettingsWindow invokes open_settings_window with no args', async () => {
  expect(await recorded(() => cmd.openSettingsWindow())).toEqual([['open_settings_window', {}]]);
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

test('the apps commands send their arguments as named', async () => {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  await cmd.appClick('code');
  await cmd.appAction('code', 'unpin');
  await cmd.startMenu();
  await cmd.appMenuClosed();
  expect(calls).toEqual([
    ['app_click', { key: 'code' }],
    ['app_action', { key: 'code', action: 'unpin' }],
    ['start_menu', {}],
    ['app_menu_closed', {}],
  ]);
});

test('the v2 layout, picker and placement commands pass their arguments through', async () => {
  expect(await recorded(() => cmd.setLayout(['apps', 'battery']))).toEqual([['set_layout', { ids: ['apps', 'battery'] }]]);
  expect(await recorded(() => cmd.openWidgetPicker())).toEqual([['open_widget_picker', {}]]);
  expect(await recorded(() => cmd.setEdge('top'))).toEqual([['set_edge', { edge: 'top' }]]);
  expect(await recorded(() => cmd.setDockDragOffset(-120.5))).toEqual([['set_dock_drag_offset', { dy: -120.5 }]]);
});

test('setGlassTiles invokes set_glass_tiles with the rects', async () => {
  const rects = [{ x: 5, y: 3, width: 90, height: 54 }];
  expect(await recorded(() => cmd.setGlassTiles(rects))).toEqual([['set_glass_tiles', { rects }]]);
});
