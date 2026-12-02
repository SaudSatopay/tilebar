import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { PreviewWindows } from '../lib/bindings/PreviewWindows';
import { apps } from '../test/fixtures';
import { Tile } from '../widgets/apps/Tile';
import { LiveTileScope } from '../widgets/live';
import type { AppsState } from '../widgets/apps/types';
import { PreviewRoot } from './PreviewRoot';

type Call = [string, Record<string, unknown>];
let calls: Call[];

beforeEach(() => {
  calls = [];
  mockIPC(
    (cmd, args) => {
      calls.push([cmd, (args ?? {}) as Record<string, unknown>]);
      return null;
    },
    { shouldMockEvents: true },
  );
});

afterEach(() => {
  cleanup();
  clearMocks();
  vi.useRealTimers();
});

const named = (name: string) => calls.filter(([c]) => c === name);
const button = (name: string) => screen.getByRole('button', { name });

/** Lets the listeners the Tile registers on mount settle. */
async function mountTile(data: AppsState = apps) {
  vi.useFakeTimers();
  const r = render(
    <LiveTileScope>
      <Tile data={data} />
    </LiveTileScope>,
  );
  await act(() => vi.advanceTimersByTimeAsync(0));
  return r;
}

test('hover_500ms_opens_previews', async () => {
  await mountTile();
  fireEvent.pointerEnter(button('Terminal'));
  await act(() => vi.advanceTimersByTimeAsync(499));
  expect(named('show_previews')).toEqual([]);
  await act(() => vi.advanceTimersByTimeAsync(1));
  expect(named('show_previews')).toHaveLength(1);
  const [, args] = named('show_previews')[0];
  expect(args.key).toBe('terminal');
  expect(args.anchor).toEqual(expect.objectContaining({ x: expect.any(Number), width: expect.any(Number) }));
});

test('hovering briefly opens nothing', async () => {
  await mountTile();
  fireEvent.pointerEnter(button('Terminal'));
  await act(() => vi.advanceTimersByTimeAsync(300));
  fireEvent.pointerLeave(button('Terminal'));
  await act(() => vi.advanceTimersByTimeAsync(2000));
  expect(named('show_previews')).toEqual([]);
  // No timer survives the hover.
  expect(vi.getTimerCount()).toBe(0);
});

test('moving_to_another_icon_switches_without_delay', async () => {
  await mountTile();
  fireEvent.pointerEnter(button('Terminal'));
  await act(() => vi.advanceTimersByTimeAsync(500));
  fireEvent.pointerLeave(button('Terminal'));
  fireEvent.pointerEnter(button('Browser'));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(named('show_previews').map(([, a]) => a.key)).toEqual(['terminal', 'browser']);
  expect(named('hide_previews')).toEqual([]);
});

test('leaving_icon_and_preview_closes_after_300ms', async () => {
  await mountTile();
  fireEvent.pointerEnter(button('Terminal'));
  await act(() => vi.advanceTimersByTimeAsync(500));
  // The pointer leaves the icon for the preview window, which reports it.
  fireEvent.pointerLeave(button('Terminal'));
  await act(() => emit('preview:hover', { over: true }));
  await act(() => vi.advanceTimersByTimeAsync(1000));
  expect(named('hide_previews')).toEqual([]);
  // Then it leaves the preview too.
  await act(() => emit('preview:hover', { over: false }));
  await act(() => vi.advanceTimersByTimeAsync(299));
  expect(named('hide_previews')).toEqual([]);
  await act(() => vi.advanceTimersByTimeAsync(1));
  expect(named('hide_previews')).toHaveLength(1);
  expect(vi.getTimerCount()).toBe(0);
});

test('no_preview_for_app_without_windows', async () => {
  const pinnedOnly = { ...apps.items[0], key: 'idle', name: 'Idle', running: false, window_count: 0 };
  await mountTile({ items: [...apps.items, pinnedOnly] });
  fireEvent.pointerEnter(button('Idle'));
  await act(() => vi.advanceTimersByTimeAsync(2000));
  expect(named('show_previews')).toEqual([]);
});

test('a click on an app closes its preview at once', async () => {
  await mountTile();
  fireEvent.pointerEnter(button('Terminal'));
  await act(() => vi.advanceTimersByTimeAsync(500));
  fireEvent.pointerDown(button('Terminal'));
  expect(named('hide_previews')).toHaveLength(1);
});

test('edit mode and fullscreen close the preview', async () => {
  await mountTile();
  fireEvent.pointerEnter(button('Terminal'));
  await act(() => vi.advanceTimersByTimeAsync(500));
  await act(() => emit('dock:edit', { on: true }));
  expect(named('hide_previews')).toHaveLength(1);
  fireEvent.pointerEnter(button('Browser'));
  await act(() => vi.advanceTimersByTimeAsync(500));
  await act(() => emit('dock:state', { hidden_for_fullscreen: true }));
  expect(named('hide_previews')).toHaveLength(2);
});

// The preview window.
const shown: PreviewWindows = {
  key: 'terminal',
  windows: [
    { hwnd: 0x1234, title: 'Build log', minimized: false },
    { hwnd: 0x5678, title: 'Notes', minimized: true },
  ],
};

async function renderPreview(payload: PreviewWindows = shown) {
  render(<PreviewRoot />);
  await act(() => emit('preview:windows', payload));
}

test('one card per window, with its title', async () => {
  await renderPreview();
  expect(button('Switch to Build log')).toBeInTheDocument();
  expect(button('Switch to Notes').closest('[data-minimized]')).not.toBeNull();
});

test('more than six windows: six cards, then +N', async () => {
  const many = Array.from({ length: 9 }, (_, i) => ({ hwnd: i + 1, title: `W${i}`, minimized: false }));
  await renderPreview({ key: 'k', windows: many });
  expect(screen.getAllByRole('button', { name: /^Switch to/ })).toHaveLength(6);
  expect(screen.getByText('+3')).toBeInTheDocument();
});

test('click_card_activates_and_closes', async () => {
  await renderPreview();
  fireEvent.click(button('Switch to Notes'));
  expect(named('preview_activate')).toEqual([['preview_activate', { hwnd: 0x5678 }]]);
  expect(screen.queryByRole('button', { name: /^Switch to/ })).toBeNull();
});

test('close_button_sends_preview_close', async () => {
  await renderPreview();
  fireEvent.click(button('Close Build log'));
  expect(named('preview_close')).toEqual([['preview_close', { hwnd: 0x1234 }]]);
  expect(named('preview_activate')).toEqual([]);
});

test('the preview reports its thumbnail slots and the pointer going in and out', async () => {
  const heard: boolean[] = [];
  const { listen } = await import('@tauri-apps/api/event');
  await listen<{ over: boolean }>('preview:hover', (e) => heard.push(e.payload.over));
  await renderPreview();
  await waitFor(() => expect(named('set_preview_slots').length).toBeGreaterThan(0));
  const slots = named('set_preview_slots');
  const last = slots[slots.length - 1][1].slots as Array<[number, unknown]>;
  expect(last.map(([hwnd]) => hwnd)).toEqual([0x1234, 0x5678]);
  const root = document.querySelector('[data-preview-root]')!;
  fireEvent.pointerEnter(root);
  fireEvent.pointerLeave(root);
  await waitFor(() => expect(heard).toEqual([true, false]));
});

test('slots_reported_without_raf', async () => {
  // The preview window is hidden until its first slot report, and a hidden window may never
  // run animation frames: the report must not wait for one.
  vi.stubGlobal('requestAnimationFrame', () => 0);
  vi.stubGlobal('cancelAnimationFrame', () => {});
  try {
    await renderPreview();
    const slots = named('set_preview_slots');
    expect(slots).toHaveLength(1);
    expect((slots[0][1].slots as Array<[number, unknown]>).map(([hwnd]) => hwnd)).toEqual([0x1234, 0x5678]);
  } finally {
    vi.unstubAllGlobals();
  }
});
