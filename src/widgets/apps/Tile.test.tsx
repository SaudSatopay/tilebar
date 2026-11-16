import { render, screen } from '@testing-library/react';
import { expect, test } from 'vitest';
import { apps } from '../../test/fixtures';
import { Tile } from './Tile';

test('Start first, then every app in order', () => {
  render(<Tile data={apps} />);
  const buttons = screen.getAllByRole('button').map((b) => b.getAttribute('aria-label'));
  expect(buttons).toEqual(['Start', 'Browser', 'Terminal', 'Recorder', 'Files']);
});

test('a dot under every running app; the active one is marked', () => {
  const items = apps.items.map((i) => ({ ...i, active: i.key === 'terminal' }));
  const idle = { ...apps.items[0], key: 'idle', name: 'Idle', running: false, active: false };
  const { container } = render(<Tile data={{ items: [...items, idle] }} />);
  expect(container.querySelectorAll('[data-running-dot]')).toHaveLength(4);
  expect(screen.getByRole('button', { name: 'Terminal' })).toHaveAttribute('data-active', 'true');
  expect(screen.getByRole('button', { name: 'Browser' })).not.toHaveAttribute('data-active');
});

test('each app shows its icon', () => {
  render(<Tile data={apps} />);
  const icon = screen.getByRole('button', { name: 'Files' }).querySelector('img');
  expect(icon).toHaveAttribute('src', apps.items[3].icon);
});

test('neutral placeholder before data arrives: just the Start button', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.getAllByRole('button').map((b) => b.getAttribute('aria-label'))).toEqual(['Start']);
});
