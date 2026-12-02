import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, test } from 'vitest';
import { freezeMinute } from '../../lib/ticker';
import { AppearanceContext } from '../../lib/appearance';
import type { Appearance } from '../../lib/bindings/Appearance';
import { MOCK_NOW, weather } from '../../test/fixtures';
import { Tile } from './Tile';

beforeEach(() => freezeMinute(MOCK_NOW));
afterEach(() => freezeMinute(null));

test('weekday, date, time, meridiem and temperature', () => {
  render(<Tile data={weather} />);
  for (const text of ['SUNDAY', 'Oct 11', '11:21', 'PM', '18°']) {
    expect(screen.getByText(text)).toBeInTheDocument();
  }
});

test('temperature is rounded', () => {
  render(<Tile data={{ ...weather, temp: 17.6 }} />);
  expect(screen.getByText('18°')).toBeInTheDocument();
});

test('neutral placeholder before weather arrives: the clock still shows', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.getByText('11:21')).toBeInTheDocument();
  expect(screen.queryByText(/°/)).toBeNull();
});

test('no location: a "Set city" button that opens Settings, no temperature', () => {
  const calls: string[] = [];
  mockIPC((name) => {
    calls.push(name);
    return null;
  });
  render(<Tile data={{ status: 'no_location', temp: null, unit: 'c', code: null, is_day: true }} />);
  expect(screen.queryByText(/°/)).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: 'Set city' }));
  expect(calls).toEqual(['open_settings_window']);
  clearMocks();
});

test('offline keeps the last value, dimmed', () => {
  const { container } = render(<Tile data={{ ...weather, status: 'offline' }} />);
  expect(screen.getByText('18°')).toBeInTheDocument();
  expect(container.querySelector('[data-dimmed]')).not.toBeNull();
  expect(screen.queryByRole('button', { name: 'Set city' })).toBeNull();
});

test('offline with no value yet shows nothing', () => {
  render(<Tile data={{ status: 'offline', temp: null, unit: 'c', code: null, is_day: true }} />);
  expect(screen.queryByText(/°/)).toBeNull();
  expect(screen.queryByRole('button', { name: 'Set city' })).toBeNull();
});

test('ok is not dimmed and has no Set city button', () => {
  const { container } = render(<Tile data={weather} />);
  expect(container.querySelector('[data-dimmed]')).toBeNull();
  expect(screen.queryByRole('button', { name: 'Set city' })).toBeNull();
});

test('clicking the clock opens the notification center', async () => {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  render(<Tile data={weather} />);
  fireEvent.click(screen.getByRole('button', { name: /Notification center/ }));
  await waitFor(() => expect(calls).toEqual([['notification_center', {}]]));
  clearMocks();
});

test('"Set city" opens Settings only, not the notification center behind it', () => {
  const calls: string[] = [];
  mockIPC((name) => {
    calls.push(name);
    return null;
  });
  render(<Tile data={{ status: 'no_location', temp: null, unit: 'c', code: null, is_day: true }} />);
  const setCity = screen.getByRole('button', { name: 'Set city' });
  fireEvent.click(setCity);
  fireEvent.keyDown(setCity, { key: 'Enter' });
  fireEvent.keyDown(setCity, { key: ' ' });
  expect(calls).toEqual(['open_settings_window']);
  // The tile body still opens the notification center, by click and by keyboard.
  const tile = screen.getByRole('button', { name: /Notification center/ });
  fireEvent.click(tile);
  fireEvent.keyDown(tile, { key: 'Enter' });
  expect(calls).toEqual(['open_settings_window', 'notification_center', 'notification_center']);
  clearMocks();
});

const appearance = (clock_24h: boolean): Appearance => ({
  edge: 'bottom',
  size: 'm',
  shape: 'pill',
  style: 'glass',
  clock_24h,
  size_factor: 1,
});

test('a 24-hour appearance shows 23:21 with no meridiem', () => {
  render(
    <AppearanceContext.Provider value={appearance(true)}>
      <Tile data={weather} />
    </AppearanceContext.Provider>,
  );
  expect(screen.getByText('23:21')).toBeInTheDocument();
  expect(screen.queryByText('PM')).toBeNull();
  expect(screen.getByRole('button', { name: /Notification center/ })).toHaveAccessibleName(
    'Notification center, SUNDAY Oct 11 23:21',
  );
});

test('a 12-hour appearance, or none yet, shows 11:21 PM', () => {
  const { unmount } = render(
    <AppearanceContext.Provider value={appearance(false)}>
      <Tile data={weather} />
    </AppearanceContext.Provider>,
  );
  expect(screen.getByText('11:21')).toBeInTheDocument();
  expect(screen.getByText('PM')).toBeInTheDocument();
  unmount();
  render(<Tile data={weather} />);
  expect(screen.getByText('PM')).toBeInTheDocument();
});
