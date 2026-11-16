import { createEvent, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { audioOutput } from '../../test/fixtures';
import { Tile } from './Tile';

let calls: Array<[string, unknown]>;
let frames: FrameRequestCallback[];

beforeEach(() => {
  calls = [];
  mockIPC((name, args) => {
    calls.push([name, args]);
    return null;
  });
  // Animation frames run only when a test flushes them.
  frames = [];
  vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => frames.push(cb));
  vi.stubGlobal('cancelAnimationFrame', () => {});
});

afterEach(() => {
  clearMocks();
  vi.unstubAllGlobals();
});

function flushFrames() {
  const pending = frames;
  frames = [];
  pending.forEach((cb) => cb(0));
}

/** The track spans x 100..286: 169 px of knob travel, knob centre at x 108.5 for 0%. */
function sliderWithRect() {
  const slider = screen.getByRole('slider', { name: 'Volume' });
  slider.getBoundingClientRect = () =>
    ({ left: 100, width: 186, top: 0, height: 20, right: 286, bottom: 20, x: 100, y: 0 }) as DOMRect;
  return slider;
}
const xFor = (level: number) => 108.5 + 169 * level;

test('shows the device name, volume and a slider at that level', () => {
  render(<Tile data={audioOutput} />);
  expect(screen.getByText('Speakers')).toBeInTheDocument();
  expect(screen.getByText('8%')).toBeInTheDocument();
  expect(screen.getByRole('slider', { name: 'Volume' })).toHaveAttribute('aria-valuenow', '8');
});

test('muted shows the muted icon', () => {
  render(<Tile data={{ ...audioOutput, muted: true }} />);
  expect(screen.getByRole('img', { name: 'Muted' })).toBeInTheDocument();
});

test('neutral placeholder before data arrives', () => {
  const { container } = render(<Tile data={undefined} />);
  expect(container.querySelector('[data-state="placeholder"]')).not.toBeNull();
  expect(screen.queryByText(/%$/)).toBeNull();
});

test('clicking the speaker icon toggles mute', async () => {
  render(<Tile data={audioOutput} />);
  const button = screen.getByRole('button', { name: 'Mute' });
  expect(button).toHaveAttribute('aria-pressed', 'false');
  fireEvent.click(button);
  await waitFor(() => expect(calls).toEqual([['toggle_mute', {}]]));
});

test('the mute button reports the muted state', () => {
  render(<Tile data={{ ...audioOutput, muted: true }} />);
  expect(screen.getByRole('button', { name: 'Mute' })).toHaveAttribute('aria-pressed', 'true');
});

test('mouse wheel over the tile nudges the volume by 2%', async () => {
  render(<Tile data={audioOutput} />);
  const tile = screen.getByText('Speakers');
  fireEvent.wheel(tile, { deltaY: -100 });
  fireEvent.wheel(tile, { deltaY: 100 });
  fireEvent.wheel(tile, { deltaX: 50, deltaY: 0 });
  await waitFor(() =>
    expect(calls).toEqual([
      ['nudge_volume', { delta: 0.02 }],
      ['nudge_volume', { delta: -0.02 }],
    ]),
  );
});

test('a touchpad swipe of small deltas steps once per 100 units, not once per event', async () => {
  render(<Tile data={audioOutput} />);
  const tile = screen.getByText('Speakers');
  // 25 events of -12 units = -300 units → exactly 3 steps up.
  for (let i = 0; i < 25; i++) fireEvent.wheel(tile, { deltaY: -12 });
  await waitFor(() => expect(calls).toHaveLength(3));
  expect(calls).toEqual(Array(3).fill(['nudge_volume', { delta: 0.02 }]));
});

test('one mouse notch is 2% also when Windows scrolls 10 lines per notch', async () => {
  render(<Tile data={audioOutput} />);
  const tile = screen.getByText('Speakers');
  // What WebView2 reports for one notch down at "10 lines per notch" (seen live on this PC).
  const notch = createEvent.wheel(tile, { deltaY: 333.33 });
  Object.defineProperty(notch, 'wheelDeltaY', { value: -120 });
  fireEvent(tile, notch);
  await waitFor(() => expect(calls).toEqual([['nudge_volume', { delta: -0.02 }]]));
});

test('dragging the slider sets the volume at most once per animation frame', async () => {
  render(<Tile data={audioOutput} />);
  const slider = sliderWithRect();
  fireEvent.pointerDown(slider, { clientX: xFor(0.25), button: 0, pointerId: 1 });
  fireEvent.pointerMove(slider, { clientX: xFor(0.4), pointerId: 1 });
  fireEvent.pointerMove(slider, { clientX: xFor(0.5), pointerId: 1 });
  // The knob follows the pointer immediately, before Rust echoes the new level.
  expect(slider).toHaveAttribute('aria-valuenow', '50');
  expect(screen.getByText('50%')).toBeInTheDocument();
  expect(frames).toHaveLength(1);
  flushFrames();
  await waitFor(() => expect(calls).toEqual([['set_volume', { level: 0.5 }]]));

  fireEvent.pointerMove(slider, { clientX: xFor(0.75), pointerId: 1 });
  fireEvent.pointerUp(slider, { clientX: xFor(0.75), pointerId: 1 });
  flushFrames();
  await waitFor(() =>
    expect(calls).toEqual([
      ['set_volume', { level: 0.5 }],
      ['set_volume', { level: 0.75 }],
    ]),
  );

  // Moving without a pressed pointer does nothing.
  fireEvent.pointerMove(slider, { clientX: xFor(0.1), pointerId: 1 });
  expect(frames).toHaveLength(0);
  expect(calls).toHaveLength(2);
});

test('the slider clamps pointer positions past either end', async () => {
  render(<Tile data={audioOutput} />);
  const slider = sliderWithRect();
  fireEvent.pointerDown(slider, { clientX: 0, button: 0, pointerId: 1 });
  flushFrames();
  fireEvent.pointerMove(slider, { clientX: 999, pointerId: 1 });
  flushFrames();
  await waitFor(() =>
    expect(calls).toEqual([
      ['set_volume', { level: 0 }],
      ['set_volume', { level: 1 }],
    ]),
  );
});

test('a right-button press does not move the volume', () => {
  render(<Tile data={audioOutput} />);
  const slider = sliderWithRect();
  fireEvent.pointerDown(slider, { clientX: xFor(0.5), button: 2, pointerId: 1 });
  fireEvent.pointerMove(slider, { clientX: xFor(0.6), pointerId: 1 });
  expect(frames).toHaveLength(0);
  expect(slider).toHaveAttribute('aria-valuenow', '8');
});

test('after a drag the tile shows the level Rust reports', () => {
  const { rerender } = render(<Tile data={audioOutput} />);
  const slider = sliderWithRect();
  fireEvent.pointerDown(slider, { clientX: xFor(0.5), button: 0, pointerId: 1 });
  fireEvent.pointerUp(slider, { clientX: xFor(0.5), pointerId: 1 });
  rerender(<Tile data={{ ...audioOutput, volume: 0.3 }} />);
  expect(slider).toHaveAttribute('aria-valuenow', '30');
});

test('the slider is keyboard operable', async () => {
  render(<Tile data={audioOutput} />);
  const slider = screen.getByRole('slider', { name: 'Volume' });
  expect(slider).toHaveAttribute('tabindex', '0');
  expect(slider).toHaveAttribute('aria-valuetext', '8%');
  for (const key of ['ArrowRight', 'ArrowUp', 'ArrowLeft', 'ArrowDown', 'PageUp', 'PageDown', 'Home', 'End', 'a']) {
    fireEvent.keyDown(slider, { key });
  }
  await waitFor(() =>
    expect(calls).toEqual([
      ['nudge_volume', { delta: 0.02 }],
      ['nudge_volume', { delta: 0.02 }],
      ['nudge_volume', { delta: -0.02 }],
      ['nudge_volume', { delta: -0.02 }],
      ['nudge_volume', { delta: 0.1 }],
      ['nudge_volume', { delta: -0.1 }],
      ['set_volume', { level: 0 }],
      ['set_volume', { level: 1 }],
    ]),
  );
});

test('a muted slider says so', () => {
  render(<Tile data={{ ...audioOutput, muted: true }} />);
  expect(screen.getByRole('slider', { name: 'Volume' })).toHaveAttribute('aria-valuetext', '8%, muted');
});
