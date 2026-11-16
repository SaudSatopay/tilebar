// @ts-expect-error no @types/node in this project (as in vite.config.ts)
import { readFileSync } from 'node:fs';
import { expect, test } from 'vitest';

// Read from disk: vitest hands CSS imports, `?raw` too, to tests as empty strings.
const here = (import.meta as ImportMeta & { dirname: string }).dirname;
const tokensCss: string = readFileSync(`${here}/tokens.css`, 'utf8');

type Rgba = [number, number, number, number];

/** The value of `--name` in tokens.css, as RGBA: `#fff`, `#rrggbb` or `rgb(r g b / a)`. */
function token(name: string): Rgba {
  const m = new RegExp(`--${name}:\\s*([^;]+);`).exec(tokensCss);
  if (!m) throw new Error(`no --${name} in tokens.css`);
  const v = m[1].trim();
  const hex = /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.exec(v);
  if (hex) {
    const h = hex[1].length === 3 ? [...hex[1]].map((c) => c + c).join('') : hex[1];
    return [0, 2, 4].map((i) => parseInt(h.slice(i, i + 2), 16)).concat(1) as Rgba;
  }
  const rgb = /^rgb\(\s*(\d+)\s+(\d+)\s+(\d+)\s*(?:\/\s*([\d.]+)\s*)?\)$/.exec(v);
  if (!rgb) throw new Error(`--${name}: can't read ${v}`);
  return [+rgb[1], +rgb[2], +rgb[3], rgb[4] === undefined ? 1 : +rgb[4]];
}

/** `fg` composited over the opaque `bg`. */
function over([r, g, b, a]: Rgba, bg: Rgba): Rgba {
  return [r * a + bg[0] * (1 - a), g * a + bg[1] * (1 - a), b * a + bg[2] * (1 - a), 1];
}

/** WCAG 2 contrast ratio of two opaque colors. */
function contrast(x: Rgba, y: Rgba): number {
  const lum = ([r, g, b]: Rgba) => {
    const [lr, lg, lb] = [r, g, b].map((c) => {
      const s = c / 255;
      return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * lr + 0.7152 * lg + 0.0722 * lb;
  };
  const [hi, lo] = [lum(x), lum(y)].sort((a, b) => b - a);
  return (hi + 0.05) / (lo + 0.05);
}

const WHITE: Rgba = [255, 255, 255, 1];

// Task 17a A2: over a light window the popover (then the dock's tint) went mid-grey, and its
// white text dropped to ~4:1 and its secondary text to ~2.5:1. PopoverRoot.module.css paints
// --popover-bg and sets --text-3 to --popover-text-3 (vitest can't read CSS-module source).
test('popover text holds 4.5:1 over a white window', () => {
  const panel = over(token('popover-bg'), WHITE);
  for (const name of ['text-1', 'text-2', 'popover-text-3']) {
    expect(contrast(over(token(name), panel), panel), name).toBeGreaterThanOrEqual(4.5);
  }
});

test('the popover stays in the dock glass family; the dock tint is unchanged', () => {
  expect(token('popover-bg').slice(0, 3)).toEqual(token('dock-bg').slice(0, 3));
  expect(token('dock-bg')).toEqual([14, 28, 32, 0.4]);
});
