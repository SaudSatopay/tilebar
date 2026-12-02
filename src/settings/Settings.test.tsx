import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, test } from 'vitest';
import type { City } from '../lib/bindings/City';
import type { SettingsPatch } from '../lib/bindings/SettingsPatch';
import type { SettingsView } from '../lib/bindings/SettingsView';
import { SettingsRoot } from './SettingsRoot';

const riyadh: City = { name: 'Riyadh, Saudi Arabia', lat: 24.7, lon: 46.7 };
const base: SettingsView = {
  taskbar_mode: 'hide_completely',
  city: null,
  unit: 'c',
  launch_at_login: true,
  edge: 'bottom',
  size: 'm',
  shape: 'pill',
  style: 'glass',
  clock_24h: null,
  previews: true,
  minimize_animation: true,
  minimize_animation_available: true,
  claude_auto_renew: true,
  glass_in_screenshots: false,
};
let view: SettingsView;
let calls: Array<[string, Record<string, unknown> | undefined]>;

beforeEach(() => {
  view = { ...base };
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
  view = { ...base, taskbar_mode: 'auto_hide', city: riyadh, unit: 'f', launch_at_login: false };
  render(<SettingsRoot />);
  expect(await screen.findByRole('radio', { name: /Auto-hide/ })).toBeChecked();
  expect(screen.getByRole('radio', { name: /Hide completely/ })).not.toBeChecked();
  expect(screen.getByRole('checkbox', { name: /Launch at login/ })).not.toBeChecked();
  expect(screen.getByRole('radio', { name: '°F' })).toBeChecked();
  expect(screen.getByText('Riyadh, Saudi Arabia')).toBeInTheDocument();
});

test('renders the dock look, the clock and the switches from get_settings', async () => {
  render(<SettingsRoot />);
  for (const name of ['Bottom', 'Medium', 'Pill', 'Glass', 'System']) {
    expect(await screen.findByRole('radio', { name })).toBeChecked();
  }
  for (const name of ['Window previews', 'Minimize animation', 'Renew Claude sign-in']) {
    expect(screen.getByRole('checkbox', { name })).toBeChecked();
  }
  expect(screen.getByRole('checkbox', { name: 'Show dock in screenshots' })).not.toBeChecked();
  cleanup();

  view = {
    ...base,
    edge: 'top',
    size: 'l',
    shape: 'full_width',
    style: 'solid_white',
    clock_24h: false,
    previews: false,
    glass_in_screenshots: true,
  };
  render(<SettingsRoot />);
  for (const name of ['Top', 'Large', 'Full width', 'Solid white', '12-hour']) {
    expect(await screen.findByRole('radio', { name })).toBeChecked();
  }
  expect(screen.getByRole('radio', { name: 'System' })).not.toBeChecked();
  expect(screen.getByRole('checkbox', { name: 'Window previews' })).not.toBeChecked();
  expect(screen.getByRole('checkbox', { name: 'Show dock in screenshots' })).toBeChecked();
});

test.each<[string, string, SettingsPatch]>([
  ['radio', 'Top', { edge: 'top' }],
  ['radio', 'Small', { size: 's' }],
  ['radio', 'Large', { size: 'l' }],
  ['radio', 'Full width', { shape: 'full_width' }],
  ['radio', 'Solid black', { style: 'solid_black' }],
  ['radio', 'Solid white', { style: 'solid_white' }],
  ['radio', '12-hour', { clock_24h: false }],
  ['radio', '24-hour', { clock_24h: true }],
  ['checkbox', 'Window previews', { previews: false }],
  ['checkbox', 'Minimize animation', { minimize_animation: false }],
  ['checkbox', 'Renew Claude sign-in', { claude_auto_renew: false }],
  ['checkbox', 'Show dock in screenshots', { glass_in_screenshots: true }],
])('the %s "%s" sends only %j', async (role, name, patch) => {
  render(<SettingsRoot />);
  fireEvent.click(await screen.findByRole(role, { name }));
  await waitFor(() => expect(updates()).toEqual([patch]));
});

// Final review m-4 (lane D O3): until the D3 gate passes the animation can't run, so the switch
// is shown off and disabled, says why, and sends nothing.
test('the Minimize animation switch is disabled, "Not available yet", while the animation is unavailable', async () => {
  view = { ...base, minimize_animation: true, minimize_animation_available: false };
  render(<SettingsRoot />);
  const toggle = await screen.findByRole('checkbox', { name: 'Minimize animation' });
  expect(toggle).toBeDisabled();
  expect(toggle).not.toBeChecked();
  expect(toggle).toHaveAccessibleDescription('Not available yet');
  fireEvent.click(toggle);
  // The other switches still work, and are not marked.
  const previews = screen.getByRole('checkbox', { name: 'Window previews' });
  expect(previews).toBeEnabled();
  expect(previews).not.toHaveAccessibleDescription();
  fireEvent.click(previews);
  await waitFor(() => expect(updates()).toEqual([{ previews: false }]));
});

test('once available, the Minimize animation switch is a normal switch', async () => {
  render(<SettingsRoot />);
  const toggle = await screen.findByRole('checkbox', { name: 'Minimize animation' });
  expect(toggle).toBeEnabled();
  expect(toggle).toBeChecked();
  expect(screen.queryByText('Not available yet')).not.toBeInTheDocument();
});

test('choosing System for the clock sends clock_24h: null, back to Windows\' format', async () => {
  view = { ...base, clock_24h: true };
  render(<SettingsRoot />);
  fireEvent.click(await screen.findByRole('radio', { name: 'System' }));
  await waitFor(() => expect(updates()).toEqual([{ clock_24h: null }]));
  expect(screen.getByRole('radio', { name: 'System' })).toBeChecked();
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
