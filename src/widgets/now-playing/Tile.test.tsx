import { render, screen } from '@testing-library/react';
import { expect, test } from 'vitest';
import { nowPlaying } from '../../test/fixtures';
import { Tile } from './Tile';

test('shows the round cover art of the current track', () => {
  render(<Tile data={nowPlaying} />);
  const art = screen.getByRole('img', { name: 'Night Lines — Mock Artist' });
  expect(art).toHaveAttribute('src', nowPlaying.art);
});

test('placeholder disc when nothing is playing', () => {
  const { container } = render(<Tile data={{ ...nowPlaying, has_session: false }} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.queryByRole('img', { name: /Night Lines/ })).toBeNull();
});

test('placeholder disc when a session has no art', () => {
  const { container } = render(<Tile data={{ ...nowPlaying, art: null }} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
});

test('neutral placeholder before data arrives', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
});
