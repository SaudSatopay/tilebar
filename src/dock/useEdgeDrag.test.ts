import { act, renderHook } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import type { PointerEvent as ReactPointerEvent } from 'react';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { DockEdge } from '../lib/bindings/DockEdge';
import { edgeForRelease, useEdgeDrag } from './useEdgeDrag';

test('edgeForRelease: the top half docks at the top', () => {
  expect(edgeForRelease(0, 0, 1080)).toBe('top');
  expect(edgeForRelease(539, 0, 1080)).toBe('top');
  expect(edgeForRelease(540, 0, 1080)).toBe('bottom');
  expect(edgeForRelease(1079, 0, 1080)).toBe('bottom');
  // A monitor that does not start at 0.
  expect(edgeForRelease(1100, 1080, 1080)).toBe('top');
  expect(edgeForRelease(1700, 1080, 1080)).toBe('bottom');
});

let calls: Array<[string, unknown]>;
let frames: Array<() => void>;
let root: HTMLDivElement;
let background: HTMLElement;
let tile: HTMLElement;

beforeEach(() => {
  calls = [];
  frames = [];
  mockIPC((cmd, args) => {
    calls.push([cmd, args]);
    return null;
  });
  vi.stubGlobal('requestAnimationFrame', (cb: () => void) => frames.push(cb));
  vi.stubGlobal('cancelAnimationFrame', (id: number) => {
    frames[id - 1] = () => {};
  });
  root = document.createElement('div');
  root.setPointerCapture = vi.fn();
  root.releasePointerCapture = vi.fn();
  background = root;
  const slot = document.createElement('div');
  slot.setAttribute('data-widget', 'battery');
  tile = document.createElement('span');
  slot.append(tile);
  root.append(slot);
});
afterEach(() => {
  clearMocks();
  vi.unstubAllGlobals();
});

const names = () => calls.map(([c]) => c);
const offsets = () => calls.filter(([c]) => c === 'set_dock_drag_offset').map(([, a]) => (a as { dy: number }).dy);
const runFrames = () => {
  const due = frames.splice(0);
  act(() => due.forEach((f) => f()));
};

function setup(opts: { enabled?: boolean; edge?: DockEdge } = {}) {
  const { result } = renderHook(() =>
    useEdgeDrag({
      enabled: opts.enabled ?? true,
      rootRef: { current: root },
      edge: opts.edge ?? 'bottom',
      monitor: () => ({ top: 0, height: 1080 }),
    }),
  );
  const ev = (target: Element, screenY: number, extra: object = {}) =>
    ({ target, screenY, pointerId: 1, button: 0, ...extra }) as unknown as ReactPointerEvent<HTMLElement>;
  const h = result.current.handlers;
  return {
    down: (target: Element, y: number) => h.onPointerDown(ev(target, y)),
    move: (y: number) => h.onPointerMove(ev(root, y)),
    up: (y: number) => h.onPointerUp(ev(root, y)),
    cancel: () => h.onPointerCancel(),
  };
}
const flush = () => act(() => new Promise<void>((r) => setTimeout(r, 0)));

test('no_drag_below_12px_threshold', async () => {
  const d = setup();
  d.down(background, 1000);
  d.move(989); // 11 px up
  d.move(1011); // 11 px down
  runFrames();
  d.up(300); // released far up, but it never became a drag
  await flush();
  expect(names()).toEqual([]);
});

test('past the threshold the window follows the pointer once per frame', () => {
  const d = setup();
  d.down(background, 1000);
  d.move(988); // 12 px: a drag
  d.move(900);
  d.move(800);
  expect(offsets()).toEqual([]); // nothing until the frame
  runFrames();
  expect(offsets()).toEqual([-200]); // the latest position, once
  d.move(700);
  runFrames();
  expect(offsets()).toEqual([-200, -300]);
});

test('release in the top half resets the offset, then docks at the top', async () => {
  const d = setup();
  d.down(background, 1000);
  d.move(400);
  runFrames();
  d.up(400);
  await flush();
  expect(names()).toEqual(['set_dock_drag_offset', 'set_dock_drag_offset', 'set_edge']);
  expect(offsets()).toEqual([-600, 0]);
  expect(calls[2][1]).toEqual({ edge: 'top' });
});

test('release in the bottom half springs back without set_edge', async () => {
  const d = setup();
  d.down(background, 1000);
  d.move(700);
  runFrames();
  d.up(700);
  await flush();
  expect(offsets()).toEqual([-300, 0]);
  expect(names()).not.toContain('set_edge');
});

test('a top dock released in the top half stays; released in the bottom half goes to the bottom', async () => {
  const stay = setup({ edge: 'top' });
  stay.down(background, 30);
  stay.move(200);
  stay.up(200);
  await flush();
  expect(names()).not.toContain('set_edge');
  calls.length = 0;
  const go = setup({ edge: 'top' });
  go.down(background, 30);
  go.move(900);
  go.up(900);
  await flush();
  expect(calls.find(([c]) => c === 'set_edge')?.[1]).toEqual({ edge: 'bottom' });
});

test('escape_cancels_and_resets_offset', async () => {
  const d = setup();
  d.down(background, 1000);
  d.move(300);
  runFrames();
  act(() => {
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
  });
  await flush();
  expect(offsets()).toEqual([-700, 0]);
  d.up(300); // the release after Esc does nothing more
  await flush();
  expect(names()).not.toContain('set_edge');
  expect(offsets()).toEqual([-700, 0]);
});

test('a cancelled pointer resets the offset and docks nowhere', async () => {
  const d = setup();
  d.down(background, 1000);
  d.move(300);
  d.cancel();
  await flush();
  expect(offsets()).toEqual([0]);
  expect(names()).not.toContain('set_edge');
});

test('drag_starts_only_on_background_not_tiles', async () => {
  const d = setup();
  d.down(tile, 1000);
  d.move(300);
  runFrames();
  d.up(300);
  await flush();
  expect(names()).toEqual([]);
  expect(root.setPointerCapture).not.toHaveBeenCalled();
});

test('no_edge_drag_in_edit_mode', async () => {
  const d = setup({ enabled: false });
  d.down(background, 1000);
  d.move(300);
  runFrames();
  d.up(300);
  await flush();
  expect(names()).toEqual([]);
});

test('only the primary button drags', async () => {
  const { result } = renderHook(() =>
    useEdgeDrag({ enabled: true, rootRef: { current: root }, edge: 'bottom', monitor: () => ({ top: 0, height: 1080 }) }),
  );
  result.current.handlers.onPointerDown({ target: background, screenY: 1000, pointerId: 1, button: 2 } as never);
  result.current.handlers.onPointerMove({ target: root, screenY: 300, pointerId: 1 } as never);
  runFrames();
  expect(names()).toEqual([]);
});
