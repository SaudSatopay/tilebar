import type { FC } from 'react';

/**
 * A dock widget. Each lives in `src/widgets/<id>/` and default-exports `defineWidget({...})`;
 * the dock renders `config.layout` (ordered ids) through the registry.
 */
export interface WidgetDef<T = unknown> {
  id: string;
  name: string;
  /** One short, plain sentence for the widget picker's card, e.g. "Battery level and charging state". */
  description: string;
  group: string;
  /**
   * The Rust event carrying this widget's payload (`widget:<id>`); its snapshot is fetched on
   * mount. Empty for frontend-only widgets (they run on the minute ticker and get no data).
   */
  event: string;
  Tile: FC<{ data: T | undefined }>;
  /**
   * The payload the widget picker's static preview renders the tile with. Defaults to the widget's
   * entry in `src/test/fixtures.ts` (the mock-mode data); set it for a widget with no fixture.
   */
  previewData?: T;
  /**
   * Optional popover. Clicking the tile opens it above the tile in the shared popover window
   * (`src/popover/PopoverRoot.tsx`), with the same `data` as the tile; the window is sized to it.
   *
   * It must render non-empty, self-sized content (its own width, height and padding) even while
   * `data` is undefined: content that measures 0 × 0 when shown is logged and the popover hidden.
   * Keep its size independent of `data` where possible, so the window doesn't resize as data
   * arrives. A Popover that throws is caught, logged and hidden without affecting the others.
   */
  Popover?: FC<{ data: T | undefined }>;
}

export function defineWidget<T>(d: WidgetDef<T>): WidgetDef<T> {
  return d;
}
