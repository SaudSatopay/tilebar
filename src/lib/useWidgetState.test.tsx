import { cleanup, renderHook, waitFor, act } from '@testing-library/react';
import { mockIPC, clearMocks } from '@tauri-apps/api/mocks';
import { emit } from '@tauri-apps/api/event';
import { afterEach, expect, test } from 'vitest';
import { useWidgetState } from './useWidgetState';

afterEach(() => {
  cleanup(); // unmount (and unlisten) while the IPC mocks still exist
  clearMocks();
});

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

test('an event arriving before the snapshot resolves wins over the stale snapshot', async () => {
  let release!: (v: unknown) => void;
  const gate = new Promise((r) => (release = r));
  let requested = false;
  mockIPC(
    async (cmd) => {
      if (cmd === 'snapshot') {
        requested = true;
        await gate;
        return { percent: 50 };
      }
      return null;
    },
    { shouldMockEvents: true },
  );
  const { result } = renderHook(() => useWidgetState<{ percent: number }>('widget:battery'));
  // snapshot is only requested after listen() registered, so wait for the request.
  await waitFor(() => expect(requested).toBe(true));
  await act(async () => {
    await emit('widget:battery', { percent: 60 });
  });
  await waitFor(() => expect(result.current).toEqual({ percent: 60 }));
  await act(async () => {
    release(null);
    await gate;
  });
  expect(result.current).toEqual({ percent: 60 });
});

test('an empty event name subscribes to nothing', async () => {
  const calls: string[] = [];
  mockIPC((cmd) => {
    calls.push(cmd);
    return null;
  });
  const { result } = renderHook(() => useWidgetState<number>(''));
  await new Promise((r) => setTimeout(r, 20));
  expect(result.current).toBeUndefined();
  expect(calls).toEqual([]);
});

test('unsubscribes on unmount', async () => {
  const calls: string[] = [];
  // No event mocking here, so the raw plugin:event|listen/unlisten calls are visible.
  mockIPC((cmd) => {
    calls.push(cmd);
    return cmd === 'plugin:event|listen' ? 1 : null;
  });
  const { result, unmount } = renderHook(() => useWidgetState<number>('widget:x'));
  expect(result.current).toBeUndefined();
  await waitFor(() => expect(calls).toContain('snapshot'));
  unmount();
  await waitFor(() => expect(calls).toContain('plugin:event|unlisten'));
});

// A window that loads while Rust is still starting can ask before the first publish, and that
// publish's event can miss it (seen live: the dock kept size L at M scale until a Settings change).
test('an empty snapshot is asked for again until the value is there', async () => {
  let asked = 0;
  mockIPC(
    (cmd) => {
      if (cmd === 'snapshot') {
        asked += 1;
        return asked < 3 ? null : { percent: 50 };
      }
      return null;
    },
    { shouldMockEvents: true },
  );
  const { result } = renderHook(() => useWidgetState<{ percent: number }>('widget:battery'));
  await waitFor(() => expect(result.current).toEqual({ percent: 50 }), { timeout: 2000 });
  expect(asked).toBe(3);
});

test('stops asking once an event has arrived', async () => {
  let asked = 0;
  mockIPC(
    (cmd) => {
      if (cmd === 'snapshot') asked += 1;
      return null;
    },
    { shouldMockEvents: true },
  );
  const { result } = renderHook(() => useWidgetState<{ percent: number }>('widget:battery'));
  await waitFor(() => expect(asked).toBe(1));
  await act(async () => {
    await emit('widget:battery', { percent: 60 });
  });
  await new Promise((r) => setTimeout(r, 600));
  expect(result.current).toEqual({ percent: 60 });
  expect(asked).toBeLessThanOrEqual(2);
});

test('unmounting stops the retries', async () => {
  let asked = 0;
  mockIPC(
    (cmd) => {
      if (cmd === 'snapshot') asked += 1;
      return null;
    },
    { shouldMockEvents: true },
  );
  const { unmount } = renderHook(() => useWidgetState<number>('widget:x'));
  await waitFor(() => expect(asked).toBe(1));
  unmount();
  await new Promise((r) => setTimeout(r, 600));
  expect(asked).toBe(1);
});

test('gives up after a bounded number of tries when nothing is ever published', async () => {
  let asked = 0;
  mockIPC(
    (cmd) => {
      if (cmd === 'snapshot') asked += 1;
      return null;
    },
    { shouldMockEvents: true },
  );
  renderHook(() => useWidgetState<number>('widget:never'));
  await waitFor(() => expect(asked).toBeGreaterThanOrEqual(1));
  await new Promise((r) => setTimeout(r, 9000));
  const settled = asked;
  expect(settled).toBeGreaterThan(1);
  expect(settled).toBeLessThanOrEqual(8);
  await new Promise((r) => setTimeout(r, 1500));
  expect(asked).toBe(settled);
}, 15000);
