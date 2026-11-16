import { render, screen } from '@testing-library/react';
import { afterEach, expect, test } from 'vitest';
import { freezeMinute } from '../../lib/ticker';
import { MOCK_NOW } from '../../test/fixtures';
import { Tile } from './Tile';

afterEach(() => freezeMinute(null));

test('at 11:21 PM: 29 of 30 dots, the date and 97%', () => {
  freezeMinute(MOCK_NOW);
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelectorAll('[data-dot]')).toHaveLength(30);
  expect(container.querySelectorAll('[data-dot="on"]')).toHaveLength(29);
  expect(screen.getByText('Oct 11')).toBeInTheDocument();
  expect(screen.getByText('97%')).toBeInTheDocument();
});

test('at midnight no dot is filled', () => {
  freezeMinute(new Date(2026, 9, 12, 0, 0));
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelectorAll('[data-dot="on"]')).toHaveLength(0);
  expect(screen.getByText('0%')).toBeInTheDocument();
});
