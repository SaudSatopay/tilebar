import { fireEvent, render, screen } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test } from 'vitest';
import { nowPlaying } from '../../test/fixtures';
import { Popover } from './Popover';

let calls: Array<[string, unknown]>;

beforeEach(() => {
  calls = [];
  mockIPC((cmd, args) => {
    calls.push([cmd, args]);
    return null;
  });
});

afterEach(() => clearMocks());

test('shows the cover, title and artist', () => {
  render(<Popover data={nowPlaying} />);
  expect(screen.getByRole('img', { name: 'Cover of Night Lines' })).toHaveAttribute('src', nowPlaying.art);
  expect(screen.getByText('Night Lines')).toBeInTheDocument();
  expect(screen.getByText('Mock Artist')).toBeInTheDocument();
});

test('previous, play/pause and next send media commands', () => {
  render(<Popover data={nowPlaying} />);
  fireEvent.click(screen.getByRole('button', { name: 'Previous' }));
  fireEvent.click(screen.getByRole('button', { name: 'Pause' }));
  fireEvent.click(screen.getByRole('button', { name: 'Next' }));
  expect(calls).toEqual([
    ['media_command', { cmd: 'prev' }],
    ['media_command', { cmd: 'play_pause' }],
    ['media_command', { cmd: 'next' }],
  ]);
});

test('the middle button offers Play while paused', () => {
  render(<Popover data={{ ...nowPlaying, playing: false }} />);
  expect(screen.getByRole('button', { name: 'Play' })).toBeEnabled();
  expect(screen.queryByRole('button', { name: 'Pause' })).toBeNull();
});

test('a session without art shows the placeholder disc', () => {
  const { container } = render(<Popover data={{ ...nowPlaying, art: null }} />);
  expect(screen.queryByRole('img')).toBeNull();
  expect(container.querySelector('[data-art="placeholder"]')).not.toBeNull();
  expect(screen.getByText('Night Lines')).toBeInTheDocument();
});

test.each([
  ['no session', { ...nowPlaying, has_session: false }],
  ['no data yet', undefined],
])('%s: "Nothing playing" with the controls disabled', (_, data) => {
  const { container } = render(<Popover data={data} />);
  expect(screen.getByText('Nothing playing')).toBeInTheDocument();
  expect(screen.queryByText('Night Lines')).toBeNull();
  expect(container.querySelector('[data-art="placeholder"]')).not.toBeNull();
  for (const name of ['Previous', 'Play', 'Next']) {
    expect(screen.getByRole('button', { name })).toBeDisabled();
  }
});
