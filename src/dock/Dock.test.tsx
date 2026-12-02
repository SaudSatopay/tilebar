import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { apps, battery, nowPlaying, screenTime } from '../test/fixtures';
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
    // (The dock itself also follows `dock:edit`; this is about its tiles.)
    expect(calls.filter(([c, a]) => c === 'snapshot' && (a as { event: string }).event.startsWith('widget:'))).toEqual([
      ['snapshot', { event: 'widget:battery' }],
    ]),
  );
});

test('the live dock still reports the app icon rects to Rust; mock mode does not', async () => {
  mockIPC(
    (cmd, args) => {
      calls.push([cmd, args]);
      if (cmd === 'snapshot' && (args as { event: string }).event === 'widget:apps') return apps;
      return null;
    },
    { shouldMockEvents: true },
  );
  const { unmount } = render(<Dock layout={['apps']} />);
  await waitFor(() => expect(calls.some(([c]) => c === 'set_app_icon_rects')).toBe(true));
  const rects = (calls.find(([c]) => c === 'set_app_icon_rects')![1] as { rects: Array<[string, unknown]> }).rects;
  expect(rects.map(([k]) => k)).toEqual(['', ...apps.items.map((i) => i.key)]);
  unmount();

  calls.length = 0;
  render(<Dock layout={['apps']} mockData={{ apps }} />);
  await waitFor(() => expect(calls.some(([c]) => c === 'set_dock_content_width')).toBe(true));
  expect(calls.some(([c]) => c === 'set_app_icon_rects')).toBe(false);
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

// --- Edit mode (the widget picker is open) ---

const slot = (root: HTMLElement, id: string) => root.querySelector(`[data-widget="${id}"]`) as HTMLElement;
const badges = (root: HTMLElement) => [...root.querySelectorAll('[data-edit-badge]')];
const setLayoutCalls = () => calls.filter(([c]) => c === 'set_layout').map(([, a]) => (a as { ids: string[] }).ids);

async function renderEditing(layout: string[], snapshots: Record<string, unknown> = {}) {
  mockIPC(
    (cmd, args) => {
      calls.push([cmd, args]);
      return cmd === 'snapshot' ? (snapshots[(args as { event: string }).event] ?? null) : null;
    },
    { shouldMockEvents: true },
  );
  const view = render(<Dock layout={layout} />);
  await act(() => emit('dock:edit', { on: true }));
  await waitFor(() => expect(view.container.querySelector('[data-edit]')).not.toBeNull());
  return view;
}

test('edit_mode_shows_remove_badges_except_apps', async () => {
  const { container } = render(<Dock layout={['battery', 'apps', 'clock-weather']} />);
  expect(badges(container)).toHaveLength(0);
  await act(() => emit('dock:edit', { on: true }));
  await waitFor(() => expect(badges(container)).toHaveLength(2));
  expect(slot(container, 'apps').querySelector('[data-edit-badge]')).toBeNull();
  expect(screen.getByRole('button', { name: 'Remove Battery' })).toBeInTheDocument();
  await act(() => emit('dock:edit', { on: false }));
  await waitFor(() => expect(badges(container)).toHaveLength(0));
});

test('clicking_badge_sets_layout_without_it', async () => {
  const { container } = await renderEditing(['battery', 'apps', 'clock-weather']);
  fireEvent.click(screen.getByRole('button', { name: 'Remove Battery' }));
  await waitFor(() => expect(setLayoutCalls()).toEqual([['apps', 'clock-weather']]));
  expect(container.querySelector('[data-edit]')).not.toBeNull();
});

test('edit_mode_disables_tile_clicks_and_popovers', async () => {
  const { container } = await renderEditing(['battery', 'screen-time'], {
    'widget:battery': battery,
    'widget:screen-time': screenTime,
  });
  await waitFor(() => expect(slot(container, 'battery').querySelector('button')).not.toBeNull());
  expect(registry['screen-time'].Popover).toBeDefined();
  expect(slot(container, 'screen-time').hasAttribute('data-popover')).toBe(false);
  fireEvent.click(slot(container, 'screen-time').firstElementChild!);
  fireEvent.click(slot(container, 'battery').querySelector('button')!);
  await new Promise((r) => setTimeout(r, 20));
  const names = calls.map(([c]) => c);
  expect(names).not.toContain('show_popover');
  expect(names).not.toContain('open_settings');
  expect(names).not.toContain('notification_center');
});

/** jsdom lays nothing out: give each slot a 100 px box side by side. */
function layOut(root: HTMLElement) {
  [...root.children]
    .filter((c) => c.hasAttribute('data-widget'))
    .forEach((el, i) => {
      el.getBoundingClientRect = () =>
        ({ left: i * 100, right: i * 100 + 100, top: 0, bottom: 60, width: 100, height: 60, x: i * 100, y: 0 }) as DOMRect;
    });
  root.getBoundingClientRect = () => ({ left: 0, right: 300, top: 0, bottom: 60, width: 300, height: 60, x: 0, y: 0 }) as DOMRect;
}

const press = (el: Element, type: string, x: number, id = 1, button = 0) =>
  fireEvent(
    el,
    Object.assign(
      new MouseEvent(type, { bubbles: true, cancelable: true, button, buttons: type === 'pointerup' ? 0 : 1, clientX: x }),
      { pointerId: id },
    ),
  );

test('drag_reorder_calls_setLayout_with_moved_layout', async () => {
  const { container } = await renderEditing(['battery', 'apps', 'clock-weather']);
  const dock = container.firstElementChild as HTMLElement;
  layOut(dock);
  const battery = slot(container, 'battery');
  press(battery, 'pointerdown', 50);
  press(dock, 'pointermove', 130);
  expect(battery.style.transform).toBe('translateX(80px)');
  expect(battery).toHaveAttribute('data-dragging');
  // Still before the apps slot's centre (150): it would land where it is, marker in its own gap.
  expect(container.querySelector('[data-drop-marker]')).not.toBeNull();
  press(dock, 'pointermove', 260); // right of the last slot's centre: the marker moves to the end
  expect((container.querySelector('[data-drop-marker]') as HTMLElement).style.transform).toBe('translateX(302px)');
  press(dock, 'pointerup', 260);
  await waitFor(() => expect(setLayoutCalls()).toEqual([['apps', 'clock-weather', 'battery']]));
  expect(battery.style.transform).toBe('');
  expect(container.querySelector('[data-drop-marker]')).toBeNull();
});

test('drag_released_on_its_own_slot_or_cancelled_changes_nothing', async () => {
  const { container } = await renderEditing(['battery', 'apps', 'clock-weather']);
  const dock = container.firstElementChild as HTMLElement;
  layOut(dock);
  const battery = slot(container, 'battery');
  press(battery, 'pointerdown', 50);
  press(dock, 'pointermove', 70);
  press(dock, 'pointerup', 70);
  press(battery, 'pointerdown', 50);
  press(dock, 'pointermove', 260);
  fireEvent.keyDown(window, { key: 'Escape' });
  press(dock, 'pointerup', 260);
  await new Promise((r) => setTimeout(r, 20));
  expect(setLayoutCalls()).toEqual([]);
  expect(battery.style.transform).toBe('');
});

test('apps_slot_cannot_be_dragged_and_a_badge_press_starts_no_drag', async () => {
  const { container } = await renderEditing(['battery', 'apps', 'clock-weather']);
  const dock = container.firstElementChild as HTMLElement;
  layOut(dock);
  press(slot(container, 'apps'), 'pointerdown', 150);
  press(dock, 'pointermove', 20);
  press(dock, 'pointerup', 20);
  press(screen.getByRole('button', { name: 'Remove Battery' }), 'pointerdown', 50);
  press(dock, 'pointermove', 260);
  press(dock, 'pointerup', 260);
  await new Promise((r) => setTimeout(r, 20));
  expect(setLayoutCalls()).toEqual([]);
  expect(slot(container, 'apps').style.transform).toBe('');
});

test('a hidden tile and an unrendered id keep their places when another tile moves', async () => {
  // 'no-such-widget' is in no registry: it is not drawn, but it stays where it is in the layout.
  const { container } = await renderEditing(['battery', 'no-such-widget', 'apps', 'clock-weather']);
  const dock = container.firstElementChild as HTMLElement;
  layOut(dock);
  press(slot(container, 'battery'), 'pointerdown', 50);
  press(dock, 'pointermove', 160);
  press(dock, 'pointerup', 160);
  await waitFor(() => expect(setLayoutCalls()).toEqual([['no-such-widget', 'apps', 'battery', 'clock-weather']]));
});

// --- Drag the dock to the other edge ---

const edgeCalls = () => calls.map(([c]) => c).filter((c) => c === 'set_dock_drag_offset' || c === 'set_edge');
const offsetsSent = () => calls.filter(([c]) => c === 'set_dock_drag_offset').map(([, a]) => (a as { dy: number }).dy);
const escapeCalls = () => calls.filter(([c]) => c === 'set_drag_escape').map(([, a]) => (a as { active: boolean }).active);
const pointer = (el: Element, type: string, screenY: number, button = 0, buttons = type === 'pointerup' ? 0 : 1) =>
  fireEvent(el, Object.assign(new MouseEvent(type, { bubbles: true, cancelable: true, button, buttons, screenY }), { pointerId: 7 }));

test('dragging the dock background to the top half docks it at the top', async () => {
  vi.spyOn(window.screen, 'height', 'get').mockReturnValue(1080);
  const { container } = render(<Dock layout={['battery', 'apps']} />);
  const dock = container.firstElementChild as HTMLElement;
  pointer(dock, 'pointerdown', 1030);
  pointer(dock, 'pointermove', 300);
  await waitFor(() => expect(calls.find(([c]) => c === 'set_dock_drag_offset')?.[1]).toEqual({ dy: -730 }));
  pointer(dock, 'pointerup', 300);
  await waitFor(() => expect(edgeCalls()).toEqual(['set_dock_drag_offset', 'set_dock_drag_offset', 'set_edge']));
  expect(escapeCalls()).toEqual([true, false]);
  expect(calls.find(([c]) => c === 'set_edge')?.[1]).toEqual({ edge: 'top' });
});

test('a press on a tile never drags the dock, and edit mode turns the edge drag off', async () => {
  const { container } = render(<Dock layout={['battery', 'apps']} />);
  const dock = container.firstElementChild as HTMLElement;
  const tile = slot(container, 'battery').firstElementChild!;
  pointer(tile, 'pointerdown', 1030);
  pointer(dock, 'pointermove', 300);
  pointer(dock, 'pointerup', 300);
  await act(() => emit('dock:edit', { on: true }));
  await waitFor(() => expect(container.querySelector('[data-edit]')).not.toBeNull());
  pointer(dock, 'pointerdown', 1030);
  pointer(dock, 'pointermove', 300);
  pointer(dock, 'pointerup', 300);
  await new Promise((r) => setTimeout(r, 50));
  expect(edgeCalls()).toEqual([]);
});

/** Starts an edge drag past the threshold and waits for its first offset. */
async function startEdgeDrag(container: HTMLElement) {
  const dock = container.firstElementChild as HTMLElement;
  pointer(dock, 'pointerdown', 1030);
  pointer(dock, 'pointermove', 500);
  await waitFor(() => expect(offsetsSent()).toEqual([-530]));
  expect(escapeCalls()).toEqual([true]);
  return dock;
}
const settle = () => new Promise((r) => setTimeout(r, 30));
const lostCapture = (el: Element, pointerId: number) =>
  fireEvent(el, Object.assign(new Event('lostpointercapture', { bubbles: true }), { pointerId }));

test('right_click_cancels_edge_drag', async () => {
  const { container } = render(<Dock layout={['battery', 'apps']} />);
  const dock = await startEdgeDrag(container);
  pointer(dock, 'pointerdown', 500, 2, 2);
  const menu = new MouseEvent('contextmenu', { bubbles: true, cancelable: true });
  fireEvent(dock, menu);
  await waitFor(() => expect(offsetsSent()).toEqual([-530, 0]));
  expect(menu.defaultPrevented).toBe(true);
  expect(calls.map(([c]) => c)).not.toContain('show_dock_menu');
  pointer(dock, 'pointerup', 500);
  await settle();
  expect(calls.map(([c]) => c)).not.toContain('set_edge');
  expect(escapeCalls()).toEqual([true, false]);
  // The next right-click is an ordinary one again.
  fireEvent.contextMenu(dock);
  await waitFor(() => expect(calls.map(([c]) => c)).toContain('show_dock_menu'));
});

test('drag_cancel_event_cancels', async () => {
  const { container } = render(<Dock layout={['battery', 'apps']} />);
  const dock = await startEdgeDrag(container);
  await act(() => emit('dock:drag-cancel', null));
  await waitFor(() => expect(offsetsSent()).toEqual([-530, 0]));
  pointer(dock, 'pointerup', 500);
  await settle();
  expect(calls.map(([c]) => c)).not.toContain('set_edge');
  expect(escapeCalls()).toEqual([true, false]);
});

test('escape_hotkey_released_on_every_exit', async () => {
  // Release, Esc key, lost capture, pointer cancel, a move with no button down, unmount.
  const exits: Array<[string, (dock: HTMLElement) => void]> = [
    ['release', (d) => pointer(d, 'pointerup', 500)],
    ['keydown', () => void fireEvent.keyDown(window, { key: 'Escape' })],
    ['lost capture', (d) => lostCapture(d, 7)],
    ['cancel', (d) => pointer(d, 'pointercancel', 500)],
    ['no button', (d) => pointer(d, 'pointermove', 480, 0, 0)],
  ];
  for (const [name, exit] of exits) {
    calls.length = 0;
    const { container, unmount } = render(<Dock layout={['battery', 'apps']} />);
    const dock = await startEdgeDrag(container);
    exit(dock);
    await waitFor(() => expect(escapeCalls(), name).toEqual([true, false]));
    await waitFor(() => expect(offsetsSent(), name).toEqual([-530, 0]));
    unmount();
  }
  calls.length = 0;
  const { container, unmount } = render(<Dock layout={['battery', 'apps']} />);
  await startEdgeDrag(container);
  unmount();
  await waitFor(() => expect(escapeCalls()).toEqual([true, false]));
  expect(offsetsSent()).toEqual([-530, 0]);
});

test('lost_capture_cancels_and_resets_offset: a later drag works again', async () => {
  const { container } = render(<Dock layout={['battery', 'apps']} />);
  const dock = await startEdgeDrag(container);
  lostCapture(dock, 7);
  await waitFor(() => expect(offsetsSent()).toEqual([-530, 0]));
  calls.length = 0;
  pointer(dock, 'pointerdown', 1030);
  pointer(dock, 'pointermove', 500);
  await waitFor(() => expect(offsetsSent()).toEqual([-530]));
});

test('background_click_without_drag_still_clicks', async () => {
  // Every tile renders nothing: the bare dock's Start button is outside any slot.
  const { container } = render(
    <Dock layout={['battery']} mockData={{ battery: { present: false, percent: 0, charging: false } }} />,
  );
  const start = screen.getByRole('button', { name: 'Start' });
  const dock = container.firstElementChild as HTMLElement;
  const capture = vi.fn();
  dock.setPointerCapture = capture;
  pointer(start, 'pointerdown', 1030);
  pointer(dock, 'pointermove', 1032);
  pointer(start, 'pointerup', 1032);
  fireEvent.click(start);
  await waitFor(() => expect(calls.map(([c]) => c)).toContain('start_menu'));
  expect(capture).not.toHaveBeenCalled();
  // A background press that stays under the threshold captures nothing either.
  pointer(dock, 'pointerdown', 1030);
  pointer(dock, 'pointermove', 1035);
  pointer(dock, 'pointerup', 1035);
  expect(capture).not.toHaveBeenCalled();
  expect(edgeCalls()).toEqual([]);
});

test('hidden_tile_removable_in_edit_mode', async () => {
  const { container } = await renderEditing(['battery', 'apps'], {
    'widget:battery': { present: false, percent: 0, charging: false },
  });
  await waitFor(() => expect(slot(container, 'battery').querySelector('[data-edit-chip]')).toHaveTextContent('Battery'));
  fireEvent.click(screen.getByRole('button', { name: 'Remove Battery' }));
  await waitFor(() => expect(setLayoutCalls()).toEqual([['apps']]));
  // Out of edit mode the chip goes away again.
  await act(() => emit('dock:edit', { on: false }));
  await waitFor(() => expect(container.querySelector('[data-edit-chip]')).toBeNull());
});

test('reorder ghost and marker track the pointer under CSS zoom', async () => {
  const { container } = await renderEditing(['battery', 'apps', 'clock-weather']);
  const dock = container.firstElementChild as HTMLElement;
  layOut(dock);
  vi.spyOn(window, 'getComputedStyle').mockImplementation(
    (el: Element) => ({ zoom: el === dock ? '1.167' : '' }) as unknown as CSSStyleDeclaration,
  );
  const battery = slot(container, 'battery');
  press(battery, 'pointerdown', 50);
  press(dock, 'pointermove', 130);
  // 80 visual px of pointer travel is 80 / 1.167 px of translate inside the zoomed dock.
  expect(parseFloat(battery.style.transform.replace('translateX(', ''))).toBeCloseTo(80 / 1.167, 3);
  press(dock, 'pointermove', 260);
  const marker = container.querySelector('[data-drop-marker]') as HTMLElement;
  expect(parseFloat(marker.style.transform.replace('translateX(', ''))).toBeCloseTo(302 / 1.167, 3);
});

test('reorder lost capture and a right press drop the drag without a move', async () => {
  const { container } = await renderEditing(['battery', 'apps', 'clock-weather']);
  const dock = container.firstElementChild as HTMLElement;
  layOut(dock);
  const battery = slot(container, 'battery');
  press(battery, 'pointerdown', 50);
  press(dock, 'pointermove', 260);
  lostCapture(dock, 1);
  expect(battery.style.transform).toBe('');
  press(battery, 'pointerdown', 50);
  press(dock, 'pointermove', 260);
  press(dock, 'pointerdown', 260, 1, 2);
  expect(battery.style.transform).toBe('');
  press(dock, 'pointerup', 260);
  await settle();
  expect(setLayoutCalls()).toEqual([]);
});

test('right_button_during_drag_via_pointermove_cancels', async () => {
  const { container } = render(<Dock layout={['battery', 'apps']} />);
  const dock = await startEdgeDrag(container);
  pointer(dock, 'pointermove', 500, 2, 3); // left still held, right added: a move with buttons & 2
  await waitFor(() => expect(offsetsSent()).toEqual([-530, 0]));
  const menu = new MouseEvent('contextmenu', { bubbles: true, cancelable: true });
  fireEvent(dock, menu);
  expect(menu.defaultPrevented).toBe(true);
  expect(calls.map(([c]) => c)).not.toContain('show_dock_menu');
  pointer(dock, 'pointerup', 500);
  await settle();
  expect(calls.map(([c]) => c)).not.toContain('set_edge');
  expect(escapeCalls()).toEqual([true, false]);
});

test('contextmenu_during_drag_cancels', async () => {
  const { container } = render(<Dock layout={['battery', 'apps']} />);
  const dock = await startEdgeDrag(container);
  const menu = new MouseEvent('contextmenu', { bubbles: true, cancelable: true });
  fireEvent(dock, menu);
  await waitFor(() => expect(offsetsSent()).toEqual([-530, 0]));
  expect(menu.defaultPrevented).toBe(true);
  expect(calls.map(([c]) => c)).not.toContain('show_dock_menu');
  expect(escapeCalls()).toEqual([true, false]);
});

test('right button via pointermove or a context menu cancels a reorder drag', async () => {
  const { container } = await renderEditing(['battery', 'apps', 'clock-weather']);
  const dock = container.firstElementChild as HTMLElement;
  layOut(dock);
  const battery = slot(container, 'battery');
  press(battery, 'pointerdown', 50);
  press(dock, 'pointermove', 260);
  fireEvent(dock, Object.assign(new MouseEvent('pointermove', { bubbles: true, button: 2, buttons: 3, clientX: 260 }), { pointerId: 1 }));
  expect(battery.style.transform).toBe('');
  press(battery, 'pointerdown', 50);
  press(dock, 'pointermove', 260);
  fireEvent.contextMenu(dock);
  expect(battery.style.transform).toBe('');
  press(dock, 'pointerup', 260);
  await settle();
  expect(setLayoutCalls()).toEqual([]);
});
