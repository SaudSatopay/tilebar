// @ts-expect-error no @types/node in this project (as in vite.config.ts)
import { readdirSync, readFileSync } from 'node:fs';
import { expect, test } from 'vitest';

// Read from disk: vitest hands CSS imports, `?raw` too, to tests as empty strings.
const here = (import.meta as ImportMeta & { dirname: string }).dirname;
const tokensCss: string = readFileSync(`${here}/tokens.css`, 'utf8');
const themesCss: string = readFileSync(`${here}/themes.css`, 'utf8');

type Rgba = [number, number, number, number];

/** The value of `--name` in `css` (tokens.css by default), as RGBA: `#fff`, `#rrggbb` or `rgb(r g b / a)`. */
function token(name: string, css: string = tokensCss): Rgba {
  const m = new RegExp(`--${name}:\\s*([^;]+);`).exec(css);
  if (!m) throw new Error(`no --${name}`);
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

/** The declarations of `:root[data-style="<style>"]` in themes.css (later blocks override). */
function styleBlock(style: string): string {
  const re = new RegExp(`:root\\[data-style="${style}"\\]\\s*\\{([^}]*)\\}`, 'g');
  const blocks = [...themesCss.matchAll(re)].map((m) => m[1]);
  if (blocks.length === 0) throw new Error(`no [data-style="${style}"] in themes.css`);
  return blocks.join('\n');
}

/** A style's token, falling back to the Glass default in tokens.css. */
function styleToken(style: string, name: string): Rgba {
  const block = styleBlock(style);
  return new RegExp(`--${name}:`).test(block) ? token(name, block) : token(name);
}

/** Text tokens over a tile composited over the (opaque) dock, for a Solid style. */
function solidTextContrasts(style: string): Record<string, number> {
  const dock = styleToken(style, 'dock-bg');
  expect(dock[3], `${style} --dock-bg is opaque`).toBe(1);
  const tile = over(styleToken(style, 'tile-fill'), dock);
  const out: Record<string, number> = {};
  for (const name of ['text-1', 'text-2', 'text-3']) out[name] = contrast(over(styleToken(style, name), tile), tile);
  return out;
}

test('solid_white_text_contrast', () => {
  const c = solidTextContrasts('solid_white');
  // --text-3 is real text too (the Claude tile's reset line, tile placeholders).
  for (const name of ['text-1', 'text-2', 'text-3']) expect(c[name], name).toBeGreaterThanOrEqual(4.5);
});

test('solid_black_text_contrast', () => {
  const c = solidTextContrasts('solid_black');
  for (const name of ['text-1', 'text-2', 'text-3']) expect(c[name], name).toBeGreaterThanOrEqual(4.5);
});

test('the solid styles use the brief\'s dock and tile colours', () => {
  expect(styleToken('solid_black', 'dock-bg')).toEqual([11, 11, 12, 1]);
  expect(styleToken('solid_black', 'tile-fill')).toEqual([24, 24, 26, 1]);
  expect(styleToken('solid_white', 'dock-bg')).toEqual([244, 244, 245, 1]);
  expect(styleToken('solid_white', 'tile-fill')).toEqual([255, 255, 255, 1]);
  expect(styleToken('solid_white', 'tile-border')).toEqual([0, 0, 0, 0.08]);
});

test('the glass drops the dock tint only where it has drawn, and a Solid style always wins', () => {
  const rule = /:root\[data-glass="on"\]\s*\{([^}]*)\}/.exec(themesCss)?.[1] ?? '';
  const dockBg = /--dock-bg:\s*([^;]+);/.exec(rule)?.[1] ?? '';
  // Beyond the size the glass last presented at (a dock that just grew), the v1 tint shows; no
  // strip is ever left with neither (fix round 1, I5).
  expect(dockBg).toMatch(/linear-gradient\(\s*to right[^)]*var\(--glass-width/);
  expect(dockBg).toMatch(/linear-gradient\(\s*to bottom[^)]*var\(--glass-height/);
  expect(dockBg.match(/var\(--dock-tint\)/g)).toHaveLength(2);
  // Without a reported size the whole dock is tinted.
  expect(dockBg).toMatch(/var\(--glass-width,\s*0px\)/);
  // The tint the glass falls back to is the v1 tint.
  expect(token('dock-tint')).toEqual(token('dock-bg'));
  // Same specificity: the Solid blocks must come after the glass rule.
  const glassAt = themesCss.indexOf(':root[data-glass="on"]');
  expect(glassAt).toBeLessThan(themesCss.indexOf(':root[data-style="solid_black"]'));
  expect(glassAt).toBeLessThan(themesCss.indexOf(':root[data-style="solid_white"]'));
});

/**
 * The painted position (viewport px) of where the glass rule's `axis` layer starts tinting, on a
 * dock root zoomed by `zoom` (lane A: `zoom: var(--size-factor)`), whose own box is `boxPx` CSS px
 * along that axis, for a glass that presented at `glassPx` viewport px. Evaluates the rule's own
 * `calc()` with the values substituted.
 */
function tintStart(axis: 'width' | 'height', glassPx: number, zoom: number, boxPx: number): number {
  const rule = /:root\[data-glass="on"\]\s*\{([^}]*)\}/.exec(themesCss)?.[1] ?? '';
  const dir = axis === 'width' ? 'right' : 'bottom';
  const stop = new RegExp(`to ${dir},\\s*transparent\\s+(calc\\(.*?\\)),\\s*var\\(--dock-tint\\)`, 's').exec(rule)?.[1];
  if (!stop) throw new Error(`no ${axis} stop in the glass rule`);
  const subs: Array<[string, string]> = [
    [`var(--glass-${axis}, 0px)`, String(glassPx)],
    ['var(--size-factor, 1)', String(zoom)],
    ['var(--dock-radius)', '18'],
    ['100%', String(boxPx)],
    ['0px', '0'],
    ['calc(', '('],
    ['min(', 'Math.min('],
    ['max(', 'Math.max('],
  ];
  const js = subs.reduce((acc, [from, to]) => acc.split(from).join(to), stop);
  // Lengths inside the zoomed root paint at zoom × their value.
  return (new Function(`return ${js};`)() as number) * zoom;
}

test('glass_size_vars_are_unzoomed', () => {
  for (const zoom of [0.867, 1, 1.167]) {
    for (const [axis, glass] of [['width', 1234], ['height', 60 * zoom]] as const) {
      // Steady state: the root's box (zoomed) is the window the glass presented at: no tint over it.
      expect(tintStart(axis, glass, zoom, glass / zoom), `${axis} at ${zoom}`).toBeCloseTo(glass, 6);
      // Grown by 46 px before the glass caught up: the tint starts at the old glass edge (minus at
      // most the old corner), so the new strip is covered.
      const start = tintStart(axis, glass, zoom, (glass + 46) / zoom);
      expect(start, `${axis} at ${zoom}`).toBeLessThanOrEqual(glass);
      expect(start, `${axis} at ${zoom}`).toBeGreaterThanOrEqual(glass - 18 * zoom - 1e-6);
    }
  }
});

// Properties that paint a colour; custom properties count too (a local `--x: #fff` is still a
// hard-coded colour).
const COLOUR_PROPERTY =
  /^(--[\w-]+|color|background(-color|-image)?|border(-(top|right|bottom|left|block|inline)(-(start|end))?)?(-color)?|outline(-color)?|box-shadow|text-shadow|filter|fill|stroke|stop-color|flood-color|lighting-color|caret-color|accent-color|text-decoration(-color)?|column-rule(-color)?|scrollbar-color)$/;
const NAMED_COLOURS =
  /\b(white|black|red|green|blue|yellow|orange|gray|grey|silver|purple|pink|brown|navy|teal|cyan|magenta|lime|maroon|olive|aqua|fuchsia|gold|indigo|violet|beige|coral|crimson|khaki|salmon|tan|tomato|turquoise)\b/i;

/** Hard-coded colours in one declaration's value, once every `var(--token)` (no fallback) is removed. */
function hardCodedColours(value: string): string[] {
  let v = value;
  for (let prev = ''; prev !== v; ) {
    prev = v;
    v = v.replace(/var\(\s*--[\w-]+\s*\)/g, 'TOKEN');
  }
  const found: string[] = [];
  for (const re of [/#[0-9a-f]{3,8}\b/gi, /\b(rgba?|hsla?|hwb|lab|lch|oklab|oklch|color)\(/gi, new RegExp(NAMED_COLOURS, 'gi')]) {
    found.push(...(v.match(re) ?? []));
  }
  return found;
}

/** Every `*.module.css` under `dir`, recursively. */
function moduleCss(dir: string): string[] {
  return (readdirSync(dir, { recursive: true }) as string[])
    .filter((f) => f.endsWith('.module.css'))
    .map((f) => `${dir}/${f.replace(/\\/g, '/')}`);
}

test('no_hard_coded_colours_in_tile_css', () => {
  const files = [...moduleCss(`${here}/../widgets`), ...moduleCss(`${here}/../dock`)];
  expect(files.length).toBeGreaterThan(10);
  const offenders: string[] = [];
  for (const file of files) {
    const css = readFileSync(file, 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
    for (const [, prop, value] of css.matchAll(/([\w-]+)\s*:\s*([^;{}]+);/g)) {
      if (!COLOUR_PROPERTY.test(prop)) continue;
      const bad = hardCodedColours(value);
      if (bad.length) offenders.push(`${file.split('/src/')[1] ?? file}: ${prop}: ${value.trim()} (${bad.join(', ')})`);
    }
  }
  expect(offenders).toEqual([]);
});

test('the colour scan catches literals and allows tokens and keywords', () => {
  expect(hardCodedColours('inset 0 0 0 1px rgb(255 255 255 / 0.07)')).toEqual(['rgb(']);
  expect(hardCodedColours('var(--text-1, #fff)')).toEqual(['#fff']);
  expect(hardCodedColours('white')).toEqual(['white']);
  expect(hardCodedColours('drop-shadow(0 1px 2px rgb(0 0 0 / 0.3))')).toEqual(['rgb(']);
  for (const prop of ['filter', 'stop-color', 'flood-color', 'border-block-start-color', 'border-inline-end']) {
    expect(COLOUR_PROPERTY.test(prop), prop).toBe(true);
  }
  expect(COLOUR_PROPERTY.test('white-space')).toBe(false);
  expect(hardCodedColours('linear-gradient(180deg, var(--battery-a), var(--battery-b))')).toEqual([]);
  expect(hardCodedColours('color-mix(in srgb, var(--battery-bubble) 90%, transparent)')).toEqual([]);
  expect(hardCodedColours('currentColor')).toEqual([]);
  expect(hardCodedColours('none')).toEqual([]);
});
