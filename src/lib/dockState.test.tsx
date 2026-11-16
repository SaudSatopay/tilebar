import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks';
import { afterEach, expect, test } from 'vitest';
import { DockStateProvider, useHiddenForFullscreen } from './dockState';

afterEach(() => {
  cleanup();
  clearMocks();
});

test('not hidden without a provider (tests, mock mode)', () => {
  const { result } = renderHook(() => useHiddenForFullscreen());
  expect(result.current).toBe(false);
});

test('DockStateProvider follows dock:state', async () => {
  let requested = false;
  mockIPC(
    (cmd, args) => {
      if (cmd === 'snapshot' && (args as { event: string }).event === 'dock:state') {
        requested = true;
        return { hidden_for_fullscreen: false };
      }
      return null;
    },
    { shouldMockEvents: true },
  );
  const { result } = renderHook(() => useHiddenForFullscreen(), { wrapper: DockStateProvider });
  await waitFor(() => expect(requested).toBe(true));
  await act(async () => {
    await emit('dock:state', { hidden_for_fullscreen: true });
  });
  await waitFor(() => expect(result.current).toBe(true));
});
