/** Pure edits of `config.layout` (the ordered widget ids) for the picker and the dock's edit mode. */

/** The apps section holds Start, the running apps and the minimize target: it stays in the dock. */
const APPS = 'apps';

/**
 * `layout` with `id` added at the end of its natural side: just before `apps` when `id` comes
 * before `apps` in `defaultLayout` (it sits left by default), else at the end. A no-op when it is
 * already there.
 */
export function addWidget(layout: readonly string[], id: string, defaultLayout: readonly string[]): string[] {
  if (layout.includes(id)) return [...layout];
  const natural = defaultLayout.indexOf(id);
  const leftSide = natural !== -1 && natural < defaultLayout.indexOf(APPS);
  const appsAt = layout.indexOf(APPS);
  if (leftSide && appsAt !== -1) return [...layout.slice(0, appsAt), id, ...layout.slice(appsAt)];
  return [...layout, id];
}

/** `layout` without `id`; `apps` can't be removed. */
export function removeWidget(layout: readonly string[], id: string): string[] {
  return id === APPS ? [...layout] : layout.filter((x) => x !== id);
}

/**
 * Moves the entry at `from` so it ends up at index `to`. `apps` can't be moved, and indexes
 * outside the layout change nothing.
 */
export function moveWidget(layout: readonly string[], from: number, to: number): string[] {
  const out = [...layout];
  const inRange = (i: number) => Number.isInteger(i) && i >= 0 && i < out.length;
  if (!inRange(from) || !inRange(to) || from === to || out[from] === APPS) return out;
  const [item] = out.splice(from, 1);
  out.splice(to, 0, item);
  return out;
}
