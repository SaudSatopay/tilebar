import { render, screen } from '@testing-library/react';
import { afterEach, expect, test } from 'vitest';
import { freezeMinute } from '../../lib/ticker';
import { MOCK_NOW, screenTime } from '../../test/fixtures';
import { Tile } from './Tile';

afterEach(() => freezeMinute(null));

test('shows the total for today and 24 hourly bars', () => {
  freezeMinute(MOCK_NOW);
  const { container } = render(<Tile data={screenTime} />);
  expect(screen.getByText('Screen Time')).toBeInTheDocument();
  expect(screen.getByText('2h 24m')).toBeInTheDocument();
  expect(container.querySelectorAll('[data-hour]')).toHaveLength(24);
  expect(container.querySelector('[data-hour="23"]')).toHaveAttribute('data-current', 'true');
});

test('neutral placeholder before data arrives', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.getByText('Screen Time')).toBeInTheDocument();
  expect(screen.queryByText('2h 24m')).toBeNull();
});
