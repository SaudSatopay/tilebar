import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test } from 'vitest';
import { apps } from '../../test/fixtures';
import { menuEntries } from './menu';
import { Tile } from './Tile';
import type { AppItem } from './types';

type Call = [string, Record<string, unknown>];
let calls: Call[];

beforeEach(() => {
  calls = [];
  let rid = 0;
  mockIPC((cmd, args) => {
    calls.push([cmd, (args ?? {}) as Record<string, unknown>]);
    // Menu.new resolves to [resource id, menu id].
    if (cmd === 'plugin:menu|new') return [++rid, `menu-${rid}`];
    return null;
  });
});

afterEach(() => {
  cleanup(); // unmount while the IPC mocks still exist
  clearMocks();
});

const item = (over: Partial<AppItem>): AppItem => ({
  key: 'k',
  name: 'App',
  icon: 'http://dockimg.localhost/icon/a.png',
  pinned: false,
  running: true,
  active: false,
  window_count: 1,
  ...over,
});

test('Start first, then every app in order', () => {
  render(<Tile data={apps} />);
  const buttons = screen.getAllByRole('button').map((b) => b.getAttribute('aria-label'));
  expect(buttons).toEqual(['Start', 'Browser', 'Terminal', 'Recorder', 'Files']);
});

test('a dot under every running app; the active one is marked', () => {
  const items = apps.items.map((i) => ({ ...i, active: i.key === 'terminal' }));
  const idle = { ...apps.items[0], key: 'idle', name: 'Idle', running: false, active: false };
  const { container } = render(<Tile data={{ items: [...items, idle] }} />);
  expect(container.querySelectorAll('[data-running-dot]')).toHaveLength(4);
  expect(screen.getByRole('button', { name: 'Terminal' })).toHaveAttribute('data-active', 'true');
  expect(screen.getByRole('button', { name: 'Browser' })).not.toHaveAttribute('data-active');
});

test('each app shows its icon', () => {
  render(<Tile data={apps} />);
  const icon = screen.getByRole('button', { name: 'Files' }).querySelector('img');
  expect(icon).toHaveAttribute('src', apps.items[3].icon);
});

test('an app without an icon shows its first letter instead of a broken image', () => {
  render(<Tile data={{ items: [item({ key: 'n', name: 'notepad', icon: '' })] }} />);
  const button = screen.getByRole('button', { name: 'notepad' });
  expect(button.querySelector('img')).toBeNull();
  expect(button.querySelector('[data-icon-placeholder]')).toHaveTextContent('N');
});

test('an icon that fails to load falls back to the placeholder', () => {
  render(<Tile data={{ items: [item({ name: 'Zed' })] }} />);
  const button = screen.getByRole('button', { name: 'Zed' });
  fireEvent.error(button.querySelector('img')!);
  expect(button.querySelector('img')).toBeNull();
  expect(button.querySelector('[data-icon-placeholder]')).toHaveTextContent('Z');
});

test('neutral placeholder before data arrives: just the Start button', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.getAllByRole('button').map((b) => b.getAttribute('aria-label'))).toEqual(['Start']);
});

test('clicking an app invokes app_click with its key', async () => {
  render(<Tile data={apps} />);
  fireEvent.click(screen.getByRole('button', { name: 'Terminal' }));
  await waitFor(() => expect(calls).toContainEqual(['app_click', { key: 'terminal' }]));
});

test('the Start button invokes start_menu', async () => {
  render(<Tile data={undefined} />);
  fireEvent.click(screen.getByRole('button', { name: 'Start' }));
  await waitFor(() => expect(calls).toContainEqual(['start_menu', {}]));
});

test('a vertical wheel scrolls the apps sideways', () => {
  const { container } = render(<Tile data={apps} />);
  const scroller = container.querySelector<HTMLElement>('[data-apps-scroll]')!;
  fireEvent.wheel(scroller, { deltaY: 120 });
  expect(scroller.scrollLeft).toBe(120);
  // A sideways gesture is left to the browser.
  fireEvent.wheel(scroller, { deltaX: 40, deltaY: 10 });
  expect(scroller.scrollLeft).toBe(120);
});

test('menu entries: unpin or pin, then close; nothing to pin without a launch target', () => {
  const texts = (i: AppItem) => menuEntries(i).map((e) => e.text);
  expect(texts(item({ pinned: true, window_count: 2 }))).toEqual(['Unpin from dock', 'Close all windows']);
  expect(texts(item({ pinned: false }))).toEqual(['Pin to dock', 'Close window']);
  expect(texts(item({ pinned: true, running: false, window_count: 0 }))).toEqual(['Unpin from dock']);
  expect(texts(item({ key: 'hwnd:1f2e', pinned: false }))).toEqual(['Close window']);
});

test('menus run one at a time; the previous one is released before the next is created', async () => {
  // Tauri's popup command holds the resource table's lock until the menu closes, and the main
  // thread runs the menu: a resource call (closing a menu) during a popup deadlocks the app.
  let releasePopup: () => void = () => {};
  let rid = 0;
  mockIPC((cmd, args) => {
    calls.push([cmd, (args ?? {}) as Record<string, unknown>]);
    if (cmd === 'plugin:menu|new') return [++rid, `menu-${rid}`];
    if (cmd === 'plugin:menu|popup') return new Promise<null>((r) => (releasePopup = () => r(null)));
    return null;
  });
  render(<Tile data={apps} />);
  const terminal = screen.getByRole('button', { name: 'Terminal' });
  fireEvent.contextMenu(terminal);
  await waitFor(() => expect(calls.map(([c]) => c)).toContain('plugin:menu|popup'));
  // A right-click while the menu is open is ignored.
  fireEvent.contextMenu(terminal);
  releasePopup();
  await waitFor(() => expect(calls.map(([c]) => c)).toContain('app_menu_closed'));
  expect(calls.filter(([c]) => c === 'plugin:menu|new')).toHaveLength(1);

  fireEvent.contextMenu(terminal);
  await waitFor(() => expect(calls.filter(([c]) => c === 'plugin:menu|popup')).toHaveLength(2));
  const order = calls.map(([c, a]) => (c === 'plugin:resources|close' ? `close ${a.rid}` : c));
  const second = order.lastIndexOf('plugin:menu|new');
  expect(order.indexOf('close 1')).toBeGreaterThan(order.indexOf('app_menu_closed'));
  expect(order.indexOf('close 1')).toBeLessThan(second);
  releasePopup();
  await waitFor(() => expect(calls.filter(([c]) => c === 'app_menu_closed')).toHaveLength(2));
});

test('right-click opens a native menu whose entries invoke app_action', async () => {
  render(<Tile data={apps} />);
  fireEvent.contextMenu(screen.getByRole('button', { name: 'Terminal' }));
  // Once the menu has closed (popup resolves then), Rust gets the foreground back from the dock.
  await waitFor(() => expect(calls.map(([c]) => c)).toContain('app_menu_closed'));
  const order = calls.map(([c]) => c);
  expect(order.indexOf('plugin:menu|popup')).toBeLessThan(order.indexOf('app_menu_closed'));
  const [, args] = calls.find(([c]) => c === 'plugin:menu|new')!;
  const entries = (args.options as { items: Array<{ text: string; handler: { onmessage: (id: string) => void } }> }).items;
  expect(entries.map((e) => e.text)).toEqual(['Unpin from dock', 'Close all windows']);
  entries[0].handler.onmessage('picked');
  entries[1].handler.onmessage('picked');
  await waitFor(() =>
    expect(calls.filter(([c]) => c === 'app_action')).toEqual([
      ['app_action', { key: 'terminal', action: 'unpin' }],
      ['app_action', { key: 'terminal', action: 'close' }],
    ]),
  );
});
