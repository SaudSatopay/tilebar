import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { nowPlaying } from '../test/fixtures';
import { defineWidget, type WidgetDef } from '../widgets/types';
import { PopoverRoot } from './PopoverRoot';

// jsdom has no ResizeObserver; the show-time size report doesn't need one.
class FakeResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}

let calls: Array<[string, unknown]>;
let snapshots: Record<string, unknown>;

beforeEach(() => {
  vi.stubGlobal('ResizeObserver', FakeResizeObserver);
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({
    x: 0, y: 0, left: 0, top: 0, right: 300.4, bottom: 112, width: 300.4, height: 112, toJSON: () => ({}),
  } as DOMRect);
  calls = [];
  snapshots = {};
  mockIPC(
    (cmd, args) => {
      calls.push([cmd, args]);
      return cmd === 'snapshot' ? (snapshots[(args as { event: string }).event] ?? null) : null;
    },
    { shouldMockEvents: true },
  );
});

afterEach(() => {
  cleanup(); // unmount (and unlisten) while the IPC mocks still exist
  clearMocks();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const counter = (id: string) =>
  defineWidget<{ n: number }>({
    id,
    name: id,
    description: '',
    group: 'Test',
    event: `widget:${id}`,
    Tile: () => null,
    Popover: ({ data }) => <p>{`${id} ${data?.n ?? 'none'}`}</p>,
  });
const plain = defineWidget({ id: 'plain', name: 'Plain', description: '', group: 'Test', event: 'widget:plain', Tile: () => null });
const broken = defineWidget<{ n: number }>({
  id: 'broken',
  name: 'Broken',
  description: '',
  group: 'Test',
  event: 'widget:broken',
  Tile: () => null,
  Popover: () => {
    throw new Error('popover bug');
  },
});
const empty = defineWidget({ id: 'empty', name: 'Empty', description: '', group: 'Test', event: '', Tile: () => null, Popover: () => null });
const widgets = { alpha: counter('alpha'), beta: counter('beta'), plain, broken, empty } as Record<string, WidgetDef>;

const named = (cmd: string) => calls.filter(([c]) => c === cmd);

/** The popover:show listener is registered once the window asks for the missed-show snapshot. */
async function mounted() {
  await waitFor(() =>
    expect(calls).toContainEqual(['snapshot', { event: 'popover:show' }]),
  );
}

async function show(widget: string) {
  await act(async () => {
    await emit('popover:show', { widget });
  });
}

test('renders nothing until a popover is shown', async () => {
  const { container } = render(<PopoverRoot widgets={widgets} />);
  await mounted();
  expect(container).toBeEmptyDOMElement();
  expect(named('set_popover_content_size')).toEqual([]);
});

test("renders any widget's Popover with that widget's live state", async () => {
  snapshots['widget:alpha'] = { n: 1 };
  render(<PopoverRoot widgets={widgets} />);
  await mounted();
  await show('alpha');
  expect(await screen.findByText('alpha 1')).toBeInTheDocument();
  await act(async () => {
    await emit('widget:alpha', { n: 2 });
  });
  expect(await screen.findByText('alpha 2')).toBeInTheDocument();
});

test('switching widgets swaps the content', async () => {
  snapshots['widget:alpha'] = { n: 1 };
  snapshots['widget:beta'] = { n: 7 };
  render(<PopoverRoot widgets={widgets} />);
  await mounted();
  await show('alpha');
  await screen.findByText('alpha 1');
  await show('beta');
  expect(await screen.findByText('beta 7')).toBeInTheDocument();
  expect(screen.queryByText('alpha 1')).toBeNull();
});

test('the real registry renders the Now Playing popover', async () => {
  snapshots['widget:now-playing'] = nowPlaying;
  render(<PopoverRoot />);
  await mounted();
  await show('now-playing');
  expect(await screen.findByText('Night Lines')).toBeInTheDocument();
});

test('reports its content size (rounded up) on every show, so Rust can fit and show the window', async () => {
  render(<PopoverRoot widgets={widgets} />);
  await mounted();
  await show('alpha');
  await show('alpha');
  expect(named('set_popover_content_size')).toEqual([
    ['set_popover_content_size', { widget: 'alpha', width: 301, height: 112 }],
    ['set_popover_content_size', { widget: 'alpha', width: 301, height: 112 }],
  ]);
});

test('picks up a popover shown before this window loaded', async () => {
  snapshots['popover:show'] = { widget: 'beta' };
  snapshots['widget:beta'] = { n: 3 };
  render(<PopoverRoot widgets={widgets} />);
  expect(await screen.findByText('beta 3')).toBeInTheDocument();
  await waitFor(() => expect(named('set_popover_content_size')).toHaveLength(1));
});

test('Esc hides the popover', async () => {
  render(<PopoverRoot widgets={widgets} />);
  await mounted();
  fireEvent.keyDown(window, { key: 'Enter' });
  expect(named('hide_popover')).toEqual([]);
  fireEvent.keyDown(window, { key: 'Escape' });
  expect(named('hide_popover')).toEqual([['hide_popover', {}]]);
});

test('a widget without a Popover renders nothing and hides the popover', async () => {
  const { container } = render(<PopoverRoot widgets={widgets} />);
  await mounted();
  await show('plain');
  await waitFor(() => expect(named('hide_popover')).toHaveLength(1));
  expect(container).toBeEmptyDOMElement();
  expect(named('set_popover_content_size')).toEqual([]);
});

test('a Popover that throws is contained: logged, popover hidden, the others still work', async () => {
  const errors = vi.spyOn(console, 'error').mockImplementation(() => {});
  snapshots['widget:alpha'] = { n: 1 };
  render(<PopoverRoot widgets={widgets} />);
  await mounted();
  await show('broken');
  await waitFor(() => expect(named('hide_popover')).toEqual([['hide_popover', {}]]));
  expect(errors).toHaveBeenCalledWith('popover: broken failed to render', expect.any(Error));
  expect(named('set_popover_content_size')).toEqual([]);
  await show('alpha');
  expect(await screen.findByText('alpha 1')).toBeInTheDocument();
  expect(named('set_popover_content_size')).toEqual([
    ['set_popover_content_size', { widget: 'alpha', width: 301, height: 112 }],
  ]);
});

test('a Popover that throws gets a fresh try on its next show', async () => {
  vi.spyOn(console, 'error').mockImplementation(() => {});
  render(<PopoverRoot widgets={widgets} />);
  await mounted();
  await show('broken');
  await show('broken');
  await waitFor(() => expect(named('hide_popover')).toHaveLength(2));
});

test('content that measures 0 × 0 at show time is reported and hidden, not shown', async () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({
    x: 0, y: 0, left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0, toJSON: () => ({}),
  } as DOMRect);
  render(<PopoverRoot widgets={widgets} />);
  await mounted();
  await show('empty');
  expect(named('hide_popover')).toEqual([['hide_popover', {}]]);
  expect(named('set_popover_content_size')).toEqual([]);
  expect(warn).toHaveBeenCalledWith(expect.stringContaining('empty rendered no content'));
});
