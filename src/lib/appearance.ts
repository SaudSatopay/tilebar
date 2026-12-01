import { createContext, createElement, type ReactNode, useContext, useLayoutEffect } from 'react';
import type { Appearance } from './bindings/Appearance';
import { useWidgetState } from './useWidgetState';

/** Rust `appearance::EVENT`: edge, size, shape, style and clock, with a snapshot. */
export const APPEARANCE_EVENT = 'dock:appearance';

/**
 * The appearance [`AppearanceRoot`] provides. Tests render a component under
 * `<AppearanceContext.Provider value={...}>` to give it one.
 */
export const AppearanceContext = createContext<Appearance | undefined>(undefined);

/** The dock's appearance; undefined until Rust's first snapshot, or outside an [`AppearanceRoot`]. */
export function useAppearance(): Appearance | undefined {
  return useContext(AppearanceContext);
}

/**
 * Mirrors `a` onto `root` (the window's `<html>`) for CSS: `data-edge`, `data-size`, `data-shape`,
 * `data-style` and `--size-factor`.
 */
export function applyAppearanceToRoot(a: Appearance, root: HTMLElement = document.documentElement): void {
  root.dataset.edge = a.edge;
  root.dataset.size = a.size;
  root.dataset.shape = a.shape;
  root.dataset.style = a.style;
  root.style.setProperty('--size-factor', String(a.size_factor));
}

/**
 * Every window's root (`main.tsx`): follows `dock:appearance` once for the window, applies it to
 * `<html>` and provides it to [`useAppearance`].
 */
export function AppearanceRoot({ children }: { children: ReactNode }) {
  const appearance = useWidgetState<Appearance>(APPEARANCE_EVENT);
  useLayoutEffect(() => {
    if (appearance) applyAppearanceToRoot(appearance);
  }, [appearance]);
  return createElement(AppearanceContext.Provider, { value: appearance }, children);
}
