import { render, screen } from '@testing-library/react';
import { expect, test } from 'vitest';
import { audioOutput } from '../../test/fixtures';
import { Tile } from './Tile';

test('shows the device name, volume and a slider at that level', () => {
  render(<Tile data={audioOutput} />);
  expect(screen.getByText('Speakers')).toBeInTheDocument();
  expect(screen.getByText('8%')).toBeInTheDocument();
  expect(screen.getByRole('slider', { name: 'Volume' })).toHaveAttribute('aria-valuenow', '8');
});

test('muted shows the muted icon', () => {
  render(<Tile data={{ ...audioOutput, muted: true }} />);
  expect(screen.getByRole('img', { name: 'Muted' })).toBeInTheDocument();
});

test('neutral placeholder before data arrives', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.queryByText(/%$/)).toBeNull();
});
