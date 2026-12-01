import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, expect, test } from 'vitest';
import { registry } from '../registry';
import { Tile } from './Tile';

afterEach(() => clearMocks());

test('tray_tile_calls_trayClick_with_anchor', async () => {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  render(<Tile data={undefined} />);
  const button = screen.getByRole('button', { name: 'Show hidden icons' });
  button.getBoundingClientRect = () =>
    ({ left: 1500, top: 3, width: 28, height: 54, right: 1528, bottom: 57, x: 1500, y: 3 }) as DOMRect;
  fireEvent.click(button);
  await waitFor(() =>
    expect(calls).toEqual([['tray_click', { anchor: { x: 1500, y: 3, width: 28, height: 54 } }]]),
  );
});

test('the tray is registered in the System group with a description', () => {
  const def = registry.tray;
  expect(def).toBeDefined();
  expect(def.name).toBe('Tray');
  expect(def.group).toBe('System');
  expect(def.description).toBe("Your tray icons, in Windows' own panel");
  // Frontend-only: it has no Rust payload and no popover of its own (Windows' panel is the popover).
  expect(def.event).toBe('');
  expect(def.Popover).toBeUndefined();
});
