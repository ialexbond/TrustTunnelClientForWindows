import { describe, it, expect } from "vitest";
import { LAN_RANGES, lanAllowed, withLanAllowed } from "./lanRoutes";

describe("lanAllowed", () => {
  it("is false for a missing or empty list", () => {
    expect(lanAllowed(undefined)).toBe(false);
    expect(lanAllowed([])).toBe(false);
  });

  it("is false when only some of the five ranges are present", () => {
    expect(lanAllowed(["10.0.0.0/8", "192.168.0.0/16"])).toBe(false);
    expect(lanAllowed(LAN_RANGES.slice(0, 4))).toBe(false);
  });

  it("is true when all five are present, whatever else the list holds", () => {
    expect(lanAllowed(["::1/128", ...LAN_RANGES, "203.0.113.7/32"])).toBe(true);
  });

  it("ignores surrounding spaces", () => {
    expect(lanAllowed(LAN_RANGES.map((range) => ` ${range} `))).toBe(true);
  });
});

describe("withLanAllowed", () => {
  it("appends the five ranges in LAN_RANGES order after existing entries", () => {
    expect(withLanAllowed(["fe80::/10"], true)).toEqual(["fe80::/10", ...LAN_RANGES]);
  });

  it("is idempotent when switched on twice", () => {
    const once = withLanAllowed(["fe80::/10"], true);
    expect(withLanAllowed(once, true)).toEqual(once);
  });

  it("adds only the missing ranges to a partial list", () => {
    const result = withLanAllowed(["192.168.0.0/16"], true);
    expect(result.filter((route) => route === "192.168.0.0/16")).toHaveLength(1);
    expect(lanAllowed(result)).toBe(true);
  });

  it("removes exactly the five ranges and keeps a user's own host route", () => {
    expect(withLanAllowed(["192.168.1.5/32", ...LAN_RANGES], false)).toEqual(["192.168.1.5/32"]);
  });

  it("changes nothing when switched off on a list without them", () => {
    const list = ["::1/128", "203.0.113.7/32"];
    expect(withLanAllowed(list, false)).toEqual(list);
  });

  it("returns an empty list for an undefined list switched off", () => {
    expect(withLanAllowed(undefined, false)).toEqual([]);
  });

  it("does not mutate its input", () => {
    const list = ["fe80::/10"];
    withLanAllowed(list, true);
    expect(list).toEqual(["fe80::/10"]);
  });
});
