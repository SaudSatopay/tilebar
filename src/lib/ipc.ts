import { invoke } from '@tauri-apps/api/core';

/** Latest published payload for an event, or null if nothing has been emitted yet. */
export function snapshot<T>(event: string): Promise<T | null> {
  return invoke<T | null>('snapshot', { event });
}

/** Typed command wrappers; later tasks add entries here. */
export const cmd = {
  snapshot,
};
