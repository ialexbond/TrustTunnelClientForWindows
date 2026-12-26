import { describe, it, expect, beforeEach, afterEach, vi, type Mock } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import i18n from "../../shared/i18n";
import {
  isForeignProxy,
  useMtProtoState,
  type MtProtoStatus,
  type SshParams,
} from "./useMtProtoState";

// Mock useConfirm: always resolve `true` so confirm-gated actions proceed.
// Individual tests can override via mockConfirm.mockResolvedValueOnce(false).
const mockConfirm = vi.fn().mockResolvedValue(true);
vi.mock("../../shared/ui/useConfirm", () => ({
  useConfirm: () => mockConfirm,
}));

// ─── Helpers ────────────────────────────────────────

const mockInvoke = vi.mocked(invoke) as unknown as Mock;
const mockListen = vi.mocked(listen) as unknown as Mock;

const mockSshParams: SshParams = {
  host: "1.2.3.4",
  port: 22,
  user: "root",
  password: "pass",
  keyPath: "",
};

const mockPushSuccess = vi.fn();

function makeStatus(overrides?: Partial<MtProtoStatus>): MtProtoStatus {
  return {
    installed: true,
    active: true,
    port: 8443,
    secret: "ee11223344",
    proxy_link: "tg://proxy?server=1.2.3.4&port=8443&secret=ee11223344",
    managedByUs: true,
    legacyMtproxy: false,
    telemtVersion: "3.4.11",
    fixState: "on",
    fixReason: null,
    needsUpgrade: false,
    tlsDomain: "",
    ...overrides,
  };
}

// WR-19: the cache key follows the app's `tt_` prefix; the unprefixed key is the one 3.2 wrote.
const STORAGE_KEY = `tt_mtproto_cache_${mockSshParams.host}`;
const LEGACY_STORAGE_KEY = `mtproto_cache_${mockSshParams.host}`;

// ─── Tests ──────────────────────────────────────────

describe("useMtProtoState", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.clearAllMocks();
    mockConfirm.mockResolvedValue(true);
    mockInvoke.mockResolvedValue(null);
    mockListen.mockResolvedValue(() => {});
  });

  it("loads status on mount via mtproto_get_status invoke (MTPROTO-05)", async () => {
    const status = makeStatus();
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") return status;
      return null;
    });

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    expect(mockInvoke).toHaveBeenCalledWith(
      "mtproto_get_status",
      expect.objectContaining({
        host: "1.2.3.4",
        port: 22,
        user: "root",
        password: "pass",
      }),
    );
    expect(result.current.status).toEqual(status);
  });

  it("install invokes mtproto_install with mtprotoPort param (MTPROTO-01)", async () => {
    const installed = makeStatus({ port: 8443 });
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") {
        return { installed: false, active: false, port: 0, secret: "", proxy_link: "" };
      }
      if (cmd === "mtproto_install") return installed;
      return null;
    });

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    await act(async () => {
      await result.current.install(8443);
    });

    expect(mockInvoke).toHaveBeenCalledWith(
      "mtproto_install",
      expect.objectContaining({
        host: "1.2.3.4",
        mtprotoPort: 8443,
      }),
    );
    expect(result.current.status).toEqual(installed);
    expect(result.current.installing).toBe(false);
  });

  it("listens for mtproto-install-step events during install (MTPROTO-02)", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") {
        return { installed: false, active: false, port: 0, secret: "", proxy_link: "" };
      }
      if (cmd === "mtproto_install") return makeStatus();
      return null;
    });

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    // listen() is registered inside a useEffect gated by installing=true.
    // Kick off an install and await the listener registration.
    let installPromise: Promise<void> | undefined;
    act(() => {
      installPromise = result.current.install(8443);
    });

    await vi.waitFor(() => {
      expect(mockListen).toHaveBeenCalledWith(
        "mtproto-install-step",
        expect.any(Function),
      );
    });

    await act(async () => {
      await installPromise;
    });
  });

  it("uninstall invokes mtproto_uninstall (MTPROTO-08)", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") return makeStatus();
      if (cmd === "mtproto_uninstall") return null;
      return null;
    });

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    await act(async () => {
      await result.current.requestUninstall();
    });

    expect(mockConfirm).toHaveBeenCalled();
    await vi.waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith(
        "mtproto_uninstall",
        expect.objectContaining({ host: "1.2.3.4" }),
      );
    });
  });

  it("requestUninstall sets confirm dialog state", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") return makeStatus();
      return null;
    });
    // Reject the confirm so we can assert that invoke(mtproto_uninstall) was NOT called.
    mockConfirm.mockResolvedValueOnce(false);

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    await act(async () => {
      await result.current.requestUninstall();
    });

    // Dialog was opened with MTPROTO strings.
    expect(mockConfirm).toHaveBeenCalledWith(
      expect.objectContaining({ variant: "warning" }),
    );
    // §K CONF-04 (09-08): the confirm must carry an action-verb confirmText
    // (e.g. «Удалить»), not fall back to the generic «Подтвердить».
    const call = mockConfirm.mock.calls[0]?.[0] as { confirmText?: string };
    expect(call.confirmText).toBeTruthy();
    expect(call.confirmText).not.toBe("Подтвердить");
    // User cancelled -> no uninstall invoke fired.
    expect(mockInvoke).not.toHaveBeenCalledWith(
      "mtproto_uninstall",
      expect.anything(),
    );
  });

  it("retry resets error and calls install (MTPROTO-01)", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") {
        return { installed: false, active: false, port: 0, secret: "", proxy_link: "" };
      }
      if (cmd === "mtproto_install") throw new Error("network down");
      return null;
    });

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    // First install fails -> error populated.
    await act(async () => {
      await result.current.install(8443);
    });
    expect(result.current.error?.detail).toContain("network down");

    // Now make install succeed.
    const installed = makeStatus({ port: 9999 });
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_install") return installed;
      if (cmd === "mtproto_get_status") {
        return { installed: false, active: false, port: 0, secret: "", proxy_link: "" };
      }
      return null;
    });

    act(() => {
      result.current.retry(9999);
    });

    // Error is cleared synchronously by retry().
    expect(result.current.error).toBeNull();

    // And a new mtproto_install was dispatched with the supplied port.
    await vi.waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith(
        "mtproto_install",
        expect.objectContaining({ mtprotoPort: 9999 }),
      );
    });
  });

  it("persists proxy_link and port to localStorage (MTPROTO-06)", async () => {
    const installed = makeStatus({
      port: 8443,
      proxy_link: "tg://proxy?server=host&port=8443&secret=aa",
    });
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") {
        return { installed: false, active: false, port: 0, secret: "", proxy_link: "" };
      }
      if (cmd === "mtproto_install") return installed;
      return null;
    });

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    await act(async () => {
      await result.current.install(8443);
    });

    const raw = localStorage.getItem(STORAGE_KEY);
    expect(raw).not.toBeNull();
    const parsed = JSON.parse(raw!) as { proxy_link: string; port: number };
    expect(parsed.proxy_link).toBe(installed.proxy_link);
    expect(parsed.port).toBe(8443);
  });

  // IN-20 (whole-phase review): the cache is a convenience; a storage that refuses the write
  // must not turn a successful install into a reported failure.
  it("keeps a successful install when the cache write is refused", async () => {
    const installed = makeStatus({
      port: 8443,
      proxy_link: "tg://proxy?server=host&port=8443&secret=aa",
    });
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") {
        return { installed: false, active: false, port: 0, secret: "", proxy_link: "" };
      }
      if (cmd === "mtproto_install") return installed;
      return null;
    });
    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });
    const setItem = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("quota", "QuotaExceededError");
    });
    try {
      await act(async () => {
        await result.current.install(8443);
      });
    } finally {
      setItem.mockRestore();
    }
    expect(result.current.error).toBeNull();
    expect(result.current.status?.installed).toBe(true);
  });

  // ─── E-13 (09-08): transient SSH probe error must NOT wipe the cache ───
  //
  // Root cause (useMtProtoState.ts:156-160): the load() catch could not tell a
  // transient SSH hiccup apart from "telemt genuinely not installed", so it
  // called saveCache(notInstalled) → localStorage.removeItem → the cached
  // proxy_link was destroyed and an installed proxy showed «Не установлен».
  // Fix: on a REJECTED probe, keep the last-known cache; only persist
  // not-installed on a SUCCESSFUL probe.
  it("E-13: transient probe error keeps the cached proxy_link (no wipe)", async () => {
    const cachedLink = "tg://proxy?server=cached&port=8443&secret=ee";
    localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({ proxy_link: cachedLink, port: 8443 }),
    );

    // Probe rejects (SSH channel hiccup / timeout).
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") throw new Error("ssh channel closed");
      return null;
    });

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    // Cache survives — NOT removed by the error catch.
    const raw = localStorage.getItem(STORAGE_KEY);
    expect(raw).not.toBeNull();
    const parsed = JSON.parse(raw!) as { proxy_link: string; port: number };
    expect(parsed.proxy_link).toBe(cachedLink);

    // And the in-memory status still surfaces the cached link, not "".
    expect(result.current.status?.proxy_link).toBe(cachedLink);

    // D-29: the proxy_link (contains the MTProto secret) must never be passed
    // to the pushSuccess channel on the error path.
    for (const call of mockPushSuccess.mock.calls) {
      for (const arg of call) {
        if (typeof arg === "string") expect(arg).not.toContain(cachedLink);
      }
    }
  });

  it("E-13 positive control: a SUCCESSFUL not-installed probe clears the cache", async () => {
    localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({ proxy_link: "tg://proxy?server=old&port=8443&secret=ee", port: 8443 }),
    );

    // Probe RESOLVES with installed:false — this is authoritative, cache clears.
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") {
        return { installed: false, active: false, port: 0, secret: "", proxy_link: "" };
      }
      return null;
    });

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    expect(localStorage.getItem(STORAGE_KEY)).toBeNull();
    expect(result.current.status?.installed).toBe(false);
  });

  it("rehydrates proxy_link and port from localStorage on mount (MTPROTO-06)", () => {
    localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({
        proxy_link: "tg://proxy?server=cached&port=7777&secret=cc",
        port: 7777,
      }),
    );

    // Keep the initial invoke hanging so we observe the pre-invoke state only.
    mockInvoke.mockImplementation(() => new Promise(() => {}));

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    // Status is pre-populated from localStorage BEFORE the server responds.
    expect(result.current.status).not.toBeNull();
    expect(result.current.status!.installed).toBe(true);
    expect(result.current.status!.port).toBe(7777);
    expect(result.current.status!.proxy_link).toBe(
      "tg://proxy?server=cached&port=7777&secret=cc",
    );
  });
});

// ─── WR-19: the link cache moves to the `tt_` key without losing the cached link ───

describe("useMtProtoState — cache key migration (WR-19)", () => {
  const CACHED = { proxy_link: "tg://proxy?server=old&port=7777&secret=cc", port: 7777 };

  beforeEach(() => {
    localStorage.clear();
    vi.clearAllMocks();
    mockListen.mockResolvedValue(() => {});
    // Keep the first status probe pending so only the rehydrated state is observed.
    mockInvoke.mockImplementation(() => new Promise(() => {}));
  });

  it("copies an old-key value to the tt_ key once and removes the old key", () => {
    localStorage.setItem(LEGACY_STORAGE_KEY, JSON.stringify(CACHED));

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    expect(result.current.status?.proxy_link).toBe(CACHED.proxy_link);
    expect(result.current.status?.port).toBe(7777);
    expect(JSON.parse(localStorage.getItem(STORAGE_KEY)!)).toEqual(CACHED);
    expect(localStorage.getItem(LEGACY_STORAGE_KEY)).toBeNull();
  });

  it("lets the tt_ value win when both keys exist, and still removes the old key", () => {
    const fresh = { proxy_link: "tg://proxy?server=new&port=8888&secret=dd", port: 8888 };
    localStorage.setItem(STORAGE_KEY, JSON.stringify(fresh));
    localStorage.setItem(LEGACY_STORAGE_KEY, JSON.stringify(CACHED));

    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));

    expect(result.current.status?.proxy_link).toBe(fresh.proxy_link);
    expect(JSON.parse(localStorage.getItem(STORAGE_KEY)!)).toEqual(fresh);
    expect(localStorage.getItem(LEGACY_STORAGE_KEY)).toBeNull();
  });

  it("works with no cached value when the storage throws on access", () => {
    const spy = vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("storage blocked");
    });
    try {
      const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
      expect(result.current.status).toBeNull();
    } finally {
      spy.mockRestore();
    }
  });
});

// ─── Install step events ─────────
//
// The install reports its steps through `mtproto-install-step`. A message on `cleanup_legacy` is
// never shown as a note (G-39-36): the old MTProxy is named before the install instead.

describe("useMtProtoState — install step events", () => {
  type StepEvent = { step: string; status: string; message: string };
  type Listener = (ev: { payload: StepEvent }) => void;

  let listeners: Listener[];
  let triggerStep: (payload: StepEvent) => void;

  beforeEach(() => {
    localStorage.clear();
    vi.clearAllMocks();
    mockConfirm.mockResolvedValue(true);

    // По умолчанию `mtproto_get_status` возвращает not-installed (чтобы install
    // мог быть инициирован) и `mtproto_install` зависает — это даёт нам
    // окно во времени когда `installing===true` и listener подписан.
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") {
        return { installed: false, active: false, port: 0, secret: "", proxy_link: "" };
      }
      if (cmd === "mtproto_install") {
        // Зависающий promise — listener остаётся подписан пока тест эмитит шаги.
        return new Promise(() => {});
      }
      return null;
    });

    // Сохраняем callbacks из listen() — затем `triggerStep` зовёт их вручную.
    listeners = [];
    mockListen.mockImplementation(async (eventName: string, callback: Listener) => {
      if (eventName === "mtproto-install-step") {
        listeners.push(callback);
      }
      return () => {
        const idx = listeners.indexOf(callback);
        if (idx >= 0) listeners.splice(idx, 1);
      };
    });
    triggerStep = (payload: StepEvent) => {
      for (const cb of listeners) cb({ payload });
    };
  });

  it("G-39-36: a cleanup_legacy message leaves no legacy note, and the step still counts", async () => {
    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });
    expect(result.current).not.toHaveProperty("legacyMigrationNote");

    act(() => {
      void result.current.install(8443);
    });
    await vi.waitFor(() => {
      expect(listeners.length).toBeGreaterThan(0);
    });

    act(() => {
      triggerStep({
        step: "cleanup_legacy",
        status: "done",
        message: "Старый MTProxy был обнаружен и удалён в процессе установки",
      });
    });

    await vi.waitFor(() => {
      expect(result.current.currentStep).toBe(1);
    });
    expect(result.current).not.toHaveProperty("legacyMigrationNote");
  });

  it("STEP_INDEX wiring: emit configure_telemt → currentStep === 3", async () => {
    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    act(() => {
      void result.current.install(8443);
    });
    await vi.waitFor(() => {
      expect(listeners.length).toBeGreaterThan(0);
    });

    act(() => {
      triggerStep({ step: "configure_telemt", status: "running", message: "" });
    });

    await vi.waitFor(() => {
      expect(result.current.currentStep).toBe(3);
    });
  });

  it("STEP_INDEX wiring: emit open_firewall → currentStep === 5", async () => {
    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    act(() => {
      void result.current.install(8443);
    });
    await vi.waitFor(() => {
      expect(listeners.length).toBeGreaterThan(0);
    });

    act(() => {
      triggerStep({ step: "open_firewall", status: "running", message: "" });
    });

    await vi.waitFor(() => {
      expect(result.current.currentStep).toBe(5);
    });
  });

  it("MTP-01: the progress list starts with the file check and keeps the other steps in order", async () => {
    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    expect(result.current.steps.map((s) => s.key)).toEqual([
      "download_binary",
      "cleanup_legacy",
      "create_user",
      "configure_telemt",
      "start_service",
      "open_firewall",
      "complete",
    ]);
  });

  it("MTP-01: download_binary is progress index 0 and cleanup_legacy index 1", async () => {
    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    act(() => {
      void result.current.install(8443);
    });
    await vi.waitFor(() => {
      expect(listeners.length).toBeGreaterThan(0);
    });

    act(() => {
      triggerStep({ step: "cleanup_legacy", status: "running", message: "" });
    });
    await vi.waitFor(() => {
      expect(result.current.currentStep).toBe(1);
    });

    act(() => {
      triggerStep({ step: "download_binary", status: "running", message: "" });
    });
    await vi.waitFor(() => {
      expect(result.current.currentStep).toBe(0);
    });
  });
});

// ─── FIX-03 (D-09): failures read as sentences, raw text only as copyable detail ───

describe("useMtProtoState — error presentation (FIX-03)", () => {
  const RAW_START = "Job for telemt.service failed because the control process exited with error code";

  beforeEach(async () => {
    await i18n.changeLanguage("ru");
    localStorage.clear();
    vi.clearAllMocks();
    mockConfirm.mockResolvedValue(true);
    mockListen.mockResolvedValue(() => {});
  });

  function rejectOn(cmd: string, message: string) {
    mockInvoke.mockImplementation(async (c: string) => {
      if (c === "mtproto_get_status") {
        return makeStatus({ installed: true, active: false });
      }
      if (c === cmd) throw new Error(message);
      return null;
    });
  }

  async function mount() {
    const hook = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(hook.result.current.loading).toBe(false);
    });
    return hook;
  }

  it("a failed start pushes the sentence without a raw tail and the raw text as detail", async () => {
    rejectOn("mtproto_start", RAW_START);
    const { result } = await mount();

    await act(async () => {
      await result.current.start();
    });

    expect(mockPushSuccess).toHaveBeenCalledWith(
      "Не удалось запустить MTProto Proxy",
      "error",
      { detail: expect.stringContaining("telemt.service") },
    );
    const [text] = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
    expect(text).not.toContain("telemt.service");
    expect(text).not.toContain("{{");
  });

  it("keeps the presented error (sentence plus detail) in state for the modal", async () => {
    rejectOn("mtproto_start", RAW_START);
    const { result } = await mount();

    await act(async () => {
      await result.current.start();
    });

    expect(result.current.error?.text).toBe("Не удалось запустить MTProto Proxy");
    expect(result.current.error?.detail).toContain("telemt.service");
  });

  it("a known MTProto code still wins over the action sentence", async () => {
    rejectOn("mtproto_start", "MTPROTO_PORT_BUSY|8443|nginx");
    const { result } = await mount();

    await act(async () => {
      await result.current.start();
    });

    const known = i18n.t("server.service.mtproto.errors.MTPROTO_PORT_BUSY");
    expect(mockPushSuccess).toHaveBeenCalledWith(known, "error", {
      detail: expect.stringContaining("MTPROTO_PORT_BUSY"),
    });
    expect(result.current.error?.text).toBe(known);
  });

  it("a bare known MTProto code reads as its own sentence and adds no detail", async () => {
    rejectOn("mtproto_start", "TELEMT_DOWNLOAD_FAILED");
    const { result } = await mount();

    await act(async () => {
      await result.current.start();
    });

    const known = i18n.t("server.service.mtproto.errors.TELEMT_DOWNLOAD_FAILED");
    expect(known).not.toBe("TELEMT_DOWNLOAD_FAILED");
    expect(mockPushSuccess).toHaveBeenCalledWith(known, "error");
    expect(result.current.error).toEqual({ text: known });
  });

  it("MTP-01: a rejected proxy file reads as one Russian sentence that says the server was not changed", async () => {
    rejectOn("mtproto_install", "TELEMT_HASH_MISMATCH");
    const { result } = await mount();

    await act(async () => {
      await result.current.install(8443);
    });

    const expected =
      "Файл прокси на сервере не прошёл проверку подлинности. Сервер не изменён. Повторите позже.";
    expect(result.current.error).toEqual({ text: expected });
    expect(mockPushSuccess).toHaveBeenCalledWith(expected, "error");
    expect(JSON.stringify(mockPushSuccess.mock.calls)).not.toContain("TELEMT_HASH_MISMATCH");
  });

  it("MTP-01: an unsupported server type reads as one Russian sentence that says the server was not changed", async () => {
    rejectOn("mtproto_install", "TELEMT_UNSUPPORTED_ARCH");
    const { result } = await mount();

    await act(async () => {
      await result.current.install(8443);
    });

    const expected = "Этот тип сервера пока не поддерживается для MTProto. Сервер не изменён.";
    expect(result.current.error).toEqual({ text: expected });
    expect(mockPushSuccess).toHaveBeenCalledWith(expected, "error");
    expect(JSON.stringify(mockPushSuccess.mock.calls)).not.toContain("TELEMT_UNSUPPORTED_ARCH");
  });

  it("an unknown code reads as the action sentence, never as its own text", async () => {
    rejectOn("mtproto_start", "SOMETHING_UNKNOWN|x");
    const { result } = await mount();

    await act(async () => {
      await result.current.start();
    });

    expect(result.current.error?.text).toBe("Не удалось запустить MTProto Proxy");
    expect(result.current.error?.text).not.toContain("SOMETHING_UNKNOWN");
  });

  it("stop and uninstall failures use their own sentences", async () => {
    rejectOn("mtproto_stop", "systemctl: unit telemt.service not loaded");
    const { result } = await mount();
    await act(async () => {
      await result.current.stop();
    });
    expect(mockPushSuccess).toHaveBeenCalledWith(
      "Не удалось остановить MTProto Proxy",
      "error",
      { detail: expect.stringContaining("not loaded") },
    );

    mockPushSuccess.mockClear();
    rejectOn("mtproto_uninstall", "rm: cannot remove /usr/local/bin/telemt");
    await act(async () => {
      await result.current.requestUninstall();
    });
    await vi.waitFor(() => {
      expect(mockPushSuccess).toHaveBeenCalledWith(
        "Не удалось удалить MTProto Proxy",
        "error",
        { detail: expect.any(String) },
      );
    });
  });

  it("a failed install pushes the install sentence with detail and no raw tail", async () => {
    rejectOn("mtproto_install", "curl: (22) The requested URL returned error: 404");
    const { result } = await mount();

    await act(async () => {
      await result.current.install(8443);
    });

    expect(mockPushSuccess).toHaveBeenCalledWith(
      "Не удалось установить MTProto Proxy",
      "error",
      { detail: expect.stringContaining("404") },
    );
  });

  it("a cancelled install shows no error and pushes no error toast", async () => {
    rejectOn("mtproto_install", "MTPROTO_INSTALL_CANCELLED");
    const { result } = await mount();

    await act(async () => {
      await result.current.install(8443);
    });

    expect(result.current.error).toBeNull();
    expect(mockPushSuccess.mock.calls.some((c) => c[1] === "error")).toBe(false);
  });

  it("D-29: the typed SSH password never reaches the activity log, the toast or the detail", async () => {
    const typed = "Sup3r-Secret-Pw";
    rejectOn("mtproto_start", `login rejected for ${typed} on the server`);
    const hook = renderHook(() =>
      useMtProtoState({ ...mockSshParams, password: typed }, mockPushSuccess),
    );
    await vi.waitFor(() => {
      expect(hook.result.current.loading).toBe(false);
    });

    await act(async () => {
      await hook.result.current.start();
    });

    const logged = mockInvoke.mock.calls
      .filter((c) => c[0] === "write_activity_log")
      .map((c) => JSON.stringify(c[1]));
    expect(logged.length).toBeGreaterThan(0);
    expect(logged.join(" ")).not.toContain(typed);
    expect(JSON.stringify(mockPushSuccess.mock.calls)).not.toContain(typed);
  });

  describe("the typed host and SSH user stay out of the copied detail", () => {
    const typed = { host: "vpn-host.example.net", user: "deploy_user", password: "Sup3r-Secret-Pw" };

    async function failStart(message: string) {
      rejectOn("mtproto_start", message);
      const hook = renderHook(() =>
        useMtProtoState({ ...mockSshParams, ...typed }, mockPushSuccess),
      );
      await vi.waitFor(() => {
        expect(hook.result.current.loading).toBe(false);
      });
      await act(async () => {
        await hook.result.current.start();
      });
      return hook;
    }

    it("on an unknown failure", async () => {
      await failStart(`systemd: ${typed.user}@${typed.host} rejected ${typed.password}: unit masked`);
      const [, , options] = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
      // The unmatched remainder proves the detail was kept and only the typed values were removed.
      expect(options.detail).toContain("unit masked");
      for (const value of Object.values(typed)) {
        expect(JSON.stringify(mockPushSuccess.mock.calls)).not.toContain(value);
      }
    });

    it("on a known MTProto code with a payload", async () => {
      const { result } = await failStart(
        `MTPROTO_PORT_BUSY|8443|${typed.user}@${typed.host} ${typed.password}`,
      );
      expect(result.current.error?.text).toBe(i18n.t("server.service.mtproto.errors.MTPROTO_PORT_BUSY"));
      expect(result.current.error?.detail).toContain("8443");
      for (const value of Object.values(typed)) {
        expect(JSON.stringify(mockPushSuccess.mock.calls)).not.toContain(value);
        expect(result.current.error?.detail).not.toContain(value);
      }
    });
  });
});

// ─── Phase 39 (D-06, MTP-02): the connection fix switch ───

describe("useMtProtoState — connection fix switch (D-06)", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("ru");
    localStorage.clear();
    vi.clearAllMocks();
    mockListen.mockResolvedValue(() => {});
  });

  async function mount(setFix: (args: Record<string, unknown>) => Promise<unknown>) {
    mockInvoke.mockImplementation(async (cmd: string, args: Record<string, unknown>) => {
      if (cmd === "mtproto_get_status") return makeStatus({ fixState: "on" });
      if (cmd === "mtproto_set_fix") return setFix(args);
      return null;
    });
    const hook = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(hook.result.current.loading).toBe(false);
    });
    return hook;
  }

  it("switching off invokes mtproto_set_fix with the SSH params and enabled=false", async () => {
    const { result } = await mount(async () => makeStatus({ fixState: "off" }));
    await act(async () => {
      await result.current.setFixEnabled(false);
    });
    expect(mockInvoke).toHaveBeenCalledWith(
      "mtproto_set_fix",
      expect.objectContaining({
        host: "1.2.3.4",
        port: 22,
        user: "root",
        password: "pass",
        keyPath: "",
        enabled: false,
      }),
    );
    expect(result.current.status?.fixState).toBe("off");
    expect(mockPushSuccess).toHaveBeenCalledWith("Исправление выключено");
  });

  it("switching on reports «Исправление включено»", async () => {
    const { result } = await mount(async () => makeStatus({ fixState: "on" }));
    await act(async () => {
      await result.current.setFixEnabled(true);
    });
    expect(mockPushSuccess).toHaveBeenCalledWith("Исправление включено");
  });

  it("holds fixBusy while the call runs and releases it afterwards", async () => {
    let release: (v: unknown) => void = () => {};
    const { result } = await mount(() => new Promise((resolve) => { release = resolve; }));
    let pending: Promise<void> = Promise.resolve();
    act(() => {
      pending = result.current.setFixEnabled(false);
    });
    await vi.waitFor(() => expect(result.current.fixBusy).toBe(true));
    await act(async () => {
      release(makeStatus({ fixState: "off" }));
      await pending;
    });
    expect(result.current.fixBusy).toBe(false);
  });

  it("a failed switch keeps the previous state and presents the known sentence", async () => {
    const { result } = await mount(async () => {
      throw new Error("MTPROTO_FIX_FAILED");
    });
    await act(async () => {
      await result.current.setFixEnabled(false);
    });
    const known = i18n.t("server.service.mtproto.errors.MTPROTO_FIX_FAILED");
    expect(known).not.toBe("server.service.mtproto.errors.MTPROTO_FIX_FAILED");
    expect(mockPushSuccess).toHaveBeenCalledWith(known, "error");
    expect(result.current.status?.fixState).toBe("on");
    expect(result.current.fixBusy).toBe(false);
  });

  it("a failed switch with server text keeps it as copyable detail and never leaks the password", async () => {
    const { result } = await mount(async () => {
      throw new Error("MTPROTO_FIX_FAILED|nft: syntax error pass");
    });
    await act(async () => {
      await result.current.setFixEnabled(true);
    });
    const call = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
    expect(call[2]).toEqual({ detail: expect.stringContaining("nft: syntax error") });
    expect(call[2].detail).not.toContain("error pass");
  });
});

// ─── Phase 39 (D-05, D-09, MTP-02, MTP-03): domain check and the two link-changing actions ───

describe("useMtProtoState — domain check, domain change and foreign replacement", () => {
  const SUGGEST = { domain: "vpn.example.com", result: "unsupported", suggestedDomain: "ozon.ru", isIp: false };
  const PROBE = {
    installed: true,
    managedByUs: false,
    legacyMtproxy: false,
    readable: true,
    port: 8443,
    userCount: 1,
    mekoRules: false,
    mekoSysctl: false,
    hasMssOrSynlimit: false,
  };

  beforeEach(async () => {
    await i18n.changeLanguage("ru");
    localStorage.clear();
    vi.clearAllMocks();
    mockConfirm.mockResolvedValue(true);
    mockListen.mockResolvedValue(() => {});
  });

  type Handlers = Partial<Record<string, (args: Record<string, unknown>) => Promise<unknown>>>;

  async function mount(status: MtProtoStatus, handlers: Handlers = {}) {
    mockInvoke.mockImplementation(async (cmd: string, args: Record<string, unknown>) => {
      const own = handlers[cmd];
      if (own) return own(args);
      if (cmd === "mtproto_get_status") return status;
      if (cmd === "mtproto_check_domain") return SUGGEST;
      return null;
    });
    const hook = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(hook.result.current.loading).toBe(false);
    });
    return hook;
  }

  function calls(cmd: string) {
    return mockInvoke.mock.calls.filter((c) => c[0] === cmd);
  }

  describe("checkDomain", () => {
    it("invokes mtproto_check_domain with the SSH params and stores the reply", async () => {
      const { result } = await mount(makeStatus({ installed: false, managedByUs: false }));
      expect(result.current.domainCheck).toBeNull();
      await act(async () => {
        await result.current.checkDomain();
      });
      expect(mockInvoke).toHaveBeenCalledWith(
        "mtproto_check_domain",
        expect.objectContaining({ host: "1.2.3.4", port: 22, user: "root", password: "pass" }),
      );
      expect(result.current.domainCheck).toEqual({
        result: "unsupported",
        domain: "vpn.example.com",
        suggestedDomain: "ozon.ru",
        isIp: false,
      });
      expect(result.current.domainChoice).toBe("suggested");
      expect(result.current.installTlsDomain).toBe("ozon.ru");
    });

    it("shows checking while the call runs and ignores a reply that a newer call replaced", async () => {
      const releases: Array<(v: unknown) => void> = [];
      const { result } = await mount(makeStatus({ installed: false }), {
        mtproto_check_domain: () => new Promise((resolve) => { releases.push(resolve); }),
      });
      act(() => {
        void result.current.checkDomain();
      });
      await vi.waitFor(() => expect(result.current.domainCheck?.result).toBe("checking"));
      act(() => {
        void result.current.checkDomain();
      });
      await vi.waitFor(() => expect(releases).toHaveLength(2));
      await act(async () => {
        releases[1]({ ...SUGGEST, result: "supported" });
      });
      await act(async () => {
        releases[0]({ ...SUGGEST, result: "unsupported" });
      });
      expect(result.current.domainCheck?.result).toBe("supported");
      expect(result.current.installTlsDomain).toBeUndefined();
    });

    it("a rejected call is unknown, never unsupported, and nothing is pushed", async () => {
      const { result } = await mount(makeStatus({ installed: false }), {
        mtproto_check_domain: async () => {
          throw new Error("SSH_CONNECT_FAILED");
        },
      });
      await act(async () => {
        await result.current.checkDomain();
      });
      expect(result.current.domainCheck?.result).toBe("unknown");
      expect(result.current.installTlsDomain).toBeUndefined();
      expect(mockPushSuccess).not.toHaveBeenCalled();
    });

    it("keeping the domain clears installTlsDomain and a new check selects the suggestion again", async () => {
      const { result } = await mount(makeStatus({ installed: false }));
      await act(async () => {
        await result.current.checkDomain();
      });
      act(() => result.current.setDomainChoice("keep"));
      expect(result.current.installTlsDomain).toBeUndefined();
      await act(async () => {
        await result.current.checkDomain();
      });
      expect(result.current.domainChoice).toBe("suggested");
    });
  });

  describe("reinstallWithDomain (D-05, one-way)", () => {
    const installedStatus = () => makeStatus({ installed: true, managedByUs: true, port: 8443 });

    it("asks with the danger dialog, then reinstalls on the current port with the suggested domain", async () => {
      const fresh = makeStatus({ port: 8443, tlsDomain: "ozon.ru" });
      const { result } = await mount(installedStatus(), {
        mtproto_reinstall_clean: async () => fresh,
      });
      await act(async () => {
        await result.current.checkDomain();
      });
      await act(async () => {
        await result.current.reinstallWithDomain();
      });
      expect(mockConfirm).toHaveBeenCalledWith(
        expect.objectContaining({
          variant: "danger",
          title: "Переустановить с другим доменом?",
          confirmText: "Переустановить прокси",
        }),
      );
      // Owner rule 8: the dialog's own «Отмена» is the decline, no word of its own.
      expect(mockConfirm.mock.calls[0][0]).not.toHaveProperty("cancelText");
      expect(mockInvoke).toHaveBeenCalledWith(
        "mtproto_reinstall_clean",
        expect.objectContaining({ mtprotoPort: 8443, tlsDomain: "ozon.ru" }),
      );
      expect(result.current.status).toEqual(fresh);
      // The domain was replaced, so the check runs again for the new proxy.
      await vi.waitFor(() => expect(calls("mtproto_check_domain").length).toBeGreaterThanOrEqual(2));
    });

    it("cancel, Escape and backdrop (a false answer) change nothing", async () => {
      mockConfirm.mockResolvedValueOnce(false);
      const { result } = await mount(installedStatus());
      await act(async () => {
        await result.current.checkDomain();
      });
      await act(async () => {
        await result.current.reinstallWithDomain();
      });
      expect(calls("mtproto_reinstall_clean")).toHaveLength(0);
    });

    it("does nothing without a suggested domain from a check", async () => {
      const { result } = await mount(installedStatus());
      await act(async () => {
        await result.current.reinstallWithDomain();
      });
      expect(mockConfirm).not.toHaveBeenCalled();
      expect(calls("mtproto_reinstall_clean")).toHaveLength(0);
    });

    it("a failed reinstall is presented and the server state is read again", async () => {
      const { result } = await mount(installedStatus(), {
        mtproto_reinstall_clean: async () => {
          throw new Error("TELEMT_DOWNLOAD_FAILED");
        },
      });
      await act(async () => {
        await result.current.checkDomain();
      });
      const statusReads = calls("mtproto_get_status").length;
      await act(async () => {
        await result.current.reinstallWithDomain();
      });
      expect(mockPushSuccess).toHaveBeenCalledWith(
        i18n.t("server.service.mtproto.errors.TELEMT_DOWNLOAD_FAILED"),
        "error",
      );
      await vi.waitFor(() => expect(calls("mtproto_get_status").length).toBeGreaterThan(statusReads));
      expect(result.current.domainBusy).toBe(false);
    });

    describe.each([
      [
        "MTPROTO_SWAP_RESTORED|TELEMT_START_FAILED",
        "Новый прокси не запустился, и приложение вернуло прежний. Порт, ключ и ссылки не изменились.",
      ],
      [
        "MTPROTO_SWAP_RESTORE_FAILED|leftover",
        "Не удалось автоматически вернуть прежний прокси. Его копия осталась на сервере: следующая попытка либо вернёт её, либо, если она непригодна или устарела, отложит в сторону. Скопируйте подробности, если нужна помощь.",
      ],
      [
        "MTPROTO_SWAP_FAILED|backup",
        "Не удалось сохранить копию текущего прокси, поэтому замена не начата. Прокси работает как раньше.",
      ],
    ])("a failed forced reinstall with %s", (raw, sentence) => {
      it("reads as its own plain sentence and keeps the code only as copyable detail", async () => {
        const { result } = await mount(installedStatus(), {
          mtproto_reinstall_clean: async () => {
            throw new Error(raw);
          },
        });
        await act(async () => {
          await result.current.checkDomain();
        });
        await act(async () => {
          await result.current.reinstallWithDomain();
        });
        const call = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
        expect(call[0]).toBe(sentence);
        expect(call[0]).not.toMatch(/MTPROTO_|\{\{/);
        expect(call[2]).toEqual({ detail: expect.stringContaining(raw.split("|")[0]) });
      });
    });

    it("the revised failed-restore sentences say the copy stays and «Обновить прокси» brings it back", () => {
      const revised =
        "Не удалось автоматически вернуть прежний прокси. Его копия осталась на сервере: нажмите «Обновить прокси», и приложение сначала вернёт её.";
      expect(i18n.t("server.service.mtproto.upgrade.restore_failed")).toBe(revised);
      expect(i18n.t("server.service.mtproto.errors.MTPROTO_UPGRADE_RESTORE_FAILED")).toBe(revised);
    });

    it("the domain never reaches the toast text of a success", async () => {
      const { result } = await mount(installedStatus(), {
        mtproto_reinstall_clean: async () => makeStatus(),
      });
      await act(async () => {
        await result.current.checkDomain();
      });
      await act(async () => {
        await result.current.reinstallWithDomain();
      });
      expect(JSON.stringify(mockPushSuccess.mock.calls)).not.toContain("ozon.ru");
    });
  });

  describe("replaceForeign (D-09)", () => {
    const foreignStatus = () =>
      makeStatus({ installed: true, managedByUs: false, fixState: "unknown", telemtVersion: null });

    it("probes, then asks with the warning dialog naming the kept port, and replaces on confirm", async () => {
      const replaced = makeStatus({ port: 8443 });
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: async () => PROBE,
        mtproto_replace_foreign: async () => replaced,
      });
      await act(async () => {
        await result.current.replaceForeign();
      });
      expect(mockInvoke).toHaveBeenCalledWith(
        "mtproto_probe_foreign",
        expect.objectContaining({ host: "1.2.3.4", user: "root" }),
      );
      const opts = mockConfirm.mock.calls[0][0];
      expect(opts.variant).toBe("warning");
      expect(opts.title).toBe("Заменить прокси?");
      expect(opts.message).toContain("порт 8443");
      expect(opts.message).toContain("ссылки tg:// продолжат работать");
      expect(opts.confirmText).toBe("Заменить прокси");
      expect(opts).not.toHaveProperty("cancelText");
      expect(mockInvoke).toHaveBeenCalledWith(
        "mtproto_replace_foreign",
        expect.objectContaining({ host: "1.2.3.4", user: "root" }),
      );
      expect(result.current.status).toEqual(replaced);
      expect(result.current.foreignBusy).toBe(false);
    });

    it("keeps the sentence that MEKO system settings stay as they are when the probe found them", async () => {
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: async () => ({ ...PROBE, mekoSysctl: true, mekoRules: true }),
        mtproto_replace_foreign: async () => makeStatus(),
      });
      await act(async () => {
        await result.current.replaceForeign();
      });
      const message: string = mockConfirm.mock.calls[0][0].message;
      expect(message).toContain("Системные настройки сети от MEKO останутся как есть.");
      expect(message).toContain("правила скрипта MEKO");
    });

    it("leaves the MEKO sentences out when the probe found nothing of MEKO", async () => {
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: async () => PROBE,
        mtproto_replace_foreign: async () => makeStatus(),
      });
      await act(async () => {
        await result.current.replaceForeign();
      });
      expect(mockConfirm.mock.calls[0][0].message).not.toContain("MEKO");
    });

    it("an unreadable config opens the danger dialog about new links", async () => {
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: async () => ({ ...PROBE, readable: false, userCount: 3 }),
        mtproto_replace_foreign: async () => makeStatus(),
      });
      await act(async () => {
        await result.current.replaceForeign();
      });
      const opts = mockConfirm.mock.calls[0][0];
      expect(opts.variant).toBe("danger");
      expect(opts.title).toBe("Заменить прокси?");
      expect(opts.message).toContain("будут выпущены новые ссылки");
      expect(opts.confirmText).toBe("Заменить и выпустить новые ссылки");
      expect(opts).not.toHaveProperty("cancelText");
    });

    describe("the official MTProxy (G-39-36)", () => {
      const LEGACY_PROBE = { ...PROBE, legacyMtproxy: true, readable: false, userCount: 0 };
      const legacyStatus = () =>
        makeStatus({
          installed: true,
          managedByUs: false,
          legacyMtproxy: true,
          secret: "",
          proxy_link: "",
          fixState: "unknown",
          telemtVersion: null,
        });

      it("asks with the danger dialog that names MTProxy and says old links stop working", async () => {
        const replaced = makeStatus({ port: 8443 });
        const { result } = await mount(legacyStatus(), {
          mtproto_probe_foreign: async () => LEGACY_PROBE,
          mtproto_replace_foreign: async () => replaced,
        });
        await act(async () => {
          await result.current.replaceForeign();
        });
        const opts = mockConfirm.mock.calls[0][0];
        expect(opts.variant).toBe("danger");
        expect(opts.title).toBe("Заменить MTProxy?");
        expect(opts.message).toContain("удалит MTProxy");
        expect(opts.message).toContain("порт 8443");
        expect(opts.message).toContain("Прежние ссылки tg:// перестанут работать");
        expect(opts.message).toContain("новую ссылку нужно будет разослать.");
        expect(opts.confirmText).toBe("Заменить прокси");
        expect(opts).not.toHaveProperty("cancelText");
        expect(calls("mtproto_replace_foreign")).toHaveLength(1);
        expect(result.current.status).toEqual(replaced);
        expect(mockPushSuccess.mock.calls[0][0]).toContain("Прежние ссылки tg:// больше не работают");
      });

      it("names port 8443 when the old proxy's port is not known", async () => {
        const { result } = await mount(legacyStatus(), {
          mtproto_probe_foreign: async () => ({ ...LEGACY_PROBE, port: 0 }),
          mtproto_replace_foreign: async () => makeStatus(),
        });
        await act(async () => {
          await result.current.replaceForeign();
        });
        expect(mockConfirm.mock.calls[0][0].message).toContain("порт 8443");
      });

      it("cancelling calls nothing", async () => {
        mockConfirm.mockResolvedValueOnce(false);
        const { result } = await mount(legacyStatus(), {
          mtproto_probe_foreign: async () => LEGACY_PROBE,
        });
        await act(async () => {
          await result.current.replaceForeign();
        });
        expect(mockConfirm).toHaveBeenCalledTimes(1);
        expect(calls("mtproto_replace_foreign")).toHaveLength(0);
        expect(result.current.foreignBusy).toBe(false);
      });

      // 39-81: the server removes the half-installed new proxy and starts MTProxy again; the
      // window says whether it is back and re-reads the server. The second code is its own
      // one (no copy of the old proxy exists for MTProxy), so its sentence promises none.
      it.each([
        [
          "MTPROTO_SWAP_RESTORED|TELEMT_START_FAILED",
          "Новый прокси не запустился, и приложение вернуло прежний. Порт, ключ и ссылки не изменились.",
        ],
        [
          "MTPROTO_LEGACY_RESTORE_FAILED|TELEMT_START_FAILED",
          "Новый прокси не запустился, и прежний MTProxy не удалось запустить снова. Попробуйте заменить прокси ещё раз.",
        ],
      ])(
        "a failed replacement of the official MTProxy says whether it came back and re-reads the server (G-39-57) %s",
        async (raw, sentence) => {
          const { result } = await mount(legacyStatus(), {
            mtproto_probe_foreign: async () => LEGACY_PROBE,
            mtproto_replace_foreign: async () => {
              throw new Error(raw);
            },
          });
          const reads = calls("mtproto_get_status").length;
          await act(async () => {
            await result.current.replaceForeign();
          });
          const call = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
          expect(call[0]).toBe(sentence);
          expect(call[0]).not.toContain("MTPROTO_");
          expect(call[2]).toEqual({ detail: expect.stringContaining(raw.split("|")[0]) });
          await vi.waitFor(() => {
            expect(calls("mtproto_get_status").length).toBeGreaterThan(reads);
          });
          expect(result.current.status).toEqual(legacyStatus());
          expect(result.current.foreignBusy).toBe(false);
        },
      );

      it("the restore failure sentence exists in English and promises no copy", async () => {
        await i18n.changeLanguage("en");
        const { result } = await mount(legacyStatus(), {
          mtproto_probe_foreign: async () => LEGACY_PROBE,
          mtproto_replace_foreign: async () => {
            throw new Error("MTPROTO_LEGACY_RESTORE_FAILED|TELEMT_START_FAILED");
          },
        });
        await act(async () => {
          await result.current.replaceForeign();
        });
        const call = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
        expect(call[0]).toBe(
          "The new proxy did not start, and the previous MTProxy could not be started again. Try replacing the proxy once more.",
        );
        expect(call[0]).not.toMatch(/copy/i);
        await i18n.changeLanguage("ru");
      });

      it("English texts exist", async () => {
        await i18n.changeLanguage("en");
        const { result } = await mount(legacyStatus(), {
          mtproto_probe_foreign: async () => LEGACY_PROBE,
          mtproto_replace_foreign: async () => makeStatus(),
        });
        await act(async () => {
          await result.current.replaceForeign();
        });
        const opts = mockConfirm.mock.calls[0][0];
        expect(opts.title).toBe("Replace MTProxy?");
        expect(opts.message).toContain("port 8443");
        expect(opts.message).toContain("tg:// links will stop working");
        expect(opts.confirmText).toBe("Replace proxy");
        await i18n.changeLanguage("ru");
      });
    });

    it("cancelling replaces nothing", async () => {
      mockConfirm.mockResolvedValueOnce(false);
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: async () => PROBE,
      });
      await act(async () => {
        await result.current.replaceForeign();
      });
      expect(calls("mtproto_replace_foreign")).toHaveLength(0);
      expect(result.current.foreignBusy).toBe(false);
    });

    it("holds foreignBusy during the probe and opens no dialog before it returns", async () => {
      let release: (v: unknown) => void = () => {};
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: () => new Promise((resolve) => { release = resolve; }),
        mtproto_replace_foreign: async () => makeStatus(),
      });
      let pending: Promise<void> = Promise.resolve();
      act(() => {
        pending = result.current.replaceForeign();
      });
      await vi.waitFor(() => expect(result.current.foreignBusy).toBe(true));
      expect(mockConfirm).not.toHaveBeenCalled();
      await act(async () => {
        release(PROBE);
        await pending;
      });
      expect(mockConfirm).toHaveBeenCalledTimes(1);
      expect(result.current.foreignBusy).toBe(false);
    });

    it("a failed probe is presented, opens no dialog and replaces nothing", async () => {
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: async () => {
          throw new Error("SSH_CONNECT_FAILED");
        },
      });
      await act(async () => {
        await result.current.replaceForeign();
      });
      expect(mockConfirm).not.toHaveBeenCalled();
      expect(calls("mtproto_replace_foreign")).toHaveLength(0);
      expect(mockPushSuccess.mock.calls.some((c) => c[1] === "error")).toBe(true);
      expect(result.current.foreignBusy).toBe(false);
    });

    it("a failed replacement is presented and the status stays as it was", async () => {
      const before = foreignStatus();
      const { result } = await mount(before, {
        mtproto_probe_foreign: async () => PROBE,
        mtproto_replace_foreign: async () => {
          throw new Error("MTPROTO_PORT_BUSY|8443|nginx");
        },
      });
      await act(async () => {
        await result.current.replaceForeign();
      });
      expect(mockPushSuccess.mock.calls.some((c) => c[1] === "error")).toBe(true);
      expect(result.current.status).toEqual(before);
      expect(result.current.foreignBusy).toBe(false);
    });

    // Phase 39 (39-21, 39-28): a swap that fails after the backup says whether the old proxy is back.
    it("a replacement that put the old proxy back says so in plain words and keeps the code as detail", async () => {
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: async () => PROBE,
        mtproto_replace_foreign: async () => {
          throw new Error("MTPROTO_SWAP_RESTORED|MTPROTO_PORT_BUSY");
        },
      });
      await act(async () => {
        await result.current.replaceForeign();
      });
      const call = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
      expect(call[0]).toBe(
        "Новый прокси не запустился, и приложение вернуло прежний. Порт, ключ и ссылки не изменились.",
      );
      expect(call[0]).not.toContain("MTPROTO_");
      expect(call[2]).toEqual({ detail: expect.stringContaining("MTPROTO_SWAP_RESTORED") });
    });

    it("a reserved port says the proxy cannot be replaced, not 'choose another port'", async () => {
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: async () => ({ ...PROBE, port: 443 }),
        mtproto_replace_foreign: async () => {
          throw new Error("MTPROTO_PORT_RESERVED|443");
        },
      });
      await act(async () => {
        await result.current.replaceForeign();
      });
      const call = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
      expect(call[0]).toBe(i18n.t("server.service.mtproto.foreign.port_reserved"));
      expect(call[0]).toContain("не может его заменить");
    });

    it("a probe that finds no foreign proxy reads the server again instead of asking", async () => {
      const { result } = await mount(foreignStatus(), {
        mtproto_probe_foreign: async () => ({ ...PROBE, managedByUs: true }),
      });
      const reads = calls("mtproto_get_status").length;
      await act(async () => {
        await result.current.replaceForeign();
      });
      expect(mockConfirm).not.toHaveBeenCalled();
      expect(calls("mtproto_replace_foreign")).toHaveLength(0);
      await vi.waitFor(() => expect(calls("mtproto_get_status").length).toBeGreaterThan(reads));
    });
  });

  it("MTPROTO_FOREIGN_PRESENT reads as a plain sentence that points to «Заменить прокси»", async () => {
    const { result } = await mount(makeStatus({ installed: false, managedByUs: false }), {
      mtproto_install: async () => {
        throw new Error("MTPROTO_FOREIGN_PRESENT");
      },
    });
    await act(async () => {
      await result.current.install(8443);
    });
    expect(result.current.error?.text).toContain("Заменить прокси");
    expect(result.current.error?.text).not.toContain("MTPROTO_FOREIGN_PRESENT");
  });
});

describe("useMtProtoState — who installed the proxy (D-09)", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.clearAllMocks();
    mockListen.mockResolvedValue(() => {});
  });

  it("a status rehydrated from the cache is marked fromCache and is not foreign", () => {
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ proxy_link: "tg://proxy?x=1", port: 8443 }));
    mockInvoke.mockImplementation(() => new Promise(() => {}));
    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    expect(result.current.status?.fromCache).toBe(true);
    expect(isForeignProxy(result.current.status)).toBe(false);
  });

  it("a status the server answered carries no cache mark", async () => {
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ proxy_link: "tg://proxy?x=1", port: 8443 }));
    mockInvoke.mockImplementation(async (cmd: string) =>
      cmd === "mtproto_get_status" ? makeStatus({ managedByUs: false }) : null,
    );
    const { result } = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => expect(result.current.status?.fromCache).toBeUndefined());
    expect(isForeignProxy(result.current.status)).toBe(true);
  });

  it.each([
    ["no status", null, false],
    ["not installed", makeStatus({ installed: false, managedByUs: false }), false],
    ["installed by the app", makeStatus({ managedByUs: true }), false],
    ["installed elsewhere", makeStatus({ managedByUs: false }), true],
    ["installed elsewhere but only remembered", makeStatus({ managedByUs: false, fromCache: true }), false],
  ])("isForeignProxy: %s", (_name, status, expected) => {
    expect(isForeignProxy(status)).toBe(expected);
  });
});

// ─── Phase 39-25: one change at a time, re-reads after a failed upgrade, Overview refresh ───

describe("useMtProtoState — one server change at a time (UI-WR-03, UI-IN-06)", () => {
  type Handler = (args: Record<string, unknown>) => Promise<unknown> | unknown;
  let handlers: Record<string, Handler>;
  const calls = (cmd: string) => mockInvoke.mock.calls.filter((c) => c[0] === cmd);

  beforeEach(async () => {
    await i18n.changeLanguage("ru");
    localStorage.clear();
    vi.clearAllMocks();
    mockConfirm.mockResolvedValue(true);
    mockListen.mockResolvedValue(() => {});
    handlers = {};
    mockInvoke.mockImplementation(async (cmd: string, args: Record<string, unknown>) => {
      if (handlers[cmd]) return handlers[cmd](args);
      if (cmd === "mtproto_get_status") return makeStatus({ needsUpgrade: true });
      return null;
    });
  });

  async function mount(onServerChanged?: () => void) {
    const hook = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess, onServerChanged));
    await vi.waitFor(() => {
      expect(hook.result.current.statusSettled).toBe(true);
      expect(hook.result.current.status?.installed).toBe(true);
    });
    return hook;
  }

  it("a second forceReinstall while the first confirm is open opens no second confirm and reinstalls once", async () => {
    let answer: (ok: boolean) => void = () => {};
    mockConfirm.mockReturnValueOnce(new Promise<boolean>((resolve) => { answer = resolve; }));
    handlers.mtproto_reinstall_clean = async () => makeStatus();
    const { result } = await mount();
    let first: Promise<void> = Promise.resolve();
    let second: Promise<void> = Promise.resolve();
    act(() => {
      first = result.current.forceReinstall();
      second = result.current.forceReinstall();
    });
    await act(async () => {
      answer(true);
      await Promise.all([first, second]);
    });
    expect(mockConfirm).toHaveBeenCalledTimes(1);
    expect(calls("mtproto_reinstall_clean")).toHaveLength(1);
  });

  it("a declined confirm releases the guard: the next action runs", async () => {
    mockConfirm.mockResolvedValueOnce(false);
    handlers.mtproto_start = async () => makeStatus();
    const { result } = await mount();
    await act(async () => {
      await result.current.forceReinstall();
    });
    expect(calls("mtproto_reinstall_clean")).toHaveLength(0);
    await act(async () => {
      await result.current.start();
    });
    expect(calls("mtproto_start")).toHaveLength(1);
  });

  it("while an upgrade runs every other server-changing action invokes nothing", async () => {
    let finish: (s: unknown) => void = () => {};
    handlers.mtproto_upgrade = () => new Promise((resolve) => { finish = resolve; });
    const { result } = await mount();
    let upgrading: Promise<void> = Promise.resolve();
    act(() => {
      upgrading = result.current.upgrade();
    });
    await vi.waitFor(() => expect(result.current.anyBusy).toBe(true));
    mockConfirm.mockClear();
    await act(async () => {
      await result.current.upgrade();
      await result.current.setFixEnabled(false);
      await result.current.start();
      await result.current.stop();
      await result.current.forceReinstall();
      await result.current.reinstallWithDomain();
      await result.current.replaceForeign();
      await result.current.requestUninstall();
      await result.current.install(8443);
    });
    for (const cmd of [
      "mtproto_set_fix", "mtproto_start", "mtproto_stop", "mtproto_reinstall_clean",
      "mtproto_probe_foreign", "mtproto_replace_foreign", "mtproto_uninstall", "mtproto_install",
    ]) {
      expect(calls(cmd), cmd).toHaveLength(0);
    }
    expect(calls("mtproto_upgrade")).toHaveLength(1);
    expect(mockConfirm).not.toHaveBeenCalled();
    await act(async () => {
      finish(makeStatus());
      await upgrading;
    });
    expect(result.current.anyBusy).toBe(false);
  });

  it("anyBusy is true while the fix switch runs and false afterwards", async () => {
    let finish: (s: unknown) => void = () => {};
    handlers.mtproto_set_fix = () => new Promise((resolve) => { finish = resolve; });
    const { result } = await mount();
    expect(result.current.anyBusy).toBe(false);
    let pending: Promise<void> = Promise.resolve();
    act(() => {
      pending = result.current.setFixEnabled(false);
    });
    await vi.waitFor(() => expect(result.current.anyBusy).toBe(true));
    await act(async () => {
      finish(makeStatus({ fixState: "off" }));
      await pending;
    });
    expect(result.current.anyBusy).toBe(false);
  });

  it("the guard is released after a failed action", async () => {
    handlers.mtproto_stop = async () => { throw new Error("MTPROTO_SERVICE_ERROR"); };
    handlers.mtproto_start = async () => makeStatus();
    const { result } = await mount();
    await act(async () => {
      await result.current.stop();
    });
    await act(async () => {
      await result.current.start();
    });
    expect(calls("mtproto_start")).toHaveLength(1);
  });

  describe("after a failed upgrade (UI-WR-04)", () => {
    it("MTPROTO_UPGRADE_FAILED|verify reads the server again and keeps the failure", async () => {
      handlers.mtproto_upgrade = async () => { throw new Error("MTPROTO_UPGRADE_FAILED|verify"); };
      const onServerChanged = vi.fn();
      const { result } = await mount(onServerChanged);
      const before = calls("mtproto_get_status").length;
      await act(async () => {
        await result.current.upgrade();
      });
      await vi.waitFor(() => expect(calls("mtproto_get_status").length).toBe(before + 1));
      expect(result.current.upgradeFailure?.kind).toBe("restored");
      expect(onServerChanged).not.toHaveBeenCalled();
    });

    it("MTPROTO_UPGRADE_RESTORE_FAILED also tells the Overview once", async () => {
      handlers.mtproto_upgrade = async () => { throw new Error("MTPROTO_UPGRADE_RESTORE_FAILED"); };
      const onServerChanged = vi.fn();
      const { result } = await mount(onServerChanged);
      const before = calls("mtproto_get_status").length;
      await act(async () => {
        await result.current.upgrade();
      });
      await vi.waitFor(() => expect(calls("mtproto_get_status").length).toBe(before + 1));
      expect(result.current.upgradeFailure?.kind).toBe("restore_failed");
      expect(onServerChanged).toHaveBeenCalledTimes(1);
    });

    // 39-43 (G-39-16): a cut connection is its own failure kind; the pooled SSH session is dead,
    // so it is closed first and the re-read opens a fresh one, without the «checking» subtitle.
    it("MTPROTO_UPGRADE_FAILED|connection is connection_lost, resets the pool, and re-reads silently", async () => {
      handlers.mtproto_upgrade = async () => { throw new Error("MTPROTO_UPGRADE_FAILED|connection"); };
      const { result } = await mount();
      const before = calls("mtproto_get_status").length;
      let release: (s: unknown) => void = () => {};
      handlers.mtproto_get_status = () => new Promise((resolve) => { release = resolve; });
      await act(async () => {
        await result.current.upgrade();
      });
      await vi.waitFor(() => expect(calls("mtproto_get_status").length).toBe(before + 1));
      expect(result.current.loading).toBe(false);
      expect(result.current.upgradeFailure?.kind).toBe("connection_lost");
      expect(result.current.error).toBeNull();
      expect(mockPushSuccess).not.toHaveBeenCalledWith(expect.anything(), "error", expect.anything());
      const order = mockInvoke.mock.calls.map((c) => c[0]);
      const disconnectAt = order.lastIndexOf("ssh_drop_connection");
      expect(disconnectAt).toBeGreaterThan(-1);
      expect(disconnectAt).toBeLessThan(order.lastIndexOf("mtproto_get_status"));
      await act(async () => {
        release(makeStatus({ needsUpgrade: true }));
      });
      expect(result.current.loading).toBe(false);
      expect(result.current.status?.installed).toBe(true);
    });

    it("a failed pool reset does not stop the re-read", async () => {
      handlers.mtproto_upgrade = async () => { throw new Error("MTPROTO_UPGRADE_FAILED|connection"); };
      handlers.ssh_drop_connection = async () => { throw new Error("no session"); };
      const { result } = await mount();
      const before = calls("mtproto_get_status").length;
      await act(async () => {
        await result.current.upgrade();
      });
      await vi.waitFor(() => expect(calls("mtproto_get_status").length).toBe(before + 1));
      expect(result.current.upgradeFailure?.kind).toBe("connection_lost");
    });

    it("MTPROTO_UPGRADE_RESTORE_FAILED|connection is restore_failed with the connection part and resets the pool", async () => {
      handlers.mtproto_upgrade = async () => { throw new Error("MTPROTO_UPGRADE_RESTORE_FAILED|connection"); };
      const onServerChanged = vi.fn();
      const { result } = await mount(onServerChanged);
      await act(async () => {
        await result.current.upgrade();
      });
      expect(result.current.upgradeFailure?.kind).toBe("restore_failed");
      expect(result.current.upgradeFailure?.partKey).toBe("connection");
      expect(calls("ssh_drop_connection")).toHaveLength(1);
      expect(onServerChanged).toHaveBeenCalledTimes(1);
    });

    it("MTPROTO_UPGRADE_FIX_FAILED stays fix_only and does not reset the pool", async () => {
      handlers.mtproto_upgrade = async () => { throw new Error("MTPROTO_UPGRADE_FIX_FAILED"); };
      const { result } = await mount();
      await act(async () => {
        await result.current.upgrade();
      });
      expect(result.current.upgradeFailure?.kind).toBe("fix_only");
      expect(calls("ssh_drop_connection")).toHaveLength(0);
    });

    it("any other failed upgrade keeps the last status on screen: loading stays false", async () => {
      handlers.mtproto_upgrade = async () => { throw new Error("MTPROTO_UPGRADE_FAILED|verify"); };
      const { result } = await mount();
      const before = calls("mtproto_get_status").length;
      let release: (s: unknown) => void = () => {};
      handlers.mtproto_get_status = () => new Promise((resolve) => { release = resolve; });
      await act(async () => {
        await result.current.upgrade();
      });
      await vi.waitFor(() => expect(calls("mtproto_get_status").length).toBe(before + 1));
      expect(result.current.loading).toBe(false);
      await act(async () => {
        release(makeStatus());
      });
    });

    it("an unclassified error (the connection dropped) reads the server again and keeps the error", async () => {
      handlers.mtproto_upgrade = async () => { throw new Error("ssh: connection reset"); };
      const { result } = await mount();
      const before = calls("mtproto_get_status").length;
      await act(async () => {
        await result.current.upgrade();
      });
      await vi.waitFor(() => expect(calls("mtproto_get_status").length).toBe(before + 1));
      expect(result.current.upgradeFailure).toBeNull();
      expect(result.current.error).not.toBeNull();
    });
  });

  // R2-UI-WR-01: the "could not restore" failure describes the proxy that was on the server when
  // the upgrade failed. Any later successful change makes that statement untrue.
  describe("a later successful change drops the restore failure (R2-UI-WR-01)", () => {
    const SUGGEST = { domain: "vpn.example.com", result: "unsupported", suggestedDomain: "front.example.com", isIp: false };
    const FOREIGN_PROBE = {
      installed: true,
      managedByUs: false,
      readable: true,
      port: 8443,
      userCount: 1,
      mekoRules: false,
      mekoSysctl: false,
      hasMssOrSynlimit: false,
    };

    async function mountWithRestoreFailure() {
      handlers.mtproto_upgrade = async () => { throw new Error("MTPROTO_UPGRADE_RESTORE_FAILED"); };
      handlers.mtproto_check_domain = async () => SUGGEST;
      const hook = await mount();
      await act(async () => {
        await hook.result.current.checkDomain();
      });
      await act(async () => {
        await hook.result.current.upgrade();
      });
      await vi.waitFor(() => expect(hook.result.current.upgradeFailure?.kind).toBe("restore_failed"));
      return hook;
    }

    it("a successful uninstall clears it", async () => {
      handlers.mtproto_uninstall = async () => null;
      const { result } = await mountWithRestoreFailure();
      await act(async () => {
        await result.current.requestUninstall();
      });
      await vi.waitFor(() => expect(result.current.status?.installed).toBe(false));
      expect(result.current.upgradeFailure).toBeNull();
    });

    it("a failed uninstall keeps it: the proxy is still there", async () => {
      handlers.mtproto_uninstall = async () => { throw new Error("MTPROTO_SERVICE_ERROR"); };
      const { result } = await mountWithRestoreFailure();
      await act(async () => {
        await result.current.requestUninstall();
      });
      expect(result.current.upgradeFailure?.kind).toBe("restore_failed");
    });

    it("a successful install clears it", async () => {
      handlers.mtproto_install = async () => makeStatus();
      const { result } = await mountWithRestoreFailure();
      await act(async () => {
        await result.current.install(8443);
      });
      expect(result.current.upgradeFailure).toBeNull();
    });

    it("a successful reinstall with the suggested domain clears it", async () => {
      handlers.mtproto_reinstall_clean = async () => makeStatus();
      const { result } = await mountWithRestoreFailure();
      await act(async () => {
        await result.current.reinstallWithDomain();
      });
      expect(calls("mtproto_reinstall_clean")).toHaveLength(1);
      expect(result.current.upgradeFailure).toBeNull();
    });

    it("a successful foreign replacement clears it", async () => {
      handlers.mtproto_probe_foreign = async () => FOREIGN_PROBE;
      handlers.mtproto_replace_foreign = async () => makeStatus();
      const { result } = await mountWithRestoreFailure();
      await act(async () => {
        await result.current.replaceForeign();
      });
      expect(calls("mtproto_replace_foreign")).toHaveLength(1);
      expect(result.current.upgradeFailure).toBeNull();
    });
  });

  describe("the Overview follows install and uninstall (UI-WR-05)", () => {
    it("a successful uninstall tells the Overview once", async () => {
      handlers.mtproto_uninstall = async () => null;
      const onServerChanged = vi.fn();
      const { result } = await mount(onServerChanged);
      await act(async () => {
        await result.current.requestUninstall();
      });
      await vi.waitFor(() => expect(result.current.status?.installed).toBe(false));
      expect(onServerChanged).toHaveBeenCalledTimes(1);
    });

    it("a failed uninstall does not", async () => {
      handlers.mtproto_uninstall = async () => { throw new Error("MTPROTO_SERVICE_ERROR"); };
      const onServerChanged = vi.fn();
      const { result } = await mount(onServerChanged);
      await act(async () => {
        await result.current.requestUninstall();
      });
      expect(onServerChanged).not.toHaveBeenCalled();
    });

    it("a successful install tells the Overview once", async () => {
      handlers.mtproto_get_status = async () => makeStatus({ installed: false, active: false });
      handlers.mtproto_install = async () => makeStatus();
      const onServerChanged = vi.fn();
      const hook = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess, onServerChanged));
      await vi.waitFor(() => expect(hook.result.current.statusSettled).toBe(true));
      await act(async () => {
        await hook.result.current.install(8443);
      });
      expect(hook.result.current.status?.installed).toBe(true);
      expect(onServerChanged).toHaveBeenCalledTimes(1);
    });

    it("a failed install does not", async () => {
      handlers.mtproto_get_status = async () => makeStatus({ installed: false, active: false });
      handlers.mtproto_install = async () => { throw new Error("MTPROTO_PORT_BUSY|8443|nginx"); };
      const onServerChanged = vi.fn();
      const hook = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess, onServerChanged));
      await vi.waitFor(() => expect(hook.result.current.statusSettled).toBe(true));
      await act(async () => {
        await hook.result.current.install(8443);
      });
      expect(onServerChanged).not.toHaveBeenCalled();
    });
  });
});

// ─── Phase 39-80 (G-39-51): link polling only for the app's own proxy, never mid-action ───

describe("useMtProtoState — link polling (G-39-51)", () => {
  type Handler = (args: Record<string, unknown>) => Promise<unknown> | unknown;
  let handlers: Record<string, Handler>;
  const statusCalls = () => mockInvoke.mock.calls.filter((c) => c[0] === "mtproto_get_status");
  const LINK = "tg://proxy?server=1.2.3.4&port=8443&secret=ee11223344";

  beforeEach(() => {
    localStorage.clear();
    vi.clearAllMocks();
    vi.useFakeTimers();
    mockConfirm.mockResolvedValue(true);
    mockListen.mockResolvedValue(() => {});
    handlers = {};
    mockInvoke.mockImplementation(async (cmd: string, args: Record<string, unknown>) => {
      if (handlers[cmd]) return handlers[cmd](args);
      return null;
    });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  async function advance(ms: number) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  }

  async function mount() {
    const hook = renderHook(() => useMtProtoState(mockSshParams, mockPushSuccess));
    await advance(0);
    expect(hook.result.current.statusSettled).toBe(true);
    return hook;
  }

  it("a foreign proxy without a link starts no link polling", async () => {
    handlers.mtproto_get_status = () => makeStatus({ managedByUs: false, proxy_link: "" });
    await mount();
    await advance(10_000);
    expect(statusCalls()).toHaveLength(1);
  });

  it("a legacy MTProxy without a link starts no link polling", async () => {
    handlers.mtproto_get_status = () =>
      makeStatus({ managedByUs: false, legacyMtproxy: true, proxy_link: "" });
    await mount();
    await advance(10_000);
    expect(statusCalls()).toHaveLength(1);
  });

  it("an app proxy without a link still polls until the link arrives", async () => {
    let answers = 0;
    handlers.mtproto_get_status = () => {
      answers += 1;
      return makeStatus({ proxy_link: answers === 1 ? "" : LINK });
    };
    const { result } = await mount();
    expect(result.current.status?.proxy_link).toBe("");
    await advance(3_100);
    expect(result.current.status?.proxy_link).toBe(LINK);
    const after = statusCalls().length;
    await advance(6_000);
    expect(statusCalls()).toHaveLength(after);
  });

  it("a poll answer that lands while an action runs does not change the status", async () => {
    let first = true;
    let answerPoll: (s: MtProtoStatus) => void = () => {};
    handlers.mtproto_get_status = () => {
      if (first) {
        first = false;
        return makeStatus({ proxy_link: "" });
      }
      return new Promise<MtProtoStatus>((resolve) => { answerPoll = resolve; });
    };
    let finishReinstall: (s: MtProtoStatus) => void = () => {};
    handlers.mtproto_reinstall_clean = () =>
      new Promise<MtProtoStatus>((resolve) => { finishReinstall = resolve; });
    const { result } = await mount();

    // The poll request goes out, then an action starts before its answer arrives.
    await advance(3_100);
    expect(statusCalls()).toHaveLength(2);
    let action: Promise<void> = Promise.resolve();
    await act(async () => {
      action = result.current.forceReinstall();
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(calls("mtproto_reinstall_clean")).toHaveLength(1);

    // A half-changed server answer lands mid-run.
    await act(async () => {
      answerPoll(makeStatus({ managedByUs: false, active: false, proxy_link: LINK }));
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current.status?.managedByUs).toBe(true);
    expect(result.current.status?.active).toBe(true);
    await advance(3_100);
    expect(result.current.status?.managedByUs).toBe(true);
    expect(result.current.status?.active).toBe(true);
    expect(localStorage.getItem(STORAGE_KEY)).toBeNull();

    // The action sets the final status itself.
    await act(async () => {
      finishReinstall(makeStatus({ secret: "ee99" }));
      await action;
    });
    expect(result.current.status?.secret).toBe("ee99");

    function calls(cmd: string) {
      return mockInvoke.mock.calls.filter((c) => c[0] === cmd);
    }
  });
});
