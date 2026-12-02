import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, test } from 'vitest';
import { addWidget } from '../lib/layout';
import { DEFAULT_LAYOUT, registry } from '../widgets/registry';
import { PickerRoot } from './PickerRoot';

let layout: string[];
let calls: Array<[string, Record<string, unknown> | undefined]>;

beforeEach(() => {
  layout = ['apps', 'clock-weather'];
  calls = [];
  mockIPC(
    (name, args) => {
      calls.push([name, args as Record<string, unknown> | undefined]);
      if (name === 'snapshot') return (args as { event: string }).event === 'dock:layout' ? layout : null;
      if (name === 'get_layout') return layout;
      if (name === 'set_layout') return (args as { ids: string[] }).ids;
      return null;
    },
    { shouldMockEvents: true },
  );
});
afterEach(() => {
  cleanup();
  clearMocks();
});

const cardFor = (name: string) =>
  document.querySelector<HTMLElement>(`li[data-widget-card="${Object.values(registry).find((d) => d.name === name)?.id}"]`) as HTMLElement;

test('renders one section per group and a card per widget, with a static tile', async () => {
  const { container } = render(<PickerRoot />);
  const groups = new Set(Object.values(registry).map((d) => d.group));
  await waitFor(() => expect(container.querySelectorAll('h2').length).toBeGreaterThan(0));
  expect([...container.querySelectorAll('h2')].map((h) => h.textContent).sort()).toEqual([...groups].sort());
  expect(container.querySelectorAll('li')).toHaveLength(Object.keys(registry).length);
  for (const def of Object.values(registry)) {
    const card = cardFor(def.name);
    expect(within(card).getByText(def.description)).toBeInTheDocument();
    const preview = card.querySelector('[inert]');
    expect(preview).not.toBeNull();
    expect(preview?.childElementCount).toBeGreaterThan(0);
  }
  // Rendering previews starts nothing in Rust.
  expect(calls.map(([n]) => n).filter((n) => n !== 'snapshot' && n !== 'get_layout' && !n.startsWith('plugin:'))).toEqual([]);
});

test('picker_preview_never_reports_icon_rects', async () => {
  const { container } = render(<PickerRoot />);
  await waitFor(() => expect(container.querySelectorAll('li').length).toBeGreaterThan(0));
  // The apps card draws real app buttons (from fixtures), but must not touch the dock's rects or previews.
  const appsCard = document.querySelector('li[data-widget-card="apps"]') as HTMLElement;
  expect(appsCard.querySelectorAll('[data-app-key]').length).toBeGreaterThan(0);
  await new Promise((r) => setTimeout(r, 50));
  const names = calls.map(([n]) => n);
  expect(names).not.toContain('set_app_icon_rects');
  expect(names).not.toContain('show_previews');
  expect(names).not.toContain('hide_previews');
});

test('search narrows the cards', async () => {
  const { container } = render(<PickerRoot />);
  fireEvent.change(await screen.findByRole('searchbox', { name: 'Search widgets' }), { target: { value: 'clock' } });
  expect([...container.querySelectorAll('li')].map((li) => li.getAttribute('data-widget-card'))).toEqual(['clock-weather']);
  expect(screen.getByText('Date, Time & Weather')).toBeInTheDocument();
  fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'zzz' } });
  expect(screen.getByText(/No widgets match/)).toBeInTheDocument();
});

test('Add calls setLayout with the widget added on its natural side', async () => {
  render(<PickerRoot />);
  const add = within(cardFor('Battery')).getByRole('button', { name: 'Add Battery' });
  await waitFor(() => expect(within(cardFor('Date, Time & Weather')).getByRole('button')).toBeDisabled());
  fireEvent.click(add);
  await waitFor(() => expect(calls.find(([n]) => n === 'set_layout')?.[1]).toEqual({ ids: addWidget(layout, 'battery', DEFAULT_LAYOUT) }));
  expect(addWidget(layout, 'battery', DEFAULT_LAYOUT)).toEqual(['battery', 'apps', 'clock-weather']);
});

test('a widget already in the layout shows Added, disabled', async () => {
  render(<PickerRoot />);
  await waitFor(() => expect(within(cardFor('Date, Time & Weather')).getByRole('button', { name: 'Added Date, Time & Weather' })).toBeDisabled());
  expect(within(cardFor('Apps')).getByRole('button', { name: 'Added Apps' })).toBeDisabled();
  expect(within(cardFor('Battery')).getByRole('button', { name: 'Add Battery' })).toBeEnabled();
});
