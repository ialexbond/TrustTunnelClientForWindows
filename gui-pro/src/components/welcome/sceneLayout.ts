/**
 * The picture of the welcome tour as numbers: where every line, plate and label stands on each of
 * its three steps. One drawing serves all three. What changes from step to step is only the place
 * where the five lines part, so the user sees what the VPN changes and not three separate pictures.
 *
 * Everything is in the units of the SVG viewBox. Nothing is measured on the screen, so the picture
 * is right in its first frame and at every window size.
 */

/** 0: without a VPN. 1: everything through the VPN. 2: a part through the VPN, a part directly. */
export type SceneStep = 0 | 1 | 2;

/** How far apart the five sites stand. */
export interface SceneRows {
  /** The middle of the first row. */
  first: number;
  /** From one row to the next. */
  gap: number;
}

/** Fits the smallest window (800×540) next to the heading and the buttons. */
export const COMPACT_ROWS: SceneRows = { first: 64, gap: 48 };
/** Uses the height that the default window has. */
export const TALL_ROWS: SceneRows = { first: 70, gap: 76 };

export const SCENE_WIDTH = 720;
export const SITE_COUNT = 5;

export const LAPTOP = { x: 0, width: 108, screenHeight: 74, baseHeight: 8 };
export const PROVIDER = { x: 176, width: 136 };
export const SERVER = { x: 392, width: 72, unitHeight: 24, units: 3 };
export const TUNNEL_HEIGHT = 44;
export const TAG = { width: 124, height: 28 };
export const SITE = { x: 660, width: 60, height: 40 };

/** The middle of the laptop: the tunnel and all the lines begin here, behind the screen. */
export const LAPTOP_MIDDLE = LAPTOP.x + LAPTOP.width / 2;
export const PROVIDER_MIDDLE = PROVIDER.x + PROVIDER.width / 2;
export const SERVER_MIDDLE = SERVER.x + SERVER.width / 2;
export const SITE_MIDDLE = SITE.x + SITE.width / 2;
/** Where a site's name stands when its traffic comes out of the server. */
const BEHIND_SERVER = 580;

/** Between two lines that run side by side. */
const LANE = 8;
const BEND = 10;
/** Which of the parallel uprights a line takes, so that no two lines cross. */
const LANES = [2, 0, 2, 1, 0];
/** The sites that go past the VPN on the last step: the bank and the state services. */
const DIRECT_WITH_RULES = [3, 4];

/** From a corner to the control point of the curve that rounds it like a quarter of a circle. */
const ARC = 0.5523;

/**
 * A line that runs level, turns up or down at `turn`, and runs level again. Every line is the same
 * list of path commands, also a straight one: only then the browser can slide one into another.
 */
export function linePath(
  from: { x: number; y: number },
  turn: number,
  to: { x: number; y: number },
  bendOut: number,
  bendIn: number,
): string {
  const span = Math.abs(to.y - from.y);
  const down = to.y < from.y ? -1 : 1;
  const fit = Math.min(1, span / (bendOut + bendIn));
  const out = bendOut * fit;
  const into = bendIn * fit;
  const n = (value: number) => Math.round(value * 100) / 100;
  const at = (x: number, y: number) => `${n(x)} ${n(y)}`;
  return [
    `M${at(from.x, from.y)}`,
    `L${at(turn - out, from.y)}`,
    `C${at(turn - out + ARC * out, from.y)} ${at(turn, from.y + down * (out - ARC * out))} ${at(turn, from.y + down * out)}`,
    `L${at(turn, to.y - down * into)}`,
    `C${at(turn, to.y - down * (into - ARC * into))} ${at(turn + into - ARC * into, to.y)} ${at(turn + into, to.y)}`,
    `L${at(to.x, to.y)}`,
  ].join("");
}

export interface SceneSite {
  y: number;
  path: string;
  /** Past the VPN: the provider sees the name of this site. */
  direct: boolean;
  /** The middle of the plate with the site's name. */
  tagX: number;
}

export interface Scene {
  height: number;
  /** The middle of the laptop, the tunnel and the server. */
  axis: number;
  /** The baseline of «Ваш компьютер» and «Сервер». */
  captionY: number;
  /** The baseline of «Сайты». */
  sitesCaptionY: number;
  provider: { y: number; height: number; captionY: number };
  tunnelLength: number;
  sites: SceneSite[];
}

export function sceneFor(step: SceneStep, rows: SceneRows): Scene {
  const height = rows.first + (SITE_COUNT - 1) * rows.gap + 32;
  // The second line is the straight one, so the middle of the bundle lies one lane below its row.
  const axis = rows.first + rows.gap + LANE;
  const captionY = axis - LAPTOP.screenHeight / 2 - 14;
  const sitesCaptionY = rows.first - SITE.height / 2 - 14;

  const sites = Array.from({ length: SITE_COUNT }, (_, i): SceneSite => {
    const y = rows.first + i * rows.gap;
    const direct = step === 0 || (step === 2 && DIRECT_WITH_RULES.includes(i));
    const side = LANES[i] * LANE;
    const turn = direct
      ? // With the tunnel on, a direct line leaves the laptop downwards and passes below it.
        (step === 0 ? LAPTOP.x + LAPTOP.width + 2 * LANE : LAPTOP_MIDDLE + 2 * LANE) + side
      : SERVER.x + SERVER.width + 2 * LANE + side;
    return {
      y,
      direct,
      tagX: direct ? PROVIDER_MIDDLE : BEHIND_SERVER,
      path: linePath(
        { x: LAPTOP_MIDDLE, y: axis + (i - 2) * LANE },
        turn,
        { x: SITE.x, y },
        BEND + side,
        BEND,
      ),
    };
  });

  // The provider's plate covers what the provider sees: everything, then the tunnel alone, then the
  // tunnel and the direct lines. It begins where its neighbours do, the pages of the sites or the
  // server, and its name stands above it in one line with theirs. It ends as far below the last
  // thing on it as it begins above the first one.
  const halfServer = (SERVER.unitHeight * SERVER.units) / 2;
  const lastRow = rows.first + (SITE_COUNT - 1) * rows.gap;
  const aboveTunnel = halfServer - TUNNEL_HEIGHT / 2;
  const top = step === 0 ? rows.first - SITE.height / 2 : axis - halfServer;
  const bottom = [
    lastRow + SITE.height / 2,
    axis + halfServer,
    lastRow + TAG.height / 2 + aboveTunnel,
  ][step];
  const provider = {
    y: top,
    height: bottom - top,
    captionY: step === 0 ? sitesCaptionY : captionY,
  };

  return {
    height,
    axis,
    captionY,
    sitesCaptionY,
    provider,
    tunnelLength: step === 0 ? 0 : SERVER.x + SERVER.width / 4 - LAPTOP_MIDDLE,
    sites,
  };
}
