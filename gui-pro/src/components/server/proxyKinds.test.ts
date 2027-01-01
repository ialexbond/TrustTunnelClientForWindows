import { describe, it, expect } from "vitest";
import {
  isLongChange,
  kindsOf,
  needsKey,
  planSteps,
  stepRows,
  withKind,
  type ProxyKinds,
  type ProxyWeb,
  type StepReports,
} from "./proxyKinds";

const READY: ProxyWeb = { on: false, link: null, block: null, needs: [], lost: null };
const BOTH: ProxyKinds = { mtproto: true, web: true };

function proxy(web: Partial<ProxyWeb> = {}, over: { installed?: boolean; needsUpgrade?: boolean } = {}) {
  return { installed: true, needsUpgrade: false, ...over, web: { ...READY, ...web } };
}

describe("the two ways of the proxy", () => {
  it("moves one switch and refuses to leave nothing", () => {
    expect(withKind(BOTH, "mtproto", false)).toEqual({ mtproto: false, web: true });
    expect(withKind({ mtproto: true, web: false }, "web", true)).toEqual(BOTH);
    expect(withKind({ mtproto: true, web: false }, "mtproto", false)).toBeNull();
  });

  it("a WEB that is switched on but does not work is still switched on", () => {
    expect(kindsOf({ mtprotoOn: true, web: { ...READY, on: true } })).toEqual(BOTH);
    expect(kindsOf({ mtprotoOn: true, web: { ...READY, lost: "domain" } })).toEqual(BOTH);
    expect(kindsOf({ mtprotoOn: false, web: READY })).toEqual({ mtproto: false, web: false });
  });

  it("has one name for what WEB adds to the server", () => {
    expect([[], ["program"], ["site"], ["program", "site"]].map((needs) => needsKey(needs as ProxyWeb["needs"]))).toEqual([
      null,
      "program",
      "site",
      "both",
    ]);
  });
});

describe("the steps of a change", () => {
  it.each([
    ["WEB on a server that has everything", proxy(), BOTH, ["check", "settings"]],
    ["WEB on a bare server", proxy({ needs: ["program", "site"] }), BOTH, ["check", "program", "site", "settings"]],
    ["WEB with an old proxy", proxy({}, { needsUpgrade: true }), BOTH, ["check", "proxy", "settings"]],
    [
      "WEB off: neither its parts nor an update belong to it",
      proxy({ needs: ["program", "site"] }, { needsUpgrade: true }),
      { mtproto: true, web: false },
      ["check", "settings"],
    ],
    [
      "a new proxy with both",
      proxy({ needs: ["site"] }, { installed: false }),
      BOTH,
      ["check", "site", "proxy", "settings"],
    ],
  ] as const)("%s", (_name, status, kinds, steps) => {
    expect(planSteps(status, kinds)).toEqual(steps);
  });

  const rows = (reports: StepReports) =>
    stepRows(["check", "program", "site", "settings"], reports).map(({ step, status }) => `${step} ${status}`);

  it("shows what is still ahead as waiting", () => {
    expect(rows({ check: "done", program: "running" })).toEqual([
      "check done",
      "program running",
      "site pending",
      "settings pending",
    ]);
  });

  it("drops a planned step the server passed without a word, it was not needed", () => {
    expect(rows({ check: "done", settings: "running" })).toEqual(["check done", "settings running"]);
  });

  it("adds a step nobody planned as soon as the server reports it", () => {
    expect(rows({ check: "done", program: "done", site: "done", proxy: "running" })).toEqual([
      "check done",
      "program done",
      "site done",
      "proxy running",
      "settings pending",
    ]);
  });

  it("only a change of the settings alone is short", () => {
    expect(isLongChange(stepRows(["check", "settings"], {}))).toBe(false);
    expect(isLongChange(stepRows(["check", "site", "settings"], {}))).toBe(true);
    expect(isLongChange(stepRows(["check", "settings"], { check: "done", proxy: "running" }))).toBe(true);
  });
});
