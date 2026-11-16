import { render, screen } from '@testing-library/react';
import { expect, test } from 'vitest';
import { battery } from '../../test/fixtures';
import { Tile } from './Tile';

test('shows the percentage and a bolt while charging', () => {
  render(<Tile data={battery} />);
  expect(screen.getByText('99')).toBeInTheDocument();
  expect(screen.getByRole('img', { name: 'Charging' })).toBeInTheDocument();
});

test('no bolt when not charging', () => {
  render(<Tile data={{ ...battery, percent: 57, charging: false }} />);
  expect(screen.getByText('57')).toBeInTheDocument();
  expect(screen.queryByRole('img', { name: 'Charging' })).toBeNull();
});

test('renders nothing on a PC without a battery', () => {
  const { container } = render(<Tile data={{ present: false, percent: 0, charging: false }} />);
  expect(container).toBeEmptyDOMElement();
});

test('neutral placeholder before data arrives', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.queryByRole('img', { name: 'Charging' })).toBeNull();
});
