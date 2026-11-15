import { renderHook, waitFor, act } from '@testing-library/react';
import { mockIPC, clearMocks } from '@tauri-apps/api/mocks';
import { emit } from '@tauri-apps/api/event';
import { afterEach, expect, test } from 'vitest';
import { useWidgetState } from './useWidgetState';

afterEach(() => clearMocks());

test('returns the snapshot, then updates on emitted events', async () => {
  mockIPC(
    (cmd, args) => {
      if (cmd === 'snapshot' && (args as { event: string }).event === 'widget:battery') {
        return { percent: 50 };
      }
      return null;
    },
    { shouldMockEvents: true },
  );
  const { result } = renderHook(() => useWidgetState<{ percent: number }>('widget:battery'));
  await waitFor(() => expect(result.current).toEqual({ percent: 50 }));
  await act(async () => {
    await emit('widget:battery', { percent: 60 });
  });
  await waitFor(() => expect(result.current).toEqual({ percent: 60 }));
});

test('unsubscribes on unmount', async () => {
  mockIPC(() => null, { shouldMockEvents: true });
  const { result, unmount } = renderHook(() => useWidgetState<number>('widget:x'));
  expect(result.current).toBeUndefined();
  unmount();
  await emit('widget:x', 1); // must not throw or update an unmounted hook
});
