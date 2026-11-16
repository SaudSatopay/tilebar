/** Payload of `widget:apps`: the Rust `AppsState` / `AppItem` ts-rs bindings, re-exported so
 * the names can't drift. `icon` is a URL (`http://dockimg.localhost/icon/<hash>.png`). */
export type { AppsState } from '../../lib/bindings/AppsState';
export type { AppItem } from '../../lib/bindings/AppItem';
