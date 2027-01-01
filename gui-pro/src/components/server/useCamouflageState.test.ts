import { describe, it, expect, beforeEach, afterEach, vi, type Mock } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import i18n from "../../shared/i18n";
import {
  useCamouflageState,
  type CamouflageSshParams,
  type CamouflageStatus,
  type CamouflageStatusKind,
} from "./useCamouflageState";

// D-29: the hook logs through the error boundary; nothing here reads the log.
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: vi.fn() }),
}));

// Every confirm resolves `true` so the confirm-gated actions run.
const mockConfirm = vi.fn().mockResolvedValue(true);
vi.mock("../../shared/ui/useConfirm", () => ({
  useConfirm: () => mockConfirm,
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));

const mockInvoke = vi.mocked(invoke) as unknown as Mock;
const mockListen = vi.mocked(listen) as unknown as Mock;

const SSH: CamouflageSshParams = {
  host: "203.0.113.10",
  port: 22,
  user: "admin",
  password: "test-camouflage-pass",
};

const pushSuccess = vi.fn();

let emit: (payload: { step: string; status: string }) => void = () => {};

function statusOf(kind: CamouflageStatusKind): CamouflageStatus {
  return { status: kind, domain: "vpn.example.org", managedByUs: kind !== "manual" };
}

const callsOf = (cmd: string) => mockInvoke.mock.calls.filter(([c]) => c === cmd).length;

/** Answers camouflage_get_status with `kind`, leaves every action pending until the test settles it. */
function serverWith(kind: CamouflageStatusKind | (() => CamouflageStatusKind)) {
  const settle: { resolve: (s: CamouflageStatus) => void; reject: (e: unknown) => void } = {
    resolve: () => {},
    reject: () => {},
  };
  mockInvoke.mockImplementation(async (cmd: string) => {
    if (cmd === "camouflage_get_status") return statusOf(typeof kind === "function" ? kind() : kind);
    if (cmd === "camouflage_inspect_site") return { fileCount: 3, totalBytes: 100, previewSrcdoc: "<p></p>" };
    if (cmd === "camouflage_cancel") return undefined;
    return new Promise<CamouflageStatus>((resolve, reject) => {
      settle.resolve = resolve;
      settle.reject = reject;
    });
  });
  return settle;
}

function mount(active = true) {
  return renderHook(({ on }) => useCamouflageState(SSH, pushSuccess, on), { initialProps: { on: active } });
}

async function settled() {
  await act(async () => {});
}

/** Starts an action and waits until the hook reports it as running. */
async function start(result: { current: ReturnType<typeof useCamouflageState> }, action: () => Promise<void>) {
  await act(async () => {
    void action();
    await Promise.resolve();
    await Promise.resolve();
  });
  await vi.waitFor(() => expect(result.current.busy).toBe(true));
  await vi.waitFor(() => expect(mockListen).toHaveBeenCalled());
}

function send(step: string, status: string) {
  act(() => emit({ step, status }));
}

beforeEach(() => {
  vi.clearAllMocks();
  mockConfirm.mockResolvedValue(true);
  mockListen.mockImplementation(async (_name: string, cb: (e: { payload: unknown }) => void) => {
    emit = (payload) => cb({ payload });
    return () => {};
  });
  void i18n.changeLanguage("ru");
});

afterEach(() => {
  vi.useRealTimers();
});

describe("useCamouflageState: steps with statuses", () => {
  it("lists every enable step with its status and label, without a step time", async () => {
    serverWith("off");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("off"));
    expect(result.current.steps).toEqual([]);
    expect(result.current).not.toHaveProperty("runningSince");

    await start(result, result.current.enable);
    send("preflight", "running");
    send("preflight", "done");
    send("install_web_server", "running");

    expect(result.current.steps).toEqual([
      { key: "preflight", label: "Проверяем сервер", status: "done" },
      { key: "install_web_server", label: "Ставим веб-сервер", status: "running" },
      { key: "prepare_page", label: "Готовим страницу", status: "pending" },
      { key: "connect_site", label: "Подключаем сайт", status: "pending" },
      { key: "restart", label: "Перезапускаем сервер", status: "pending" },
      { key: "verify_site", label: "Проверяем, что сайт открывается", status: "pending" },
      {
        key: "verify_vpn",
        label: "Проверяем, что VPN принимает подключения (ваше подключение не затрагивается)",
        status: "pending",
      },
    ]);
  });

  it("marks a failed step as failed and forgets the steps when the run ends", async () => {
    const server = serverWith("off");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("off"));

    await start(result, result.current.enable);
    send("install_web_server", "running");
    send("install_web_server", "failed");
    expect(result.current.steps.find((s) => s.key === "install_web_server")?.status).toBe("failed");
    expect(result.current).not.toHaveProperty("runningSince");

    await act(async () => server.reject("CAMOUFLAGE_INSTALL_FAILED|restored"));
    expect(result.current.busy).toBe(false);
    expect(result.current.steps).toEqual([]);
  });

  it("shows the verify_vpn events of a switch-off on the restart row", async () => {
    serverWith("on_builtin");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("on_builtin"));

    await start(result, result.current.disable);
    expect(result.current.steps.map((s) => s.key)).toEqual(["restore_settings", "restart", "remove_page"]);
    send("restore_settings", "done");
    send("verify_vpn", "running");

    expect(result.current.steps.map((s) => s.status)).toEqual(["done", "running", "pending"]);
  });
});

describe("useCamouflageState: confirmations", () => {
  it("switches the site on without asking anything", async () => {
    serverWith("off");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("off"));

    await start(result, result.current.enable);

    expect(mockConfirm.mock.calls.length).toBe(0);
    expect(callsOf("camouflage_enable")).toBe(1);
  });

  it("runs one switch-on when enable fires twice at once", async () => {
    serverWith("off");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("off"));

    await act(async () => {
      void result.current.enable();
      void result.current.enable();
      await Promise.resolve();
      await Promise.resolve();
    });
    await vi.waitFor(() => expect(result.current.busy).toBe(true));

    expect(mockConfirm.mock.calls.length).toBe(0);
    expect(callsOf("camouflage_enable")).toBe(1);
  });

  it("does not switch on while the card is locked", async () => {
    serverWith("needs_restore");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("needs_restore"));

    await act(async () => {
      await result.current.enable();
    });

    expect(callsOf("camouflage_enable")).toBe(0);
  });

  // Each of these warns about a real consequence, so it still asks; the dialog's own «Отмена»
  // shows because no cancel word is passed.
  it.each([
    ["disable", "on_builtin", "camouflage_disable"],
    ["replaceManual", "manual", "camouflage_replace_manual"],
    ["restoreBuiltin", "on_custom", "camouflage_restore_builtin"],
    ["retryRestore", "needs_restore", "camouflage_retry_restore"],
  ] as const)("%s asks with the default cancel wording and changes nothing when declined", async (action, kind, cmd) => {
    serverWith(kind);
    mockConfirm.mockResolvedValue(false);
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe(kind));

    await act(async () => {
      await result.current[action]();
    });

    expect(mockConfirm).toHaveBeenCalledTimes(1);
    const options = mockConfirm.mock.calls[0][0] as Record<string, unknown>;
    expect(options.title).toEqual(expect.any(String));
    expect(options).not.toHaveProperty("cancelText");
    expect(callsOf(cmd)).toBe(0);
  });

  // G-39-30: both remove something the user set up (the camouflage, or their own site), so they
  // ask the strong way; the other two keep the warning look.
  it.each([
    ["disable", "on_builtin", "danger"],
    ["restoreBuiltin", "on_custom", "danger"],
    ["replaceManual", "manual", "warning"],
    ["retryRestore", "needs_restore", "warning"],
  ] as const)("%s (%s) asks with the %s variant", async (action, kind, variant) => {
    serverWith(kind);
    mockConfirm.mockResolvedValue(false);
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe(kind));

    await act(async () => {
      await result.current[action]();
    });

    expect(mockConfirm).toHaveBeenCalledTimes(1);
    expect(mockConfirm.mock.calls[0][0]).toEqual(expect.objectContaining({ variant }));
  });
});

describe("useCamouflageState: WEB of the Telegram proxy (phase 47)", () => {
  function withProxy(proxyWeb: "on" | "off" | "unknown") {
    const onChanged = vi.fn();
    const hook = renderHook(() => useCamouflageState(SSH, pushSuccess, true, { proxyWeb, onChanged }));
    return { ...hook, onChanged };
  }

  it.each([
    ["on", " WEB в прокси для Telegram перестанет работать."],
    ["unknown", " Если в прокси для Telegram включён WEB, он перестанет работать."],
    ["off", ""],
  ] as const)("switching the website off names what WEB loses unless it is off (%s)", async (known, said) => {
    serverWith("on_builtin");
    mockConfirm.mockResolvedValue(false);
    const { result } = withProxy(known);
    await vi.waitFor(() => expect(result.current.status?.status).toBe("on_builtin"));
    await act(async () => {
      await result.current.disable();
    });
    const { message } = mockConfirm.mock.calls[0][0] as { message: string };
    expect(message).toBe(`${i18n.t("server.service.camouflage.dialogs.disable.message")}${said}`);
  });

  it.each(["resolve", "reject"] as const)("the proxy is read again after every change (%s)", async (end) => {
    const server = serverWith("off");
    const { result, onChanged } = withProxy("off");
    await vi.waitFor(() => expect(result.current.status?.status).toBe("off"));
    await start(result, result.current.enable);
    expect(onChanged).not.toHaveBeenCalled();
    await act(async () => {
      if (end === "resolve") server.resolve(statusOf("on_builtin"));
      else server.reject("CAMOUFLAGE_CHECK_FAILED|restored");
    });
    await vi.waitFor(() => expect(result.current.busy).toBe(false));
    expect(onChanged).toHaveBeenCalledTimes(1);
  });

  it("a change from another card is read without a word", async () => {
    let kind: CamouflageStatusKind = "off";
    serverWith(() => kind);
    const { result } = withProxy("off");
    await vi.waitFor(() => expect(result.current.status?.status).toBe("off"));
    kind = "on_builtin";
    await act(async () => {
      const reading = result.current.reload();
      expect(result.current.loading).toBe(false);
      await reading;
    });
    expect(result.current.status?.status).toBe("on_builtin");
    expect(pushSuccess).not.toHaveBeenCalled();
  });
});

describe("useCamouflageState: cancellable", () => {
  it("is true for an enable until the restart step is reported, then false", async () => {
    serverWith("off");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("off"));

    await start(result, result.current.enable);
    expect(result.current.cancellable).toBe(true);
    for (const step of ["preflight", "install_web_server", "prepare_page", "connect_site"]) {
      send(step, "running");
      expect(result.current.cancellable).toBe(true);
      send(step, "done");
    }
    send("restart", "running");
    expect(result.current.cancellable).toBe(false);
    send("restart", "done");
    send("verify_site", "running");
    expect(result.current.cancellable).toBe(false);
  });

  it("is true for a replacement while the manual copy and the early steps run", async () => {
    serverWith("manual");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("manual"));

    await start(result, result.current.replaceManual);
    send("save_manual", "running");
    expect(result.current.cancellable).toBe(true);
    send("save_manual", "done");
    send("restart", "running");
    expect(result.current.cancellable).toBe(false);
  });

  it("is false for a switch-off, even before any step is reported", async () => {
    serverWith("on_builtin");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("on_builtin"));

    await start(result, result.current.disable);
    expect(result.current.cancellable).toBe(false);
    send("restore_settings", "running");
    expect(result.current.cancellable).toBe(false);
  });

  it("is false for the way back to the built-in page and for the retry of an unfinished change", async () => {
    serverWith("on_custom");
    const custom = mount();
    await vi.waitFor(() => expect(custom.result.current.status?.status).toBe("on_custom"));
    await start(custom.result, custom.result.current.restoreBuiltin);
    expect(custom.result.current.cancellable).toBe(false);
    custom.unmount();

    serverWith("needs_restore");
    const stuck = mount();
    await vi.waitFor(() => expect(stuck.result.current.status?.status).toBe("needs_restore"));
    await start(stuck.result, stuck.result.current.retryRestore);
    expect(stuck.result.current.cancellable).toBe(false);
  });

  it("is false while publishing the user's own site", async () => {
    serverWith("on_builtin");
    vi.mocked(open).mockResolvedValue("C:\\site.zip");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("on_builtin"));
    await act(async () => {
      await result.current.pickAndInspect();
    });
    await vi.waitFor(() => expect(result.current.inspection).not.toBeNull());

    await start(result, result.current.publishCustom);
    expect(result.current.cancellable).toBe(false);
  });

  it("turns false after cancel() and calls camouflage_cancel once", async () => {
    serverWith("off");
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe("off"));

    await start(result, result.current.enable);
    send("install_web_server", "running");
    await act(async () => {
      await result.current.cancel();
      await result.current.cancel();
    });

    expect(result.current.cancelling).toBe(true);
    expect(result.current.cancellable).toBe(false);
    expect(callsOf("camouflage_cancel")).toBe(1);
    expect(mockInvoke).toHaveBeenCalledWith("camouflage_cancel");
  });
});

describe("useCamouflageState: operationLabel", () => {
  it.each([
    ["enable", "off", "Включаем маскировку"],
    ["disable", "on_builtin", "Выключаем маскировку"],
    ["replaceManual", "manual", "Заменяем сайт, настроенный вручную"],
    ["restoreBuiltin", "on_custom", "Возвращаем встроенную страницу"],
    ["retryRestore", "needs_restore", "Возвращаем прежние настройки"],
  ] as const)("names the %s operation through card.applying", async (action, kind, label) => {
    serverWith(kind);
    const { result } = mount();
    await vi.waitFor(() => expect(result.current.status?.status).toBe(kind));
    expect(result.current.operationLabel).toBeNull();

    await start(result, result.current[action]);

    expect(result.current.operationLabel).toBe(label);
  });
});

describe("useCamouflageState: re-check of an unfinished change", () => {
  const INTERVAL = 15_000;

  /** Fake timers that leave the promise machinery alone. */
  function useTimers() {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"] });
  }

  // One interval at a time, each in its own act(): React flushes the state update that re-arms the
  // timer when act() ends, so a single long advance would run only the first timer.
  async function advance(ms: number) {
    for (let left = ms; left > 0; left -= INTERVAL) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(Math.min(left, INTERVAL));
      });
    }
  }

  it("re-reads every 15 s without setting loading, for 20 reads, then stops and says so", async () => {
    useTimers();
    serverWith("pending");
    const seenLoading: boolean[] = [];
    const { result } = renderHook(() => {
      const state = useCamouflageState(SSH, pushSuccess, true);
      seenLoading.push(state.loading);
      return state;
    });
    await settled();
    expect(result.current.status?.status).toBe("pending");
    expect(callsOf("camouflage_get_status")).toBe(1);
    seenLoading.length = 0;

    await advance(INTERVAL - 1);
    expect(callsOf("camouflage_get_status")).toBe(1);
    await advance(1);
    expect(callsOf("camouflage_get_status")).toBe(2);

    await advance(INTERVAL * 18);
    expect(callsOf("camouflage_get_status")).toBe(20);
    expect(result.current.recheckStopped).toBe(false);
    await advance(INTERVAL);
    // 20 re-reads after the first read, then the loop ends.
    expect(callsOf("camouflage_get_status")).toBe(21);
    expect(result.current.recheckStopped).toBe(true);
    await advance(INTERVAL * 4);
    expect(callsOf("camouflage_get_status")).toBe(21);

    expect(seenLoading.every((l) => !l)).toBe(true);
  });

  it("checkNow() re-reads at once, clears the stop and opens a new 5-minute window", async () => {
    useTimers();
    serverWith("pending");
    const { result } = mount();
    await settled();
    await advance(INTERVAL * 20);
    expect(result.current.recheckStopped).toBe(true);
    const before = callsOf("camouflage_get_status");

    await act(async () => {
      await result.current.checkNow();
    });
    expect(callsOf("camouflage_get_status")).toBe(before + 1);
    expect(result.current.recheckStopped).toBe(false);

    await advance(INTERVAL);
    expect(callsOf("camouflage_get_status")).toBe(before + 2);
  });

  it("does not re-read while the tab is hidden and continues when it is shown again", async () => {
    useTimers();
    serverWith("pending");
    const { result, rerender } = mount(true);
    await settled();
    rerender({ on: false });
    await advance(INTERVAL * 6);
    expect(callsOf("camouflage_get_status")).toBe(1);
    expect(result.current.recheckStopped).toBe(false);
  });

  it("stops the loop once the status is no longer pending", async () => {
    useTimers();
    let reads = 0;
    serverWith(() => {
      reads += 1;
      return reads < 3 ? "pending" : "off";
    });
    const { result } = mount();
    await settled();

    await advance(INTERVAL * 2);
    expect(result.current.status?.status).toBe("off");
    expect(callsOf("camouflage_get_status")).toBe(3);
    await advance(INTERVAL * 5);
    expect(callsOf("camouflage_get_status")).toBe(3);
    expect(result.current.recheckStopped).toBe(false);
  });

  it("never re-reads a status that is not pending", async () => {
    useTimers();
    serverWith("off");
    mount();
    await settled();
    await advance(INTERVAL * 3);
    expect(callsOf("camouflage_get_status")).toBe(1);
  });

  it("clears its timer when the card goes away", async () => {
    useTimers();
    serverWith("pending");
    const { unmount } = mount();
    await settled();
    unmount();
    await advance(INTERVAL * 3);
    expect(callsOf("camouflage_get_status")).toBe(1);
  });
});
