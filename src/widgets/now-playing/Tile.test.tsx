import { render, screen } from '@testing-library/react';
import { expect, test } from 'vitest';
import { nowPlaying } from '../../test/fixtures';
import { Tile } from './Tile';

const art = () => screen.getByRole('img', { name: 'Night Lines — Mock Artist' });

test('shows the round cover art of the current track', () => {
  render(<Tile data={nowPlaying} />);
  expect(art()).toHaveAttribute('src', nowPlaying.art);
});

// Task 17a A1: a spinning cover cost 12-25% of one core while music played; v1's cover is static.
test('the cover is static: the same while playing and paused', () => {
  const { unmount } = render(<Tile data={{ ...nowPlaying, playing: true }} />);
  const playing = art().className;
  unmount();
  render(<Tile data={{ ...nowPlaying, playing: false }} />);
  expect(art().className).toBe(playing);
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
