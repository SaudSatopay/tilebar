/** Payload of `widget:now-playing` — Rust `MediaState` (Task 12 replaces this with its ts-rs binding). */
export interface MediaState {
  has_session: boolean;
  title: string;
  artist: string;
  playing: boolean;
  /** Cover art URL (`http://dockimg.localhost/art/<hash>.png`), or null. */
  art: string | null;
}
