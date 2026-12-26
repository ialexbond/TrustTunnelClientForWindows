import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, waitFor, act } from "@testing-library/react";
import { useSessionOverrides } from "./useSessionOverrides";
import { activityLogSpy, installActivityLogSpy } from "../../test/fixtures";
import { captureListeners } from "../../test/fixtures/events";
import type { VpnStatus } from "../types";

const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("./useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

const EMPTY = {
  killswitchForced: false,
  lanSession: null,
  http2Session: false,
  http2Reason: "none",
  protocolInUse: null,
};

interface HookProps {
  configId: string;
  enabled: boolean;
  status: VpnStatus;
}

function mount(initial: HookProps) {
  return renderHook((p: HookProps) => useSessionOverrides(p.configId, p.enabled, p.status), {
    initialProps: initial,
  });
}

describe("useSessionOverrides", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    installActivityLogSpy();
  });

  it("does not ask while disabled", () => {
    const { result } = mount({ configId: "a", enabled: false, status: "connected" });
    expect(invokeMock).not.toHaveBeenCalled();
    expect(result.current).toEqual(EMPTY);
  });

  it("asks once with the id for a live status and returns the answer", async () => {
    invokeMock.mockResolvedValue({ killswitchForced: true, lanSession: false, http2Session: true });
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() =>
      expect(result.current).toEqual({
        killswitchForced: true,
        lanSession: false,
        http2Session: true,
        http2Reason: "none",
        protocolInUse: null,
      }),
    );
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith("get_session_overrides", { id: "a" });
  });

  it("refetches on a status change and returns the empty value for a non-live status without a call", async () => {
    invokeMock.mockResolvedValue({ killswitchForced: true, lanSession: null });
    const { result, rerender } = mount({ configId: "a", enabled: true, status: "connecting" });
    await waitFor(() => expect(result.current.killswitchForced).toBe(true));
    rerender({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
    rerender({ configId: "a", enabled: true, status: "disconnected" });
    await waitFor(() => expect(result.current).toEqual(EMPTY));
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("shows nothing for a rejected call, and logs nothing", async () => {
    invokeMock.mockRejectedValue(new Error("boom"));
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    expect(result.current).toEqual(EMPTY);
    expect(activityLogSpy).not.toHaveBeenCalled();
  });

  it.each([
    ["a string field", { killswitchForced: "yes", lanSession: null }],
    ["a numeric lanSession", { killswitchForced: true, lanSession: 1 }],
    ["a missing field", { killswitchForced: true }],
    ["null", null],
    ["a bare boolean", true],
    ["a string http2Session", { killswitchForced: true, lanSession: null, http2Session: "yes" }],
    ["a null http2Session", { killswitchForced: true, lanSession: null, http2Session: null }],
  ])("shows nothing for a malformed answer (%s)", async (_name, payload) => {
    invokeMock.mockResolvedValue(payload);
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    await act(async () => {});
    expect(result.current).toEqual(EMPTY);
  });

  it("reads the HTTP/2 pin as a boolean and defaults it to false when the answer omits it", async () => {
    invokeMock.mockResolvedValue({ killswitchForced: false, lanSession: null });
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    await act(async () => {});
    expect(result.current.http2Session).toBe(false);
  });

  it("returns the HTTP/2 pin for the live server and drops it when the session ends", async () => {
    invokeMock.mockResolvedValue({ killswitchForced: false, lanSession: null, http2Session: true });
    const { result, rerender } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(result.current.http2Session).toBe(true));
    rerender({ configId: "a", enabled: true, status: "disconnected" });
    await waitFor(() => expect(result.current.http2Session).toBe(false));
  });

  it("keeps the reason for HTTP/2 and the protocol in use the Rust view sends", async () => {
    invokeMock.mockResolvedValue({
      killswitchForced: false,
      lanSession: null,
      http2Session: true,
      http2Reason: "fallback",
      protocolInUse: "http2",
    });
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(result.current.http2Reason).toBe("fallback"));
    expect(result.current.protocolInUse).toBe("http2");
  });

  it.each([["fallback"], ["core-recovery"], ["none"]])(
    "reads the %s reason as sent",
    async (reason) => {
      invokeMock.mockResolvedValue({
        killswitchForced: false,
        lanSession: null,
        http2Session: false,
        http2Reason: reason,
        protocolInUse: "http3",
      });
      const { result } = mount({ configId: "a", enabled: true, status: "connected" });
      await waitFor(() => expect(result.current.protocolInUse).toBe("http3"));
      expect(result.current.http2Reason).toBe(reason);
    },
  );

  it.each([["http2"], ["http3"], ["auto"]])("reads the %s protocol in use as sent", async (protocol) => {
    invokeMock.mockResolvedValue({
      killswitchForced: false,
      lanSession: null,
      protocolInUse: protocol,
    });
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(result.current.protocolInUse).toBe(protocol));
  });

  it("reads an answer without the new fields as no reason and no protocol", async () => {
    invokeMock.mockResolvedValue({ killswitchForced: true, lanSession: null, http2Session: true });
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(result.current.killswitchForced).toBe(true));
    expect(result.current.http2Reason).toBe("none");
    expect(result.current.protocolInUse).toBeNull();
  });

  it("reads an unknown reason as none and keeps the card data it can trust", async () => {
    invokeMock.mockResolvedValue({
      killswitchForced: true,
      lanSession: null,
      http2Session: true,
      http2Reason: "mystery",
      protocolInUse: "http3",
    });
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(result.current.killswitchForced).toBe(true));
    expect(result.current.http2Reason).toBe("none");
    expect(result.current.http2Session).toBe(true);
    expect(result.current.protocolInUse).toBe("http3");
  });

  it.each([[42], [true], [{}], ["quic"], ["HTTP2"], [""]])(
    "reads the protocol %j that is not one of the three as null",
    async (protocol) => {
      invokeMock.mockResolvedValue({
        killswitchForced: true,
        lanSession: null,
        http2Session: false,
        http2Reason: "none",
        protocolInUse: protocol,
      });
      const { result } = mount({ configId: "a", enabled: true, status: "connected" });
      await waitFor(() => expect(result.current.killswitchForced).toBe(true));
      expect(result.current.protocolInUse).toBeNull();
    },
  );

  it("reads a non-string reason as none", async () => {
    invokeMock.mockResolvedValue({
      killswitchForced: true,
      lanSession: null,
      http2Session: true,
      http2Reason: 7,
    });
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(result.current.killswitchForced).toBe(true));
    expect(result.current.http2Reason).toBe("none");
  });

  // Owner UAT 2026-10-28: the core recovered by itself over HTTP/2 while the status stayed
  // «connected», and the card kept the HTTP/3 answer it read at connect.
  it("reads the view again when the backend says the session changed within one status", async () => {
    const events = captureListeners();
    invokeMock.mockResolvedValueOnce({ ...EMPTY, protocolInUse: "http3" });
    invokeMock.mockResolvedValueOnce({
      ...EMPTY,
      http2Reason: "core-recovery",
      protocolInUse: "http2",
    });
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(result.current.protocolInUse).toBe("http3"));
    await waitFor(() => expect(events.count("session-overrides-changed")).toBe(1));
    await act(async () => {
      events.emitEvent("session-overrides-changed");
    });
    await waitFor(() => expect(result.current.http2Reason).toBe("core-recovery"));
    expect(result.current.protocolInUse).toBe("http2");
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("keeps the newest answer when an earlier read lands after it", async () => {
    const events = captureListeners();
    let resolveFirst: (v: unknown) => void = () => {};
    invokeMock.mockImplementationOnce(() => new Promise((r) => (resolveFirst = r)));
    invokeMock.mockResolvedValueOnce({ ...EMPTY, http2Reason: "core-recovery", protocolInUse: "http2" });
    const { result } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(events.count("session-overrides-changed")).toBe(1));
    await act(async () => {
      events.emitEvent("session-overrides-changed");
    });
    await waitFor(() => expect(result.current.http2Reason).toBe("core-recovery"));
    await act(async () => {
      resolveFirst({ ...EMPTY, protocolInUse: "http3" });
    });
    expect(result.current.protocolInUse).toBe("http2");
  });

  it("stops listening when the session ends", async () => {
    const events = captureListeners();
    invokeMock.mockResolvedValue({ ...EMPTY, protocolInUse: "http3" });
    const { rerender } = mount({ configId: "a", enabled: true, status: "connected" });
    await waitFor(() => expect(events.count("session-overrides-changed")).toBe(1));
    rerender({ configId: "a", enabled: true, status: "disconnected" });
    await waitFor(() => expect(events.count("session-overrides-changed")).toBe(0));
    await act(async () => {
      events.emitEvent("session-overrides-changed");
    });
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it("ignores an answer that arrives after the config changed", async () => {
    let resolveFirst: (v: unknown) => void = () => {};
    invokeMock.mockImplementationOnce(() => new Promise((r) => (resolveFirst = r)));
    invokeMock.mockResolvedValueOnce({ killswitchForced: false, lanSession: true, http2Session: false });
    const { result, rerender } = mount({ configId: "a", enabled: true, status: "connected" });
    rerender({ configId: "b", enabled: true, status: "connected" });
    const second = { ...EMPTY, lanSession: true };
    await waitFor(() => expect(result.current).toEqual(second));
    await act(async () => {
      resolveFirst({ killswitchForced: true, lanSession: null, http2Session: true });
    });
    expect(result.current).toEqual(second);
  });
});
