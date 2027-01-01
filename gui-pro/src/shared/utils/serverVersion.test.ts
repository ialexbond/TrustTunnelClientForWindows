import { describe, expect, it } from "vitest";
import { isOfficialBuild, isOwnBuild, isUpdateOf, newestUpdateOf } from "./serverVersion";

describe("serverVersion", () => {
  it("knows our own build by its suffix", () => {
    expect(isOwnBuild("1.3.1-mod.2")).toBe(true);
    for (const official of ["1.3.1", "v1.3.1", "1.3.2-rc.1", "1.3.1-mod", "unknown", ""]) {
      expect(isOwnBuild(official)).toBe(false);
    }
  });

  it("calls a program official only when it says a version", () => {
    for (const official of ["1.3.1", "v1.3.1", "1.3.2-rc.1"]) expect(isOfficialBuild(official)).toBe(true);
    for (const other of ["1.3.1-mod.2", "unknown", ""]) expect(isOfficialBuild(other)).toBe(false);
  });

  it("calls something an update only inside its own line", () => {
    expect(isUpdateOf("1.3.1", "1.1.0")).toBe(true);
    expect(isUpdateOf("1.3.1-mod.2", "1.3.1-mod.1")).toBe(true);
    // Our build is no update of an official release, and a newer official release is none of ours.
    expect(isUpdateOf("1.3.1-mod.2", "1.1.0")).toBe(false);
    expect(isUpdateOf("1.3.2", "1.3.1-mod.2")).toBe(false);
    expect(isUpdateOf("1.3.1", "1.3.1")).toBe(false);
  });

  it("finds the newest update, whatever the order of the list", () => {
    const offered = ["1.1.0", "1.3.1-mod.2", "1.3.1", "1.0.33"];
    expect(newestUpdateOf("1.0.33", offered)).toBe("1.3.1");
    expect(newestUpdateOf("1.3.1", offered)).toBe("");
    expect(newestUpdateOf("1.3.1-mod.1", offered)).toBe("1.3.1-mod.2");
    expect(newestUpdateOf("1.3.1-mod.2", offered)).toBe("");
    // Nothing is known about the server.
    expect(newestUpdateOf("", offered)).toBe("");
    expect(newestUpdateOf("unknown", offered)).toBe("");
  });
});
