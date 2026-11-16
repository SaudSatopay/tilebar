import { render, screen } from '@testing-library/react';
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
