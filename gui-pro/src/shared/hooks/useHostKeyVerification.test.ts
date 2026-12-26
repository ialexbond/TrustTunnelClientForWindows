import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { useHostKeyVerification } from "./useHostKeyVerification";
import { captureListeners } from "../../test/fixtures/events";

// `listen` and `invoke` are globally mocked in src/test/tauri-mock.ts. captureListeners points
// `listen` at an in-memory registry so the tests can fire the `ssh-host-key-verify` event.

const EVENT = "ssh-host-key-verify";
const EXPIRED = "ssh-host-key-verify-expired";

const confirmCalls = () =>
  vi.mocked(invoke).mock.calls.filter((c) => c[0] === "confirm_host_key");

describe("useHostKeyVerification (H1: the answer is bound to its question)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(invoke).mockResolvedValue(undefined);
  });

  it("sends the host and fingerprint of the dialog the user saw with the answer", async () => {
    const events = captureListeners();
    const { result } = renderHook(() => useHostKeyVerification());

    await act(async () => {
      events.emitEvent(EVENT, { host: "h", fingerprint: "SHA256:x" });
    });
    expect(result.current.pending).toEqual({ host: "h", fingerprint: "SHA256:x" });

    await act(async () => {
      await result.current.respond(true);
    });

    expect(confirmCalls()).toEqual([
      ["confirm_host_key", { accepted: true, host: "h", fingerprint: "SHA256:x" }],
    ]);
    expect(result.current.pending).toBeNull();
  });

  it("sends a decline with the same binding", async () => {
    const events = captureListeners();
    const { result } = renderHook(() => useHostKeyVerification());
    await act(async () => {
      events.emitEvent(EVENT, { host: "h", fingerprint: "SHA256:x" });
    });

    await act(async () => {
      await result.current.respond(false);
    });

    expect(confirmCalls()).toEqual([
      ["confirm_host_key", { accepted: false, host: "h", fingerprint: "SHA256:x" }],
    ]);
  });

  it("invokes nothing when no dialog is pending", async () => {
    captureListeners();
    const { result } = renderHook(() => useHostKeyVerification());

    await act(async () => {
      await result.current.respond(true);
    });

    expect(confirmCalls()).toHaveLength(0);
    expect(result.current.pending).toBeNull();
  });

  it("answers the newest question when a second one replaced the first", async () => {
    const events = captureListeners();
    const { result } = renderHook(() => useHostKeyVerification());
    await act(async () => {
      events.emitEvent(EVENT, { host: "a", fingerprint: "SHA256:1" });
      events.emitEvent(EVENT, { host: "b", fingerprint: "SHA256:2" });
    });

    await act(async () => {
      await result.current.respond(true);
    });

    expect(confirmCalls()).toEqual([
      ["confirm_host_key", { accepted: true, host: "b", fingerprint: "SHA256:2" }],
    ]);
  });

  it("closes the dialog when its question expired, and a later click answers nothing", async () => {
    const events = captureListeners();
    const { result } = renderHook(() => useHostKeyVerification());
    await act(async () => {
      events.emitEvent(EVENT, { host: "h", fingerprint: "SHA256:x" });
    });

    await act(async () => {
      events.emitEvent(EXPIRED, { host: "h", fingerprint: "SHA256:x" });
    });
    expect(result.current.pending).toBeNull();

    await act(async () => {
      await result.current.respond(true);
    });
    expect(confirmCalls()).toHaveLength(0);
  });

  it.each([
    ["another server", { host: "other", fingerprint: "SHA256:x" }],
    ["another key of the same server", { host: "h", fingerprint: "SHA256:other" }],
  ])("keeps the dialog when the question of %s expired", async (_name, expired) => {
    const events = captureListeners();
    const { result } = renderHook(() => useHostKeyVerification());
    await act(async () => {
      events.emitEvent(EVENT, { host: "h", fingerprint: "SHA256:x" });
      events.emitEvent(EXPIRED, expired);
    });

    expect(result.current.pending).toEqual({ host: "h", fingerprint: "SHA256:x" });
  });

  it("keeps a question that arrives while the previous answer is in flight", async () => {
    const events = captureListeners();
    let release: () => void = () => {};
    vi.mocked(invoke).mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          release = resolve;
        }),
    );
    const { result } = renderHook(() => useHostKeyVerification());
    await act(async () => {
      events.emitEvent(EVENT, { host: "a", fingerprint: "SHA256:1" });
    });

    let answer: Promise<void> = Promise.resolve();
    await act(async () => {
      answer = result.current.respond(true);
    });
    await act(async () => {
      events.emitEvent(EVENT, { host: "b", fingerprint: "SHA256:2" });
    });
    await act(async () => {
      release();
      await answer;
    });

    expect(result.current.pending).toEqual({ host: "b", fingerprint: "SHA256:2" });
  });
});
