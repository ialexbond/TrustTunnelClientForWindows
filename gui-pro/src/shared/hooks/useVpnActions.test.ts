import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../i18n";
import { useVpnActions } from "./useVpnActions";
import { useVpnEvents } from "./useVpnEvents";
import type { VpnStatus, VpnConfig } from "../types";
import { RECONNECT_SUPERSEDED, type ReconnectBefore } from "../context/VpnContext";

// ─────────────────────────────────────────────────────────────────────────
// Plan 02-12 — manual reconnect («Сохранить и переподключить») must show the
// «Переподключение…» label CONTINUOUSLY and NEVER dwell on «Отключено»
// (disconnected) during the disconnect→reconnect window.
//
// 02-20 status-UX split: a manual save+reconnect is «Переподключение» (re-establish),
// so the up-front token is now "reconnecting" — NOT "recovering" (which is reserved for
// a LOCAL-network wait). The no-dwell behavior is unchanged.
//
// The no-dwell property is an INTERACTION between two hooks:
//   • useVpnActions.handleReconnect sets status to "reconnecting" up-front, then
//     tears the tunnel down without flipping to "disconnecting".
//   • useVpnEvents' vpn-status listener suppresses the intermediate
//     "disconnected" event while prev === "recovering" || prev === "reconnecting".
// So we render BOTH hooks against one shared status state and drive the real
// status reducer — exactly the wiring App.tsx uses — to prove the visible
// status never becomes "disconnected" during a manual reconnect.
// ─────────────────────────────────────────────────────────────────────────

// eslint-disable-next-line @typescript-eslint/no-explicit-any
type ListenCallback = (event: { payload: any }) => void;
let listenCallbacks: Record<string, ListenCallback[]> = {};

function setupListenMock() {
  listenCallbacks = {};
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  vi.mocked(listen).mockImplementation(async (eventName: string, callback: any) => {
    if (!listenCallbacks[eventName]) listenCallbacks[eventName] = [];
    listenCallbacks[eventName].push(callback);
    return () => {};
  });
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
function emitEvent(eventName: string, payload: any) {
  const cbs = listenCallbacks[eventName] || [];
  cbs.forEach((cb) => cb({ payload }));
}

const CONFIG: VpnConfig = {
  configPath: "/config.json",
  logLevel: "info",
} as VpnConfig;

// Render useVpnActions + useVpnEvents together with a REAL status state so the
// no-dwell guard in useVpnEvents actually runs against handleReconnect's
// "reconnecting" set. We record every status the reducer ever produced so a test
// can assert "disconnected" never appears mid-reconnect.
function renderReconnectHarness(
  initialStatus: VpnStatus,
  opts?: {
    // WR-01 (03.1): App's arm for the pending «last used» stamp.
    armLastUsedStamp?: (path: string) => void;
    // IN-01 (03.1 round 4): App's drop for that stamp, called from handleConnect's catch.
    dropLastUsedStamp?: (path: string) => void;
    // R2-02: App's live status reader, read again after an awaited `before` step. R3-02: it may
    // answer with a promise.
    liveStatus?: () => VpnStatus | Promise<VpnStatus>;
  },
) {
  const statusHistory: VpnStatus[] = [];

  const hook = renderHook(() => {
    const [status, setStatus] = useState<VpnStatus>(initialStatus);
    const [, setError] = useState<string | null>(null);
    const [, setConnectedSince] = useState<Date | null>(null);
    const [, setVpnLogs] = useState<unknown[]>([]);
    const reconnectResolve = useRef<(() => void) | null>(null);
    // AUDIT-2026-06-11 #8: the shared manual-reconnect mark, wired between the two
    // hooks exactly like App.tsx does. handleReconnect raises it; the no-dwell guard
    // in useVpnEvents suppresses the teardown's "disconnected" ONLY while it is up.
    const manualReconnectActiveRef = useRef(false);

    statusHistory.push(status);

    useVpnEvents({
      i18n,
      setStatus,
      setError,
      setConnectedSince,
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      setVpnLogs: setVpnLogs as any,
      reconnectResolve,
      manualReconnectActiveRef,
    });

    const actions = useVpnActions({
      config: CONFIG,
      status,
      setStatus,
      setError,
      i18n,
      reconnectResolve,
      manualReconnectActiveRef,
      armLastUsedStamp: opts?.armLastUsedStamp,
      dropLastUsedStamp: opts?.dropLastUsedStamp,
      liveStatus: opts?.liveStatus,
    });

    return { status, actions, reconnectResolve, manualReconnectActiveRef };
  });

  return { hook, statusHistory };
}

describe("useVpnActions.handleReconnect (Plan 02-12 — no dwell on «Отключено»)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    setupListenMock();
    i18n.changeLanguage("ru");
    vi.mocked(invoke).mockResolvedValue(null);
  });

  it("sets status to 'reconnecting' up-front, never to 'disconnecting'", async () => {
    const { hook, statusHistory } = renderReconnectHarness("connected");

    // Fire the manual reconnect but DO NOT await it yet — we want to inspect the
    // status the instant the teardown is in flight (before the disconnected event).
    let reconnectPromise: Promise<void>;
    await act(async () => {
      reconnectPromise = hook.result.current.actions.handleReconnect();
      // Let the synchronous setStatus("reconnecting") + the vpn_disconnect microtask
      // settle so the harness re-renders with the new status.
      await Promise.resolve();
    });

    // During the teardown window the visible status is "reconnecting" …
    expect(hook.result.current.status).toBe("reconnecting");
    // … and it was NEVER flipped to "disconnecting" (that would have broken the
    // no-dwell guard in useVpnEvents and re-introduced the «Отключено» flash).
    expect(statusHistory).not.toContain("disconnecting");

    // Now deliver the real "disconnected" event (sidecar fully torn down) and let
    // the reconnect complete so the test leaves no dangling promise.
    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
      await reconnectPromise;
    });
  });

  it("the intermediate 'disconnected' event is suppressed — status never becomes «Отключено»", async () => {
    const { hook, statusHistory } = renderReconnectHarness("connected");

    let reconnectPromise: Promise<void>;
    await act(async () => {
      reconnectPromise = hook.result.current.actions.handleReconnect();
      await Promise.resolve();
    });

    // Mid-teardown the visible status is "reconnecting" (set up-front), not «Отключено».
    expect(hook.result.current.status).toBe("reconnecting");

    // The teardown emits the intermediate "disconnected" status event. The
    // no-dwell guard suppresses it from the VISIBLE status; the SAME event also
    // resolves the reconnect promise, so handleConnect proceeds straight to
    // "connecting". The user therefore goes reconnecting → connecting with no
    // «Отключено» in between.
    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
      await reconnectPromise;
    });

    // The "disconnected" status was NEVER committed to the visible state — that is
    // the whole bug fix (no dwell on «Отключено» during a manual reconnect).
    expect(statusHistory).not.toContain("disconnected");
    expect(statusHistory).not.toContain("disconnecting");
  });

  it("reconnect still completes end-to-end: reconnecting → connecting → connected", async () => {
    const { hook, statusHistory } = renderReconnectHarness("connected");

    let reconnectPromise: Promise<void>;
    await act(async () => {
      reconnectPromise = hook.result.current.actions.handleReconnect();
      // Let a render commit the up-front "reconnecting" status before the teardown
      // event arrives, so the reconnecting phase is observable in the history.
      await Promise.resolve();
    });

    // The up-front "reconnecting" phase is now committed (no «Отключено» dwell).
    expect(hook.result.current.status).toBe("reconnecting");

    await act(async () => {
      // Sidecar torn down — resolves the reconnect promise and lets handleConnect run.
      emitEvent("vpn-status", { status: "disconnected" });
      await reconnectPromise;
    });

    // handleConnect moved the status to "connecting" (invoke("vpn_connect") resolved).
    expect(hook.result.current.status).toBe("connecting");

    // The backend then confirms the tunnel is up.
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
      await Promise.resolve();
    });
    expect(hook.result.current.status).toBe("connected");

    // The full visible path was reconnecting → connecting → connected, with no
    // disconnected/disconnecting dwell anywhere in between.
    expect(statusHistory).toContain("reconnecting");
    expect(statusHistory).toContain("connecting");
    expect(statusHistory).toContain("connected");
    expect(statusHistory).not.toContain("disconnected");
    expect(statusHistory).not.toContain("disconnecting");
  });

  it("a real connect failure still surfaces 'error' (the catch path is intact)", async () => {
    const { hook } = renderReconnectHarness("connected");
    // vpn_disconnect succeeds, but the reconnect's vpn_connect rejects.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_connect") throw new Error("connect failed");
      return null;
    });

    await act(async () => {
      const p = hook.result.current.actions.handleReconnect();
      await Promise.resolve();
      emitEvent("vpn-status", { status: "disconnected" });
      await p;
    });

    // handleConnect's catch set the honest error status — a failed reconnect is
    // NOT hidden behind the recovering label.
    expect(hook.result.current.status).toBe("error");
  });

  it("AUDIT #8: a tray disconnect during an AUTO-reconnect commits 'disconnected' (no manual reconnect in flight)", async () => {
    // The backend supervisor drives «Переподключение» on a server-silent drop; the
    // user then disconnects from the TRAY (no frontend action — handleReconnect was
    // never called, the manual-reconnect mark is down). The backend kills the core
    // and emits ONE bare "disconnected" (D-09 / the supervisor's T-31 forced
    // Disconnected). Before the #8 fix the unconditional no-dwell guard swallowed
    // it and the window stuck on yellow «Переподключение» forever.
    const { hook } = renderReconnectHarness("connected");

    // Backend-driven auto-reconnect attempt (NOT a manual save+reconnect).
    await act(async () => {
      emitEvent("vpn-status", { status: "reconnecting" });
    });
    expect(hook.result.current.status).toBe("reconnecting");
    expect(hook.result.current.manualReconnectActiveRef.current).toBe(false);

    // Tray disconnect → single terminal "disconnected" — must COMMIT, not be eaten.
    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
    });
    expect(hook.result.current.status).toBe("disconnected");
  });

  it("AUDIT #8: the manual-reconnect mark is raised during the teardown window and cleared before the re-connect", async () => {
    // Pins the mark's lifecycle: handleReconnect raises it synchronously (that is what
    // arms the no-dwell suppression), and clears it once the teardown completed — so a
    // LATER real "disconnected" (e.g. tray disconnect after the reconnect) still lands.
    const { hook } = renderReconnectHarness("connected");

    let reconnectPromise: Promise<void>;
    await act(async () => {
      reconnectPromise = hook.result.current.actions.handleReconnect();
      await Promise.resolve();
    });

    // Mid-teardown: the mark is up — the "disconnected" below gets suppressed.
    expect(hook.result.current.manualReconnectActiveRef.current).toBe(true);

    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
      await reconnectPromise;
    });

    // Teardown done, handleConnect ran: the mark must be DOWN again so the guard
    // no longer suppresses real terminal Disconnected events.
    expect(hook.result.current.manualReconnectActiveRef.current).toBe(false);
    expect(hook.result.current.status).toBe("connecting");

    // A real disconnect after the reconnect flow commits normally.
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
    });
    expect(hook.result.current.status).toBe("disconnected");
  });

  it("AUDIT #8: a failed teardown clears the manual-reconnect mark (error path)", async () => {
    // WR-02 abort path: vpn_disconnect rejects → handleReconnect stops with "error".
    // The mark must not stay latched (a stale true would silently eat the next
    // reconnecting → disconnected transition for up to the 5s safety window).
    const { hook } = renderReconnectHarness("connected");
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_disconnect") throw new Error("Lock error");
      return null;
    });

    await act(async () => {
      await hook.result.current.actions.handleReconnect();
    });

    expect(hook.result.current.status).toBe("error");
    expect(hook.result.current.manualReconnectActiveRef.current).toBe(false);
  });

  it("is a no-op when not connected/connecting (guard at the top of handleReconnect)", async () => {
    const { hook, statusHistory } = renderReconnectHarness("disconnected");

    await act(async () => {
      await hook.result.current.actions.handleReconnect();
    });

    // No reconnect was attempted, so the status was never touched and
    // vpn_disconnect was never invoked.
    expect(statusHistory).not.toContain("reconnecting");
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("vpn_disconnect");
  });

  it("BL-01: raises the switch/reconnect-pending signal BEFORE the teardown and clears it on completion", async () => {
    // A manual reconnect is disconnect→connect from a healthy session. Its teardown leg
    // writes a genuine Connected → Disconnected transition; without a signal the Rust
    // decider fired a spurious «Отключено» before «Подключено». handleReconnect must set
    // set_switch_or_reconnect_pending(true) BEFORE the vpn_disconnect (so the intermediate
    // Disconnected is suppressed) and set it back to false once the flow finishes.
    const { hook } = renderReconnectHarness("connected");

    let reconnectPromise: Promise<void>;
    await act(async () => {
      reconnectPromise = hook.result.current.actions.handleReconnect();
      await Promise.resolve();
    });

    // The pending(true) was invoked, and it came BEFORE the vpn_disconnect teardown.
    const calls = vi.mocked(invoke).mock.calls;
    const pendingTrueIdx = calls.findIndex(
      (c) => c[0] === "set_switch_or_reconnect_pending" && (c[1] as { pending: boolean }).pending === true,
    );
    const disconnectIdx = calls.findIndex((c) => c[0] === "vpn_disconnect");
    expect(pendingTrueIdx).toBeGreaterThanOrEqual(0);
    expect(disconnectIdx).toBeGreaterThan(pendingTrueIdx);

    // Finish the flow — the pending signal is cleared (false) on completion.
    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
      await reconnectPromise;
    });
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_switch_or_reconnect_pending", {
      pending: false,
    });
  });

  it("BL-01: clears the switch/reconnect-pending signal on the teardown-reject error path", async () => {
    // If vpn_disconnect rejects, handleReconnect aborts to 'error'. The pending signal must
    // NOT stay latched true (a stale true would swallow the next genuine user disconnect's
    // «Отключено» until the Rust terminal-outcome backstop clears it).
    const { hook } = renderReconnectHarness("connected");
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_disconnect") throw new Error("Lock error");
      return null;
    });

    await act(async () => {
      await hook.result.current.actions.handleReconnect();
    });

    expect(hook.result.current.status).toBe("error");
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_switch_or_reconnect_pending", {
      pending: false,
    });
  });

  it("#6: raises the pending intent with the RECONNECT hint (isSwitch: false → «Настройки применены» start plate)", async () => {
    // A save-and-reconnect and a manual switch BOTH carry origin=Manual, so the Rust seam needs
    // the explicit hint. The FE call is unchanged (isSwitch:false); the Rust picker now maps that hint
    // to the voluntary `applyingSettings` start plate (Phase 22 UAT — was `reconnecting`, whose
    // link-drop copy read wrong for a deliberate save), while the manual switch stays on `switching`.
    const { hook } = renderReconnectHarness("connected");

    let reconnectPromise: Promise<void>;
    await act(async () => {
      reconnectPromise = hook.result.current.actions.handleReconnect();
      await Promise.resolve();
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_switch_or_reconnect_pending", {
      pending: true,
      isSwitch: false,
    });

    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
      await reconnectPromise;
    });
  });
});

// ─────────────────────────────────────────────────────────────────────────
// Phase 11 (P11-04 / D-20) — switchTo: MANUAL config switch is a PLAIN
// disconnect→connect of the selected config through the existing VPN commands,
// reusing handleReconnect's teardown-wait, marking the manifest last-used on
// connect. NO new VpnStatus value, NO `switching` wire-state, NO VPN-core change.
// A brief gap during the switch is acceptable (P11-04).
// ─────────────────────────────────────────────────────────────────────────
describe("useVpnActions.switchTo (Phase 11 — manual switch = disconnect→connect)", () => {
  const OTHER_PATH = "/other-config.json";

  beforeEach(() => {
    vi.clearAllMocks();
    setupListenMock();
    i18n.changeLanguage("ru");
    vi.mocked(invoke).mockResolvedValue(null);
  });

  it("from CONNECTED: tears down (vpn_disconnect) THEN connects the new path THEN marks last-used (order verified)", async () => {
    // list_configs resolves the manifest id for OTHER_PATH so set_last_used can mark it.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") {
        return [{ id: "other-id", path: OTHER_PATH }];
      }
      return null;
    });

    const { hook } = renderReconnectHarness("connected");

    let switchPromise: Promise<{ ok: boolean }>;
    await act(async () => {
      switchPromise = hook.result.current.actions.switchTo(OTHER_PATH);
      // Let the synchronous setStatus("disconnecting") + the vpn_disconnect microtask
      // settle so the teardown-wait is armed before we deliver the disconnected event.
      await Promise.resolve();
    });

    // Deliver the real "disconnected" event (sidecar torn down) → resolves the
    // teardown-wait promise and lets the connect proceed.
    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
      await switchPromise;
    });

    // Assert the call ORDER: vpn_disconnect → vpn_connect(newPath) → set_last_used.
    const calls = vi.mocked(invoke).mock.calls.map((c) => c[0]);
    const disconnectIdx = calls.indexOf("vpn_disconnect");
    const connectIdx = calls.indexOf("vpn_connect");
    const lastUsedIdx = calls.indexOf("set_last_used");
    expect(disconnectIdx).toBeGreaterThanOrEqual(0);
    expect(connectIdx).toBeGreaterThan(disconnectIdx);
    expect(lastUsedIdx).toBeGreaterThan(connectIdx);

    // vpn_connect targeted the SELECTED path (not the app-level config.configPath).
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", {
      configPath: OTHER_PATH,
      logLevel: "info",
    });
    // set_last_used was called with the manifest id resolved from the path.
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "other-id" });
  });

  it("from DISCONNECTED: connects directly (no teardown) THEN marks last-used", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") {
        return [{ id: "other-id", path: OTHER_PATH }];
      }
      return null;
    });

    const { hook } = renderReconnectHarness("disconnected");

    await act(async () => {
      await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    // No teardown from a disconnected state.
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("vpn_disconnect");
    // Connected the selected path and marked it last-used.
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", {
      configPath: OTHER_PATH,
      logLevel: "info",
    });
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "other-id" });
  });

  it("a disconnect REJECT aborts cleanly (no hang, no connect) → status 'error'", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_disconnect") throw new Error("Lock error");
      return null;
    });

    const { hook } = renderReconnectHarness("connected");

    // No disconnected event will ever fire on a reject — switchTo must NOT hang on the
    // teardown-wait; it returns straight away with an error status.
    await act(async () => {
      await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    expect(hook.result.current.status).toBe("error");
    // The new config was NEVER connected (we aborted before the connect step).
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith(
      "vpn_connect",
      expect.objectContaining({ configPath: OTHER_PATH }),
    );
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  it("a failed set_last_used does NOT undo the successful connect (best-effort marker)", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") throw new Error("manifest read failed");
      return null;
    });

    const { hook } = renderReconnectHarness("disconnected");

    await act(async () => {
      await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    // The connect succeeded — the status is NOT flipped to error by a marker failure.
    expect(hook.result.current.status).not.toBe("error");
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", {
      configPath: OTHER_PATH,
      logLevel: "info",
    });
  });

  it("BL-01: raises the switch/reconnect-pending signal BEFORE the teardown (from CONNECTED) and clears it on completion", async () => {
    // A manual «Переключиться» from a live session is disconnect→connect; its teardown
    // Disconnected must be suppressed by the Rust decider. switchTo must set
    // set_switch_or_reconnect_pending(true) BEFORE the vpn_disconnect and clear it (false)
    // once the switch completes.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "other-id", path: OTHER_PATH }];
      return null;
    });
    const { hook } = renderReconnectHarness("connected");

    let switchPromise: Promise<{ ok: boolean }>;
    await act(async () => {
      switchPromise = hook.result.current.actions.switchTo(OTHER_PATH);
      await Promise.resolve();
    });

    const calls = vi.mocked(invoke).mock.calls;
    const pendingTrueIdx = calls.findIndex(
      (c) => c[0] === "set_switch_or_reconnect_pending" && (c[1] as { pending: boolean }).pending === true,
    );
    const disconnectIdx = calls.findIndex((c) => c[0] === "vpn_disconnect");
    expect(pendingTrueIdx).toBeGreaterThanOrEqual(0);
    expect(disconnectIdx).toBeGreaterThan(pendingTrueIdx);

    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
      await switchPromise;
    });
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_switch_or_reconnect_pending", {
      pending: false,
    });
  });

  it("BL-01: from DISCONNECTED (no teardown) does NOT raise the pending signal", async () => {
    // Connecting directly from a disconnected state has NO teardown Disconnected to
    // suppress, so switchTo must NOT set the pending signal true (the origin/label path
    // handles the destination plate). This keeps the signal reserved for real teardowns.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "other-id", path: OTHER_PATH }];
      return null;
    });
    const { hook } = renderReconnectHarness("disconnected");

    await act(async () => {
      await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith(
      "set_switch_or_reconnect_pending",
      { pending: true },
    );
  });

  it("BL-01: a teardown REJECT clears the pending signal (no latch)", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_disconnect") throw new Error("Lock error");
      return null;
    });
    const { hook } = renderReconnectHarness("connected");

    await act(async () => {
      await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    expect(hook.result.current.status).toBe("error");
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_switch_or_reconnect_pending", {
      pending: false,
    });
  });

  it("#6: raises the pending intent with the SWITCH hint (isSwitch: true → neutral «Переключаю сервер…» start plate)", async () => {
    // A MANUAL server switch shares origin=Manual with the save-and-reconnect, so without the
    // hint the Rust seam fired the `reconnecting` start plate whose body «Связь прервалась —
    // восстанавливаю» falsely claimed the link dropped — the user just picked another healthy
    // server. The explicit isSwitch:true routes it to the neutral `switching` plate instead
    // (the auto-switch also flows through switchTo, so it keeps `switching` unchanged).
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "other-id", path: OTHER_PATH }];
      return null;
    });
    const { hook } = renderReconnectHarness("connected");

    let switchPromise: Promise<{ ok: boolean }>;
    await act(async () => {
      switchPromise = hook.result.current.actions.switchTo(OTHER_PATH);
      await Promise.resolve();
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_switch_or_reconnect_pending", {
      pending: true,
      isSwitch: true,
    });

    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
      await switchPromise;
    });
  });

  // ─── Phase 14 (14-04): switchTo surfaces an explicit { ok } result ───
  //
  // D-05/D-05-impl: the App revert orchestration needs a TESTABLE signal that B failed to
  // connect so it can re-point to A. switchTo now RESOLVES to { ok: boolean } — ok:true on a
  // successful vpn_connect (the path that reaches set_last_used), ok:false on the connect catch
  // that sets status=error. Everything else about its contract (teardown-only-when-live, the
  // reject-abort, the pending signal, set_last_used) is UNCHANGED — the { ok } is purely additive.
  it("14-04: resolves { ok: true } when the connect succeeds (from DISCONNECTED)", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "other-id", path: OTHER_PATH }];
      return null;
    });
    const { hook } = renderReconnectHarness("disconnected");

    let result: { ok: boolean } | undefined;
    await act(async () => {
      result = await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    expect(result).toEqual({ ok: true });
    expect(hook.result.current.status).not.toBe("error");
  });

  it("3.5 F-VERDICT: a NO-SPAWN supersede resolves { ok:false, superseded:true } and does NOT stamp last-used", async () => {
    // vpn_connect bailed (a genuine disconnect landed mid-connect) → ConnectOutcome { spawned:false }.
    // switchTo reports the supersede distinctly (so performSwitch skips the 15s park + the revert), and
    // it must NOT mark the path last-used (no live session was created).
    const calls: string[] = [];
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      calls.push(cmd);
      if (cmd === "list_configs") return [{ id: "other-id", path: OTHER_PATH }];
      if (cmd === "vpn_connect") return { spawned: false, reason: "superseded-by-disconnect" };
      return null;
    });
    const { hook } = renderReconnectHarness("disconnected");

    let result: { ok: boolean; superseded?: boolean } | undefined;
    await act(async () => {
      result = await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    expect(result).toEqual({ ok: false, superseded: true });
    expect(calls).not.toContain("set_last_used"); // no last-used stamp for a superseded connect
    expect(hook.result.current.status).not.toBe("error"); // a supersede is NOT a failure
  });

  it("14-04: resolves { ok: false } with the reason when the connect leg rejects (status → error)", async () => {
    // vpn_connect rejects → switchTo's connect catch sets status=error; the result carries ok:false
    // so the App can trigger the revert-to-previous. switchTo STILL never rejects (the caller awaits
    // a resolved result, not a thrown error).
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_connect") throw new Error("B connect failed");
      return null;
    });
    const { hook } = renderReconnectHarness("disconnected");

    let result: { ok: boolean } | undefined;
    await act(async () => {
      // Must NOT throw — it resolves to a result the caller reads.
      result = await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    expect(result).toEqual({ ok: false, reason: "B connect failed" });
    expect(hook.result.current.status).toBe("error");
  });

  it("14-04: resolves { ok: false } with the reason on a teardown REJECT (from CONNECTED, no connect attempted)", async () => {
    // A teardown reject aborts before the connect — the switch did NOT reach B, so the result is
    // ok:false (the App's revert re-points to A, which is still the connected server anyway).
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_disconnect") throw new Error("Lock error");
      return null;
    });
    const { hook } = renderReconnectHarness("connected");

    let result: { ok: boolean } | undefined;
    await act(async () => {
      result = await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    expect(result).toEqual({ ok: false, reason: "Lock error" });
    expect(hook.result.current.status).toBe("error");
  });

  it("14-04: resolves { ok: false } when no path is given (guard path)", async () => {
    const { hook } = renderReconnectHarness("disconnected");

    let result: { ok: boolean } | undefined;
    await act(async () => {
      result = await hook.result.current.actions.switchTo("");
    });

    expect(result).toEqual({ ok: false });
    expect(hook.result.current.status).toBe("error");
  });

  // ─── Phase 14 (FAB-07): the revert leg's skipTeardown ───
  // The App revert reconnects A from an ALREADY-settled error/disconnected state — there is no live
  // tunnel to tear down. switchTo(path, { skipTeardown: true }) must go STRAIGHT to vpn_connect
  // WITHOUT a vpn_disconnect, even if the status happens to read connected/connecting. This avoids a
  // spurious second teardown that (if it rejected) would abort the revert without ever reconnecting A.
  it("FAB-07: skipTeardown goes straight to vpn_connect (no vpn_disconnect) even from CONNECTED", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "other-id", path: OTHER_PATH }];
      return null;
    });
    // Status reads "connected" — normally that would trigger a teardown; skipTeardown must bypass it.
    const { hook } = renderReconnectHarness("connected");

    let result: { ok: boolean } | undefined;
    await act(async () => {
      result = await hook.result.current.actions.switchTo(OTHER_PATH, { skipTeardown: true });
    });

    // No teardown was performed — the revert connects A directly.
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("vpn_disconnect");
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", {
      configPath: OTHER_PATH,
      logLevel: "info",
    });
    expect(result).toEqual({ ok: true });
  });

  // ─── Phase 14 (FAB-02): stampLastUsed:false defers the last-used marker ───
  // A vpn_connect ACCEPT only means the process spawned — a spawned config can still die
  // never-connected. So the forward switch passes stampLastUsed:false and the App stamps last-used
  // only after the terminal `connected` edge (via the exported markLastUsed). switchTo must NOT call
  // set_last_used when stampLastUsed:false, even on a successful spawn-accept.
  it("FAB-02: stampLastUsed:false does NOT call set_last_used on a spawn-accept", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "other-id", path: OTHER_PATH }];
      return null;
    });
    const { hook } = renderReconnectHarness("disconnected");

    let result: { ok: boolean } | undefined;
    await act(async () => {
      result = await hook.result.current.actions.switchTo(OTHER_PATH, { stampLastUsed: false });
    });

    // The connect was accepted (ok:true) but last-used was NOT stamped — the App does that after the
    // terminal connected edge.
    expect(result).toEqual({ ok: true });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  // The DEFAULT (no opts) still stamps last-used on accept — direct callers / the revert's A keep it.
  it("FAB-02: the default (stampLastUsed omitted) still stamps last-used on accept", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "other-id", path: OTHER_PATH }];
      return null;
    });
    const { hook } = renderReconnectHarness("disconnected");

    await act(async () => {
      await hook.result.current.actions.switchTo(OTHER_PATH);
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "other-id" });
  });

  // markLastUsed is exported so the App can stamp last-used after the terminal connected edge.
  it("FAB-02: markLastUsed(path) resolves the id from the manifest and stamps set_last_used", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "other-id", path: OTHER_PATH }];
      return null;
    });
    const { hook } = renderReconnectHarness("connected");

    await act(async () => {
      await hook.result.current.actions.markLastUsed(OTHER_PATH);
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "other-id" });
  });

  // ─── 13-10 / §B: every connect of the hook names itself the user's own ───
  // The origin is one cell that the next `connected` spends. A launch origin nobody spent would call
  // the user's own connect «Автоподключение при запуске».
  describe("the origin of a connect", () => {
    // Everything on the way to the connect: the origin comes last before it, and nothing else does.
    const way = () =>
      vi
        .mocked(invoke)
        .mock.calls.map((c) =>
          c[0] === "set_pending_connect_origin" ? `origin=${(c[1] as { origin: string }).origin}` : c[0],
        )
        .filter((name) => /^vpn_|^origin=|ping/.test(name));

    type Actions = ReturnType<typeof renderReconnectHarness>["hook"]["result"]["current"]["actions"];
    it.each<[string, VpnStatus, (actions: Actions) => Promise<unknown>]>([
      ["«Подключить» on the active profile", "disconnected", (a) => a.handleConnect()],
      ["«Подключить» on another card", "disconnected", (a) => a.switchTo(OTHER_PATH)],
      ["the way back after a failed switch", "error", (a) => a.switchTo(OTHER_PATH, { skipTeardown: true })],
      ["a switch of a live session", "connected", (a) => a.switchTo(OTHER_PATH)],
      ["save and reconnect", "connected", (a) => a.handleReconnect()],
    ])("%s is stamped manual right before it, and no probe holds it up", async (_name, status, go) => {
      const { hook } = renderReconnectHarness(status);

      let done: Promise<unknown> = Promise.resolve();
      await act(async () => {
        done = go(hook.result.current.actions);
        await Promise.resolve();
      });
      await act(async () => {
        emitEvent("vpn-status", { status: "disconnected" });
        await done;
      });

      const teardown = status === "connected" ? ["vpn_disconnect"] : [];
      expect(way()).toEqual([...teardown, "origin=manual", "vpn_connect"]);
    });

    it("a connect goes on when the stamp is refused", async () => {
      vi.mocked(invoke).mockImplementation(async (cmd: string) => {
        if (cmd === "set_pending_connect_origin") throw new Error("unknown command");
        return null;
      });
      const { hook } = renderReconnectHarness("disconnected");

      await act(async () => {
        await hook.result.current.actions.handleConnect();
      });

      expect(way()).toEqual(["origin=manual", "vpn_connect"]);
      expect(hook.result.current.status).not.toBe("error");
    });
  });
});

// ─────────────────────────────────────────────────────────────────────────
// Item 7 (30.1 milestone review) — «Сохранить и переподключиться» must stop
// burning the full 5 s safety window on every single use.
//
// Rust emits the terminal `disconnected` event from INSIDE the teardown, BEFORE
// `vpn_disconnect`'s IPC promise resolves. handleReconnect armed its completion
// latch (`reconnectResolve.current`) only AFTER awaiting that promise, so the real
// event always arrived with the latch still null and the wait could only ever end
// via the 5 s backstop — a five-second stall on the happy path, every time.
//
// The identical bug was fixed for `switchTo` as F-8 (the settled promise is built
// and the ref armed BEFORE the invoke, awaited after) and never carried over here.
//
// Both cases below drive a FAKE clock, because "did this need the clock to move?"
// is precisely the property under test. The second case exists so that deleting the
// safety timer cannot pass as a fix for the first.
// ─────────────────────────────────────────────────────────────────────────
describe("useVpnActions.handleReconnect — item 7 (30.1): the completion latch is armed before the teardown", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    setupListenMock();
    i18n.changeLanguage("ru");
    vi.mocked(invoke).mockResolvedValue(null);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  /** Let the awaited continuations inside handleReconnect run WITHOUT moving the clock. */
  async function flushMicrotasks(times = 20) {
    for (let i = 0; i < times; i += 1) await Promise.resolve();
  }

  it("completes on the REAL event: a Disconnected emitted before vpn_disconnect resolves reconnects with the clock untouched", async () => {
    vi.useFakeTimers();
    // The event ordering Rust actually produces — the terminal Disconnected is emitted from
    // inside the teardown, before the disconnect's own promise settles.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_disconnect") emitEvent("vpn-status", { status: "disconnected" });
      return null;
    });

    const { hook } = renderReconnectHarness("connected");

    let reconnectPromise!: Promise<void>;
    await act(async () => {
      reconnectPromise = hook.result.current.actions.handleReconnect();
      await flushMicrotasks();
    });

    // The reconnect already reached vpn_connect and the clock has NOT advanced one millisecond.
    // Before the fix this assertion failed: the latch was armed too late to catch the event, so
    // nothing could release the wait until the 5000 ms backstop fired.
    expect(vi.mocked(invoke).mock.calls.map((c) => c[0])).toContain("vpn_connect");

    // Drain whatever is still pending so the test leaves no dangling promise behind.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
      await reconnectPromise;
    });
  });

  it("keeps the 5 s backstop: with NO teardown event at all the safety timer still releases the wait", async () => {
    // The timer is a BACKSTOP, not the normal path — removing it is not the fix for the case
    // above, and this case is what says so. A teardown that never emits (a wedged sidecar) must
    // still let the reconnect through rather than hanging the spinner forever.
    vi.useFakeTimers();
    vi.mocked(invoke).mockResolvedValue(null); // no vpn-status event is ever emitted

    const { hook } = renderReconnectHarness("connected");

    let reconnectPromise!: Promise<void>;
    await act(async () => {
      reconnectPromise = hook.result.current.actions.handleReconnect();
      await flushMicrotasks();
    });

    // Nothing has reconnected yet — the wait is genuinely parked on the backstop.
    expect(vi.mocked(invoke).mock.calls.map((c) => c[0])).not.toContain("vpn_connect");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
      await reconnectPromise;
    });

    expect(vi.mocked(invoke).mock.calls.map((c) => c[0])).toContain("vpn_connect");
  });

  // A hotspot that shares the VPN goes off before its core, so a teardown can last 20 s. All that
  // time it stays one teardown: no «Отключено» in between and no live «Отмена».
  const LEGS = [
    ["save and reconnect", (a: ReturnType<typeof useVpnActions>) => a.handleReconnect()],
    ["switch", (a: ReturnType<typeof useVpnActions>) => a.switchTo("/cfg/b.toml")],
  ] as const;

  it.each(LEGS)("waits for a slow teardown to its end: %s", async (leg, go) => {
    vi.useFakeTimers();
    let answer!: () => void;
    vi.mocked(invoke).mockImplementation((cmd: string) =>
      cmd === "vpn_disconnect"
        ? new Promise((resolve) => {
            answer = () => resolve(null);
          })
        : Promise.resolve(null),
    );
    const { hook, statusHistory } = renderReconnectHarness("connected");

    let done!: Promise<unknown>;
    await act(async () => {
      done = go(hook.result.current.actions);
      await vi.advanceTimersByTimeAsync(20_000);
    });
    expect(hook.result.current.reconnectResolve.current).not.toBeNull();
    expect(vi.mocked(invoke).mock.calls.map((c) => c[0])).not.toContain("vpn_connect");

    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
      answer();
      await done;
    });
    expect(hook.result.current.reconnectResolve.current).toBeNull();
    expect(vi.mocked(invoke).mock.calls.map((c) => c[0])).toContain("vpn_connect");
    if (leg === "save and reconnect") expect(statusHistory).not.toContain("disconnected");
  });

  it.each(LEGS)("gives the wait back at once when the teardown is refused: %s", async (_leg, go) => {
    vi.useFakeTimers();
    vi.mocked(invoke).mockImplementation((cmd: string) =>
      cmd === "vpn_disconnect" ? Promise.reject("Lock error") : Promise.resolve(null),
    );
    const { hook } = renderReconnectHarness("connected");

    await act(async () => {
      await go(hook.result.current.actions);
    });

    expect(hook.result.current.reconnectResolve.current).toBeNull();
    expect(hook.result.current.manualReconnectActiveRef.current).toBe(false);
    expect(hook.result.current.status).toBe("error");
    expect(vi.mocked(invoke).mock.calls.map((c) => c[0])).not.toContain("vpn_connect");
  });

  it("does not stay armed for ever when the command never answers", async () => {
    vi.useFakeTimers();
    vi.mocked(invoke).mockImplementation((cmd: string) =>
      cmd === "vpn_disconnect" ? new Promise(() => {}) : Promise.resolve(null),
    );
    const { hook } = renderReconnectHarness("connected");

    await act(async () => {
      void hook.result.current.actions.handleReconnect();
      await vi.advanceTimersByTimeAsync(25_000);
    });

    expect(hook.result.current.reconnectResolve.current).toBeNull();
    expect(hook.result.current.manualReconnectActiveRef.current).toBe(false);
  });
});

// ─────────────────────────────────────────────────────────────────────────
// The raw-path-comparison class (30.1 class sweep) — site 1 of 3.
//
// `markLastUsed` resolves a manifest id from a path so the connected server sorts
// to the top and becomes the next boot's auto-connect target. It matched with a
// byte `===`, so when the manifest spelled the file differently from the path the
// connect flow carried — routine on Windows — no entry was found and the marker was
// silently skipped. Best-effort by design, so nothing ever surfaced.
// ─────────────────────────────────────────────────────────────────────────
describe("useVpnActions.markLastUsed — the raw-path-comparison class (30.1, site 1 of 3)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    setupListenMock();
    i18n.changeLanguage("ru");
    vi.mocked(invoke).mockResolvedValue(null);
  });

  it("resolves the manifest id when the two spellings of the path differ only cosmetically", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "id-a", path: "C:\\cfg\\a.toml" }];
      return null;
    });
    const { hook } = renderReconnectHarness("connected");

    await act(async () => {
      await hook.result.current.actions.markLastUsed("C:/cfg/a.toml");
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-a" });
  });

  it("still marks nothing when the path names a config the manifest does not hold", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_configs") return [{ id: "id-a", path: "C:\\cfg\\a.toml" }];
      return null;
    });
    const { hook } = renderReconnectHarness("connected");

    await act(async () => {
      await hook.result.current.actions.markLastUsed("C:/cfg/somewhere-else.toml");
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });
});

// WR-01 (03.1): `handleConnect` — the connect of the ACTIVE config behind the status-panel
// «Подключить», Ctrl+Shift+C and the last leg of save-and-reconnect — arms the App's pending
// «last used» stamp with the path it is about to connect. It arms when the connect STARTS (after
// any teardown), so the teardown's own `disconnected` edge cannot drop the stamp; `switchTo` is
// not part of this rule (a real switch stamps in the App's park, the revert leg on accept).
describe("useVpnActions.handleConnect — arms the pending «last used» stamp (WR-01)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    setupListenMock();
    i18n.changeLanguage("ru");
    vi.mocked(invoke).mockResolvedValue(null);
  });

  it("arms with the active config's path, before vpn_connect is invoked", async () => {
    const armLastUsedStamp = vi.fn();
    const { hook } = renderReconnectHarness("disconnected", { armLastUsedStamp });

    await act(async () => {
      await hook.result.current.actions.handleConnect();
    });

    expect(armLastUsedStamp).toHaveBeenCalledTimes(1);
    expect(armLastUsedStamp).toHaveBeenCalledWith("/config.json");
    const connectCall = vi.mocked(invoke).mock.calls.findIndex((c) => c[0] === "vpn_connect");
    expect(connectCall).toBeGreaterThanOrEqual(0);
    expect(armLastUsedStamp.mock.invocationCallOrder[0]).toBeLessThan(
      vi.mocked(invoke).mock.invocationCallOrder[connectCall],
    );
  });

  it("save-and-reconnect arms only after the teardown, when the connect starts", async () => {
    const armLastUsedStamp = vi.fn();
    const { hook } = renderReconnectHarness("connected", { armLastUsedStamp });

    let reconnect: Promise<void> | undefined;
    await act(async () => {
      reconnect = hook.result.current.actions.handleReconnect();
      await Promise.resolve();
    });
    // The teardown is in flight: nothing is armed yet.
    expect(armLastUsedStamp).not.toHaveBeenCalled();

    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
    });
    await act(async () => {
      await reconnect;
    });

    expect(armLastUsedStamp).toHaveBeenCalledTimes(1);
    expect(armLastUsedStamp).toHaveBeenCalledWith("/config.json");
    const disconnectCall = vi.mocked(invoke).mock.calls.findIndex((c) => c[0] === "vpn_disconnect");
    expect(armLastUsedStamp.mock.invocationCallOrder[0]).toBeGreaterThan(
      vi.mocked(invoke).mock.invocationCallOrder[disconnectCall],
    );
  });

  it("does not arm when there is no active config to connect", async () => {
    const armLastUsedStamp = vi.fn();
    const hook = renderHook(() => {
      const [status, setStatus] = useState<VpnStatus>("disconnected");
      const [, setError] = useState<string | null>(null);
      const reconnectResolve = useRef<(() => void) | null>(null);
      return useVpnActions({
        config: { configPath: "", logLevel: "info" } as VpnConfig,
        status,
        setStatus,
        setError,
        i18n,
        reconnectResolve,
        armLastUsedStamp,
      });
    });

    await act(async () => {
      await hook.result.current.handleConnect();
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("vpn_connect", expect.anything());
    expect(armLastUsedStamp).not.toHaveBeenCalled();
  });

  // IN-01 (03.1 round 4): a rejected connect started from `error` produces no status edge, so the
  // App's status effect cannot drop the stamp. The catch drops it explicitly, naming the path it
  // armed so the App can leave a newer connect's stamp alone.
  it("IN-01: a rejected vpn_connect drops the stamp it armed, naming that path", async () => {
    const armLastUsedStamp = vi.fn();
    const dropLastUsedStamp = vi.fn();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_connect") throw new Error("connect failed");
      return null;
    });
    const { hook } = renderReconnectHarness("error", { armLastUsedStamp, dropLastUsedStamp });

    await act(async () => {
      await hook.result.current.actions.handleConnect();
    });

    expect(armLastUsedStamp).toHaveBeenCalledWith("/config.json");
    expect(dropLastUsedStamp).toHaveBeenCalledTimes(1);
    expect(dropLastUsedStamp).toHaveBeenCalledWith("/config.json");
    expect(armLastUsedStamp.mock.invocationCallOrder[0]).toBeLessThan(
      dropLastUsedStamp.mock.invocationCallOrder[0],
    );
    expect(hook.result.current.status).toBe("error");
  });

  it("IN-01: an accepted vpn_connect does not drop the stamp", async () => {
    const dropLastUsedStamp = vi.fn();
    const { hook } = renderReconnectHarness("disconnected", { dropLastUsedStamp });

    await act(async () => {
      await hook.result.current.actions.handleConnect();
    });

    expect(dropLastUsedStamp).not.toHaveBeenCalled();
  });

  it("switchTo does not arm: a switch and the revert leg keep their own stamping", async () => {
    const armLastUsedStamp = vi.fn();
    const { hook } = renderReconnectHarness("disconnected", { armLastUsedStamp });

    await act(async () => {
      await hook.result.current.actions.switchTo("/other.json", { stampLastUsed: false });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", expect.objectContaining({ configPath: "/other.json" }));
    expect(armLastUsedStamp).not.toHaveBeenCalled();
  });
});

// ─────────────────────────────────────────────────────────────────────────
// Phase 37.1 (D-18): handleReconnect can run ONE server-side step between the teardown and the
// reconnect. The server panel uses it to restart the endpoint (verbose journal switch) while the
// app's own session is safely down. Without a step the flow is exactly the one tested above.
// ─────────────────────────────────────────────────────────────────────────
describe("useVpnActions.handleReconnect(between) (Phase 37.1 D-18)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    setupListenMock();
    i18n.changeLanguage("ru");
    vi.mocked(invoke).mockResolvedValue(null);
  });

  /** Drive a reconnect to the end: deliver the teardown's "disconnected" event, await the flow. */
  async function runReconnect(
    hook: ReturnType<typeof renderReconnectHarness>["hook"],
    between?: () => Promise<void>,
  ): Promise<unknown> {
    let outcome: unknown = "resolved";
    await act(async () => {
      const p = hook.result.current.actions.handleReconnect(between);
      await Promise.resolve();
      emitEvent("vpn-status", { status: "disconnected" });
      try {
        await p;
      } catch (e) {
        outcome = e;
      }
    });
    return outcome;
  }
  const names = () => vi.mocked(invoke).mock.calls.map((c) => c[0]);

  it("runs the step once, after the teardown and before the reconnect", async () => {
    let ledgerAtStep: unknown[] = [];
    const between = vi.fn(async () => {
      ledgerAtStep = names();
    });
    const { hook } = renderReconnectHarness("connected");

    const outcome = await runReconnect(hook, between);

    expect(outcome).toBe("resolved");
    expect(between).toHaveBeenCalledTimes(1);
    // At the step the tunnel was already torn down and the reconnect had not started.
    expect(ledgerAtStep).toContain("vpn_disconnect");
    expect(ledgerAtStep).not.toContain("vpn_connect");
    expect(names()).toContain("vpn_connect");
  });

  it("without a step the calls are exactly the plain reconnect", async () => {
    const { hook } = renderReconnectHarness("connected");

    expect(await runReconnect(hook)).toBe("resolved");

    expect(names().filter((n) => n === "vpn_disconnect")).toHaveLength(1);
    expect(names().filter((n) => n === "vpn_connect")).toHaveLength(1);
  });

  it("a rejecting step still reconnects, then the reconnect rejects with the step's error", async () => {
    const failure = new Error("SSH_CONNECT_FAILED");
    const between = vi.fn(async () => {
      throw failure;
    });
    const { hook } = renderReconnectHarness("connected");

    const outcome = await runReconnect(hook, between);

    expect(between).toHaveBeenCalledTimes(1);
    // The user is never left disconnected by a server-side failure.
    expect(names()).toContain("vpn_connect");
    expect(outcome).toBe(failure);
  });

  it("does not run the step when the reconnect does not start (not connected)", async () => {
    const between = vi.fn(async () => {});
    const { hook } = renderReconnectHarness("disconnected");

    await act(async () => {
      await hook.result.current.actions.handleReconnect(between);
    });

    expect(between).not.toHaveBeenCalled();
    expect(names()).not.toContain("vpn_disconnect");
  });

  it("does not run the step when the teardown is refused", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_disconnect") throw new Error("Lock error");
      return null;
    });
    const between = vi.fn(async () => {});
    const { hook } = renderReconnectHarness("connected");

    await act(async () => {
      await hook.result.current.actions.handleReconnect(between);
    });

    expect(between).not.toHaveBeenCalled();
    expect(names()).not.toContain("vpn_connect");
  });
});

// ─────────────────────────────────────────────────────────────────────────
// Phase 37.1 (FE-03, FE-08): handleReconnect(between, before). `before` runs once the reconnect is
// certain to start (the status guard passed) and BEFORE the teardown. A caller puts there what must
// change only when a reconnect really follows: the planned-restart announcement, the deletion of the
// HTTP/2 record. A `before` that rejects stops the reconnect before anything is touched.
// ─────────────────────────────────────────────────────────────────────────
describe("useVpnActions.handleReconnect(between, before) (Phase 37.1 FE-03, FE-08)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    setupListenMock();
    i18n.changeLanguage("ru");
    vi.mocked(invoke).mockResolvedValue(null);
  });

  async function run(
    hook: ReturnType<typeof renderReconnectHarness>["hook"],
    between: (() => Promise<void>) | undefined,
    before: ReconnectBefore | undefined,
  ): Promise<unknown> {
    let outcome: unknown = "resolved";
    await act(async () => {
      const p = hook.result.current.actions.handleReconnect(between, before);
      // Handled at once: a flow that stops early rejects while the macrotask below is awaited.
      const settled = p.then(
        () => ({ failed: false as const }),
        (e: unknown) => ({ failed: true as const, e }),
      );
      // A macrotask, not one microtask: an asynchronous live-status read (R3-02) sits ahead of the
      // teardown, and the `disconnected` edge must arrive once the flow waits for it.
      await new Promise((resolve) => setTimeout(resolve, 0));
      emitEvent("vpn-status", { status: "disconnected" });
      const result = await settled;
      if (result.failed) outcome = result.e;
    });
    return outcome;
  }
  const names = () => vi.mocked(invoke).mock.calls.map((c) => c[0]);

  it("runs before once, ahead of the teardown", async () => {
    let ledger: unknown[] = [];
    const before = vi.fn(async () => {
      ledger = names();
    });
    const { hook } = renderReconnectHarness("connected");

    expect(await run(hook, undefined, before)).toBe("resolved");

    expect(before).toHaveBeenCalledTimes(1);
    expect(ledger).not.toContain("vpn_disconnect");
    expect(names()).toContain("vpn_disconnect");
    expect(names()).toContain("vpn_connect");
  });

  it("runs before ahead of the between step too", async () => {
    const order: string[] = [];
    const before = vi.fn(async () => {
      order.push("before");
    });
    const between = vi.fn(async () => {
      order.push("between");
    });
    const { hook } = renderReconnectHarness("connected");

    await run(hook, between, before);

    expect(order).toEqual(["before", "between"]);
  });

  it("a before that rejects stops the reconnect before the teardown and rethrows", async () => {
    const failure = new Error("BEFORE_STEP_FAILED");
    const before = vi.fn(async () => {
      throw failure;
    });
    const between = vi.fn(async () => {});
    const { hook } = renderReconnectHarness("connected");

    const outcome = await run(hook, between, before);

    expect(outcome).toBe(failure);
    expect(names()).not.toContain("vpn_disconnect");
    expect(names()).not.toContain("vpn_connect");
    expect(between).not.toHaveBeenCalled();
  });

  // R2-02: `before` can take seconds (forgetting the record reads the gateway, which waits for an
  // ARP answer on a flaky network). A backend recovery that starts meanwhile owns the session, so
  // the flow reads the live status again and stops before the teardown.
  it.each(["recovering", "reconnecting", "disconnected", "error", "disconnecting"] as const)(
    "a before that resolves after the status moved to %s tears nothing down and says why",
    async (moved) => {
      let live: VpnStatus = "connected";
      const undo = vi.fn(async () => {});
      const before = vi.fn(async () => {
        live = moved;
        return undo;
      });
      const between = vi.fn(async () => {});
      const { hook } = renderReconnectHarness("connected", { liveStatus: () => live });

      const outcome = await run(hook, between, before);

      expect(outcome).toBeInstanceOf(Error);
      expect((outcome as Error).message).toBe(RECONNECT_SUPERSEDED);
      expect(names()).not.toContain("vpn_disconnect");
      expect(names()).not.toContain("vpn_connect");
      expect(names()).not.toContain("set_switch_or_reconnect_pending");
      expect(between).not.toHaveBeenCalled();
      // What the step changed for this reconnect alone is taken back (the announcement).
      expect(undo).toHaveBeenCalledTimes(1);
      expect(hook.result.current.manualReconnectActiveRef.current).toBe(false);
    },
  );

  // R3-02: the live status may be asked of the backend, so the reader can answer with a promise.
  it("an asynchronous live status that says recovering stops the reconnect before the teardown", async () => {
    const undo = vi.fn(async () => {});
    const before = vi.fn(async () => undo);
    const { hook } = renderReconnectHarness("connected", {
      liveStatus: async () => "recovering" as VpnStatus,
    });

    const outcome = await run(hook, undefined, before);

    expect((outcome as Error).message).toBe(RECONNECT_SUPERSEDED);
    expect(names()).not.toContain("vpn_disconnect");
    expect(undo).toHaveBeenCalledTimes(1);
  });

  it("an asynchronous live status that says connected lets the reconnect go on", async () => {
    const before = vi.fn(async () => {});
    const { hook } = renderReconnectHarness("connected", {
      liveStatus: async () => "connected" as VpnStatus,
    });

    expect(await run(hook, undefined, before)).toBe("resolved");
    expect(names()).toContain("vpn_disconnect");
    expect(names()).toContain("vpn_connect");
  });

  it("a before whose session is still live goes on and never runs its undo", async () => {
    const undo = vi.fn(async () => {});
    const before = vi.fn(async () => undo);
    const { hook } = renderReconnectHarness("connected", { liveStatus: () => "connected" });

    expect(await run(hook, undefined, before)).toBe("resolved");

    expect(names()).toContain("vpn_disconnect");
    expect(names()).toContain("vpn_connect");
    expect(undo).not.toHaveBeenCalled();
  });

  it("a failing undo still reports the superseded reconnect", async () => {
    const before = vi.fn(async () => async () => {
      throw new Error("journal is not writable");
    });
    let live: VpnStatus = "connected";
    const { hook } = renderReconnectHarness("connected", { liveStatus: () => live });
    before.mockImplementationOnce(async () => {
      live = "recovering";
      return async () => {
        throw new Error("journal is not writable");
      };
    });

    const outcome = await run(hook, undefined, before);

    expect((outcome as Error).message).toBe(RECONNECT_SUPERSEDED);
    expect(names()).not.toContain("vpn_disconnect");
  });

  it("does not run before when the reconnect does not start (not connected)", async () => {
    const before = vi.fn(async () => {});
    const { hook } = renderReconnectHarness("disconnected");

    await act(async () => {
      await hook.result.current.actions.handleReconnect(undefined, before);
    });

    expect(before).not.toHaveBeenCalled();
    expect(names()).not.toContain("vpn_disconnect");
  });
});
