import { render, screen } from '@testing-library/react';
import { expect, test } from 'vitest';
import { quickToggles } from '../../test/fixtures';
import { Tile } from './Tile';

test('a pill per radio, pressed when on', () => {
  render(<Tile data={quickToggles} />);
  expect(screen.getByRole('button', { name: 'Wi-Fi' })).toHaveAttribute('aria-pressed', 'true');
  expect(screen.getByRole('button', { name: 'Bluetooth' })).toHaveAttribute('aria-pressed', 'false');
  expect(screen.getByRole('button', { name: 'Wi-Fi settings' })).toBeInTheDocument();
  expect(screen.getByRole('button', { name: 'Bluetooth settings' })).toBeInTheDocument();
});

test('an absent radio has no pill', () => {
  render(<Tile data={{ wifi: null, bluetooth: false }} />);
  expect(screen.queryByRole('button', { name: 'Wi-Fi' })).toBeNull();
  expect(screen.getByRole('button', { name: 'Bluetooth' })).toBeInTheDocument();
});

test('no radios at all renders nothing', () => {
  const { container } = render(<Tile data={{ wifi: null, bluetooth: null }} />);
  expect(container).toBeEmptyDOMElement();
});

test('neutral placeholder before data arrives', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.queryByRole('button', { name: 'Wi-Fi' })).toBeNull();
});
