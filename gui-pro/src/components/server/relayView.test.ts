import { describe, expect, it } from "vitest";
import { deriveRelayView, EMPTY_ACCESS, hasRelay, isBroken, relayEntry, typedAccess, typedPort } from "./relayView";
import type { RelayFailure, RelayStatus } from "./useRelayState";

const status = (state: RelayStatus["state"]): RelayStatus => ({
  state,
  domain: "relay.example.org",
  address: "203.0.113.20",
  port: 443,
});
const failure = {} as RelayFailure;

describe("deriveRelayView", () => {
  it("a running change comes first, then the last known state, also while it is read again", () => {
    expect(deriveRelayView({ loading: true, busy: true, failure: null, status: status("on") })).toBe("applying");
    expect(deriveRelayView({ loading: true, busy: false, failure: null, status: status("on") })).toBe("on");
    expect(deriveRelayView({ loading: false, busy: false, failure, status: status("off") })).toBe("off");
  });

  it("nothing read yet is loading, nothing to read is said openly", () => {
    expect(deriveRelayView({ loading: true, busy: false, failure: null, status: null })).toBe("loading");
    expect(deriveRelayView({ loading: false, busy: false, failure: null, status: null })).toBe("unread");
    expect(deriveRelayView({ loading: true, busy: false, failure, status: null })).toBe("unread");
  });

  it("only a finished relay that does not work counts as broken", () => {
    for (const view of [
      "relay_silent",
      "main_silent",
      "bad_certificate",
      "foreign_certificate",
      "no_tunnel",
    ] as const) {
      expect(isBroken(view)).toBe(true);
    }
    for (const view of ["off", "on", "unfinished", "unknown", "loading"] as const) expect(isBroken(view)).toBe(false);
  });
});

describe("relayEntry", () => {
  it("a relay that is set up gives out connections, also while it is silent", () => {
    const entry = { domain: "relay.example.org", address: "203.0.113.20", port: 443 };
    for (const state of ["on", "relay_silent", "unknown"] as const) expect(relayEntry(status(state))).toEqual(entry);
  });

  it("no relay, an unfinished one or an incomplete answer gives out none", () => {
    for (const state of ["off", "unfinished", "unavailable"] as const) expect(relayEntry(status(state))).toBeNull();
    // Somebody there could read the logins of everybody who is sent to it.
    expect(relayEntry(status("foreign_certificate"))).toBeNull();
    expect(relayEntry(null)).toBeNull();
    expect(relayEntry({ ...status("on"), address: null })).toBeNull();
  });
});

describe("hasRelay", () => {
  it("also counts a relay whose setup was not finished or that is silent", () => {
    for (const state of ["on", "unfinished", "relay_silent", "foreign_certificate", "unknown"] as const) {
      expect(hasRelay(status(state))).toBe(true);
    }
    for (const state of ["off", "unavailable"] as const) expect(hasRelay(status(state))).toBe(false);
    expect(hasRelay(null)).toBe(false);
    expect(hasRelay(undefined)).toBe(false);
  });
});

describe("the typed access", () => {
  const full = { ...EMPTY_ACCESS, host: " 203.0.113.20 ", password: " pass word " };

  it("is complete with an address and a password; the password is taken as typed", () => {
    expect(typedAccess(full)).toEqual({
      host: "203.0.113.20",
      port: 22,
      user: "root",
      password: " pass word ",
      keyPath: null,
      keyData: null,
    });
    expect(typedAccess({ ...full, port: "" })?.port).toBe(22);
    for (const missing of [{ host: " " }, { user: "" }, { password: "" }, { port: "0" }, { port: "70000" }]) {
      expect(typedAccess({ ...full, ...missing })).toBeNull();
    }
  });

  it("with a key sends the key file or the pasted key, and never a password typed before", () => {
    expect(typedAccess({ ...full, auth: "key" })).toBeNull();
    const file = { path: "D:\\keys\\relay", text: "" };
    expect(typedAccess({ ...full, auth: "key", sshKey: file })).toMatchObject({
      password: "",
      keyPath: "D:\\keys\\relay",
      keyData: null,
    });
    const pasted = { path: "", text: "pasted key" };
    expect(typedAccess({ ...full, auth: "key", sshKey: pasted })).toMatchObject({
      password: "",
      keyPath: null,
      keyData: "pasted key",
    });
    // Back to the password: the key stays in the window.
    expect(typedAccess({ ...full, sshKey: pasted })).toMatchObject({ keyPath: null, keyData: null });
  });

  it("reads a port or refuses it", () => {
    expect(typedPort("", 443)).toBe(443);
    expect(typedPort("8443", 443)).toBe(8443);
    expect(typedPort("65536", 443)).toBeNull();
  });
});
