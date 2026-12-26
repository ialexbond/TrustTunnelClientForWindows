import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import type { VpnStatus } from "../types";
import {
  useVpnHeld,
  heldView,
  parseVpnHeldPayload,
  __resetVpnHeldStoreForTests,
} from "./useVpnHeld";

const { listenMock, invokeMock } = vi.hoisted(() => ({
  listenMock: vi.fn(),
  invokeMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock, emit: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));

let handlers: Array<(event: { payload: unknown }) => void> = [];
const unlistenMock = vi.fn();

async function fire(payload: unknown) {
  await act(async () => {
    for (const handler of handlers) handler({ payload });
  });
}

function snapshot(value: unknown) {
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === "check_vpn_status_full") return value;
    return undefined;
  });
}

describe("useVpnHeld", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    handlers = [];
    __resetVpnHeldStoreForTests();
    listenMock.mockImplementation(
      async (_name: string, handler: (event: { payload: unknown }) => void) => {
        handlers.push(handler);
        return unlistenMock;
      },
    );
    snapshot({ status: "disconnected", error: null });
  });

  it("listens on vpn-held and follows the flag", async () => {
    const { result } = renderHook(() => useVpnHeld());
    await act(async () => {});
    expect(listenMock).toHaveBeenCalledWith("vpn-held", expect.any(Function));
    expect(result.current.held).toBe(false);

    await fire({ held: true });
    expect(result.current.held).toBe(true);

    await fire({ held: false });
    expect(result.current.held).toBe(false);
  });

  it("reads held from the status snapshot on mount", async () => {
    snapshot({ status: "reconnecting", error: null, held: true });
    const { result } = renderHook(() => useVpnHeld());
    await act(async () => {});
    expect(result.current.held).toBe(true);
  });

  it("reads a snapshot without held as not held", async () => {
    snapshot({ status: "reconnecting", error: null });
    const { result } = renderHook(() => useVpnHeld());
    await act(async () => {});
    expect(result.current.held).toBe(false);
  });

  it("keeps a live event that arrived before a late snapshot", async () => {
    let release: (value: unknown) => void = () => {};
    invokeMock.mockImplementation(
      (cmd: string) =>
        new Promise((resolve) => {
          if (cmd === "check_vpn_status_full") release = resolve;
          else resolve(undefined);
        }),
    );
    const { result } = renderHook(() => useVpnHeld());
    await act(async () => {});

    await fire({ held: false });
    await act(async () => {
      release({ status: "reconnecting", error: null, held: true });
    });
    expect(result.current.held).toBe(false);
  });

  it.each([[undefined], ["x"], [{ held: "yes" }], [null], [{}], [{ held: 1 }]])(
    "reads the malformed payload %j as not held without throwing",
    async (payload) => {
      const { result } = renderHook(() => useVpnHeld());
      await act(async () => {});
      await fire({ held: true });
      expect(result.current.held).toBe(true);
      await fire(payload);
      expect(result.current.held).toBe(false);
    },
  );

  it("survives a failing snapshot request", async () => {
    invokeMock.mockRejectedValue(new Error("boom"));
    const { result } = renderHook(() => useVpnHeld());
    await act(async () => {});
    expect(result.current.held).toBe(false);
  });

  it("shares one listener and one snapshot request between consumers", async () => {
    const a = renderHook(() => useVpnHeld());
    const b = renderHook(() => useVpnHeld());
    await act(async () => {});
    expect(listenMock).toHaveBeenCalledTimes(1);
    expect(
      invokeMock.mock.calls.filter(([cmd]) => cmd === "check_vpn_status_full"),
    ).toHaveLength(1);

    await fire({ held: true });
    expect(a.result.current.held).toBe(true);
    expect(b.result.current.held).toBe(true);

    a.unmount();
    await act(async () => {});
    expect(unlistenMock).not.toHaveBeenCalled();
    b.unmount();
    await act(async () => {});
    expect(unlistenMock).toHaveBeenCalledTimes(1);
  });
});

describe("parseVpnHeldPayload", () => {
  it("is true only for an explicit boolean true", () => {
    expect(parseVpnHeldPayload({ held: true })).toBe(true);
    expect(parseVpnHeldPayload({ held: false })).toBe(false);
    expect(parseVpnHeldPayload(undefined)).toBe(false);
    expect(parseVpnHeldPayload("x")).toBe(false);
    expect(parseVpnHeldPayload({ held: "yes" })).toBe(false);
  });
});

describe("heldView", () => {
  it.each<[boolean, VpnStatus, boolean]>([
    [true, "reconnecting", true],
    [true, "recovering", true],
    [true, "connected", false],
    [true, "connecting", false],
    [true, "disconnected", false],
    [true, "error", false],
    [false, "reconnecting", false],
  ])("heldView(%s, %s) is %s", (held, status, expected) => {
    expect(heldView(held, status)).toBe(expected);
  });
});
