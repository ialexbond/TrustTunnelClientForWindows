import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import type { VpnStatus } from "../types";
import { __resetAdguardWaitForTests, setAdguardWait, useAdguardWait } from "./useAdguardWait";

const { listenMock } = vi.hoisted(() => ({ listenMock: vi.fn() }));

vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock, emit: vi.fn() }));

let handler: ((event: { payload: unknown }) => void) | undefined;
const unlistenMock = vi.fn();
const fire = (payload: unknown) => act(async () => handler?.({ payload }));

describe("useAdguardWait", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    __resetAdguardWaitForTests();
    listenMock.mockImplementation(async (_name: string, on: typeof handler) => {
      handler = on;
      return unlistenMock;
    });
  });

  it("follows the backend's wait between two cores", async () => {
    const { result } = renderHook(() => useAdguardWait("connecting"));
    await act(async () => {});
    expect(listenMock).toHaveBeenCalledWith("vpn-adguard-wait", expect.any(Function));
    expect(result.current).toBe(false);

    await fire({ active: true });
    expect(result.current).toBe(true);
    await fire({ active: false });
    expect(result.current).toBe(false);
  });

  it("follows the wait of this window on every panel with one listener", async () => {
    const card = renderHook(() => useAdguardWait("connecting"));
    const panel = renderHook(() => useAdguardWait("connecting"));
    act(() => setAdguardWait(true));
    expect([card.result.current, panel.result.current]).toEqual([true, true]);
    expect(listenMock).toHaveBeenCalledTimes(1);
  });

  it("says nothing about a connect that is not in progress", () => {
    const { result, rerender } = renderHook(({ status }) => useAdguardWait(status), {
      initialProps: { status: "connecting" as VpnStatus },
    });
    act(() => setAdguardWait(true));
    for (const status of ["connected", "disconnecting", "disconnected", "error", "reconnecting"] as const) {
      rerender({ status });
      expect(result.current).toBe(false);
    }
  });

  it("ignores a payload that is not an explicit active flag", async () => {
    const { result } = renderHook(() => useAdguardWait("connecting"));
    await act(async () => {});
    await fire({ active: "yes" });
    await fire(null);
    expect(result.current).toBe(false);
  });

  it("releases its listener with the last panel", async () => {
    const { unmount } = renderHook(() => useAdguardWait("connecting"));
    await act(async () => {});
    unmount();
    await act(async () => {});
    expect(unlistenMock).toHaveBeenCalledTimes(1);
  });
});
