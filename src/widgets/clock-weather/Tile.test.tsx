import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, expect, test } from 'vitest';
import { freezeMinute } from '../../lib/ticker';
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
  expect(calls).toEqual(['open_settings']);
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
  expect(screen.queryByRole('button')).toBeNull();
});

test('ok is not dimmed and has no Set city button', () => {
  const { container } = render(<Tile data={weather} />);
  expect(container.querySelector('[data-dimmed]')).toBeNull();
  expect(screen.queryByRole('button')).toBeNull();
});
