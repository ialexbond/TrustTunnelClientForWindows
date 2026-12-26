import { describe, expect, it } from "vitest";
import {
  COMPACT_ROWS,
  LAPTOP,
  PROVIDER,
  PROVIDER_MIDDLE,
  SCENE_WIDTH,
  SERVER,
  SITE,
  TAG,
  TALL_ROWS,
  TUNNEL_HEIGHT,
  linePath,
  sceneFor,
  type SceneStep,
} from "./sceneLayout";

const commands = (path: string) => path.replace(/[^A-Z]/g, "");
const numbers = (path: string) => path.match(/-?\d+(\.\d+)?/g)!.map(Number);

describe("the lines of the welcome picture", () => {
  it("are the same list of commands on every step, or the browser cannot slide them", () => {
    for (const rows of [COMPACT_ROWS, TALL_ROWS]) {
      for (const step of [0, 1, 2] as SceneStep[]) {
        for (const site of sceneFor(step, rows).sites) expect(commands(site.path)).toBe("MLCLCL");
      }
    }
    expect(commands(linePath({ x: 0, y: 5 }, 20, { x: 90, y: 5 }, 8, 8))).toBe("MLCLCL");
  });

  it("begin behind the screen of the laptop and end at their sites", () => {
    for (const step of [0, 1, 2] as SceneStep[]) {
      sceneFor(step, COMPACT_ROWS).sites.forEach((site, i) => {
        const n = numbers(site.path);
        expect(n[0]).toBe(LAPTOP.x + LAPTOP.width / 2);
        expect(n.slice(-2)).toEqual([SITE.x, COMPACT_ROWS.first + i * COMPACT_ROWS.gap]);
      });
    }
  });

  it("never run backwards", () => {
    for (const rows of [COMPACT_ROWS, TALL_ROWS]) {
      for (const step of [0, 1, 2] as SceneStep[]) {
        for (const site of sceneFor(step, rows).sites) {
          const xs = numbers(site.path).filter((_, i) => i % 2 === 0);
          expect([...xs].sort((a, b) => a - b)).toEqual(xs);
        }
      }
    }
  });
});

describe("what the provider sees", () => {
  const direct = (step: SceneStep) =>
    sceneFor(step, COMPACT_ROWS).sites.map((site) => site.direct);

  it("is every site without the VPN, none with it, and the bank and the state services with rules", () => {
    expect(direct(0)).toEqual([true, true, true, true, true]);
    expect(direct(1)).toEqual([false, false, false, false, false]);
    expect(direct(2)).toEqual([false, false, false, true, true]);
  });

  it("is what its plate covers: the name of a direct site stands on it, the others do not", () => {
    for (const rows of [COMPACT_ROWS, TALL_ROWS]) {
      for (const step of [0, 1, 2] as SceneStep[]) {
        const scene = sceneFor(step, rows);
        const { y, height } = scene.provider;
        for (const site of scene.sites) {
          const onPlate =
            site.tagX === PROVIDER_MIDDLE &&
            site.y - TAG.height / 2 >= y &&
            site.y + TAG.height / 2 <= y + height;
          expect(onPlate).toBe(site.direct);
        }
        if (step > 0) {
          expect(y).toBeLessThan(scene.axis - TUNNEL_HEIGHT / 2);
          expect(y + height).toBeGreaterThan(scene.axis + TUNNEL_HEIGHT / 2);
        }
      }
    }
  });
});

describe("the provider's plate", () => {
  it("begins in one line with its neighbours, and so does its name", () => {
    for (const rows of [COMPACT_ROWS, TALL_ROWS]) {
      const bottom = ({ y, height }: { y: number; height: number }) => y + height;
      const pagesTop = rows.first - SITE.height / 2;
      const pagesBottom = pagesTop + 4 * rows.gap + SITE.height;
      const half = (SERVER.unitHeight * SERVER.units) / 2;

      const plain = sceneFor(0, rows);
      expect([plain.provider.y, bottom(plain.provider)]).toEqual([pagesTop, pagesBottom]);
      expect(plain.provider.captionY).toBe(plain.sitesCaptionY);

      const vpn = sceneFor(1, rows);
      expect([vpn.provider.y, bottom(vpn.provider)]).toEqual([vpn.axis - half, vpn.axis + half]);
      expect(vpn.provider.captionY).toBe(vpn.captionY);

      const rules = sceneFor(2, rows);
      expect(rules.provider.y).toBe(rules.axis - half);
      expect(rules.provider.captionY).toBe(rules.captionY);
    }
  });

  it("leaves as much room below the last thing on it as above the first", () => {
    for (const rows of [COMPACT_ROWS, TALL_ROWS]) {
      for (const step of [0, 1, 2] as SceneStep[]) {
        const { provider, sites, axis, height } = sceneFor(step, rows);
        const names = sites.filter((site) => site.direct).map((site) => site.y);
        const tops = names.map((y) => y - TAG.height / 2);
        const bottoms = names.map((y) => y + TAG.height / 2);
        if (step > 0) {
          tops.push(axis - TUNNEL_HEIGHT / 2);
          bottoms.push(axis + TUNNEL_HEIGHT / 2);
        }
        const above = Math.min(...tops) - provider.y;
        expect(above).toBeGreaterThan(0);
        expect(provider.y + provider.height - Math.max(...bottoms)).toBe(above);
        expect(provider.y + provider.height).toBeLessThan(height);
      }
    }
  });
});

describe("the room in the picture", () => {
  it("is enough for the names: they touch neither their neighbours nor the server nor the pages", () => {
    expect(TAG.width).toBeLessThan(PROVIDER.width);
    expect(TAG.height).toBeLessThan(COMPACT_ROWS.gap);
    for (const site of sceneFor(1, COMPACT_ROWS).sites) {
      expect(site.tagX - TAG.width / 2).toBeGreaterThan(SERVER.x + SERVER.width + 40);
      expect(site.tagX + TAG.width / 2).toBeLessThan(SITE.x - 16);
    }
    expect(SITE.x + SITE.width).toBe(SCENE_WIDTH);
  });

  it("keeps the direct lines below the server and the laptop above the bottom", () => {
    for (const rows of [COMPACT_ROWS, TALL_ROWS]) {
      const scene = sceneFor(2, rows);
      const serverBottom = scene.axis + (SERVER.unitHeight * SERVER.units) / 2;
      for (const site of scene.sites.filter((s) => s.direct)) {
        expect(site.y - 10).toBeGreaterThan(serverBottom);
        expect(site.y + TAG.height / 2).toBeLessThan(scene.height);
      }
    }
  });
});
