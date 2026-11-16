import { createContext, useContext, type ReactNode } from 'react';
import type { DockState } from './bindings/DockState';
import { useWidgetState } from './useWidgetState';

const SHOWN: DockState = { hidden_for_fullscreen: false };

/** Rust's `dock:state`. Defaults to shown, so tiles rendered without the provider (tests, mock mode) behave. */
export const DockStateContext = createContext<DockState>(SHOWN);

/** Feeds the dock window's tiles the live `dock:state`. */
export function DockStateProvider({ children }: { children: ReactNode }) {
  const state = useWidgetState<DockState>('dock:state');
  return <DockStateContext.Provider value={state ?? SHOWN}>{children}</DockStateContext.Provider>;
}

/** True while the dock is hidden for a fullscreen app: tiles pause their animations. */
export function useHiddenForFullscreen(): boolean {
  return useContext(DockStateContext).hidden_for_fullscreen;
}
