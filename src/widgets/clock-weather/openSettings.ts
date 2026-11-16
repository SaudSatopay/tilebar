import { cmd } from '../../lib/ipc';

/** "Set city" opens the Settings window. */
export function openSettings(): void {
  cmd.openSettings().catch((err) => console.warn('open_settings failed', err));
}
