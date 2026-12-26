import type { SceneStep } from "./sceneLayout";

/**
 * The order in which the picture of the welcome tour changes from one step to the next. All at once
 * it was over before anybody looked, and the parts ran through each other: the tunnel came out
 * before the shield, and the names slid over the server. Nothing may jump either: what comes takes
 * its time to come. `sceneMotion.test.ts` plays every change and looks that nothing meets on the way.
 */

/** When a part starts to change and how long that takes, in milliseconds. */
export interface Beat {
  wait: number;
  last: number;
}

export interface SceneMotion {
  /** The tunnel, the lines and the names on them: one front, the tunnel pushes the rest along. */
  front: Beat;
  /** The provider's plate and its name. */
  plate: Beat;
  /** The page on the screen of the laptop. */
  page: Beat;
  shield: Beat;
  server: Beat;
  /** What the provider sees of the tunnel: «обычный сайт». */
  ordinarySite: Beat;
  /** «напрямую» on the lines past the VPN. */
  directly: Beat;
}

const beat = (wait: number, last: number): Beat => ({ wait, last });
const AT_ONCE = beat(0, 0);
const GOES = beat(0, 210);

/** For the first picture and for a window of another height: there is nothing to tell. */
const STILL: SceneMotion = {
  front: AT_ONCE,
  plate: AT_ONCE,
  page: AT_ONCE,
  shield: AT_ONCE,
  server: AT_ONCE,
  ordinarySite: AT_ONCE,
  directly: AT_ONCE,
};

/**
 * The shield comes, the tunnel grows out of it and pushes the names off the provider's plate, the
 * plate closes around the tunnel, the server receives it, and last comes what the provider sees now.
 */
const VPN_ON: SceneMotion = {
  page: beat(0, 300),
  shield: beat(150, 450),
  front: beat(450, 1050),
  plate: beat(870, 450),
  server: beat(1170, 420),
  ordinarySite: beat(1440, 360),
  directly: beat(1440, 360),
};

/** The way back is known already, so it is shorter: the plate opens first, the names come onto it. */
const VPN_OFF: SceneMotion = {
  server: GOES,
  ordinarySite: GOES,
  directly: GOES,
  plate: beat(0, 420),
  front: beat(0, 750),
  shield: beat(630, 300),
  page: beat(660, 300),
};

const SOME_GO_DIRECTLY: SceneMotion = {
  ...STILL,
  plate: beat(0, 420),
  front: beat(0, 750),
  directly: beat(600, 300),
};

const ALL_THROUGH_VPN: SceneMotion = {
  ...STILL,
  directly: GOES,
  front: beat(0, 750),
  plate: beat(270, 420),
};

export function motionFor(from: SceneStep, to: SceneStep): SceneMotion {
  if (from === to) return STILL;
  if (from === 0) return VPN_ON;
  if (to === 0) return VPN_OFF;
  return to === 2 ? SOME_GO_DIRECTLY : ALL_THROUGH_VPN;
}
