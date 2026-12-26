import { describe, it, expect } from "vitest";

/**
 * Every colour token the source names must exist (WR-10, whole-phase review of phase 35).
 *
 * `var(--color-warning-tint-25)` was used for the log-search highlight, but tokens.css defines
 * tint-20 and tint-30 only. An undefined custom property resolves to nothing, so the highlight
 * was invisible and no test noticed. This scan turns that class of mistake into a failing test.
 */

const styleSheets = import.meta.glob("/src/**/*.css", {
  query: "?raw",
  import: "default",
  eager: true,
}) as Record<string, string>;

const sources = import.meta.glob(["/src/**/*.{ts,tsx}", "!/src/**/*.test.{ts,tsx}"], {
  query: "?raw",
  import: "default",
  eager: true,
}) as Record<string, string>;

const DEFINED = /(--color-[a-z0-9-]+)\s*:/g;
const USED = /var\(\s*(--color-[a-z0-9-]+)/g;

describe("colour tokens", () => {
  it("scans the style sheets and the source", () => {
    expect(Object.keys(styleSheets).length).toBeGreaterThan(0);
    expect(Object.keys(sources).length).toBeGreaterThan(100);
  });

  it("uses no colour token that tokens.css does not define", () => {
    const defined = new Set<string>();
    for (const css of Object.values(styleSheets)) {
      for (const m of css.matchAll(DEFINED)) defined.add(m[1]);
    }
    const missing: string[] = [];
    for (const [file, text] of Object.entries(sources)) {
      for (const m of text.matchAll(USED)) {
        // A name built in a template string (`var(--color-accent-tint-${n})`) is not checked here.
        if (text.startsWith("${", (m.index ?? 0) + m[0].length)) continue;
        if (!defined.has(m[1])) missing.push(`${file}: ${m[1]}`);
      }
    }
    expect(missing).toEqual([]);
  });
});
