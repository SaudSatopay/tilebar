import { createContext, useContext, type ReactNode } from 'react';

const LiveContext = createContext(false);

/**
 * Marks a tile as the dock's real, live one. Tiles with side effects that are not clicks (reporting
 * icon rects to Rust, hover previews and their listeners) only run inside it: the widget picker's
 * static preview and the dock's mock mode render the same tiles without it.
 */
export function LiveTileScope({ children }: { children: ReactNode }) {
  return <LiveContext.Provider value={true}>{children}</LiveContext.Provider>;
}

/** Whether this tile is the dock's live one (false in the picker's previews and in mock mode). */
export function useIsLive(): boolean {
  return useContext(LiveContext);
}
