import { describe, it, expect } from "vitest";
// The real token file, as text: a later edit of the palette is measured, not bypassed.
import tokensCss from "./tokens.css?raw";
import { readTokenTable, type Declarations } from "./tokenTable";

/**
 * The unfilled part of a ProgressBar inside a tinted (warning) notice must be visible
 * (39-UAT G-39-25: «контраст полосы, прокрутки незаполненной части и желтого фона»).
 *
 * `--color-progress-track-tinted` is a translucent token, so the check composites it the way
 * the browser does: notice = warning-tint-08 over the modal surface, track = the token over
 * that notice, then measures the WCAG contrast ratio of track against notice.
 */

const MIN_RATIO = 1.5;

type Rgb = [number, number, number];

const TOKENS = readTokenTable(tokensCss);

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

/** Alpha-blend `top` over an opaque `base` in sRGB, per channel. */
const composite = (top: Rgb, alpha: number, base: Rgb): Rgb =>
  [0, 1, 2].map((i) => top[i] * alpha + base[i] * (1 - alpha)) as Rgb;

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

const trackOnNoticeRatio = (theme: Declarations): number => {
  const read = (name: string) => TOKENS.resolve(name, theme);
  const surface = hexToRgb(read("--color-bg-surface"));
  const tint = parseRgba(read("--color-warning-tint-08"));
  const track = parseRgba(read("--color-progress-track-tinted"));
  const notice = composite(tint.rgb, tint.alpha, surface);
  const trackOnNotice = composite(track.rgb, track.alpha, notice);
  return contrastRatio(trackOnNotice, notice);
};

describe("ProgressBar track on a tinted notice", () => {
  it("dark theme: the unfilled track reads against the warning notice", () => {
    expect(trackOnNoticeRatio(TOKENS.dark)).toBeGreaterThanOrEqual(MIN_RATIO);
  });

  it("light theme: the unfilled track reads against the warning notice", () => {
    expect(trackOnNoticeRatio(TOKENS.light)).toBeGreaterThanOrEqual(MIN_RATIO);
  });
});
