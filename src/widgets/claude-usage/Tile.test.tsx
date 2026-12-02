import { render, screen } from '@testing-library/react';
import { afterEach, beforeEach, expect, test } from 'vitest';
import { freezeMinute } from '../../lib/ticker';
import { claudeUsage, MOCK_NOW } from '../../test/fixtures';
import { Tile } from './Tile';
import type { ClaudeUsage } from './types';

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

const withStatus = (status: ClaudeUsage['status']): ClaudeUsage => ({ ...claudeUsage, status });

test('signed out shows the sign-in hint instead of numbers', () => {
  render(<Tile data={withStatus('signed_out')} />);
  expect(screen.getByText('Sign in to Claude Code')).toBeInTheDocument();
  expect(screen.queryByRole('progressbar')).toBeNull();
  expect(screen.queryByText('34%')).toBeNull();
});

test('expired shows the refresh hint instead of numbers', () => {
  render(<Tile data={withStatus('expired')} />);
  expect(screen.getByText('Open Claude Code to refresh')).toBeInTheDocument();
  expect(screen.queryByRole('progressbar')).toBeNull();
});

test('sign_in_again_copy', () => {
  render(<Tile data={withStatus('sign_in_again')} />);
  expect(screen.getByText('Open Claude Code to sign in again')).toBeInTheDocument();
  expect(screen.queryByRole('progressbar')).toBeNull();
});

test('a failed renewal keeps the open-Claude-Code hint', () => {
  render(<Tile data={withStatus('renew_failed')} />);
  expect(screen.getByText('Open Claude Code to refresh')).toBeInTheDocument();
  expect(screen.queryByRole('progressbar')).toBeNull();
});

test('error keeps the last values, dimmed, with a warning dot', () => {
  const { container } = render(<Tile data={withStatus('error')} />);
  expect(screen.getByText('34%')).toBeInTheDocument();
  expect(screen.getByText('Opus 5.5')).toBeInTheDocument();
  expect(screen.getByRole('img', { name: "Couldn't refresh usage" })).toBeInTheDocument();
  expect(container.querySelector('[data-state="error"]')).not.toBeNull();
});

test('ok shows no warning dot', () => {
  render(<Tile data={claudeUsage} />);
  expect(screen.queryByRole('img')).toBeNull();
});

test('a session with no active window shows 0% and no countdown', () => {
  const data: ClaudeUsage = { ...claudeUsage, session: { percent: 0, resets_at: null } };
  render(<Tile data={data} />);
  expect(screen.getByText('0%')).toBeInTheDocument();
  expect(screen.getByRole('progressbar', { name: 'Session' })).toHaveAttribute('aria-valuenow', '0');
  expect(screen.queryByText('2h 59m')).toBeNull();
  expect(screen.getByText('28%')).toBeInTheDocument();
});
