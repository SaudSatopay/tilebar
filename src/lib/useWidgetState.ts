import { useEffect, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { snapshot } from './ipc';

/**
 * Delays (ms) before asking again for a snapshot that came back empty. The windows created with
 * the app (dock, popover, preview) can load before Rust's first publish, and that publish's event
 * can miss them, so a state that is published once (the appearance, a desktop's battery) would
 * otherwise never arrive. About 8 s in all, then events alone.
 */
export const SNAPSHOT_RETRY_MS = [100, 250, 500, 1000, 2000, 4000];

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
    let retry: ReturnType<typeof setTimeout> | undefined;

    const fetchSnapshot = (attempt: number): Promise<void> =>
      snapshot<T>(event).then((s) => {
        // A live event that arrived first is newer than the snapshot.
        if (!active || gotEvent) return;
        if (s !== null && s !== undefined) {
          setValue(s);
        } else if (attempt < SNAPSHOT_RETRY_MS.length) {
          retry = setTimeout(() => {
            fetchSnapshot(attempt + 1).catch((err) => console.error(`useWidgetState(${event}) failed`, err));
          }, SNAPSHOT_RETRY_MS[attempt]);
        }
      });

    // Subscribe first; only once the listener is registered do we fetch the
    // snapshot, so no emit can fall in the gap between the two.
    listen<T>(event, (e) => {
      if (!active) return;
      gotEvent = true;
      clearTimeout(retry);
      setValue(e.payload);
    })
      .then((fn) => {
        if (!active) {
          fn();
          return;
        }
        unlisten = fn;
        return fetchSnapshot(0);
      })
      .catch((err) => console.error(`useWidgetState(${event}) failed`, err));

    return () => {
      active = false;
      clearTimeout(retry);
      unlisten?.();
    };
  }, [event]);

  return value;
}
