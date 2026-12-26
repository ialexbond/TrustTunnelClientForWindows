import { describe, it, expect } from "vitest";
// The real token file, as text. Reading it (instead of copying hex values into the test) means a
// later edit of the palette is measured, not silently bypassed.
import tokensCss from "./tokens.css?raw";
import { readTokenTable } from "./tokenTable";

/**
 * WCAG AA contrast gate for the LIGHT theme status colours (FIX-04, E-12).
 *
 * Contrast is measured against every light surface, plain and under the own-hue tints that the
 * status banners paint, because a colour that passes on white (#ffffff) can still fail on the
 * elevated surface or on a tinted banner. Dark theme values are pinned to their previous hex so
 * a light-theme fix cannot leak into the dark theme.
 */

const CANNOT_MEASURE = "cannot measure";

type Rgb = [number, number, number];
type Declarations = Map<string, string>;

// ── Token file parsing (shared with the Colors story, WR-23) ──────────────────────────────────

const TOKENS = readTokenTable(tokensCss);
const PRIMITIVES = TOKENS.primitives;
const DARK = TOKENS.dark;
const LIGHT = TOKENS.light;
const resolveValue = TOKENS.resolve;

// ── Colour maths ───────────────────────────────────────────────────────────────────────────────

const hexToRgb = (hex: string): Rgb => {
  const m = /^#([0-9a-f]{6})$/i.exec(hex.trim());
  if (!m) throw new Error(`not a 6-digit hex colour: ${hex}`);
  const n = parseInt(m[1], 16);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
};

const parseRgba = (value: string): { rgb: Rgb; alpha: number } => {
  const m = /^rgba\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*([\d.]+)\s*\)$/.exec(value.trim());
  if (!m) throw new Error(`not an rgba() colour: ${value}`);
  return { rgb: [Number(m[1]), Number(m[2]), Number(m[3])], alpha: Number(m[4]) };
};

/** Alpha-blend `top` over an opaque `base`, per channel. */
const composite = (top: Rgb, alpha: number, base: Rgb): Rgb =>
  [0, 1, 2].map((i) => top[i] * alpha + base[i] * (1 - alpha)) as Rgb;

// WCAG 2.x relative luminance + contrast ratio (same maths as Button.test.tsx).
const relLuminance = ([r, g, b]: Rgb): number => {
  const channel = (v8: number) => {
    const v = v8 / 255;
    return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
  };
  return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
};

const contrastRatio = (a: Rgb, b: Rgb): number => {
  const la = relLuminance(a);
  const lb = relLuminance(b);
  return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05);
};

// ── Gate subjects ──────────────────────────────────────────────────────────────────────────────

const SURFACE_TOKENS = [
  "--color-bg-primary",
  "--color-bg-secondary",
  "--color-bg-surface",
  "--color-bg-elevated",
  "--color-bg-hover",
] as const;

const TINT_ALPHAS = [0, 0.08, 0.12, 0.15] as const;

/** Each text token with the status surface token that carries its own hue. */
const SUBJECTS = [
  { token: "--color-warning-fg", hueSource: "--color-status-connecting-bg" },
  { token: "--color-status-connecting", hueSource: "--color-status-connecting-bg" },
  { token: "--color-status-warning", hueSource: "--color-status-warning-bg" },
  { token: "--color-danger-fg", hueSource: "--color-status-error-bg" },
  { token: "--color-status-error", hueSource: "--color-status-error-bg" },
  { token: "--color-status-info", hueSource: "--color-status-info-bg" },
  // WR-22 (whole-phase review): green text («Подключено», success messages) is text too.
  { token: "--color-success-fg", hueSource: "--color-status-connected-bg" },
  { token: "--color-status-connected", hueSource: "--color-status-connected-bg" },
] as const;

/** Guard: a gate that measures nothing is indistinguishable from a gate that found nothing wrong. */
const requireSubjects = <T>(subjects: readonly T[], label: string): readonly T[] => {
  if (subjects.length === 0) throw new Error(`${CANNOT_MEASURE}: no subjects found in ${label}`);
  return subjects;
};

const measureOnSurfaces = (
  tokens: ReadonlyArray<{ token: string; hueSource: string }>,
  theme: Declarations,
): Array<{ label: string; ratio: number }> => {
  requireSubjects(tokens, "the token list");
  const results: Array<{ label: string; ratio: number }> = [];
  for (const { token, hueSource } of tokens) {
    const text = hexToRgb(resolveValue(token, theme));
    const hue = parseRgba(resolveValue(hueSource, theme)).rgb;
    for (const surfaceToken of SURFACE_TOKENS) {
      const surface = hexToRgb(resolveValue(surfaceToken, theme));
      for (const alpha of TINT_ALPHAS) {
        const backdrop = alpha === 0 ? surface : composite(hue, alpha, surface);
        results.push({
          label: `${token} on ${surfaceToken} with ${Math.round(alpha * 100)}% tint`,
          ratio: contrastRatio(text, backdrop),
        });
      }
    }
  }
  return results;
};

describe("light theme status colour contrast (FIX-04, E-12)", () => {
  it("the token file was parsed into non-empty primitive, dark and light blocks", () => {
    expect(PRIMITIVES.size).toBeGreaterThan(0);
    expect(DARK.size).toBeGreaterThan(0);
    expect(LIGHT.size).toBeGreaterThan(0);
  });

  it("success, warning, danger and info text reach 4.5:1 on all five light surfaces, plain and under 8/12/15% own-hue tints", () => {
    const results = measureOnSurfaces(SUBJECTS, LIGHT);
    // 8 tokens x 5 surfaces x 4 tints: a smaller set would mean part of the matrix was skipped.
    expect(results).toHaveLength(SUBJECTS.length * SURFACE_TOKENS.length * TINT_ALPHAS.length);
    const failing = results
      .filter((r) => r.ratio < 4.5)
      .map((r) => `${r.label}: ${r.ratio.toFixed(2)}`);
    // One line on purpose: a multi-line diff would break the TAP YAML diagnostics of a RED report.
    expect(failing.join(" | ")).toBe("");
  });

  it("white text on the light danger button fill reaches 4.5:1", () => {
    const fill = hexToRgb(resolveValue("--color-danger-interactive", LIGHT));
    expect(contrastRatio([255, 255, 255], fill)).toBeGreaterThanOrEqual(4.5);
  });

  it("dark theme values of the six tokens are unchanged", () => {
    // Baseline captured from tokens.css before the light-theme fix.
    const DARK_BASELINE: Record<string, string> = {
      "--color-warning-fg": "#fbbf24",
      "--color-danger-fg": "#f87171",
      "--color-status-connecting": "#fbbf24",
      "--color-status-warning": "#fbbf24",
      "--color-status-error": "#f87171",
      "--color-status-info": "#60a5fa",
    };
    const resolved = Object.fromEntries(
      Object.keys(DARK_BASELINE).map((name) => [name, resolveValue(name, DARK)]),
    );
    expect(resolved).toEqual(DARK_BASELINE);
  });

  it("the gate refuses to pass when it has no tokens to measure", () => {
    expect(() => measureOnSurfaces([], LIGHT)).toThrow(new RegExp(CANNOT_MEASURE));
  });
});

/**
 * Phase 37 (UI-13): the unsaved-changes bar and the pinned modal footers.
 * Text pairs need 4.5:1; the warning dot is a non-text marker and needs 3:1 (WCAG 1.4.11). The bar
 * sits on the elevated surface, the footer note on the plain surface, and the tab dot on the page.
 */
describe("Phase 37 unsaved-changes bar and footer contrast (UI-13)", () => {
  // [foreground token, background token, minimum ratio, role]
  const PAIRS: ReadonlyArray<readonly [string, string, number, string]> = [
    ["--color-text-primary", "--color-bg-elevated", 4.5, "bar note"],
    ["--color-text-secondary", "--color-bg-elevated", 4.5, "bar hint and ghost button"],
    ["--color-danger-fg", "--color-bg-elevated", 4.5, "bar invalid text"],
    ["--color-warning-marker", "--color-bg-elevated", 3, "bar dot"],
    ["--color-warning-marker", "--color-bg-primary", 3, "tab dot"],
    ["--color-warning-title", "--color-bg-elevated", 4.5, "warning dialog title"],
    ["--color-text-primary", "--color-bg-surface", 4.5, "footer note"],
    ["--color-text-secondary", "--color-bg-surface", 4.5, "footer hint"],
    ["--color-danger-fg", "--color-bg-surface", 4.5, "footer invalid text"],
    ["--color-warning-marker", "--color-bg-surface", 3, "footer dot"],
  ];

  const THEMES = [
    ["dark", DARK],
    ["light", LIGHT],
  ] as const;

  describe.each(THEMES)("%s theme", (_name, theme) => {
    it.each(PAIRS)("%s on %s reaches %s:1 (%s)", (fg, bg, minimum) => {
      const ratio = contrastRatio(hexToRgb(resolveValue(fg, theme)), hexToRgb(resolveValue(bg, theme)));
      expect(ratio).toBeGreaterThanOrEqual(minimum);
    });
  });
});
