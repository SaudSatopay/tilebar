import { createContext, createElement, type ReactNode, useContext, useLayoutEffect } from 'react';
import type { Appearance } from './bindings/Appearance';
import type { GlassState } from './bindings/GlassState';
import { useWidgetState } from './useWidgetState';

/** Rust `appearance::EVENT`: edge, size, shape, style and clock, with a snapshot. */
export const APPEARANCE_EVENT = 'dock:appearance';

/** Rust `shell::glass::EVENT`: whether the refracting glass draws behind the dock, with a snapshot. */
export const GLASS_EVENT = 'dock:glass';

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

/**
 * Whether the refracting glass is drawing behind the dock (`dock:glass`). While it is, `<html>`
 * gets `data-glass="on"` and `--glass-width`/`--glass-height` (the size the glass last presented
 * at, CSS px), and `themes.css` drops the CSS tint wherever the glass has drawn. Anything else (no
 * glass yet, a failure, a Solid style, "Show dock in screenshots") keeps or brings back the v1
 * tint. For the dock window ([`useGlassTiles`](../dock/useGlassTiles.ts) calls it). `enabled`
 * false follows nothing (a dock with a fixed layout: tests, previews).
 */
export function useGlassActive(enabled = true): boolean {
  const state = useWidgetState<GlassState>(enabled ? GLASS_EVENT : '');
  const active = state?.active === true;
  const width = active ? state.width : 0;
  const height = active ? state.height : 0;
  useLayoutEffect(() => {
    if (!active) return;
    const root = document.documentElement;
    root.dataset.glass = 'on';
    return () => {
      delete root.dataset.glass;
    };
  }, [active]);
  useLayoutEffect(() => {
    if (!active) return;
    const root = document.documentElement;
    root.style.setProperty('--glass-width', `${width}px`);
    root.style.setProperty('--glass-height', `${height}px`);
    return () => {
      root.style.removeProperty('--glass-width');
      root.style.removeProperty('--glass-height');
    };
  }, [active, width, height]);
  return active;
}
