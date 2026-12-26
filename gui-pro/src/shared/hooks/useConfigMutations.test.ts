import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../i18n";
import type { ConfigSummary } from "./useConfigList";
import { useConfigMutations } from "./useConfigMutations";

const CONFIG = {
  id: "one",
  path: "C:\\data\\one.toml",
  name: "one",
} as unknown as ConfigSummary;

/** The hook with a confirm dialog the test answers when it likes. */
function setup() {
  let answer: (ok: boolean) => void = () => {};
  const confirm = vi.fn(() => new Promise<boolean>((resolve) => { answer = resolve; }));
  const fixed = {
    status: "connected" as const,
    activeConfigPath: CONFIG.path,
    reload: vi.fn(),
    refresh: vi.fn(),
    reloadAndReveal: vi.fn(),
    confirm,
    pushSnack: vi.fn(),
    t: i18n.t,
  };
  const atOpening = {
    ...fixed,
    isSwitching: false,
    isLiveActive: () => false,
    onDisconnect: vi.fn(),
  };
  const hook = renderHook((props: typeof atOpening) => useConfigMutations(props), {
    initialProps: atOpening,
  });
  return { hook, atOpening, answer: (ok: boolean) => answer(ok) };
}

const deleted = () => vi.mocked(invoke).mock.calls.filter(([command]) => command === "delete_config");

describe("useConfigMutations: a delete looks at the tunnel after the answer", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(invoke).mockResolvedValue(undefined);
  });

  it("disconnects first when the tunnel came up while the dialog was open", async () => {
    const { hook, atOpening, answer } = setup();
    let done: Promise<void> = Promise.resolve();
    act(() => {
      done = hook.result.current.handleDelete(CONFIG);
    });

    const onDisconnect = vi.fn(async () => {
      expect(deleted()).toHaveLength(0);
    });
    hook.rerender({ ...atOpening, isLiveActive: () => true, onDisconnect });
    await act(async () => {
      answer(true);
      await done;
    });

    expect(onDisconnect).toHaveBeenCalledTimes(1);
    expect(atOpening.onDisconnect).not.toHaveBeenCalled();
    expect(deleted()).toHaveLength(1);
  });

  it("deletes nothing when a switch began while the dialog was open", async () => {
    const { hook, atOpening, answer } = setup();
    let done: Promise<void> = Promise.resolve();
    act(() => {
      done = hook.result.current.handleDelete(CONFIG);
    });

    hook.rerender({ ...atOpening, isSwitching: true });
    await act(async () => {
      answer(true);
      await done;
    });

    expect(deleted()).toHaveLength(0);
    expect(atOpening.onDisconnect).not.toHaveBeenCalled();
  });
});
