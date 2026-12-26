/**
 * Reads colour tokens out of the text of tokens.css, so a test or a story measures the palette
 * the app ships instead of a copy of its hex values (WR-23: a copied matrix drifted from the
 * tokens). Shared by the contrast gate and the Colors story.
 */

export type Declarations = Map<string, string>;

const stripComments = (css: string): string => css.replace(/\/\*[\s\S]*?\*\//g, "");

/** Innermost `selector { declarations }` blocks of a stylesheet, comments removed. */
const parseBlocks = (css: string): Array<{ selector: string; body: string }> => {
  const blocks: Array<{ selector: string; body: string }> = [];
  const re = /([^{}]+)\{([^{}]*)\}/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(stripComments(css))) !== null) {
    blocks.push({ selector: m[1].replace(/\s+/g, " ").trim(), body: m[2] });
  }
  return blocks;
};

const parseDeclarations = (body: string): Declarations => {
  const out: Declarations = new Map();
  for (const decl of body.split(";")) {
    const idx = decl.indexOf(":");
    if (idx < 0) continue;
    const name = decl.slice(0, idx).trim();
    if (name.startsWith("--")) out.set(name, decl.slice(idx + 1).trim());
  }
  return out;
};

/** Merge every block whose selector is exactly one of `selectors`. Later blocks win. */
export const declarationsFor = (css: string, selectors: string[]): Declarations => {
  const merged: Declarations = new Map();
  for (const block of parseBlocks(css)) {
    if (!selectors.includes(block.selector)) continue;
    for (const [k, v] of parseDeclarations(block.body)) merged.set(k, v);
  }
  return merged;
};

export interface TokenTable {
  primitives: Declarations;
  dark: Declarations;
  light: Declarations;
  /** Follow `var(--x)` chains: theme block first, then the theme-independent primitives. */
  resolve: (name: string, theme: Declarations) => string;
}

export function readTokenTable(css: string): TokenTable {
  const primitives = declarationsFor(css, [":root"]);
  const dark = declarationsFor(css, ['[data-theme="dark"], :root']);
  const light = declarationsFor(css, ['[data-theme="light"]']);
  const resolve = (name: string, theme: Declarations, seen: string[] = []): string => {
    if (seen.includes(name)) {
      throw new Error(`circular token reference: ${[...seen, name].join(" -> ")}`);
    }
    const raw = theme.get(name) ?? primitives.get(name);
    if (raw === undefined) throw new Error(`token ${name} is not defined`);
    const ref = /^var\(\s*(--[\w-]+)\s*\)$/.exec(raw);
    return ref ? resolve(ref[1], theme, [...seen, name]) : raw;
  };
  return { primitives, dark, light, resolve: (name, theme) => resolve(name, theme) };
}
