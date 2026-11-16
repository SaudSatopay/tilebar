import { cleanup, render, screen, waitFor } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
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
  vi.restoreAllMocks();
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

test('mock data replaces IPC for every tile', async () => {
  render(
    <Dock layout={['battery']} mockData={{ battery: { present: true, percent: 99, charging: true } }} />,
  );
  expect(screen.getByText('99')).toBeInTheDocument();
  await waitFor(() => expect(calls.some(([c]) => c === 'set_dock_content_width')).toBe(true));
  expect(calls.some(([c]) => c === 'snapshot')).toBe(false);
});

test('apps_overflow_scrolls: 40 apps sit in the scrolling section; the other tiles never shrink', () => {
  const items = Array.from({ length: 40 }, (_, i) => ({
    key: `app-${i}`,
    name: `App ${i}`,
    icon: '',
    pinned: i < 5,
    running: true,
    active: false,
    window_count: 1,
  }));
  const { container } = render(
    <Dock
      layout={['battery', 'apps', 'clock-weather']}
      mockData={{ battery: { present: true, percent: 50, charging: false }, apps: { items } }}
    />,
  );
  const scroller = container.querySelector('[data-apps-scroll]')!;
  expect(scroller).toHaveClass('scroller');
  expect(scroller.querySelectorAll('button')).toHaveLength(40);
  // `.apps` (flex: 0 1 auto; min-width: 0) is the dock's one shrinkable item and `.scroller`
  // (overflow-x: auto) scrolls, with the Start button outside it; the other tiles carry `.tile`
  // (flex: none). jsdom computes no layout, so the real overflow is checked live.
  expect(container.querySelector('[data-widget="apps"] > *')).toHaveClass('apps');
  expect(screen.getByRole('button', { name: 'Start' }).closest('[data-apps-scroll]')).toBeNull();
  for (const id of ['battery', 'clock-weather']) {
    expect(container.querySelector(`[data-widget="${id}"] > *`)).toHaveClass('tile');
  }
});

test('the dock is capped at the screen width minus its side margins', () => {
  vi.spyOn(window.screen, 'width', 'get').mockReturnValue(1920);
  const { container } = render(<Dock layout={['battery']} />);
  expect((container.firstChild as HTMLElement).style.getPropertyValue('--dock-max-width')).toBe('1888px');
});
