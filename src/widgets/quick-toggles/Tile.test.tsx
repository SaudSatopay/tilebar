import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, expect, test } from 'vitest';
import { quickToggles } from '../../test/fixtures';
import { Tile } from './Tile';

afterEach(() => clearMocks());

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

function recordIPC() {
  const calls: Array<[string, unknown]> = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  return calls;
}

test('pill body sets the radio to the opposite of its state', async () => {
  const calls = recordIPC();
  render(<Tile data={quickToggles} />);
  fireEvent.click(screen.getByRole('button', { name: 'Wi-Fi' }));
  fireEvent.click(screen.getByRole('button', { name: 'Bluetooth' }));
  await waitFor(() =>
    expect(calls).toEqual([
      ['set_radio', { kind: 'wifi', on: false }],
      ['set_radio', { kind: 'bluetooth', on: true }],
    ]),
  );
});

test('chevrons open the Wi-Fi and Bluetooth settings pages', async () => {
  const calls = recordIPC();
  render(<Tile data={quickToggles} />);
  fireEvent.click(screen.getByRole('button', { name: 'Wi-Fi settings' }));
  fireEvent.click(screen.getByRole('button', { name: 'Bluetooth settings' }));
  await waitFor(() =>
    expect(calls).toEqual([
      ['open_settings', { uri: 'ms-settings:network-wifi' }],
      ['open_settings', { uri: 'ms-settings:bluetooth' }],
    ]),
  );
});

test('a PC with no Wi-Fi adapter shows only the Bluetooth pill', () => {
  render(<Tile data={{ wifi: null, bluetooth: true }} />);
  expect(screen.queryByRole('button', { name: /Wi-Fi/ })).toBeNull();
  expect(screen.getAllByRole('button')).toHaveLength(2);
});
