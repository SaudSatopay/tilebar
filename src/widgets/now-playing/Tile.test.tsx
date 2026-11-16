import { render, screen } from '@testing-library/react';
import { expect, test } from 'vitest';
import { DockStateContext } from '../../lib/dockState';
import { nowPlaying } from '../../test/fixtures';
import { Tile } from './Tile';
import s from './Tile.module.css';

const art = () => screen.getByRole('img', { name: 'Night Lines — Mock Artist' });

test('the spin class name resolves in tests', () => {
  expect(s.spin).toBe('spin');
});

test('shows the round cover art of the current track', () => {
  render(<Tile data={nowPlaying} />);
  expect(art()).toHaveAttribute('src', nowPlaying.art);
});

test('the cover spins while playing', () => {
  render(<Tile data={{ ...nowPlaying, playing: true }} />);
  expect(art()).toHaveClass(s.spin);
});

test('the cover is still while paused', () => {
  render(<Tile data={{ ...nowPlaying, playing: false }} />);
  expect(art()).not.toHaveClass(s.spin);
});

test('the spin pauses while the dock is hidden for a fullscreen app', () => {
  render(
    <DockStateContext.Provider value={{ hidden_for_fullscreen: true }}>
      <Tile data={{ ...nowPlaying, playing: true }} />
    </DockStateContext.Provider>,
  );
  expect(art()).not.toHaveClass(s.spin);
});

test('placeholder disc when nothing is playing', () => {
  const { container } = render(<Tile data={{ ...nowPlaying, has_session: false }} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.queryByRole('img', { name: /Night Lines/ })).toBeNull();
  expect(container.querySelector(`.${s.spin}`)).toBeNull();
});

test('placeholder disc when a session has no art', () => {
  const { container } = render(<Tile data={{ ...nowPlaying, art: null }} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
});

test('neutral placeholder before data arrives', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
});
