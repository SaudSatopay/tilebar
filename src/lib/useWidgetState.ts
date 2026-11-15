import { useEffect, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { snapshot } from './ipc';

/** Current state for a widget event: initial snapshot, then live updates. */
export function useWidgetState<T>(event: string): T | undefined {
  const [value, setValue] = useState<T | undefined>(undefined);

  useEffect(() => {
    let active = true;
    let gotEvent = false;
    let unlisten: (() => void) | undefined;

    listen<T>(event, (e) => {
      if (!active) return;
      gotEvent = true;
      setValue(e.payload);
    }).then((fn) => {
      if (active) unlisten = fn;
      else fn();
    });

    snapshot<T>(event)
      .then((s) => {
        // A live event that arrived first is newer than the snapshot.
        if (active && !gotEvent && s !== null && s !== undefined) setValue(s);
      })
      .catch(() => {});

    return () => {
      active = false;
      unlisten?.();
    };
  }, [event]);

  return value;
}
