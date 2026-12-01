import { cleanup, render, waitFor } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { mockData } from '../test/fixtures';
import { Dock } from './Dock';

// jsdom has no ResizeObserver: report a size as soon as anything is observed.
class FakeResizeObserver {
  constructor(private cb: ResizeObserverCallback) {}
  observe(target: Element) {
    const entry = { target, borderBoxSize: [{ inlineSize: 1200, blockSize: 60 }] } as unknown as ResizeObserverEntry;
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
      // The layout from Rust never arrives in these tests unless a test passes one.
      return cmd === 'get_layout' ? new Promise(() => {}) : null;
    },
    { shouldMockEvents: true },
  );
  // jsdom lays nothing out: give each tile (a slot's child) a 90 × 54 box, 100 px apart.
  vi.spyOn(Element.prototype, 'getBoundingClientRect').mockImplementation(function (this: Element) {
    const slot = this.parentElement;
    if (slot?.hasAttribute('data-widget')) {
      const i = [...slot.parentElement!.children].indexOf(slot);
      return new DOMRect(5 + i * 100, 3, 90, 54);
    }
    return new DOMRect(0, 0, 0, 0);
  });
});

afterEach(() => {
  cleanup();
  clearMocks();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const tileReports = () => calls.filter(([cmd]) => cmd === 'set_glass_tiles').map(([, args]) => args);

test('reports_tile_rects_once_laid_out', async () => {
  const layout = ['battery', 'clock-weather', 'audio-output'];
  const ipc = (cmd: string, args: unknown) => {
    calls.push([cmd, args]);
    return cmd === 'get_layout' ? layout : null;
  };
  mockIPC(ipc, { shouldMockEvents: true });
  render(<Dock />);
  // One report once the layout from Rust is laid out: dock-window CSS px, one rect per tile in
  // order, however often the observers fire.
  await waitFor(() => expect(tileReports()).toHaveLength(1));
  expect(tileReports()).toEqual([
    {
      rects: [
        { x: 5, y: 3, width: 90, height: 54 },
        { x: 105, y: 3, width: 90, height: 54 },
        { x: 205, y: 3, width: 90, height: 54 },
      ],
    },
  ]);
});

test('an empty dock (layout not known yet) reports no tiles', () => {
  render(<Dock />);
  expect(tileReports()).toEqual([]);
});

test('a dock with a fixed layout (tests, previews) neither reports tiles nor follows the glass', async () => {
  render(<Dock layout={['battery', 'clock-weather']} mockData={mockData} />);
  await waitFor(() => expect(calls.some(([c]) => c === 'set_dock_content_width')).toBe(true));
  expect(tileReports()).toEqual([]);
  expect(calls.filter(([c, a]) => c === 'snapshot' && (a as { event: string }).event === 'dock:glass')).toEqual([]);
});

test('the mock-mode dock (no fixed layout) follows the glass', async () => {
  render(<Dock mockData={mockData} />);
  await waitFor(() =>
    expect(calls.filter(([c, a]) => c === 'snapshot' && (a as { event: string }).event === 'dock:glass')).toHaveLength(1),
  );
});
