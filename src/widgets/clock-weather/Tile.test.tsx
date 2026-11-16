import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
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
