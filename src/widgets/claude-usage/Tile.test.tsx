import { render, screen } from '@testing-library/react';
import { afterEach, beforeEach, expect, test } from 'vitest';
import { freezeMinute } from '../../lib/ticker';
import { claudeUsage, MOCK_NOW } from '../../test/fixtures';
import { Tile } from './Tile';

beforeEach(() => freezeMinute(MOCK_NOW));
afterEach(() => freezeMinute(null));

test('session and weekly limits with resets, and the most-used model', () => {
  render(<Tile data={claudeUsage} />);
  for (const text of ['Session', '34%', '2h 59m', 'Weekly', '28%', '13 Tue', 'Opus 5.5', 'most used', '48.1M']) {
    expect(screen.getByText(text)).toBeInTheDocument();
  }
  expect(screen.getByRole('progressbar', { name: 'Session' })).toHaveAttribute('aria-valuenow', '34');
  expect(screen.getByRole('progressbar', { name: 'Weekly' })).toHaveAttribute('aria-valuenow', '28');
});

test('neutral placeholder before data arrives', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.getByText('Session')).toBeInTheDocument();
  expect(screen.queryByText('34%')).toBeNull();
});
