import { describe, it, expect, vi, beforeEach, type Mock } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { hasAddressLimit } from "./userLink";

const mockInvoke = vi.mocked(invoke) as unknown as Mock;
const ssh = { host: "203.0.113.5", port: 22, user: "root", password: "x" };

describe("hasAddressLimit", () => {
  beforeEach(() => mockInvoke.mockReset());

  it.each([
    [{ client_random_prefix: "a1b2c3d4", cidr: "198.51.100.7/32" }, true],
    [{ client_random_prefix: "a1b2c3d4", cidr: "0.0.0.0/0" }, false],
    [{ client_random_prefix: "a1b2c3d4", cidr: null }, false],
    // The server finds the rule of a user by the mark alone.
    [{ client_random_prefix: null, cidr: "198.51.100.7/32" }, false],
    [null, false],
  ])("%o: %s", async (rule, limited) => {
    mockInvoke.mockResolvedValue(rule);
    expect(await hasAddressLimit(ssh, "anna")).toBe(limited);
  });
});
