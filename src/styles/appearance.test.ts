// @ts-expect-error no @types/node in this project (as in tokens.test.ts)
import { readFileSync } from 'node:fs';
import { expect, test } from 'vitest';

// Read from disk: vitest hands CSS imports to tests as empty strings.
const here = (import.meta as ImportMeta & { dirname: string }).dirname;
const css: string = readFileSync(`${here}/appearance.css`, 'utf8');

/** The declarations of the rule whose selector is exactly `selector`. */
function rule(selector: string): string {
  const start = css.indexOf(`${selector} {`);
  if (start < 0) throw new Error(`no rule for ${selector}`);
  return css.slice(css.indexOf('{', start) + 1, css.indexOf('}', start));
}

test('the dock root scales with the size factor', () => {
  expect(css).toContain('zoom: var(--size-factor');
  expect(rule('[data-dock-root]')).toContain('zoom: var(--size-factor, 1)');
});

test('the zoom is divided out of the px cap so it stays the visual cap', () => {
  const r = rule(':root [data-dock-root]');
  expect(r).toContain('max-width: calc(var(--dock-max-width) / var(--size-factor, 1))');
});

test('the size factor comes from Rust only: no number is copied into the CSS', () => {
  expect(css).not.toMatch(/0\.867|1\.167/);
  expect(css).not.toMatch(/^s*--size-factors*:/m);
});

test('full width squares the edge-side corners, one rule per edge', () => {
  const bottom = rule('[data-shape="full_width"][data-edge="bottom"] [data-dock-root]');
  expect(bottom).toContain('border-bottom-left-radius: 0');
  expect(bottom).toContain('border-bottom-right-radius: 0');
  expect(bottom).toContain('var(--dock-radius)');
  const top = rule('[data-shape="full_width"][data-edge="top"] [data-dock-root]');
  expect(top).toContain('border-top-left-radius: 0');
  expect(top).toContain('border-top-right-radius: 0');
  expect(top).toContain('var(--dock-radius)');
});

test('full width stretches the root and keeps the tiles centered', () => {
  const r = rule('[data-shape="full_width"] [data-dock-root]');
  expect(r).toContain('width: 100%');
  expect(r).toContain('max-width: none');
  expect(r).toContain('justify-content: center');
});

test('only the dock root is zoomed, never the popover, picker or settings roots', () => {
  expect(css).not.toMatch(/popover|preview|picker|settings/i);
  expect(css.match(/zoom:/g)).toHaveLength(1);
});

test('no hard-coded colours', () => {
  expect(css).not.toMatch(/#[0-9a-f]{3,8}\b|rgba?\(|hsla?\(/i);
});
