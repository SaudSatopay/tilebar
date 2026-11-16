import { render, screen } from '@testing-library/react';
import { expect, test } from 'vitest';
import { screenTime } from '../../test/fixtures';
import { Popover } from './Popover';

test('lists today’s top apps with their durations', () => {
  render(<Popover data={screenTime} />);
  expect(screen.getByText('Terminal')).toBeInTheDocument();
  expect(screen.getByText('1h 5m')).toBeInTheDocument();
  expect(screen.getByText('Browser')).toBeInTheDocument();
  expect(screen.getByText('48m')).toBeInTheDocument();
  expect(screen.getByText('Recorder')).toBeInTheDocument();
  expect(screen.getByText('10m')).toBeInTheDocument();
});

test('shows the day’s total', () => {
  render(<Popover data={screenTime} />);
  expect(screen.getByText('Today')).toBeInTheDocument();
  expect(screen.getByText('2h 24m')).toBeInTheDocument();
});

test('renders non-empty content before data arrives and with no usage yet', () => {
  const { container, rerender } = render(<Popover data={undefined} />);
  expect(container.firstElementChild).not.toBeNull();
  expect(screen.getByText('Screen Time')).toBeInTheDocument();
  rerender(<Popover data={{ total_secs: 0, hourly: new Array<number>(24).fill(0), top_apps: [] }} />);
  expect(screen.getByText('No activity yet today')).toBeInTheDocument();
});
