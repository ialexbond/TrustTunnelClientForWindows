import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { StrictMode } from "react";
import { renderHook, act } from "@testing-library/react";
import { __resetAdguardWaitForTests, useAdguardWait } from "./useAdguardWait";
import { __resetNetworkWaitForTests, useConnectWait } from "./useConnectWait";
import { useAutoConnect } from "./useAutoConnect";
import ru from "../i18n/locales/ru.json";
import en from "../i18n/locales/en.json";
import type { VpnConfig, VpnStatus } from "../types";

// Mock @tauri-apps/api/core
const mockInvoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

const baseConfig: VpnConfig = {
  configPath: "/config.json",
  logLevel: "info",
} as VpnConfig;

// Phase 11 (P11-03): the auto-connect target is now the MANIFEST's last-used config,
// resolved via list_configs — NOT config.configPath. Most tests mock list_configs to
// return this single entry whose path matches the legacy "/config.json" so the existing
// connect-target assertions still read "/config.json" (now sourced from the manifest).
const LAST_USED_LIST = [
  { id: "id-1", path: "/config.json", last_used: true },
];

const setStatus = vi.fn();
const setError = vi.fn();
// 30.1 defect 1: the hook now localizes a rejected `vpn_connect` through the shared reason-code
// map, so it needs an i18n instance. A minimal stub is enough here — every error these tests throw
// is an ordinary Error, which `localizeVpnError` passes through UNCHANGED without calling `t`; the
// mapping itself is asserted in vpnEventHelpers.test.ts against the real bundle.
const testI18n = { t: (key: string) => key } as unknown as Parameters<
  typeof useAutoConnect
>[0]["i18n"];
// G-32-8: the in-window announcement channel (App wires it to the SnackBar push). Injected, so the
// hook keeps no coupling to a UI context.
const notify = vi.fn();
// WR-01 (03.1): App hands the hook a callback that arms the pending «last used» stamp, so the launch
// connect settles the manifest marker on its own `connected` edge like every other window connect.
const armLastUsedStamp = vi.fn();
// IN-01 (03.1 round 4): the matching drop, called when the launch connect is refused.
const dropLastUsedStamp = vi.fn();

// AUDIT-2026-06-11 #15/#23: the harness now supports rerendering with a changed
// `status` (the live value App passes every render — feeds the hook's statusRef)
// and a changed `config` (whose configPath change cancels an in-flight wait).
const renderAutoConnect = (
  initialProps: { status: VpnStatus; config: VpnConfig } = {
    status: "disconnected",
    config: baseConfig,
  },
) =>
  renderHook(
    ({ status, config }: { status: VpnStatus; config: VpnConfig }) =>
      useAutoConnect({
        config,
        status,
        setStatus,
        setError,
        notify,
        armLastUsedStamp,
        dropLastUsedStamp,
        i18n: testI18n,
      }),
    { initialProps },
  );

/** Drain the post-1500ms async poll/connect microtask chain under fake timers. */
const flush = async () => {
  // Run the 1500ms mount delay timer.
  await act(async () => {
    await vi.advanceTimersByTimeAsync(1600);
  });
  // Run any bounded poll-interval timers + their awaited probes.
  await act(async () => {
    await vi.advanceTimersByTimeAsync(35_000);
  });
};

beforeEach(() => {
  vi.clearAllMocks();
  localStorage.clear();
  __resetAdguardWaitForTests();
  __resetNetworkWaitForTests();
  vi.useFakeTimers();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("useAutoConnect — T-22 B3 boot guard", () => {
  // G-32-9: an ABSENT key means what the Settings screen already shows for it — ENABLED.
  //
  // This test used to assert the opposite, and it was the defect written down as a contract: the
  // screen painted the switch ON from `APP_SETTINGS_DEFAULTS.autoConnectOnLaunch` while this hook
  // required the literal "true" and stood down. Both readings cannot be right, and the screen is
  // the promise, so the hook is what changed.
  it("auto-connects when the key is ABSENT (the default the Settings screen shows)", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });
    renderAutoConnect();
    await flush();
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
  });

  it("does nothing when tt_auto_connect is explicitly false", async () => {
    localStorage.setItem("tt_auto_connect", "false");
    mockInvoke.mockResolvedValue(null);
    renderAutoConnect();
    await flush();
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
  });

  it("connects when the network is ready on the first probe", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(mockInvoke).toHaveBeenCalledWith("network_ready");
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
    // Phase 13 (Pitfall 2): the launch auto-connect marks the AutoConnectLaunch origin so the next
    // Rust `Connected` edge emits «Автоподключение при запуске» (camelCase serde wire value).
    expect(mockInvoke).toHaveBeenCalledWith("set_pending_connect_origin", {
      origin: "autoConnectLaunch",
    });
  });

  it("marks the AutoConnectLaunch origin in Rust right BEFORE vpn_connect (Phase 13, Pitfall 2)", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    // Record, at the moment vpn_connect is invoked, whether the origin mark already fired — proving
    // the mark PRECEDES the launch connect (and only the guarded launch path, not a manual connect).
    let originMarkedBeforeConnect = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      if (cmd === "vpn_connect") {
        originMarkedBeforeConnect = mockInvoke.mock.calls.some(
          (c) =>
            c[0] === "set_pending_connect_origin" &&
            (c[1] as { origin?: string })?.origin === "autoConnectLaunch",
        );
        return null;
      }
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
    expect(originMarkedBeforeConnect).toBe(true);
  });

  it("starts the connect without a probe of its own", async () => {
    // The core measures the round trip at the connect; a probe here only delayed it by up to 1.5 s.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await flush();

    const names = mockInvoke.mock.calls.map((c) => c[0]);
    expect(names).toContain("vpn_connect");
    expect(names.filter((name) => String(name).includes("ping"))).toEqual([]);
  });

  // CONN-DNS-03: AdGuard resets every connection while it starts.
  async function runWithAdguard(answer: () => boolean) {
    const calls: string[] = [];
    mockInvoke.mockImplementation(async (cmd: string) => {
      calls.push(cmd);
      if (cmd === "network_ready") return true;
      if (cmd === "adguard_settled") return answer();
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });
    localStorage.setItem("tt_auto_connect", "true");
    renderAutoConnect();
    return calls;
  }
  const pass = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));

  it("waits while AdGuard is starting and connects once it is up", async () => {
    let asked = 0;
    const calls = await runWithAdguard(() => ++asked > 3);

    await pass(1500 + 2000);
    expect(calls).not.toContain("vpn_connect");
    await pass(3000);
    expect(calls).toContain("vpn_connect");
    expect(mockInvoke).toHaveBeenCalledWith(
      "write_activity_log",
      expect.objectContaining({
        message: "autoconnect.adguard_wait",
        details: expect.stringContaining("settled=true"),
      }),
    );
  });

  it("says on the screen that it waits for AdGuard, and stops saying it when it connects", async () => {
    let up = false;
    const calls = await runWithAdguard(() => up);
    const { result } = renderHook(() => useAdguardWait("connecting"));
    expect(result.current).toBe(false);

    await pass(1500 + 2000);
    expect(result.current).toBe(true);
    up = true;
    await pass(2000);
    expect(calls).toContain("vpn_connect");
    expect(result.current).toBe(false);
  });

  it("connects anyway when AdGuard never settles within its bound", async () => {
    const calls = await runWithAdguard(() => false);
    const { result } = renderHook(() => useAdguardWait("connecting"));

    await pass(1500 + 25_000);
    expect(calls).not.toContain("vpn_connect");
    await pass(10_000);
    expect(calls).toContain("vpn_connect");
    expect(result.current).toBe(false);
  });

  it("stops waiting and returns to idle when the user cancels during the wait", async () => {
    const calls: string[] = [];
    mockInvoke.mockImplementation(async (cmd: string) => {
      calls.push(cmd);
      if (cmd === "network_ready") return true;
      if (cmd === "adguard_settled") return false;
      if (cmd === "check_vpn_status_full") return { status: "disconnected" };
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });
    localStorage.setItem("tt_auto_connect", "true");
    const { rerender } = renderAutoConnect();
    const { result } = renderHook(() => useAdguardWait("connecting"));
    await pass(1500 + 1500);
    expect(result.current).toBe(true);
    rerender({ status: "disconnecting", config: baseConfig });
    await pass(2000);

    expect(result.current).toBe(false);
    expect(calls).not.toContain("vpn_connect");
    const last = setStatus.mock.calls[setStatus.mock.calls.length - 1]?.[0] as (s: VpnStatus) => VpnStatus;
    expect(last("disconnecting")).toBe("disconnected");
    expect(last("connected")).toBe("connected");
  });

  it("does not connect when the user cancels during the last call before the connect", async () => {
    const calls: string[] = [];
    let endStamp: (value: unknown) => void = () => {};
    mockInvoke.mockImplementation(async (cmd: string) => {
      calls.push(cmd);
      if (cmd === "network_ready" || cmd === "adguard_settled") return true;
      if (cmd === "check_vpn_status_full") return { status: "disconnected" };
      if (cmd === "list_configs") return LAST_USED_LIST;
      if (cmd === "set_pending_connect_origin" && !calls.includes("stamped")) {
        calls.push("stamped");
        return new Promise((resolve) => (endStamp = resolve));
      }
      return null;
    });
    localStorage.setItem("tt_auto_connect", "true");
    const { rerender } = renderAutoConnect();
    await pass(1500 + 500);
    expect(calls).toContain("stamped");

    rerender({ status: "disconnecting", config: baseConfig });
    await act(async () => endStamp(null));
    await pass(500);

    expect(calls).not.toContain("vpn_connect");
    expect(armLastUsedStamp).not.toHaveBeenCalled();
    const last = setStatus.mock.calls[setStatus.mock.calls.length - 1]?.[0] as (s: VpnStatus) => VpnStatus;
    expect(last("disconnecting")).toBe("disconnected");
  });

  it("returns to idle when the profile changes just before the connect", async () => {
    const calls: string[] = [];
    let endList: (value: unknown) => void = () => {};
    mockInvoke.mockImplementation(async (cmd: string) => {
      calls.push(cmd);
      if (cmd === "network_ready" || cmd === "adguard_settled") return true;
      if (cmd === "check_vpn_status_full") return { status: "disconnected" };
      if (cmd === "list_configs") return new Promise((resolve) => (endList = resolve));
      return null;
    });
    localStorage.setItem("tt_auto_connect", "true");
    const { rerender } = renderAutoConnect();
    await pass(1500 + 500);
    rerender({ status: "connecting", config: { ...baseConfig, configPath: "/other.json" } });
    await act(async () => endList(LAST_USED_LIST));
    await pass(500);

    expect(calls).not.toContain("vpn_connect");
    const last = setStatus.mock.calls[setStatus.mock.calls.length - 1]?.[0] as (s: VpnStatus) => VpnStatus;
    expect(last("connecting")).toBe("disconnected");
  });

  it("stands down when the tray started a connect during the wait", async () => {
    const calls: string[] = [];
    mockInvoke.mockImplementation(async (cmd: string) => {
      calls.push(cmd);
      if (cmd === "network_ready" || cmd === "adguard_settled") return true;
      if (cmd === "check_vpn_status_full") return { status: "connecting" };
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });
    localStorage.setItem("tt_auto_connect", "true");
    renderAutoConnect();
    await pass(1500 + 500);

    expect(calls).not.toContain("vpn_connect");
    expect(calls).not.toContain("set_pending_connect_origin");
  });

  it("does not mention AdGuard when there was nothing to wait for", async () => {
    const calls = await runWithAdguard(() => true);

    await pass(1500 + 500);
    expect(calls).toContain("vpn_connect");
    expect(mockInvoke).not.toHaveBeenCalledWith(
      "write_activity_log",
      expect.objectContaining({ message: "autoconnect.adguard_wait" }),
    );
  });

  it("WAITS while network_ready is false, then connects once it returns true (boot guard)", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    let ready = false;
    const probeCalls: number[] = [];
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") {
        probeCalls.push(Date.now());
        return ready;
      }
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();

    // Fire the 1500ms mount delay → first probe runs, returns false → no connect yet.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1600);
    });
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());

    // Network comes up; advance past one poll interval → next probe returns true.
    ready = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(probeCalls.length).toBeGreaterThanOrEqual(2);
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
  });

  it("connects anyway after the bounded budget if the network never comes up", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return false; // never ready
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await flush();

    // Captive-net philosophy: after the bounded wait it connects regardless.
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
  });

  it("proceeds immediately when the network_ready probe is unavailable (throws)", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") throw new Error("unknown command");
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
  });
});

// AUTOCONNECT-NO-NET-01: the PC started without any network and got one minutes later. The bounded
// wait ran out, the core ended at once without a way out, and nothing connected after that.
describe("useAutoConnect — a PC without a way out", () => {
  const pass = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
  const HOUR = 3_600_000;

  /** A PC whose network, AdGuard and backend answer as `pc` says at that moment. */
  function boot(status: VpnStatus = "connecting", list: unknown = LAST_USED_LIST, config = baseConfig) {
    const pc = {
      ready: false,
      wayOut: false as unknown,
      settled: true,
      backend: "disconnected" as VpnStatus,
      renamedTo: null as string | null,
    };
    const calls: string[] = [];
    mockInvoke.mockImplementation(async (cmd: string) => {
      calls.push(cmd);
      if (cmd === "network_ready") return pc.ready;
      if (cmd === "network_way_out") return pc.wayOut;
      if (cmd === "adguard_settled") return pc.settled;
      if (cmd === "check_vpn_status_full") return { status: pc.backend };
      if (cmd === "list_configs") return list;
      if (cmd === "moved_profile_path") return pc.renamedTo;
      return null;
    });
    localStorage.setItem("tt_auto_connect", "true");
    const view = renderAutoConnect({ status: "disconnected", config });
    const screen = renderHook(() => useConnectWait("connecting"));
    const show = (next: VpnStatus, shown = config) => view.rerender({ status: next, config: shown });
    const start = async () => {
      await pass(1500);
      show(status);
    };
    return { pc, calls, show, start, waitsFor: () => screen.result.current };
  }
  const logged = (message: string) =>
    mockInvoke.mock.calls
      .filter((c) => c[0] === "write_activity_log" && (c[1] as { message: string }).message === message)
      .map((c) => (c[1] as { details: string | null }).details);
  const lastMark = () =>
    setStatus.mock.calls[setStatus.mock.calls.length - 1]?.[0] as (s: VpnStatus) => VpnStatus;

  it("waits for the network however late it comes, says so, and connects once", async () => {
    const { pc, calls, start, waitsFor } = boot();
    await start();
    await pass(1000);
    expect(waitsFor()).toBe("status.network_wait");
    await pass(2 * HOUR);
    expect(calls).not.toContain("vpn_connect");
    expect(waitsFor()).toBe("status.network_wait");

    pc.wayOut = true;
    pc.ready = true;
    await pass(3000);
    expect(calls.filter((cmd) => cmd === "vpn_connect")).toHaveLength(1);
    expect(waitsFor()).toBeNull();
    await pass(HOUR);
    expect(calls.filter((cmd) => cmd === "vpn_connect")).toHaveLength(1);
  });

  it("gives the network that came late its seconds, and asks AdGuard after that", async () => {
    const { pc, calls, start, waitsFor } = boot();
    await start();
    await pass(HOUR);
    calls.length = 0;
    pc.wayOut = true; // the adapter is there, the network behind it does not answer yet
    pc.settled = false;
    await pass(10_000);
    expect(calls).not.toContain("vpn_connect");
    expect(calls).not.toContain("adguard_settled");
    expect(waitsFor()).toBe("status.network_wait");

    pc.ready = true;
    await pass(3000);
    expect(waitsFor()).toBe("status.adguard_wait");
    expect(calls).not.toContain("vpn_connect");
    pc.settled = true;
    await pass(2000);
    expect(calls).toContain("vpn_connect");
  });

  it("goes on waiting when the network is gone again before it answered", async () => {
    const { pc, calls, start } = boot();
    await start();
    await pass(HOUR);
    pc.wayOut = true;
    await pass(5000);
    pc.wayOut = false;
    await pass(HOUR);
    expect(calls).not.toContain("vpn_connect");
    expect(logged("autoconnect.network_wait")).toHaveLength(3); // started, ended, started

    pc.wayOut = true;
    pc.ready = true;
    await pass(3000);
    expect(calls).toContain("vpn_connect");
  });

  it("asks for the way to the server it is going to connect to", async () => {
    // The start of the app renamed the profile, and the window still names the old file.
    const renamed = { ...baseConfig, configPath: "/config.conf" };
    const { pc, start, waitsFor } = boot("connecting", LAST_USED_LIST, renamed);
    pc.renamedTo = "/config.json";
    await start();
    await pass(35_000);
    expect(mockInvoke).toHaveBeenCalledWith("network_way_out", { configPath: "/config.json" });
    expect(mockInvoke).not.toHaveBeenCalledWith("network_way_out", { configPath: "/config.conf" });
    expect(waitsFor()).toBe("status.network_wait");
  });

  it("waits for nothing when there is no server to connect to", async () => {
    const { calls, start, waitsFor } = boot("connecting", []);
    await start();
    await pass(35_000);
    expect(calls).not.toContain("network_way_out");
    expect(logged("autoconnect.network_wait")).toEqual([]);
    expect(waitsFor()).toBeNull();
    expect(notify).toHaveBeenCalledTimes(1);
    expect(lastMark()("connecting")).toBe("disconnected");
  });

  it("does not wait without a bound for a server that the window does not show", async () => {
    // No card, no «Отмена»: only the end of the attempt gives the user the window back.
    const { calls, start } = boot("connecting", LAST_USED_LIST, { ...baseConfig, configPath: "" });
    await start();
    await pass(35_000);
    expect(calls).toContain("vpn_connect");
    expect(logged("autoconnect.network_wait")).toEqual([]);
  });

  it("connects after the bound into a network that is there and does not answer", async () => {
    const { pc, calls, start } = boot();
    pc.wayOut = true;
    await start();
    await pass(25_000);
    expect(calls).not.toContain("vpn_connect");
    await pass(10_000);
    expect(calls).toContain("vpn_connect");
    expect(logged("autoconnect.network_wait")).toEqual([]);
  });

  it.each([
    ["a backend without the question", null],
    ["a backend that cannot answer it", undefined],
  ])("does not wait longer because of %s", async (_name, answer) => {
    const { pc, calls, start } = boot();
    pc.wayOut = answer;
    await start();
    await pass(35_000);
    expect(calls).toContain("vpn_connect");
  });

  it.each([
    ["«Отмена»", "cancelled", (t: ReturnType<typeof boot>) => t.show("disconnecting")],
    [
      "another profile",
      "cancelled",
      (t: ReturnType<typeof boot>) => t.show("connecting", { ...baseConfig, configPath: "/b.json" }),
    ],
    [
      "the switch turned off",
      "toggle_off",
      () => localStorage.setItem("tt_auto_connect", "false"),
    ],
    ["an error on the screen", "status_not_idle", (t: ReturnType<typeof boot>) => t.show("error")],
    [
      "a connect of the tray",
      "backend_busy",
      (t: ReturnType<typeof boot>) => void (t.pc.backend = "connecting"),
    ],
  ])("is over for good after %s", async (_name, reason, act_) => {
    const t = boot();
    await t.start();
    await pass(HOUR);
    act_(t);
    await pass(2000);
    expect(t.waitsFor()).toBeNull();
    expect(mockInvoke).toHaveBeenCalledWith(
      "write_activity_log",
      expect.objectContaining({
        message: `autoconnect.stood_down reason=${reason} stage=no_network`,
      }),
    );
    // Only the window's own mark is taken back, and never one of a connect that runs.
    if (reason !== "backend_busy") {
      expect(lastMark()("connecting")).toBe("disconnected");
      expect(lastMark()("error")).toBe("error");
    } else {
      expect(setStatus).toHaveBeenCalledTimes(1);
    }

    t.pc.wayOut = true;
    t.pc.ready = true;
    t.pc.backend = "disconnected";
    await pass(HOUR);
    expect(t.calls).not.toContain("vpn_connect");
  });

  it("writes two lines about the wait, not one a second", async () => {
    const { pc, start } = boot();
    await start();
    await pass(HOUR);
    expect(logged("autoconnect.network_wait")).toEqual(["state=started"]);
    pc.wayOut = true;
    pc.ready = true;
    await pass(3000);
    expect(logged("autoconnect.network_wait")).toEqual([
      "state=started",
      expect.stringMatching(/^state=ended by=network waited_ms=\d+$/),
    ]);
  });
});

describe("useAutoConnect — AUDIT-2026-06-11 #15 (live-status re-check, no stale closure)", () => {
  it("stands down when the mount snapshot restored a live status before the 1.5s timer fires", async () => {
    // Webview remount with a live tunnel: the snapshot restores "connected" within
    // ~100ms — well inside the 1.5s auto-connect delay. The old guard read `status`
    // from a stale closure (always the initial "disconnected"), so auto-connect fired
    // anyway, clobbered the green status with "connecting" and bounced off the backend
    // R8 «VPN is already running» guard into a STUCK error. The timer callback must
    // re-check the LIVE status (statusRef) and do nothing.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    const { rerender } = renderAutoConnect();
    // Snapshot lands BEFORE the 1.5s timer: App re-renders with the live status.
    rerender({ status: "connected", config: baseConfig });

    await flush();

    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
    // The optimistic "connecting" mark was never written — the green status survives.
    expect(setStatus).not.toHaveBeenCalledWith("connecting");
    expect(setStatus).not.toHaveBeenCalledWith("error");
  });

  it("aborts right before vpn_connect when the status went live DURING the network wait", async () => {
    // The second re-check point: the timer already fired (status "connecting" set
    // optimistically) and the bounded network wait is polling. A live vpn-status
    // event then lands "connected" (e.g. a tray connect / late snapshot). Firing
    // vpn_connect now would hit the backend R8 guard → stuck error. The pre-invoke
    // re-check must bail instead.
    localStorage.setItem("tt_auto_connect", "true");
    let ready = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return ready;
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    const { rerender } = renderAutoConnect();

    // Timer fires → optimistic "connecting" + the wait loop starts (probe false).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1600);
    });
    expect(setStatus).toHaveBeenCalledWith("connecting");

    // A live event commits "connected" mid-wait; App re-renders with it.
    rerender({ status: "connected", config: baseConfig });

    // Network becomes ready → the wait loop exits → pre-invoke re-check must bail.
    ready = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
    expect(setStatus).not.toHaveBeenCalledWith("error");
  });

  it("still connects when the status stays 'disconnected' through the wait (no false stand-down)", async () => {
    // Regression guard for the re-checks themselves: a normal boot (status stays
    // disconnected, network comes up) must still auto-connect exactly as before.
    localStorage.setItem("tt_auto_connect", "true");
    let ready = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return ready;
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1600);
    });
    ready = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
  });
});

describe("useAutoConnect — AUDIT-2026-06-11 #23 (cancel mid-wait rolls back the optimistic 'connecting')", () => {
  it("rolls 'connecting' back to 'disconnected' when cancelled during the network wait", async () => {
    // T-22 B3 boot scenario: timer fired → optimistic "connecting" shown, network not
    // ready yet (wait loop polling). The config path then changes (e.g. the watched
    // config file disappears → useConfigLifecycle clears it) → the effect cleanup
    // cancels the wait. vpn_connect was never invoked, so NO backend event will ever
    // correct the optimistic "connecting" — the old code left it on screen forever.
    // The cancelled exit must roll back our own mark (functional updater).
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return false; // never ready → keeps polling
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    const { rerender } = renderAutoConnect();

    // Timer fires → optimistic "connecting", wait loop starts polling.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1600);
    });
    expect(setStatus).toHaveBeenCalledWith("connecting");
    setStatus.mockClear();

    // The config path changes → effect deps change → cleanup sets cancelled=true.
    rerender({ status: "connecting", config: { ...baseConfig, configPath: "" } });

    // Let the in-flight wait loop wake (≤1s poll sleep) and hit the cancelled exit.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });

    // vpn_connect must never have fired …
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
    // … and the rollback is a FUNCTIONAL updater that only undoes our own mark:
    // "connecting" → "disconnected", but any backend-owned status passes through.
    const updaterCalls = setStatus.mock.calls.filter(
      (c) => typeof c[0] === "function",
    );
    expect(updaterCalls.length).toBeGreaterThanOrEqual(1);
    const updater = updaterCalls[updaterCalls.length - 1][0] as (
      s: VpnStatus,
    ) => VpnStatus;
    expect(updater("connecting")).toBe("disconnected");
    expect(updater("connected")).toBe("connected");
    expect(updater("reconnecting")).toBe("reconnecting");
  });

  it("does NOT roll back when the connect already fired (backend owns the status)", async () => {
    // If cancellation happens AFTER vpn_connect was invoked, the backend is emitting
    // its own vpn-status events — the frontend must not second-guess them. The
    // cancelled rollback only exists on the pre-invoke path.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true; // ready at once → connect fires
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    const { rerender } = renderAutoConnect();
    await flush();
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", expect.anything());
    setStatus.mockClear();

    // Cancel after the fact (config path cleared) — nothing to roll back.
    rerender({ status: "connecting", config: { ...baseConfig, configPath: "" } });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(setStatus).not.toHaveBeenCalled();
  });
});

describe("useAutoConnect — Phase 11 (P11-03 / D-05): targets the manifest last-used config", () => {
  it("connects to the manifest LAST-USED path, NOT config.configPath", async () => {
    // The manifest last-used config is a DIFFERENT file than the app-level
    // config.configPath — proving the target is sourced from list_configs, not the
    // single config path. The list also carries a non-last-used entry that must be
    // ignored.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") {
        return [
          { id: "id-other", path: "/other.json", last_used: false },
          { id: "id-last", path: "/last-used.json", last_used: true },
        ];
      }
      return null;
    });

    renderAutoConnect();
    await flush();

    // Connected the manifest last-used path — NOT the app-level "/config.json".
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/last-used.json",
      logLevel: "info",
    });
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
  });

  it("does NOT connect when the manifest has NO last-used config (clean no-op)", async () => {
    // Empty/none-marked manifest → no target → vpn_connect must never fire and the
    // optimistic "connecting" mark is rolled back to "disconnected".
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return []; // empty manifest — nothing last-used
      if (cmd === "vpn_connect") return null;
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
    // The optimistic "connecting" was rolled back (functional updater), not left stuck.
    expect(setStatus).toHaveBeenCalledWith("connecting");
    const updaterCalls = setStatus.mock.calls.filter(
      (c) => typeof c[0] === "function",
    );
    expect(updaterCalls.length).toBeGreaterThanOrEqual(1);
    const updater = updaterCalls[updaterCalls.length - 1][0] as (
      s: VpnStatus,
    ) => VpnStatus;
    expect(updater("connecting")).toBe("disconnected");
    // setError must NOT have fired — a missing last-used config is not an error.
    expect(setError).not.toHaveBeenCalled();
  });

  it("stands down (no connect, no error) when list_configs throws", async () => {
    // An unreadable manifest is treated as "no target" — auto-connect must not surface
    // a hard error, just quietly stand down.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") throw new Error("manifest read failed");
      if (cmd === "vpn_connect") return null;
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
    expect(setStatus).not.toHaveBeenCalledWith("error");
    expect(setError).not.toHaveBeenCalled();
  });

  it("still honours the network_ready boot-guard before resolving the last-used target", async () => {
    // Boot-guard preserved: while network_ready is false, NEITHER list_configs' result
    // nor vpn_connect should drive a connect; once the network comes up, it connects to
    // the last-used path.
    localStorage.setItem("tt_auto_connect", "true");
    let ready = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return ready;
      if (cmd === "list_configs") return LAST_USED_LIST;
      if (cmd === "vpn_connect") return null;
      return null;
    });

    renderAutoConnect();

    // 1.5s mount delay → first probe false → no connect yet (boot-guard holds).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1600);
    });
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());

    // Network comes up → next probe true → connect to the resolved last-used path.
    ready = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
  });

  it("WR-05: reconciles to the app-level active config when it differs from manifest last-used", async () => {
    // The manifest last-used marker and the app-level active config (config.configPath,
    // what the status panel / Routing tab show as active) can diverge at runtime. When
    // they disagree AND the active path is still a tracked config, auto-connect must
    // target the DISPLAYED active config — not silently reconnect a different server.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") {
        // last_used points at /stale.json, but the app-level active is /config.json,
        // which is ALSO a tracked entry → the active config must win.
        return [
          { id: "id-active", path: "/config.json", last_used: false },
          { id: "id-stale", path: "/stale.json", last_used: true },
        ];
      }
      return null;
    });

    // baseConfig.configPath === "/config.json" — the displayed active config.
    renderAutoConnect();
    await flush();

    // Auto-connect targets the displayed active config, NOT the divergent last-used.
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", {
      configPath: "/stale.json",
      logLevel: "info",
    });
  });

  it("WR-05: falls back to manifest last-used when the app-level active path is not tracked", async () => {
    // If config.configPath is not (or no longer) a manifest entry, the app-level pointer
    // is stale/unknown — fall back to the manifest last-used so auto-connect still works.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") {
        // /config.json (the app-level active) is NOT in the list → cannot reconcile to it.
        return [{ id: "id-last", path: "/last-used.json", last_used: true }];
      }
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/last-used.json",
      logLevel: "info",
    });
  });

  it("preserves the once-guard: a re-render does not trigger a second connect", async () => {
    // The autoConnectDone once-guard must survive the target change — StrictMode / a
    // status re-render must not fire a second auto-connect.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      if (cmd === "vpn_connect") return null;
      return null;
    });

    const { rerender } = renderAutoConnect();
    await flush();

    const connectCallsAfterFirst = mockInvoke.mock.calls.filter(
      (c) => c[0] === "vpn_connect",
    ).length;
    expect(connectCallsAfterFirst).toBe(1);

    // A re-render with the same config must not re-arm auto-connect.
    rerender({ status: "connected", config: baseConfig });
    await flush();

    const connectCallsAfterRerender = mockInvoke.mock.calls.filter(
      (c) => c[0] === "vpn_connect",
    ).length;
    expect(connectCallsAfterRerender).toBe(1);
  });

  // WR-01 (03.1): the launch connect arms the pending «last used» stamp with the config it is about
  // to connect — the reconciled target, not the manifest marker — so App's status effect can stamp
  // it on the `connected` edge. The arm comes right before `vpn_connect`, never on a stand-down.
  it("WR-01: arms the pending stamp with the config it connects, right before vpn_connect", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "vpn_connect") return null;
      if (cmd === "list_configs") {
        // The marker is on /stale.json; the app-level active config (/config.json) wins (WR-05).
        return [
          { id: "id-active", path: "/config.json", last_used: false },
          { id: "id-stale", path: "/stale.json", last_used: true },
        ];
      }
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(armLastUsedStamp).toHaveBeenCalledTimes(1);
    expect(armLastUsedStamp).toHaveBeenCalledWith("/config.json");
    const connectCallIndex = mockInvoke.mock.calls.findIndex((c) => c[0] === "vpn_connect");
    expect(connectCallIndex).toBeGreaterThanOrEqual(0);
    expect(armLastUsedStamp.mock.invocationCallOrder[0]).toBeLessThan(
      mockInvoke.mock.invocationCallOrder[connectCallIndex],
    );
  });

  it("WR-01: does not arm the pending stamp when there is no target to connect", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return [];
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
    expect(armLastUsedStamp).not.toHaveBeenCalled();
  });

  // IN-01 (03.1 round 4): a launch connect that `vpn_connect` refuses drops the stamp it armed. The
  // App's status effect needs a status edge to do that, and the cancelled path below never writes a
  // status at all, so the hook drops it explicitly, naming the path it armed.
  it("IN-01: a rejected vpn_connect drops the stamp it armed, naming that path", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      if (cmd === "vpn_connect") throw new Error("connect failed");
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(armLastUsedStamp).toHaveBeenCalledWith("/config.json");
    expect(dropLastUsedStamp).toHaveBeenCalledTimes(1);
    expect(dropLastUsedStamp).toHaveBeenCalledWith("/config.json");
    expect(setStatus).toHaveBeenCalledWith("error");
  });

  it("IN-01: a vpn_connect that rejects after the effect was cleaned up still drops the stamp", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    let rejectConnect: (e: Error) => void = () => {};
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      if (cmd === "vpn_connect") {
        return new Promise((_resolve, reject) => {
          rejectConnect = reject;
        });
      }
      return null;
    });

    const { rerender } = renderAutoConnect();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1600);
    });
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", expect.anything());
    expect(dropLastUsedStamp).not.toHaveBeenCalled();
    setStatus.mockClear();

    // The active config changes while the connect is in flight: the effect is cleaned up.
    rerender({
      status: "connecting",
      config: { configPath: "/other.json", logLevel: "info" } as VpnConfig,
    });
    await act(async () => {
      rejectConnect(new Error("connect failed"));
    });

    expect(dropLastUsedStamp).toHaveBeenCalledTimes(1);
    expect(dropLastUsedStamp).toHaveBeenCalledWith("/config.json");
    // The cancelled path still writes no error of its own.
    expect(setStatus).not.toHaveBeenCalledWith("error");
  });

  // The backend answers a refused connect with no event, or with an error it already told: without
  // this the window stayed on «Подключение» for ever.
  it.each(["disconnected", "error"])(
    "a vpn_connect that rejects after the effect was cleaned up takes the window's own mark back (backend: %s)",
    async (backend) => {
      localStorage.setItem("tt_auto_connect", "true");
      let rejectConnect: (e: Error) => void = () => {};
      let refused = false;
      mockInvoke.mockImplementation(async (cmd: string) => {
        if (cmd === "network_ready") return true;
        if (cmd === "list_configs") return LAST_USED_LIST;
        if (cmd === "check_vpn_status_full") return { status: refused ? backend : "disconnected" };
        if (cmd === "vpn_connect") {
          return new Promise((_resolve, reject) => {
            rejectConnect = reject;
          });
        }
        return null;
      });

      const { rerender } = renderAutoConnect();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1600);
      });
      expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", expect.anything());
      setStatus.mockClear();
      rerender({
        status: "connecting",
        config: { configPath: "/other.json", logLevel: "info" } as VpnConfig,
      });
      await act(async () => {
        refused = true;
        rejectConnect(new Error("connect failed"));
      });

      expect(setStatus).toHaveBeenCalledTimes(1);
      const back = setStatus.mock.calls[0][0] as (s: VpnStatus) => VpnStatus;
      expect(back("connecting")).toBe("disconnected");
      expect(back("error")).toBe("error");
    },
  );

  it("IN-01: an accepted vpn_connect does not drop the stamp", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(armLastUsedStamp).toHaveBeenCalledTimes(1);
    expect(dropLastUsedStamp).not.toHaveBeenCalled();
  });

  it("WR-01: does not arm the pending stamp when the toggle is off", async () => {
    localStorage.setItem("tt_auto_connect", "false");
    mockInvoke.mockResolvedValue(null);

    renderAutoConnect();
    await flush();

    expect(armLastUsedStamp).not.toHaveBeenCalled();
  });
});

// ─────────────────────────────────────────────────────────────────────────
// The raw-path-comparison class (30.1 class sweep) — site 2 of 3.
//
// WR-05 prefers the APP-LEVEL active config over the manifest's last-used marker,
// so that «what auto-connect reconnects to» equals «what the UI shows active». The
// membership test that gates that preference was a byte `===` against the manifest
// paths, so when the manifest spelled the same file differently the active config
// looked absent from the list and the preference was skipped — auto-connect then
// launched a DIFFERENT server than the one the user sees marked active.
// ─────────────────────────────────────────────────────────────────────────
describe("useAutoConnect — the raw-path-comparison class (30.1, site 2 of 3)", () => {
  it("prefers the app-level active config even when the manifest spells its path differently", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    // The manifest holds two servers in Windows' native spelling and marks A last-used…
    const list = [
      { id: "id-a", path: "C:\\cfg\\a.toml", last_used: true },
      { id: "id-b", path: "C:\\cfg\\b.toml", last_used: false },
    ];
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return list;
      return null;
    });

    // …while the app shows B as active, holding its path in the forward-slash form.
    renderAutoConnect({
      status: "disconnected",
      config: { configPath: "C:/cfg/b.toml", logLevel: "info" } as VpnConfig,
    });
    await flush();

    // Auto-connect must launch the server the user sees active. Before the sweep the membership
    // test failed on the spelling, the preference was skipped, and it launched A instead.
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "C:/cfg/b.toml",
      logLevel: "info",
    });
    // The line says which of the two was taken and never the path: it holds the VPN login (D-29).
    expect(activityMessages()).toContain("autoconnect.connect_invoked target=active");
    expect(activityMessages().join("\n")).not.toContain("cfg");
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", {
      configPath: "C:\\cfg\\a.toml",
      logLevel: "info",
    });
  });
});

// ─────────────────────────────────────────────────────────────────────────
// WR-02 (38-20): the startup move renames the active profile before the window loads.
//
// A 3.2.0 import kept as `client.conf` becomes `client.toml`, and the manifest entry is repointed.
// The app-level pointer still names `client.conf` until useConfigLifecycle repoints it, and the
// launch auto-connect can resolve its target first. Without asking where the file went, the old
// path was absent from the list and auto-connect launched the manifest's last-used server instead
// of the one the user had selected.
// ─────────────────────────────────────────────────────────────────────────
describe("useAutoConnect — WR-02 (38-20): the active profile was moved at startup", () => {
  const MOVED_LIST = [
    { id: "id-other", path: "C:/data/other.toml", last_used: true },
    { id: "id-active", path: "C:/data/client.toml", last_used: false },
  ];
  const STALE_ACTIVE = {
    status: "disconnected" as VpnStatus,
    config: { configPath: "C:/data/client.conf", logLevel: "info" } as VpnConfig,
  };
  const connectTargets = () =>
    mockInvoke.mock.calls
      .filter((c) => c[0] === "vpn_connect")
      .map((c) => (c[1] as { configPath: string }).configPath);

  it("connects the moved active profile, not the manifest's last-used one", async () => {
    mockInvoke.mockImplementation(async (cmd: string, args?: { configPath?: string }) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return MOVED_LIST;
      if (cmd === "moved_profile_path") {
        return args?.configPath === "C:/data/client.conf" ? "C:/data/client.toml" : null;
      }
      return null;
    });

    renderAutoConnect(STALE_ACTIVE);
    await flush();

    expect(mockInvoke).toHaveBeenCalledWith("moved_profile_path", {
      configPath: "C:/data/client.conf",
    });
    expect(connectTargets()).toEqual(["C:/data/client.toml"]);
    expect(armLastUsedStamp).toHaveBeenCalledWith("C:/data/client.toml");
  });

  it("does not ask when the active profile is listed, and connects it as before", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return MOVED_LIST;
      if (cmd === "moved_profile_path") return "C:/data/elsewhere.toml";
      return null;
    });

    renderAutoConnect({
      status: "disconnected",
      config: { configPath: "C:/data/client.toml", logLevel: "info" } as VpnConfig,
    });
    await flush();

    expect(mockInvoke).not.toHaveBeenCalledWith("moved_profile_path", expect.anything());
    expect(connectTargets()).toEqual(["C:/data/client.toml"]);
  });

  it("falls back to the manifest's last-used entry when no move is recorded", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return MOVED_LIST;
      if (cmd === "moved_profile_path") return null;
      return null;
    });

    renderAutoConnect(STALE_ACTIVE);
    await flush();

    expect(connectTargets()).toEqual(["C:/data/other.toml"]);
  });

  it("falls back to the manifest's last-used entry when the lookup fails", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return MOVED_LIST;
      if (cmd === "moved_profile_path") throw new Error("lookup failed");
      return null;
    });

    renderAutoConnect(STALE_ACTIVE);
    await flush();

    // The failure neither drops the target nor surfaces as a connect error.
    expect(connectTargets()).toEqual(["C:/data/other.toml"]);
    expect(setError).not.toHaveBeenCalled();
    expect(setStatus).not.toHaveBeenCalledWith("error");
  });
});

// ─────────────────────────────────────────────────────────────────────────
// G-32-8: every terminal outcome of the launch auto-connect leaves a trace.
//
// The hook used to write NOTHING anywhere — not to activity.log, not to app.log, not even to the
// console. It can stand down in five different ways and from outside all five look identical
// («не подключилось»), so the first complaint about this feature could not be diagnosed at all:
// «the toggle is off» was indistinguishable from «there is no server to connect to» from «the
// core refused». Each outcome now writes ONE line through the existing `write_activity_log` sink,
// in the established `namespace.event key=value` shape.
//
// These assertions are about OBSERVABILITY ONLY. The suites above pin the BEHAVIOUR (the one-shot
// latch, the bounded network poll, the live-status re-check, the last-used resolution) and none of
// them change here — instrumentation that alters the decision it reports is worse than none.
// ─────────────────────────────────────────────────────────────────────────

/** Every `write_activity_log` payload the hook emitted, in call order. */
const activityLines = () =>
  mockInvoke.mock.calls
    .filter((c) => c[0] === "write_activity_log")
    .map((c) => c[1] as { tag: string; message: string; details?: string | null });

/** The `message` field of every activity line (what a person greps for in activity.log). */
const activityMessages = () => activityLines().map((l) => l.message);

describe("useAutoConnect — G-32-8: each outcome is written to activity.log", () => {
  it("records the stand-down when the tt_auto_connect toggle is off (:114)", async () => {
    // The user turned the switch off — a likely reason for «it did not connect», and the one they
    // are most able to fix themselves once they can see it.
    //
    // G-32-9: this used to leave the key ABSENT, back when absent also meant off. It no longer
    // does (absent = the Settings default = ON), so the arrangement now writes the "false" that a
    // deliberate flip of the switch writes.
    localStorage.setItem("tt_auto_connect", "false");
    mockInvoke.mockResolvedValue(null);
    renderAutoConnect();
    await flush();

    expect(activityMessages()).toContain("autoconnect.skipped reason=toggle_off");
    // Still a no-op: observability must not connect anything.
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
  });

  it("writes the toggle-off line ONCE even if the effect re-runs on a config path change", async () => {
    // The effect's dep is `config.configPath`, which legitimately changes a couple of times while
    // the app loads its config at startup. A line per re-run would bury the useful entries.
    localStorage.setItem("tt_auto_connect", "false");
    mockInvoke.mockResolvedValue(null);
    const { rerender } = renderAutoConnect();
    rerender({
      status: "disconnected",
      config: { configPath: "/other.json", logLevel: "info" } as VpnConfig,
    });
    await flush();

    const offLines = activityMessages().filter(
      (m) => m === "autoconnect.skipped reason=toggle_off",
    );
    expect(offLines).toHaveLength(1);
  });

  it("never reaches the toggle-off stand-down when the switch was simply never touched", async () => {
    // G-32-9, stated as the contract that replaced the old one.
    //
    // There used to be a test here asserting `details === "stored=absent"` — that an untouched
    // switch stood DOWN, and that the log line said so. It described the bug faithfully and
    // pinned it in place: the Settings screen renders the «Автоподключение при запуске» switch from
    // APP_SETTINGS_DEFAULTS.autoConnectOnLaunch (= true) whenever the key is absent, so standing
    // down on absent meant the screen and the behaviour disagreed.
    //
    // Now both readers take the default from the same constant, so «absent» cannot reach this
    // branch at all — it proceeds instead. That is the whole fix, expressed where it is visible.
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });
    renderAutoConnect();
    await flush();

    expect(activityMessages()).not.toContain("autoconnect.skipped reason=toggle_off");
    expect(activityMessages()).toContain("autoconnect.connect_invoked target=last_used");
  });

  it("says stored=false when the user has actually turned the switch off", async () => {
    localStorage.setItem("tt_auto_connect", "false");
    mockInvoke.mockResolvedValue(null);
    renderAutoConnect();
    await flush();

    const line = activityLines().find(
      (l) => l.message === "autoconnect.skipped reason=toggle_off",
    );
    expect(line?.details).toBe("stored=false");
  });

  it("records that the network came up inside the budget (:141, the ready branch)", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(activityMessages()).toContain("autoconnect.network_ready");
    expect(activityMessages()).not.toContain("autoconnect.network_timeout");
  });

  it("records that the network never came up and we proceeded anyway (:141, the budget branch)", async () => {
    // The two halves of the bounded wait must be distinguishable in the log: connecting into a
    // dead early-boot network is a different story from connecting into a live one, and the
    // outcome the user sees («не подключилось») is the same in both.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return false; // never ready
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(activityMessages()).toContain("autoconnect.network_timeout");
    expect(activityMessages()).not.toContain("autoconnect.network_ready");
    // Unchanged captive-net behaviour: it still connects after the budget elapses.
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
  });

  it("records the live-status stand-down BEFORE the wait, with the status value (:288)", async () => {
    // The mount snapshot restored a live tunnel inside the 1.5s delay. Correct behaviour, but
    // silent: from outside it is «autostart did nothing».
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    const { rerender } = renderAutoConnect();
    rerender({ status: "connected", config: baseConfig });
    await flush();

    expect(activityMessages()).toContain(
      "autoconnect.stood_down reason=status_not_idle stage=pre_wait status=connected",
    );
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
  });

  it("records the live-status stand-down DURING the wait, with the status value (:175)", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    let ready = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return ready;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    const { rerender } = renderAutoConnect();
    // Timer fires → optimistic "connecting" + the poll loop starts (probe false).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1600);
    });
    // A live vpn-status event lands mid-wait, then the network comes up.
    rerender({ status: "connected", config: baseConfig });
    ready = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(activityMessages()).toContain(
      "autoconnect.stood_down reason=status_not_idle stage=pre_connect status=connected",
    );
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
  });

  it("records the no-last-used stand-down (:227) — the branch a fresh install always hits", async () => {
    // A full uninstall takes the manifest with it, so after re-installing there is nothing marked
    // last-used. This branch is CORRECT and was completely silent: no log, no message, nothing.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return []; // empty manifest — nothing last-used
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(activityMessages()).toContain("autoconnect.stood_down reason=no_last_used");
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
  });

  it("records the no-last-used stand-down when the manifest itself is unreadable (:222)", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") throw new Error("manifest read failed");
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(activityMessages()).toContain("autoconnect.stood_down reason=no_last_used");
  });

  it("records the chosen config path and that vpn_connect was invoked (the success path)", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(activityMessages()).toContain("autoconnect.connect_invoked target=last_used");
  });

  it("records a REFUSED vpn_connect as an ERROR line (the core said no)", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      if (cmd === "vpn_connect") throw new Error("core refused");
      return null;
    });

    renderAutoConnect();
    await flush();

    const failed = activityLines().find((l) =>
      l.message.startsWith("autoconnect.connect_failed"),
    );
    expect(failed).toBeDefined();
    expect(failed?.tag).toBe("ERROR");
    // Unchanged behaviour: the refusal still reaches the UI the way it always did.
    expect(setError).toHaveBeenCalled();
    expect(setStatus).toHaveBeenCalledWith("error");
  });

  it("D-29: no logged argument carries a password or anything password-shaped", async () => {
    // The manifest entry the hook reads is a whole record; only its `path` may be written down.
    // A well-meaning `JSON.stringify(entry)` in a log line would ship the user's secret into a
    // plain-text file the app itself offers to collect and hand over. The token is assembled at
    // runtime so it is never spelled out in this file (comment-text discipline, T-17-01).
    const SECRET = ["AUTOCONNECT", "TOKEN", "D29"].join("-");
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") {
        return [
          {
            id: "id-1",
            path: "/config.json",
            last_used: true,
            // Shapes a manifest entry could plausibly grow; none of them may be logged.
            password: SECRET,
            ssh_password: SECRET,
          },
        ];
      }
      return null;
    });

    renderAutoConnect();
    await flush();

    // The hook DID write lines — otherwise the assertions below are vacuously true.
    expect(activityLines().length).toBeGreaterThan(0);
    const written = JSON.stringify(activityLines());
    expect(written).not.toContain(SECRET);
    expect(written).not.toMatch(/password|passwd|secret|credential/i);
  });
});

// ─────────────────────────────────────────────────────────────────────────
// G-32-8, second half: the no-target stand-down says something to the PERSON.
//
// The log line above is for whoever is diagnosing afterwards. The user standing in front of a
// disconnected screen at launch, having switched auto-connect on, gets nothing from it — they do
// not open activity.log, and the app never told them their auto-connect had no server to aim at.
//
// Why this is not a first-run nag: the ANNOUNCEMENT (not the connect) requires `tt_auto_connect`
// to hold the literal "true", which only a deliberate flip of the switch writes.
//
// G-32-9 moved that gate. It used to be free: absent meant off, so a fresh install stood down at
// :114 and never reached this branch. Now absent means ON — so a brand-new install with an empty
// manifest DOES arrive here, and without an explicit gate it would greet a first-time user with a
// message about a feature they never asked for. The connect still follows the screen's default;
// only the sentence is held back to the person who asked for it and has nothing to connect to,
// which is the one case where silence is indistinguishable from a broken feature.
// ─────────────────────────────────────────────────────────────────────────
describe("useAutoConnect — G-32-8: the no-target stand-down is announced", () => {
  it("announces it once when the manifest names no last-used config (:227)", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return []; // empty manifest — nothing last-used
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(notify).toHaveBeenCalledTimes(1);
    // Localized through the injected i18n instance (the stub echoes the key back).
    expect(notify).toHaveBeenCalledWith("messages.auto_connect_no_target");
  });

  it("announces it when the manifest itself could not be read", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") throw new Error("manifest read failed");
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(notify).toHaveBeenCalledWith("messages.auto_connect_no_target");
  });

  it("says NOTHING when auto-connect was never switched on (no first-run nag)", async () => {
    // The branch a brand-new install actually takes after G-32-9: the key is absent, so the connect
    // is attempted, `list_configs` names nothing last-used, and the hook stands down. Silence here
    // is correct — the user did not ask for auto-connect, so there is nothing to report to them.
    mockInvoke.mockResolvedValue(null);
    renderAutoConnect();
    await flush();

    expect(notify).not.toHaveBeenCalled();
    // …but the stand-down is still WRITTEN DOWN. Sparing the user a message must not also cost
    // whoever diagnoses this afterwards the one line that explains it (G-32-8).
    expect(activityMessages()).toContain("autoconnect.stood_down reason=no_last_used");
  });

  it("says NOTHING on the success path", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    renderAutoConnect();
    await flush();

    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: "/config.json",
      logLevel: "info",
    });
    expect(notify).not.toHaveBeenCalled();
  });

  it("says NOTHING when a live session already owns the tunnel", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return LAST_USED_LIST;
      return null;
    });

    const { rerender } = renderAutoConnect();
    rerender({ status: "connected", config: baseConfig });
    await flush();

    expect(notify).not.toHaveBeenCalled();
  });

  it("stays a clean no-op when no announcement channel is wired (Storybook / standalone tests)", async () => {
    // `notify` is optional; a call site without it must not throw.
    localStorage.setItem("tt_auto_connect", "true");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return [];
      return null;
    });

    renderHook(() =>
      useAutoConnect({
        config: baseConfig,
        status: "disconnected",
        setStatus,
        setError,
        i18n: testI18n,
      }),
    );
    await flush();

    expect(setError).not.toHaveBeenCalled();
  });

  it("both bundles carry the copy, and the Russian one is the one a person reads", () => {
    // ru.json is the source language and en.json mirrors it (project convention). A key present in
    // only one bundle renders as the raw key on the other language — the exact silent failure this
    // message exists to end.
    const ruText = (ru as { messages: Record<string, string> }).messages
      .auto_connect_no_target;
    const enText = (en as { messages: Record<string, string> }).messages
      .auto_connect_no_target;
    expect(ruText).toBeTruthy();
    expect(enText).toBeTruthy();
    // Cyrillic, i.e. actually translated rather than the English string copied across.
    expect(ruText).toMatch(/[а-яА-Я]/);
    expect(enText).not.toMatch(/[а-яА-Я]/);
  });
});

// ─────────────────────────────────────────────────────────────────────────
// G-32-10 — the one-shot latch must protect the WORK, not the INTENT.
//
// The latch used to be armed synchronously in the effect body, BEFORE the 1.5s timer that does
// the work was even created, while the cleanup unconditionally cleared that timer. So any re-run
// of the effect inside the window — a `config.configPath` write, or StrictMode's dev-only
// mount/cleanup/mount — killed the pending auto-connect and then returned at the latch on the way
// back in. Nothing rescheduled: auto-connect was dead for the life of the webview.
//
// It died BEFORE the timer callback, and every G-32-8 log line sits inside or after that callback,
// so the diagnostics built to remove exactly this blind spot could not see it either.
//
// These contracts fail against the old ordering and pass against the new one. The pair matters:
// the reschedule must happen AND the one-shot guarantee must survive it.
// ─────────────────────────────────────────────────────────────────────────
describe("useAutoConnect — G-32-10: the latch guards the work, not the intent", () => {
  const SECOND_CONFIG = "/second.json";
  const SECOND_LIST = [{ id: "id-2", path: SECOND_CONFIG, last_used: true }];

  const happyPath = () =>
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "network_ready") return true;
      if (cmd === "list_configs") return SECOND_LIST;
      if (cmd === "vpn_connect") return null;
      return null;
    });

  it("still connects when config.configPath changes INSIDE the 1.5s window", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    happyPath();

    const { rerender } = renderAutoConnect();

    // Half-way through the mount delay — the timer is pending, nothing has run yet.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(700);
    });
    expect(mockInvoke).not.toHaveBeenCalledWith("vpn_connect", expect.anything());

    // App resolves its config path (a genuine startup write) → the effect re-runs.
    rerender({
      status: "disconnected",
      config: { ...baseConfig, configPath: SECOND_CONFIG },
    });

    await flush();

    // Under the old ordering this is where auto-connect simply ceased to exist.
    expect(mockInvoke).toHaveBeenCalledWith("vpn_connect", {
      configPath: SECOND_CONFIG,
      logLevel: "info",
    });
  });

  it("connects EXACTLY once even when the path changes several times inside the window", async () => {
    // The reschedule must not stack timers, start a second network wait, or double-connect.
    localStorage.setItem("tt_auto_connect", "true");
    happyPath();

    const { rerender } = renderAutoConnect();

    for (const path of ["/a.json", "/b.json", SECOND_CONFIG]) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(400);
      });
      rerender({ status: "disconnected", config: { ...baseConfig, configPath: path } });
    }

    await flush();

    const connects = mockInvoke.mock.calls.filter((c) => c[0] === "vpn_connect");
    expect(connects).toHaveLength(1);
    // One work run ⇒ one origin mark and one network wait, not three of each.
    expect(
      mockInvoke.mock.calls.filter((c) => c[0] === "set_pending_connect_origin"),
    ).toHaveLength(1);
  });

  it("keeps the one-shot guarantee: a path change AFTER the connect never connects again", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    happyPath();

    const { rerender } = renderAutoConnect();
    await flush();
    expect(mockInvoke.mock.calls.filter((c) => c[0] === "vpn_connect")).toHaveLength(1);

    rerender({ status: "connected", config: { ...baseConfig, configPath: "/third.json" } });
    await flush();

    expect(mockInvoke.mock.calls.filter((c) => c[0] === "vpn_connect")).toHaveLength(1);
  });

  it("fires under React.StrictMode, whose dev-only remount is this exact re-run", async () => {
    // StrictMode double-invokes effects in DEVELOPMENT only: mount → cleanup → mount. That is the
    // defect's trigger with no config change at all, which means the old ordering left
    // auto-connect dead on every `npm run tauri:dev` launch and alive in the packaged build — the
    // inverse of the usual asymmetry, and the reason nobody read the dev behaviour as a bug.
    localStorage.setItem("tt_auto_connect", "true");
    happyPath();

    renderHook(
      () =>
        useAutoConnect({
          config: { ...baseConfig, configPath: SECOND_CONFIG },
          status: "disconnected",
          setStatus,
          setError,
          notify,
          i18n: testI18n,
        }),
      { wrapper: StrictMode },
    );

    await flush();

    expect(mockInvoke.mock.calls.filter((c) => c[0] === "vpn_connect")).toHaveLength(1);
  });

  it("writes the reschedule down, the way every other outcome is written down", async () => {
    // The class was invisible to G-32-8 because it died upstream of every line G-32-8 added. It
    // now writes through the same fire-and-forget helper. D-29: a reason token and a counter, no
    // path and nothing credential-shaped.
    localStorage.setItem("tt_auto_connect", "true");
    happyPath();

    const { rerender } = renderAutoConnect();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(700);
    });
    rerender({
      status: "disconnected",
      config: { ...baseConfig, configPath: SECOND_CONFIG },
    });
    await flush();

    const logged = mockInvoke.mock.calls.filter((c) => c[0] === "write_activity_log");
    const rescheduled = logged.filter((c) =>
      String((c[1] as { message?: string }).message).startsWith("autoconnect.rescheduled"),
    );
    expect(rescheduled).toHaveLength(1);
    expect(rescheduled[0][1]).toMatchObject({
      tag: "STATE",
      message: "autoconnect.rescheduled reason=deps_changed stage=pre_wait",
      details: "attempt=2",
    });
  });

  it("says nothing about a reschedule when there was none", async () => {
    localStorage.setItem("tt_auto_connect", "true");
    happyPath();

    renderAutoConnect();
    await flush();

    const rescheduled = mockInvoke.mock.calls
      .filter((c) => c[0] === "write_activity_log")
      .filter((c) =>
        String((c[1] as { message?: string }).message).includes("rescheduled"),
      );
    expect(rescheduled).toHaveLength(0);
  });
});
