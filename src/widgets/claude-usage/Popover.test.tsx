import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, expect, test } from 'vitest';
import { freezeMinute } from '../../lib/ticker';
import { claudeUsage, MOCK_NOW } from '../../test/fixtures';
import { Popover } from './Popover';
import type { ClaudeUsage } from './types';

beforeEach(() => freezeMinute(MOCK_NOW));
afterEach(() => {
  freezeMinute(null);
  clearMocks();
});

const withStatus = (status: ClaudeUsage['status']): ClaudeUsage => ({ ...claudeUsage, status });

test('limits, resets, most-used model and when it was updated', () => {
  render(<Popover data={claudeUsage} />);
  for (const text of [
    'Session',
    '34%',
    'Resets in 2h 59m',
    'Weekly',
    '28%',
    'Resets 13 Tue',
    'Opus 5.5',
    '48.1M',
    'Updated 1 min ago',
  ]) {
    expect(screen.getByText(text)).toBeInTheDocument();
  }
  expect(screen.getByRole('progressbar', { name: 'Session' })).toHaveAttribute('aria-valuenow', '34');
  expect(screen.getByRole('progressbar', { name: 'Weekly' })).toHaveAttribute('aria-valuenow', '28');
});

test('updated text for just now and never', () => {
  const { rerender } = render(<Popover data={{ ...claudeUsage, updated_at: MOCK_NOW.getTime() }} />);
  expect(screen.getByText('Updated just now')).toBeInTheDocument();
  rerender(<Popover data={{ ...claudeUsage, updated_at: null }} />);
  expect(screen.getByText('Not updated yet')).toBeInTheDocument();
});

test('Refresh asks Rust to poll now', () => {
  const calls: string[] = [];
  mockIPC((name) => {
    calls.push(name);
    return null;
  });
  render(<Popover data={claudeUsage} />);
  fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
  expect(calls).toEqual(['refresh_claude']);
});

test('signed out shows the sign-in hint instead of numbers', () => {
  render(<Popover data={withStatus('signed_out')} />);
  expect(screen.getByText('Sign in to Claude Code')).toBeInTheDocument();
  expect(screen.queryByRole('progressbar')).toBeNull();
});

test('expired shows the refresh hint instead of numbers', () => {
  render(<Popover data={withStatus('expired')} />);
  expect(screen.getByText('Open Claude Code to refresh')).toBeInTheDocument();
  expect(screen.queryByRole('progressbar')).toBeNull();
});

test('sign_in_again_copy', () => {
  render(<Popover data={withStatus('sign_in_again')} />);
  expect(screen.getByText('Open Claude Code to sign in again')).toBeInTheDocument();
  expect(screen.queryByRole('progressbar')).toBeNull();
});

test('error keeps the last values and shows a warning dot', () => {
  const { container } = render(<Popover data={withStatus('error')} />);
  expect(screen.getByText('34%')).toBeInTheDocument();
  expect(screen.getByRole('img', { name: "Couldn't refresh usage" })).toBeInTheDocument();
  expect(container.querySelector('[data-state="error"]')).not.toBeNull();
});

test('placeholder before data arrives', () => {
  const { container } = render(<Popover data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.queryByText('34%')).toBeNull();
  expect(screen.getByRole('button', { name: 'Refresh' })).toBeInTheDocument();
});
