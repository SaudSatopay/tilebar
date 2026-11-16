import { cmd } from '../../lib/ipc';

/** "Set city" opens the Settings window. */
export function openSettings(): void {
  cmd.openSettingsWindow().catch((err) => console.warn('open_settings_window failed', err));
}
