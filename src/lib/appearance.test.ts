import { act, cleanup, render, screen, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { createElement } from 'react';
import { afterEach, expect, test } from 'vitest';
import type { Appearance } from './bindings/Appearance';
import { AppearanceRoot, applyAppearanceToRoot, useAppearance } from './appearance';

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
