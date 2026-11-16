/** Payload of `widget:apps` — Rust `AppsState` (Task 8 replaces this with its ts-rs binding). */
export interface AppsState {
  items: AppItem[];
}

/** Rust `AppItem`. `icon` is a URL (`http://dockimg.localhost/icon/<hash>.png`). */
export interface AppItem {
  key: string;
  name: string;
  icon: string;
  pinned: boolean;
  running: boolean;
  active: boolean;
  window_count: number;
}
