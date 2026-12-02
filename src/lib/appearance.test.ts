import { act, cleanup, render, screen, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { createElement } from 'react';
import { afterEach, expect, test } from 'vitest';
import type { Appearance } from './bindings/Appearance';
import { AppearanceRoot, applyAppearanceToRoot, useAppearance, useGlassActive } from './appearance';

const top: Appearance = {
  edge: 'top',
  size: 'l',
  shape: 'full_width',
  style: 'solid_white',
  clock_24h: true,
  size_factor: 1.167,
};

afterEach(() => {
  cleanup(); // unmount (and unlisten) while the IPC mocks still exist
  clearMocks();
});

test('applyAppearanceToRoot sets the four data attributes and --size-factor', () => {
  const root = document.createElement('div');
  applyAppearanceToRoot(top, root);
  expect(root.dataset).toMatchObject({ edge: 'top', size: 'l', shape: 'full_width', style: 'solid_white' });
  expect(root.style.getPropertyValue('--size-factor')).toBe('1.167');

  applyAppearanceToRoot({ ...top, edge: 'bottom', size: 'm', shape: 'pill', style: 'glass', size_factor: 1 });
  const html = document.documentElement;
  expect(html.dataset).toMatchObject({ edge: 'bottom', size: 'm', shape: 'pill', style: 'glass' });
  expect(html.style.getPropertyValue('--size-factor')).toBe('1');
});

function Probe() {
  const a = useAppearance();
  return createElement('output', null, a ? `${a.edge} ${a.clock_24h ? '24h' : '12h'}` : 'unknown');
}

test('useAppearance is undefined outside an AppearanceRoot', () => {
  render(createElement(Probe));
  expect(screen.getByRole('status')).toHaveTextContent('unknown');
});

test('AppearanceRoot follows dock:appearance: the snapshot, then each change, onto <html> and useAppearance', async () => {
  mockIPC(
    (cmd, args) =>
      cmd === 'snapshot' && (args as { event: string }).event === 'dock:appearance' ? { ...top, edge: 'bottom' } : null,
    { shouldMockEvents: true },
  );
  render(createElement(AppearanceRoot, null, createElement(Probe)));
  await waitFor(() => expect(screen.getByRole('status')).toHaveTextContent('bottom 24h'));
  expect(document.documentElement.dataset.edge).toBe('bottom');

  await act(() => emit('dock:appearance', { ...top, clock_24h: false }));
  await waitFor(() => expect(screen.getByRole('status')).toHaveTextContent('top 12h'));
  expect(document.documentElement.dataset.edge).toBe('top');
  expect(document.documentElement.dataset.style).toBe('solid_white');
});

function GlassProbe() {
  const active = useGlassActive();
  return createElement('output', null, active ? 'glass' : 'tint');
}

test('useGlassActive follows dock:glass and marks <html> data-glass="on" only while active', async () => {
  mockIPC(
    (cmd, args) =>
      cmd === 'snapshot' && (args as { event: string }).event === 'dock:glass'
        ? { active: true, width: 1234, height: 60 }
        : null,
    { shouldMockEvents: true },
  );
  const html = document.documentElement;
  const { unmount } = render(createElement(GlassProbe));
  await waitFor(() => expect(screen.getByRole('status')).toHaveTextContent('glass'));
  expect(html.dataset.glass).toBe('on');
  // The size the glass last presented at: the CSS tints whatever lies beyond it (a dock that just
  // grew), so no frame shows neither glass nor tint.
  expect(html.style.getPropertyValue('--glass-width')).toBe('1234px');
  expect(html.style.getPropertyValue('--glass-height')).toBe('60px');

  // The glass presented at the dock's new width.
  await act(() => emit('dock:glass', { active: true, width: 1280.5, height: 60 }));
  await waitFor(() => expect(html.style.getPropertyValue('--glass-width')).toBe('1280.5px'));

  // Any fallback (a failure, a Solid style, screenshots on) brings the CSS tint back.
  await act(() => emit('dock:glass', { active: false, width: 0, height: 0 }));
  await waitFor(() => expect(screen.getByRole('status')).toHaveTextContent('tint'));
  expect(html.dataset.glass).toBeUndefined();
  expect(html.style.getPropertyValue('--glass-width')).toBe('');

  await act(() => emit('dock:glass', { active: true, width: 1234, height: 60 }));
  await waitFor(() => expect(html.dataset.glass).toBe('on'));
  // Leaving (the dock unmounting) never leaves the tint switched off.
  unmount();
  expect(html.dataset.glass).toBeUndefined();
  expect(html.style.getPropertyValue('--glass-height')).toBe('');
});
