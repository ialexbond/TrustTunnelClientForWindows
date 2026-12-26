import { describe, expect, it } from "vitest";
import {
  COMPACT_ROWS,
  LAPTOP_MIDDLE,
  PROVIDER,
  PROVIDER_MIDDLE,
  SERVER,
  SERVER_MIDDLE,
  TAG,
  TALL_ROWS,
  sceneFor,
  type SceneRows,
  type SceneStep,
} from "./sceneLayout";
import { motionFor, type Beat } from "./sceneMotion";

type Box = { left: number; right: number; top: number; bottom: number };
const box = (middle: number, width: number, top: number, bottom: number): Box => ({
  left: middle - width / 2,
  right: middle + width / 2,
  top,
  bottom,
});
const meet = (a: Box, b: Box) =>
  a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom;

/** cubic-bezier(x1, y1, x2, y2) at the time x, as the browser computes it. */
function bezier(x1: number, y1: number, x2: number, y2: number, x: number): number {
  const at = (s: number, a: number, b: number) =>
    3 * a * s * (1 - s) ** 2 + 3 * b * s ** 2 * (1 - s) + s ** 3;
  let low = 0;
  let high = 1;
  for (let i = 0; i < 40; i++) {
    const middle = (low + high) / 2;
    if (at(middle, x1, x2) < x) low = middle;
    else high = middle;
  }
  return at((low + high) / 2, y1, y2);
}
const part = ({ wait, last }: Beat, ms: number) =>
  last === 0 ? 1 : Math.min(1, Math.max(0, (ms - wait) / last));
// --ease-in-out of tokens.css
const moved = (beat: Beat, ms: number) => bezier(0.45, 0, 0.55, 1, part(beat, ms));

/** The picture `ms` after the change from one step to another. */
function pictureAt(from: SceneStep, to: SceneStep, rows: SceneRows, ms: number) {
  const motion = motionFor(from, to);
  const [a, b] = [sceneFor(from, rows), sceneFor(to, rows)];
  const slide = (beat: Beat, x: number, y: number) => x + (y - x) * moved(beat, ms);
  const seen = (beat: Beat, before: boolean, after: boolean) =>
    Number(before) + (Number(after) - Number(before)) * moved(beat, ms);

  const plateTop = slide(motion.plate, a.provider.y, b.provider.y);
  const plateBottom = plateTop + slide(motion.plate, a.provider.height, b.provider.height);
  const rack = (SERVER.unitHeight * SERVER.units) / 2;
  return {
    names: a.sites.map((site, i) =>
      box(
        slide(motion.front, site.tagX, b.sites[i].tagX),
        TAG.width,
        site.y - TAG.height / 2,
        site.y + TAG.height / 2,
      ),
    ),
    plate: box(PROVIDER_MIDDLE, PROVIDER.width, plateTop, plateBottom),
    plateCaption: captionBox(PROVIDER_MIDDLE, 122, slide(motion.plate, a.provider.captionY, b.provider.captionY)),
    tunnelEnd: LAPTOP_MIDDLE + slide(motion.front, a.tunnelLength, b.tunnelLength),
    shield: seen(motion.shield, from > 0, to > 0),
    server: seen(motion.server, from > 0, to > 0),
    serverBox: box(SERVER_MIDDLE, SERVER.width, a.axis - rack, a.axis + rack),
    serverCaption: captionBox(SERVER_MIDDLE, 54, a.captionY),
    ordinarySite: seen(motion.ordinarySite, from > 0, to > 0),
    directly: seen(motion.directly, from === 2, to === 2),
    directlyBoxes: [3, 4].map((i) => box(SERVER_MIDDLE, 84, a.sites[i].y - 10, a.sites[i].y + 10)),
  };
}
const captionBox = (middle: number, width: number, baseline: number) =>
  box(middle, width, baseline - 11, baseline + 4);

const CHANGES: [SceneStep, SceneStep][] = [
  [0, 1],
  [1, 0],
  [1, 2],
  [2, 1],
];
/** A part that is almost gone, or has only begun to come, is not on the picture. */
const ON = 0.12;

describe.each(CHANGES)("the change from step %i to step %i", (from, to) => {
  const each = (look: (picture: ReturnType<typeof pictureAt>, ms: number) => void) => {
    for (const rows of [COMPACT_ROWS, TALL_ROWS]) {
      for (let ms = 0; ms <= 1900; ms += 10) look(pictureAt(from, to, rows, ms), ms);
    }
  };

  it("keeps every name on the provider's plate whole on it", () => {
    each(({ names, plate, plateCaption }, ms) => {
      for (const name of names) {
        if (name.left < plate.right) {
          expect(name.top, `${ms} ms`).toBeGreaterThanOrEqual(plate.top);
          expect(name.bottom, `${ms} ms`).toBeLessThanOrEqual(plate.bottom);
        }
        expect(meet(name, plateCaption), `caption, ${ms} ms`).toBe(false);
      }
    });
  });

  it("never lets a name slide over the server or over «напрямую»", () => {
    each(({ names, server, serverBox, serverCaption, directly, directlyBoxes }, ms) => {
      for (const name of names) {
        if (server > ON) {
          expect(meet(name, serverBox), `server, ${ms} ms`).toBe(false);
          expect(meet(name, serverCaption), `its caption, ${ms} ms`).toBe(false);
        }
        if (directly > ON) for (const label of directlyBoxes) expect(meet(name, label), `${ms} ms`).toBe(false);
      }
    });
  });

  it("never shows a tunnel without the shield it grows from, nor its words without the tunnel", () => {
    each(({ tunnelEnd, shield, ordinarySite, plate }, ms) => {
      // The shield is 48 wide and stands on the beginning of the tunnel.
      if (tunnelEnd > LAPTOP_MIDDLE + 24) expect(shield, `${ms} ms`).toBeGreaterThan(0.9);
      if (ordinarySite > ON) expect(tunnelEnd, `${ms} ms`).toBeGreaterThan(plate.right);
    });
  });

  it("lets nothing jump", () => {
    const beats = Object.values(motionFor(from, to)).filter(({ last }) => last > 0);
    expect(beats.length).toBeGreaterThan(0);
    for (const { last } of beats) expect(last).toBeGreaterThanOrEqual(200);
  });

  it("is over in time and leaves the picture of the step", () => {
    const beats = Object.values(motionFor(from, to));
    expect(Math.max(...beats.map(({ wait, last }) => wait + last))).toBeLessThanOrEqual(1800);
    for (const rows of [COMPACT_ROWS, TALL_ROWS]) {
      const end = sceneFor(to, rows);
      const { plate, names, tunnelEnd } = pictureAt(from, to, rows, 1800);
      expect([plate.top, plate.bottom]).toEqual([end.provider.y, end.provider.y + end.provider.height]);
      expect(names.map((name) => name.left + TAG.width / 2)).toEqual(end.sites.map((site) => site.tagX));
      expect(tunnelEnd).toBe(LAPTOP_MIDDLE + end.tunnelLength);
    }
  });
});

it("a picture that stays on its step does not move", () => {
  for (const step of [0, 1, 2] as SceneStep[]) {
    for (const beat of Object.values(motionFor(step, step))) expect(beat).toEqual({ wait: 0, last: 0 });
  }
});
