import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, test } from 'vitest';
import type { City } from '../lib/bindings/City';
import type { SettingsView } from '../lib/bindings/SettingsView';
import { SettingsRoot } from './SettingsRoot';

const riyadh: City = { name: 'Riyadh, Saudi Arabia', lat: 24.7, lon: 46.7 };
let view: SettingsView;
let calls: Array<[string, Record<string, unknown> | undefined]>;

beforeEach(() => {
  view = { taskbar_mode: 'hide_completely', city: null, unit: 'c', launch_at_login: true };
  calls = [];
  mockIPC((name, args) => {
    calls.push([name, args as Record<string, unknown> | undefined]);
    if (name === 'get_settings') return view;
    if (name === 'search_city') return [riyadh];
    if (name === 'update_settings') {
      view = { ...view, ...(args as { patch: Partial<SettingsView> }).patch };
      return view;
    }
    return null;
  });
});
afterEach(() => clearMocks());

const updates = () => calls.filter(([n]) => n === 'update_settings').map(([, a]) => a?.patch);

test('renders the current values from get_settings', async () => {
  view = { taskbar_mode: 'auto_hide', city: riyadh, unit: 'f', launch_at_login: false };
  render(<SettingsRoot />);
  expect(await screen.findByRole('radio', { name: /Auto-hide/ })).toBeChecked();
  expect(screen.getByRole('radio', { name: /Hide completely/ })).not.toBeChecked();
  expect(screen.getByRole('checkbox', { name: /Launch at login/ })).not.toBeChecked();
  expect(screen.getByRole('radio', { name: '°F' })).toBeChecked();
  expect(screen.getByText('Riyadh, Saudi Arabia')).toBeInTheDocument();
});

test('typing a city searches; choosing a result updates the city', async () => {
  render(<SettingsRoot />);
  fireEvent.change(await screen.findByRole('searchbox', { name: 'City' }), { target: { value: 'Riyadh' } });
  const result = await screen.findByRole('button', { name: 'Riyadh, Saudi Arabia' });
  expect(calls).toContainEqual(['search_city', { q: 'Riyadh' }]);
  fireEvent.click(result);
  await waitFor(() => expect(updates()).toEqual([{ city: riyadh }]));
});

test('toggling launch at login sends only that field', async () => {
  render(<SettingsRoot />);
  fireEvent.click(await screen.findByRole('checkbox', { name: /Launch at login/ }));
  await waitFor(() => expect(updates()).toEqual([{ launch_at_login: false }]));
});

test('choosing a taskbar mode or unit sends only that field', async () => {
  render(<SettingsRoot />);
  fireEvent.click(await screen.findByRole('radio', { name: /Auto-hide/ }));
  await waitFor(() => expect(updates()).toEqual([{ taskbar_mode: 'auto_hide' }]));
  fireEvent.click(screen.getByRole('radio', { name: '°F' }));
  await waitFor(() => expect(updates()).toEqual([{ taskbar_mode: 'auto_hide' }, { unit: 'f' }]));
});

test('a failed update shows the error and resyncs from get_settings', async () => {
  mockIPC((name) => {
    if (name === 'get_settings') return view;
    if (name === 'update_settings') throw 'could not hide the taskbar';
    return null;
  });
  render(<SettingsRoot />);
  fireEvent.click(await screen.findByRole('radio', { name: /Auto-hide/ }));
  expect(await screen.findByRole('alert')).toHaveTextContent('could not hide the taskbar');
  expect(screen.getByRole('radio', { name: /Hide completely/ })).toBeChecked();
});

// Final review S1 (spec §5.7).
test('"Restore taskbar & quit" quits through the same command as the dock menu', async () => {
  render(<SettingsRoot />);
  fireEvent.click(await screen.findByRole('button', { name: 'Restore taskbar & quit' }));
  await waitFor(() => expect(calls.map(([n]) => n)).toContain('quit_and_restore'));
  expect(updates()).toEqual([]);
});
