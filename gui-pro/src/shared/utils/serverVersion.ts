import { compareSemver } from "./compareSemver";
import { latestSemver } from "./latestSemver";

/** Our own build of the server program, `1.3.1-mod.2`. Every other version is an official release. */
export function isOwnBuild(version: string): boolean {
  return /-mod\.\d+$/.test(version);
}

/** A known official release. What does not say its version is neither this nor our build. */
export function isOfficialBuild(version: string): boolean {
  return /^v?\d/.test(version) && !isOwnBuild(version);
}

/**
 * Is `version` an update of `installed`? Only inside one line: to go from an official release to
 * our build, or back, is a choice the user makes, never an update the app calls for.
 */
export function isUpdateOf(version: string, installed: string): boolean {
  return isOwnBuild(version) === isOwnBuild(installed) && compareSemver(version, installed) > 0;
}

/** The newest update of `installed` among `offered`, or "" when there is none or no version is known. */
export function newestUpdateOf(installed: string, offered: string[]): string {
  if (!/^v?\d/.test(installed)) return "";
  return latestSemver(offered.filter((version) => isUpdateOf(version, installed)));
}
