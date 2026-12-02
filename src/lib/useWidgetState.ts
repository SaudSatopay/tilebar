import { useEffect, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { snapshot } from './ipc';

/**
 * Current state for a widget event: initial snapshot, then live updates. An empty `event`
 * subscribes to nothing and stays undefined.
 */
export function useWidgetState<T>(event: string): T | undefined {
  const [value, setValue] = useState<T | undefined>(undefined);

  useEffect(() => {
    if (!event) return;
    let active = true;
    let gotEvent = false;
    let unlisten: (() => void) | undefined;

    // Subscribe first; only once the listener is registered do we fetch the
    // snapshot, so no emit can fall in the gap between the two.
    listen<T>(event, (e) => {
      if (!active) return;
      gotEvent = true;
      setValue(e.payload);
    })
      .then((fn) => {
        if (!active) {
          fn();
          return;
        }
        unlisten = fn;
        return snapshot<T>(event).then((s) => {
          // A live event that arrived first is newer than the snapshot.
          if (active && !gotEvent && s !== null && s !== undefined) setValue(s);
        });
      })
      .catch((err) => console.error(`useWidgetState(${event}) failed`, err));

    return () => {
      active = false;
      unlisten?.();
    };
  }, [event]);

  return value;
}
