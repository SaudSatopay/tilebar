import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { battery, nowPlaying } from '../test/fixtures';
import { DEFAULT_LAYOUT } from '../widgets/registry';
import { Dock } from './Dock';

// jsdom has no ResizeObserver: report one border-box size as soon as the dock is observed.
class FakeResizeObserver {
  constructor(private cb: ResizeObserverCallback) {}
  observe(target: Element) {
    const entry = {
      target,
      borderBoxSize: [{ inlineSize: 1234.4, blockSize: 60 }],
      contentRect: { width: 1224.4, height: 54 },
    } as unknown as ResizeObserverEntry;
    this.cb([entry], this as unknown as ResizeObserver);
  }
  unobserve() {}
  disconnect() {}
}

let calls: Array<[string, unknown]>;

beforeEach(() => {
  vi.stubGlobal('ResizeObserver', FakeResizeObserver);
  calls = [];
  mockIPC(
    (cmd, args) => {
      calls.push([cmd, args]);
      return null;
    },
    { shouldMockEvents: true },
  );
});

afterEach(() => {
  cleanup(); // unmount (and unlisten) while the IPC mocks still exist
  clearMocks();
  vi.unstubAllGlobals();
});

const order = (root: HTMLElement) =>
  [...root.querySelectorAll('[data-widget]')].map((el) => el.getAttribute('data-widget'));

test('renders tiles in layout order', () => {
  const { container } = render(<Dock layout={['clock-weather', 'battery', 'audio-output']} />);
  expect(order(container)).toEqual(['clock-weather', 'battery', 'audio-output']);
});

test('skips an unknown id', () => {
  const { container } = render(<Dock layout={['battery', 'no-such-widget', 'apps']} />);
  expect(order(container)).toEqual(['battery', 'apps']);
});

test('the default layout is the nine v1 widgets, in the spec order', () => {
  const { container } = render(<Dock />);
  expect(order(container)).toEqual([...DEFAULT_LAYOUT]);
  expect(DEFAULT_LAYOUT).toEqual([
    'battery',
    'now-playing',
    'audio-output',
    'quick-toggles',
    'day-progress',
    'apps',
    'screen-time',
    'claude-usage',
    'clock-weather',
  ]);
});

test('reports its width (rounded up) to Rust once mounted', async () => {
  render(<Dock layout={['battery']} />);
  await waitFor(() =>
    expect(calls.filter(([c]) => c === 'set_dock_content_width')).toEqual([
      ['set_dock_content_width', { width: 1235 }],
    ]),
  );
});

test('each live tile fetches its own widget snapshot; frontend-only widgets fetch nothing', async () => {
  render(<Dock layout={['battery', 'day-progress']} />);
  await waitFor(() =>
    expect(calls.filter(([c]) => c === 'snapshot')).toEqual([['snapshot', { event: 'widget:battery' }]]),
  );
});

test('a PC without a battery shows no battery tile once Rust reports present: false', async () => {
  mockIPC(
    (cmd, args) =>
      cmd === 'snapshot' && (args as { event: string }).event === 'widget:battery'
        ? { present: false, percent: 0, charging: false }
        : null,
    { shouldMockEvents: true },
  );
  const { container } = render(<Dock layout={['battery']} />);
  const slot = container.querySelector('[data-widget="battery"]');
  expect(slot?.querySelector('[data-state="placeholder"]')).not.toBeNull();
  await waitFor(() => expect(slot).toBeEmptyDOMElement());
});

test('mock data replaces IPC for every tile', async () => {
  render(
    <Dock layout={['battery']} mockData={{ battery: { present: true, percent: 99, charging: true } }} />,
  );
  expect(screen.getByText('99')).toBeInTheDocument();
  await waitFor(() => expect(calls.some(([c]) => c === 'set_dock_content_width')).toBe(true));
  expect(calls.some(([c]) => c === 'snapshot')).toBe(false);
});

const tile = (root: HTMLElement, id: string) =>
  root.querySelector(`[data-widget="${id}"]`)!.firstElementChild as HTMLElement;
const mock = { battery, 'now-playing': nowPlaying };

test('clicking a tile whose widget has a popover opens it above that tile', () => {
  const { container } = render(<Dock layout={['battery', 'now-playing']} mockData={mock} />);
  const np = tile(container, 'now-playing');
  vi.spyOn(np, 'getBoundingClientRect').mockReturnValue({
    x: 70, y: 3, left: 70, top: 3, right: 124, bottom: 57, width: 54, height: 54, toJSON: () => ({}),
  } as DOMRect);
  fireEvent.click(np);
  expect(calls.filter(([c]) => c === 'show_popover')).toEqual([
    ['show_popover', { widget: 'now-playing', anchor: { x: 70, y: 3, width: 54, height: 54 } }],
  ]);
});

test('a tile without a popover opens none', () => {
  const { container } = render(<Dock layout={['battery', 'now-playing']} mockData={mock} />);
  fireEvent.click(tile(container, 'battery'));
  expect(calls.filter(([c]) => c === 'show_popover')).toEqual([]);
});

test('pressing anywhere on the dock but a popover tile closes the popover', () => {
  const { container } = render(<Dock layout={['battery', 'now-playing']} mockData={mock} />);
  fireEvent.pointerDown(tile(container, 'now-playing'));
  expect(calls.filter(([c]) => c === 'hide_popover')).toEqual([]);
  fireEvent.pointerDown(tile(container, 'battery'));
  expect(calls.filter(([c]) => c === 'hide_popover')).toEqual([['hide_popover', {}]]);
});

test('right-click on the dock pops the native menu', async () => {
  const { container } = render(<Dock layout={['battery']} />);
  const notPrevented = fireEvent.contextMenu(container.querySelector('[data-widget="battery"]') as Element);
  expect(notPrevented).toBe(false); // the webview's own menu is suppressed
  await waitFor(() => expect(calls.map(([c]) => c)).toContain('show_dock_menu'));
});

test('a tile that handled its own right-click keeps the dock menu away', async () => {
  const { container } = render(<Dock layout={['battery']} />);
  const tile = container.querySelector('[data-widget="battery"]') as HTMLElement;
  tile.addEventListener('contextmenu', (e) => e.preventDefault());
  fireEvent.contextMenu(tile);
  await new Promise((r) => setTimeout(r, 20));
  expect(calls.map(([c]) => c)).not.toContain('show_dock_menu');
});
