import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { battery, nowPlaying } from '../test/fixtures';
import { DEFAULT_LAYOUT, registry } from '../widgets/registry';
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

/** The default layout as the dock renders it: ids with a registered widget. */
const RENDERED_DEFAULT = DEFAULT_LAYOUT.filter((id) => id in registry);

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

// The tray's id is in the default layout before its widget is registered: the dock skips it
// (RENDERED_DEFAULT leaves it out until then) instead of failing to render.
test('the default layout is the nine v1 widgets then the tray', async () => {
  const { container } = render(<Dock />);
  await waitFor(() => expect(order(container)).toEqual(RENDERED_DEFAULT));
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
    'tray',
  ]);
});

test('a dock:layout event re-renders the tiles in the new order', async () => {
  mockIPC(
    (cmd, args) => {
      calls.push([cmd, args]);
      return cmd === 'get_layout' ? ['battery', 'apps', 'clock-weather'] : null;
    },
    { shouldMockEvents: true },
  );
  const { container } = render(<Dock />);
  await waitFor(() => expect(order(container)).toEqual(['battery', 'apps', 'clock-weather']));
  await act(() => emit('dock:layout', ['clock-weather', 'apps', 'no-such-widget', 'audio-output']));
  await waitFor(() => expect(order(container)).toEqual(['clock-weather', 'apps', 'audio-output']));
});

test('the layout snapshot from Rust wins over get_layout', async () => {
  mockIPC(
    (cmd, args) => {
      if (cmd === 'get_layout') return ['battery', 'apps'];
      if (cmd === 'snapshot' && (args as { event: string }).event === 'dock:layout') return ['apps', 'clock-weather'];
      return null;
    },
    { shouldMockEvents: true },
  );
  const { container } = render(<Dock />);
  await waitFor(() => expect(order(container)).toEqual(['apps', 'clock-weather']));
});

test('a fixed layout or mock mode follows no dock:layout', async () => {
  render(<Dock layout={['battery']} />);
  render(<Dock mockData={{ battery }} />);
  await new Promise((r) => setTimeout(r, 20));
  expect(calls.filter(([c, a]) => c === 'snapshot' && (a as { event: string }).event === 'dock:layout')).toEqual([]);
});

test('the dock root is marked data-dock-root', () => {
  const { container } = render(<Dock layout={['battery']} />);
  expect(container.firstElementChild).toHaveAttribute('data-dock-root', '');
});

// Final review S3: the dock renders config.layout, the list Rust starts services from.
test('without a layout prop it renders the layout Rust reports', async () => {
  mockIPC((cmd, args) => {
    calls.push([cmd, args]);
    return cmd === 'get_layout' ? ['clock-weather', 'apps', 'battery'] : null;
  });
  const { container } = render(<Dock />);
  await waitFor(() => expect(order(container)).toEqual(['clock-weather', 'apps', 'battery']));
  expect(calls.filter(([c]) => c === 'get_layout')).toHaveLength(1);
});

test('falls back to the default layout when get_layout fails', async () => {
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  mockIPC((cmd) => {
    if (cmd === 'get_layout') throw new Error('no such command');
    return null;
  });
  const { container } = render(<Dock />);
  await waitFor(() => expect(order(container)).toEqual(RENDERED_DEFAULT));
});

// Task 17a A4: a config.layout with no known widget rendered no tile, so the dock never
// reported a width and stayed an empty glass strip.
test.each([[[]], [['no-such-widget']]])('config.layout %j falls back to the default layout', async (layout) => {
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  const observers: Array<() => void> = [];
  vi.stubGlobal(
    'ResizeObserver',
    class {
      constructor(private cb: ResizeObserverCallback) {}
      observe(target: Element) {
        const entry = { target, borderBoxSize: [{ inlineSize: 812, blockSize: 60 }] } as unknown as ResizeObserverEntry;
        const fire = () => this.cb([entry], this as unknown as ResizeObserver);
        observers.push(fire);
        fire();
      }
      unobserve() {}
      disconnect() {}
    },
  );
  mockIPC((cmd, args) => {
    calls.push([cmd, args]);
    return cmd === 'get_layout' ? layout : null;
  });
  const { container } = render(<Dock />);
  await waitFor(() => expect(order(container)).toEqual(RENDERED_DEFAULT));
  observers.forEach((fire) => fire()); // the tiles' arrival resizes the dock
  expect(calls.filter(([c]) => c === 'set_dock_content_width')).toEqual([['set_dock_content_width', { width: 812 }]]);
});

test('mock mode uses the default layout without asking Rust', () => {
  const { container } = render(<Dock mockData={{ battery }} />);
  expect(order(container)).toEqual(RENDERED_DEFAULT);
  expect(calls.some(([c]) => c === 'get_layout')).toBe(false);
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

// Task 17c F2: a layout whose tiles all render nothing (a battery-only layout on a desktop PC)
// must not leave an empty glass strip with no Start button and no menu target.
test('when every tile renders nothing, the dock shows a Start button and reports that width', async () => {
  let width = 70;
  const observers: Array<() => void> = [];
  vi.stubGlobal(
    'ResizeObserver',
    class {
      constructor(private cb: ResizeObserverCallback) {}
      observe(target: Element) {
        const fire = () =>
          this.cb(
            [{ target, borderBoxSize: [{ inlineSize: width, blockSize: 60 }] } as unknown as ResizeObserverEntry],
            this as unknown as ResizeObserver,
          );
        observers.push(fire);
        fire();
      }
      unobserve() {}
      disconnect() {}
    },
  );
  mockIPC(
    (cmd, args) => {
      calls.push([cmd, args]);
      return cmd === 'snapshot' ? { present: false, percent: 0, charging: false } : null;
    },
    { shouldMockEvents: true },
  );
  const widths = () => calls.filter(([c]) => c === 'set_dock_content_width').map(([, a]) => a);
  const fire = (w: number) => {
    width = w;
    observers.forEach((f) => f());
  };
  const { container } = render(<Dock layout={['battery']} />);
  const slot = container.querySelector('[data-widget="battery"]');
  await waitFor(() => expect(slot).toBeEmptyDOMElement());
  expect(screen.queryByRole('button', { name: 'Start' })).toBeNull();

  fire(10); // the dock shrank to its padding: no width for an empty strip...
  await waitFor(() => expect(screen.getByRole('button', { name: 'Start' })).toBeInTheDocument());
  expect(widths()).toEqual([{ width: 70 }]);
  fire(51); // ...but the Start button's
  expect(widths()).toEqual([{ width: 70 }, { width: 51 }]);

  // It is still the dock: right-click pops the dock menu, and Start opens Start.
  fireEvent.contextMenu(screen.getByRole('button', { name: 'Start' }));
  await waitFor(() => expect(calls.map(([c]) => c)).toContain('show_dock_menu'));
  fireEvent.click(screen.getByRole('button', { name: 'Start' }));
  expect(calls.map(([c]) => c)).toContain('start_menu');

  // A tile that renders again replaces the fallback.
  await act(() => emit('widget:battery', { present: true, percent: 80, charging: false }));
  fire(70);
  await waitFor(() => expect(screen.queryByRole('button', { name: 'Start' })).toBeNull());
  expect(screen.getByText('80')).toBeInTheDocument();
});

test('a layout whose tiles render nothing from the start still gets the Start button', async () => {
  // Nothing resizes the dock (it was padding-only before and after the layout), so the check
  // can't wait for the resize observer.
  const { container } = render(
    <Dock layout={['battery']} mockData={{ battery: { present: false, percent: 0, charging: false } }} />,
  );
  expect(container.querySelector('[data-widget="battery"]')).toBeEmptyDOMElement();
  expect(screen.getByRole('button', { name: 'Start' })).toBeInTheDocument();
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

const appItems = (n: number) =>
  Array.from({ length: n }, (_, i) => ({
    key: `app-${i}`,
    name: `App ${i}`,
    icon: '',
    pinned: i < 5,
    running: true,
    active: false,
    window_count: 1,
  }));

test('right-clicking an app opens only its own menu, never the dock menu', async () => {
  let rid = 0;
  mockIPC(
    (cmd, args) => {
      calls.push([cmd, args]);
      // Menu.new resolves to [resource id, menu id].
      return cmd === 'plugin:menu|new' ? [++rid, `menu-${rid}`] : null;
    },
    { shouldMockEvents: true },
  );
  render(<Dock layout={['battery', 'apps']} mockData={{ battery, apps: { items: appItems(2) } }} />);
  const notPrevented = fireEvent.contextMenu(screen.getByRole('button', { name: 'App 0' }));
  expect(notPrevented).toBe(false);
  await waitFor(() => expect(calls.map(([c]) => c)).toContain('app_menu_closed'));
  expect(calls.map(([c]) => c)).toContain('plugin:menu|popup');
  expect(calls.map(([c]) => c)).not.toContain('show_dock_menu');
});

test('the dock menu and an app menu are never open together, in either order', async () => {
  // Tauri's JS popup holds the webview's resource lock until its menu closes, and the dock
  // menu runs on the same main thread: one menu at a time, and no menu call while one is open.
  let rid = 0;
  let closeAppMenu: () => void = () => {};
  let closeDockMenu: () => void = () => {};
  mockIPC(
    (cmd, args) => {
      calls.push([cmd, args]);
      if (cmd === 'plugin:menu|new') return [++rid, `menu-${rid}`];
      if (cmd === 'plugin:menu|popup') return new Promise<null>((r) => (closeAppMenu = () => r(null)));
      if (cmd === 'show_dock_menu') return new Promise<null>((r) => (closeDockMenu = () => r(null)));
      return null;
    },
    { shouldMockEvents: true },
  );
  render(<Dock layout={['apps']} mockData={{ apps: { items: appItems(2) } }} />);
  const names = () => calls.map(([c]) => c);
  const count = (c: string) => names().filter((n) => n === c).length;

  // An app menu is open: right-clicking Start (the dock menu's area) does nothing.
  fireEvent.contextMenu(screen.getByRole('button', { name: 'App 0' }));
  await waitFor(() => expect(names()).toContain('plugin:menu|popup'));
  fireEvent.contextMenu(screen.getByRole('button', { name: 'Start' }));
  await new Promise((r) => setTimeout(r, 20));
  expect(names()).not.toContain('show_dock_menu');
  closeAppMenu();
  await waitFor(() => expect(names()).toContain('app_menu_closed'));

  // The dock menu is open: right-clicking an app creates no menu and pops nothing.
  fireEvent.contextMenu(screen.getByRole('button', { name: 'Start' }));
  await waitFor(() => expect(count('show_dock_menu')).toBe(1));
  const before = calls.length;
  fireEvent.contextMenu(screen.getByRole('button', { name: 'App 1' }));
  await new Promise((r) => setTimeout(r, 20));
  expect(calls.slice(before).map(([c]) => c)).toEqual([]);
  closeDockMenu();

  // Once it has closed, menus open again.
  await waitFor(() => {
    fireEvent.contextMenu(screen.getByRole('button', { name: 'App 1' }));
    expect(count('plugin:menu|popup')).toBe(2);
  });
  closeAppMenu();
});

test('right-clicking the Start button (no menu of its own) still pops the dock menu', async () => {
  render(<Dock layout={['apps']} mockData={{ apps: { items: appItems(2) } }} />);
  fireEvent.contextMenu(screen.getByRole('button', { name: 'Start' }));
  await waitFor(() => expect(calls.map(([c]) => c)).toContain('show_dock_menu'));
  expect(calls.map(([c]) => c)).not.toContain('plugin:menu|new');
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
