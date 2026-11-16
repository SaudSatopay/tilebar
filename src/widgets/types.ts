import type { FC } from 'react';

/**
 * A dock widget. Each lives in `src/widgets/<id>/` and default-exports `defineWidget({...})`;
 * the dock renders `config.layout` (ordered ids) through the registry.
 */
export interface WidgetDef<T = unknown> {
  id: string;
  name: string;
  group: string;
  /**
   * The Rust event carrying this widget's payload (`widget:<id>`); its snapshot is fetched on
   * mount. Empty for frontend-only widgets (they run on the minute ticker and get no data).
   */
  event: string;
  Tile: FC<{ data: T | undefined }>;
  /**
   * Optional popover. Clicking the tile opens it above the tile in the shared popover window
   * (`src/popover/PopoverRoot.tsx`), with the same `data` as the tile; the window is sized to it.
   * Keep its size independent of `data` where possible, so the window doesn't resize as data
   * arrives.
   */
  Popover?: FC<{ data: T | undefined }>;
}

export function defineWidget<T>(d: WidgetDef<T>): WidgetDef<T> {
  return d;
}
