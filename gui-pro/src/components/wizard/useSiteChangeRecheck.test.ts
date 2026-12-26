import { describe, it, expect, beforeEach, afterEach, vi, type Mock } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { useSiteChangeRecheck } from "./useSiteChangeRecheck";

const mockInvoke = vi.mocked(invoke) as unknown as Mock;

const AUTH = {
  password: "pw",
  keyPath: undefined,
  keyData: undefined,
  authMethod: "password" as const,
};

function setup(enabled = true) {
  return renderHook(
    (props: { enabled: boolean }) =>
      useSiteChangeRecheck({
        enabled: props.enabled,
        host: "203.0.113.4",
        port: 22,
        user: "root",
        authArgs: AUTH,
      }),
    { initialProps: { enabled } },
  );
}

async function tick(ms: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

function statuses(...list: Array<string | "fail">) {
  const queue = [...list];
  mockInvoke.mockImplementation(async () => {
    const next = queue.length > 1 ? queue.shift()! : queue[0];
    if (next === "fail") throw new Error("SSH_TIMEOUT");
    return { status: next, domain: null, managedByUs: false };
  });
}

describe("useSiteChangeRecheck", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockInvoke.mockReset();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("reads nothing while disabled", async () => {
    statuses("pending");
    setup(false);
    await tick(60_000);
    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it("counts seconds, first read at 15 s with the single chosen auth method", async () => {
    statuses("pending");
    const { result } = setup();
    expect(result.current.phase).toBe("waiting");
    expect(result.current.elapsedSeconds).toBe(0);
    await tick(14_000);
    expect(mockInvoke).not.toHaveBeenCalled();
    expect(result.current.elapsedSeconds).toBe(14);
    await tick(1_000);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
    expect(mockInvoke).toHaveBeenCalledWith("camouflage_get_status", {
      host: "203.0.113.4",
      port: 22,
      user: "root",
      ...AUTH,
    });
    expect(result.current.phase).toBe("waiting");
    expect(result.current.elapsedSeconds).toBe(15);
  });

  it("ends in done and stops polling once the server reports a settled state", async () => {
    statuses("pending", "off");
    const { result } = setup();
    await tick(15_000);
    expect(result.current.phase).toBe("waiting");
    await tick(15_000);
    expect(result.current.phase).toBe("done");
    await tick(120_000);
    expect(mockInvoke).toHaveBeenCalledTimes(2);
  });

  it("ends in needs_restore when the server left the change unfinished", async () => {
    statuses("needs_restore");
    const { result } = setup();
    await tick(15_000);
    expect(result.current.phase).toBe("needs_restore");
    await tick(60_000);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
  });

  it("stops after 20 reads (5 minutes) of pending", async () => {
    statuses("pending");
    const { result } = setup();
    await tick(299_000);
    expect(result.current.phase).toBe("waiting");
    expect(mockInvoke).toHaveBeenCalledTimes(19);
    await tick(1_000);
    expect(mockInvoke).toHaveBeenCalledTimes(20);
    expect(result.current.phase).toBe("stopped");
    await tick(120_000);
    expect(mockInvoke).toHaveBeenCalledTimes(20);
  });

  it("counts a failed read as an attempt and keeps waiting", async () => {
    statuses("fail", "off");
    const { result } = setup();
    await tick(15_000);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
    expect(result.current.phase).toBe("waiting");
    await tick(15_000);
    expect(result.current.phase).toBe("done");
  });

  it("checkNow reads at once and opens a new window after the loop stopped", async () => {
    statuses("pending");
    const { result } = setup();
    await tick(300_000);
    expect(result.current.phase).toBe("stopped");
    mockInvoke.mockClear();
    await act(async () => {
      result.current.checkNow();
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(mockInvoke).toHaveBeenCalledTimes(1);
    expect(result.current.phase).toBe("waiting");
    expect(result.current.elapsedSeconds).toBe(0);
    await tick(15_000);
    expect(mockInvoke).toHaveBeenCalledTimes(2);
  });

  it("checkNow from needs_restore re-reads and can end in done", async () => {
    statuses("needs_restore", "off");
    const { result } = setup();
    await tick(15_000);
    expect(result.current.phase).toBe("needs_restore");
    await act(async () => {
      result.current.checkNow();
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current.phase).toBe("done");
  });

  it("clears its timers and ignores a late answer after unmount", async () => {
    let release: (v: unknown) => void = () => {};
    mockInvoke.mockImplementation(() => new Promise((r) => { release = r; }));
    const { result, unmount } = setup();
    await tick(15_000);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
    unmount();
    await act(async () => {
      release({ status: "off" });
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(mockInvoke).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
    expect(result.current.phase).toBe("waiting");
  });
});
