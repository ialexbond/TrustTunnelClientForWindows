import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { act, fireEvent, screen } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getVersion } from "@tauri-apps/api/app";
import i18n from "./shared/i18n";
import App from "./App";
import { renderWithProviders as render } from "./test/test-utils";
import { publishUnsaved, registerPeerSave, type PeerResult } from "./shared/utils/saveCoordinator";

// Phase 28 (28-03, OQ-1) — the active-config pointer seam.
//
// WHY A SEPARATE FILE: `App.test.tsx` is 3.7k lines of switch/status-machine coverage; this
// spec is a single narrow contract (which `vpn-flow` origins the window adopts a pointer
// from) and its harness needs nothing that file's fixtures provide. Keeping it apart means a
// failure here names the seam, not "App".
//
// THE CONTRACT: Rust owns the failover walk (28-02) but the ACTIVE-CONFIG POINTER is
// frontend-owned — only `performSwitch` and this listener write it. When the walk recovers on
// a candidate that is not the origin, Rust announces the switch on the `vpn-flow` event the
// tray connect already uses, and the window adopts the pointer from it. Without this, Rust is
// connected to B while every single-config surface (Routing, Settings, the status panel) still
// says A — the exact desync `App.tsx:790-803` documents.

// ─── Heavy children are mocked; only App's own wiring is under test ───

vi.mock("./components/SetupWizard", () => ({
  __esModule: true,
  default: () => <div data-testid="setup-wizard">SetupWizard</div>,
}));

// Mount counters (37-12): a failover adoption must not remount the panels that can hold an open editor
// window (connection editor, user edit window, Fail2ban), or their drafts would be torn down.
const mounts = { connection: 0, control: 0 };
// eslint-disable-next-line @typescript-eslint/no-explicit-any
let controlPanelProps: any = {};
vi.mock("./components/ControlPanelPage", async () => {
  const React = await import("react");
  return {
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    ControlPanelPage: (props: any) => {
      controlPanelProps = props;
      React.useEffect(() => {
        mounts.control += 1;
      }, []);
      return <div data-testid="control-panel-page">ControlPanelPage</div>;
    },
  };
});

// The panel's `refresh()` is the third half of the adoption (the hero card must follow the
// pointer), so the double records the calls instead of no-oping them silently.
const refreshCalls = { count: 0 };
// eslint-disable-next-line @typescript-eslint/no-explicit-any
let connectionPanelProps: any = {};
vi.mock("./components/connection/ConnectionPanel", async () => {
  const React = await import("react");
  return {
    __esModule: true,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    ConnectionPanel: React.forwardRef((props: any, ref: any) => {
      // eslint-disable-next-line react-hooks/globals
      connectionPanelProps = props;
      React.useEffect(() => {
        mounts.connection += 1;
      }, []);
      React.useImperativeHandle(
        ref,
        () => ({ reload: () => {}, refresh: () => { refreshCalls.count += 1; } }),
        [],
      );
      return <div data-testid="connection-panel">ConnectionPanel</div>;
    }),
  };
});

vi.mock("./components/RoutingPanel", () => ({
  __esModule: true,
  default: () => <div data-testid="routing-panel">RoutingPanel</div>,
}));

vi.mock("./components/LogPanel", () => ({
  __esModule: true,
  default: () => <div data-testid="log-panel">LogPanel</div>,
}));

vi.mock("./components/AboutPanel", () => ({
  __esModule: true,
  default: () => <div data-testid="about-panel">AboutPanel</div>,
}));

vi.mock("./components/AppSettingsPanel", () => ({
  __esModule: true,
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  default: (props: any) => <div data-testid="app-settings-panel">{props.statusPanel}</div>,
}));

// The status panel's «Подключить» is one of the window's connect initiators (it calls
// `handleConnectActive`), so the double exposes it as a button instead of swallowing the props.
vi.mock("./components/StatusPanel", () => ({
  __esModule: true,
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  default: (props: any) => (
    <div data-testid="status-panel">
      StatusPanel
      <button type="button" data-testid="status-panel-connect" onClick={() => void props.onConnect?.()}>
        connect
      </button>
    </div>
  ),
}));

// eslint-disable-next-line @typescript-eslint/no-explicit-any
(globalThis as any).fetch = vi.fn().mockResolvedValue({
  ok: true,
  json: async () => ({ tag_name: "v1.5.0", assets: [], body: "", html_url: "https://github.com" }),
});

// ─── Event plumbing: capture the listen callbacks so a test can emit on a channel ───

// eslint-disable-next-line @typescript-eslint/no-explicit-any
type ListenCallback = (event: { payload: any }) => void;
let listenCallbacks: Record<string, ListenCallback[]> = {};

// eslint-disable-next-line @typescript-eslint/no-explicit-any
function emitEvent(eventName: string, payload: any) {
  (listenCallbacks[eventName] || []).forEach((cb) => cb({ payload }));
}

const CFG_A = "/config-a.toml";
const CFG_B = "/config-b.toml";

function twoConfigInvoke() {
  return async (cmd: string) => {
    if (cmd === "read_client_config") return { vpn_mode: "general" };
    if (cmd === "auto_detect_config") return null;
    if (cmd === "get_auto_connect") return false;
    if (cmd === "list_configs")
      return [
        { id: "id-a", name: "A", host: "a.example.com", user: "u", path: CFG_A, order: 0, last_used: true },
        { id: "id-b", name: "B", host: "b.example.com", user: "u", path: CFG_B, order: 1, last_used: false },
      ];
    if (cmd === "ping_config_endpoint") return { status: "ok", ms: 30 };
    return null;
  };
}

// G-03.1-5: the REAL spelling pair. Rust's tray door announces the canonical Windows
// extended-length form of the path while `list_configs` (and the card) hold the plain one.
// The synthetic CFG_A/CFG_B above share one string for both sides, which is why the
// mismatch stayed green; these two never do.
const WIN_A = "C:\\cfg\\a.toml";
const WIN_B = "C:\\cfg\\b.toml";
const WIN_B_VERBATIM = "\\\\?\\C:\\cfg\\b.toml";

function windowsSpelledInvoke() {
  return async (cmd: string) => {
    if (cmd === "read_client_config") return { vpn_mode: "general" };
    if (cmd === "auto_detect_config") return null;
    if (cmd === "get_auto_connect") return false;
    if (cmd === "list_configs")
      return [
        { id: "id-a", name: "A", host: "a.example.com", user: "u", path: WIN_A, order: 0, last_used: true },
        { id: "id-b", name: "B", host: "b.example.com", user: "u", path: WIN_B, order: 1, last_used: false },
      ];
    if (cmd === "ping_config_endpoint") return { status: "ok", ms: 30 };
    return null;
  };
}

/** Mount App with the Windows-spelled manifest; `pointer` is the stored tt_config_path. */
async function mountWindowsSpelled(pointer: string) {
  localStorage.setItem("tt_config_path", pointer);
  localStorage.setItem("tt_log_level", "info");
  vi.mocked(invoke).mockImplementation(windowsSpelledInvoke());
  await act(async () => {
    render(<App />);
  });
  await act(async () => {
    await vi.advanceTimersByTimeAsync(50);
  });
  refreshCalls.count = 0;
}

/**
 * Mount App with the two-config manifest (marker on A) and `pointer` as the active config.
 * The launch auto-connect is switched OFF unless a test asks for it: it would otherwise arm a
 * pending stamp 1.5 s after mount and make every other test in the file timing-dependent.
 */
async function mountWithPointer(pointer: string, opts: { autoConnect?: boolean } = {}) {
  localStorage.setItem("tt_config_path", pointer);
  localStorage.setItem("tt_log_level", "info");
  localStorage.setItem("tt_auto_connect", opts.autoConnect ? "true" : "false");
  vi.mocked(invoke).mockImplementation(twoConfigInvoke());
  await act(async () => {
    render(<App />);
  });
  await act(async () => {
    await vi.advanceTimersByTimeAsync(50);
  });
  refreshCalls.count = 0;
}

/** Mount App with the two-config manifest and A as the active pointer. */
async function mountWithActiveA() {
  await mountWithPointer(CFG_A);
}

describe("App — vpn-flow pointer adoption (28-03 / OQ-1)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.useFakeTimers({ shouldAdvanceTime: true });
    i18n.changeLanguage("ru");
    localStorage.clear();
    listenCallbacks = {};
    refreshCalls.count = 0;
    connectionPanelProps = {};
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    vi.mocked(listen).mockImplementation(async (eventName: string, callback: any) => {
      if (!listenCallbacks[eventName]) listenCallbacks[eventName] = [];
      listenCallbacks[eventName].push(callback);
      return () => {};
    });
    vi.mocked(getVersion).mockResolvedValue("3.0.0");
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("adopts the pointer from a failover connect: active config, tt_config_path, and a list refresh", async () => {
    await mountWithActiveA();
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_A);

    // Rust walked the queue and recovered on candidate #2 — it announces the switch on the
    // channel the tray connect already uses, carrying the config PATH only (D-29, no secret).
    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover", configPath: CFG_B });
    });

    expect(connectionPanelProps.activeConfigPath).toBe(CFG_B);
    expect(localStorage.getItem("tt_config_path")).toBe(CFG_B);
    expect(refreshCalls.count).toBeGreaterThan(0);
  });

  it("ignores a failover connect that carries no config path", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover" });
    });

    // Nothing to adopt → nothing changes. A blanked pointer would unmount the hero card.
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_A);
    expect(localStorage.getItem("tt_config_path")).toBe(CFG_A);
    expect(refreshCalls.count).toBe(0);
  });

  it("still adopts the pointer from a tray connect (the precedent must not regress)", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });

    expect(connectionPanelProps.activeConfigPath).toBe(CFG_B);
    expect(localStorage.getItem("tt_config_path")).toBe(CFG_B);
  });

  // ─── FB-02: the switch must be announced IN THE WINDOW too (D-04) ───
  //
  // The desktop notification is suppressed by `notify::maybe_fire` whenever the main window is
  // visible and not minimized, on the premise that an in-app surface already reports the
  // transition. For the failover switch that premise was false — the adoption branch pushed
  // nothing — so with the window open the hero card silently changed to a different server, i.e.
  // a different exit country, with no explanation anywhere. These pin the restored premise.

  it("announces a failover switch in the window, naming the server it moved to", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover", configPath: CFG_B });
    });

    expect(
      await screen.findByText(i18n.t("messages.auto_switched", { name: "B" })),
    ).toBeInTheDocument();
  });

  it("still announces the switch when the target is not in the list, without inventing a name", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover", configPath: "/gone.toml" });
    });

    expect(
      await screen.findByText(i18n.t("messages.auto_switched_unnamed")),
    ).toBeInTheDocument();
  });

  it("does not announce a TRAY connect — the user just did that by hand", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });

    expect(
      screen.queryByText(i18n.t("messages.auto_switched", { name: "B" })),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(i18n.t("messages.auto_switched_unnamed")),
    ).not.toBeInTheDocument();
  });

  // ─── WR-06: the adopted server must also become the PERSISTED last-used one ───
  //
  // The frontend sibling of blocker CR-01. CR-01 kept the BACKEND's own record of the live
  // config honest; this keeps the MANIFEST honest. The manifest marker is a file, so unlike the
  // in-session pointer it survives a restart — and `useAutoConnect` reads it to decide which
  // server to resume, while `list_configs` sorts `last_used DESC, order ASC`. Left un-moved, a
  // failover A→C leaves the dead A recorded as the last used server: it stays at the top of the
  // list, and a restart whose app-level pointer is unusable resumes A — the server that just
  // died — burning a fresh failover walk to get back to C.
  //
  // These fail on the pre-fix branch: the adoption body never called `markLastUsed`, so
  // `set_last_used` was simply never invoked for either origin.

  it("WR-06: moves the manifest last-used marker to the failover target", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover", configPath: CFG_B });
    });

    // The id is resolved from the manifest by path (set_last_used takes the id, not the path).
    // Only an id crosses — no config content, no password (D-29).
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-b" });
    // …and it is B that is marked, never the abandoned A.
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-a" });
  });

  // WR-02 (03.1 review): the tray announces the connect BEFORE routing, spawn and handshake, so
  // the announcement is not proof that the server works. The window's own switch rule
  // (performSwitch) stamps «last used» only on the terminal `connected` edge — a failed connect
  // must not move the manifest marker, which drives the list order and the tray's choice after a
  // relaunch (the launch auto-connect follows the app-level pointer when one is set and usable,
  // so the marker does not govern it in that case). A tray connect follows the same rule; only
  // the failover origin (its candidate has already connected) stamps at once.

  it("WR-02: a TRAY connect does not stamp «last used» on the announcement", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  it("WR-02: a TRAY connect stamps «last used» once the terminal `connected` edge arrives", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    // Only an id crosses (D-29); B is marked, never the abandoned A.
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-b" });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-a" });
  });

  it("WR-02: a TRAY connect that ends in `error` leaves the previous marker untouched", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "error", error: "connect-timeout" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  it("WR-02: a failed tray connect is forgotten — a LATER connect of another config never stamps the dead one", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "error", error: "connect-timeout" });
    });
    // A later, unrelated connect reaches `connected` (a reconnect, a window connect …).
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  it("WR-02: a tray connect cancelled back to `disconnected` never stamps", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  it("WR-02: a tray disconnect announcement drops the pending stamp", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });
    await act(async () => {
      emitEvent("vpn-flow", { action: "disconnect", origin: "tray" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  // The `samePath(pending, active)` guard in the status effect is the only thing that stops a
  // pending stamp from marking a config the window has since left. Every test above announces a
  // tray connect, which itself moves the active pointer to that path, so the guard is always
  // true there; this one moves the pointer away before `connected` and fails if the guard goes.
  it("WR-02: a pending tray stamp is dropped when the window has moved to another config before `connected`", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    // A failover announcement adopts A: the active pointer leaves B while B's stamp is pending.
    // The failover origin stamps its own candidate at once, without touching B's pending stamp.
    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover", configPath: CFG_A });
    });
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-a" });

    vi.mocked(invoke).mockClear();
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    // A is the active config at `connected`, so B, which did not become the live server, is
    // never marked.
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  // WR-02 (second round): the same rule for a FRESH connect started from the window (a card's
  // «Подключить» with no live tunnel). `vpn_connect` accepting the spawn proves nothing about the
  // server, so the window must not stamp «last used» there either: a failed connect would move the
  // manifest marker (list order, the tray's choice after a relaunch). It stamps on the terminal
  // `connected` edge through the same pending-stamp mechanism the tray connect uses. The launch
  // auto-connect follows the app-level pointer when one is set and usable (WR-05), so this edge-only
  // stamp does not decide it in that case.

  it("WR-02: a fresh window connect does not stamp «last used» when vpn_connect is accepted", async () => {
    await mountWithActiveA();

    await act(async () => {
      await connectionPanelProps.onSwitchTo(CFG_B);
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", expect.objectContaining({ configPath: CFG_B }));
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  it("WR-02: a fresh window connect stamps «last used» once the terminal `connected` edge arrives", async () => {
    await mountWithActiveA();

    await act(async () => {
      await connectionPanelProps.onSwitchTo(CFG_B);
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-b" });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-a" });
  });

  it("WR-02: a fresh window connect stamps once, not again on a later reconnect", async () => {
    await mountWithActiveA();

    await act(async () => {
      await connectionPanelProps.onSwitchTo(CFG_B);
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });
    vi.mocked(invoke).mockClear();
    await act(async () => {
      emitEvent("vpn-status", { status: "reconnecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  it("WR-02: a fresh window connect that ends in `error` leaves the previous marker untouched", async () => {
    await mountWithActiveA();

    await act(async () => {
      await connectionPanelProps.onSwitchTo(CFG_B);
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "error", error: "connect-timeout" });
    });
    // A later, unrelated connect reaches `connected`: the dead B must not be stamped by it.
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  it("WR-02: a fresh window connect whose spawn is refused never stamps, not even at a later `connected`", async () => {
    await mountWithActiveA();
    const base = twoConfigInvoke();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_connect") throw new Error("connect failed");
      return base(cmd);
    });

    await act(async () => {
      await connectionPanelProps.onSwitchTo(CFG_B);
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  // IN-02 (03.1): the explicit clear after a refused spawn is what covers the case where the batch
  // produces NO status edge. Starting from `disconnected`, the refused test above sees the
  // `disconnected` → `error` edge and the status effect clears the stamp on its own, so it would pass
  // without the explicit clear. Starting from `error` the refused connect goes `error` → `connecting`
  // → `error` inside one batch: no edge, the effect never runs, and only the explicit clear stops the
  // stamp from lingering until a later `connected`.
  it("IN-02: a refused spawn from `error` (no status edge) never stamps, not even at a later `connected`", async () => {
    await mountWithActiveA();
    await act(async () => {
      emitEvent("vpn-status", { status: "error", error: "connect-timeout" });
    });
    const base = twoConfigInvoke();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_connect") throw new Error("connect failed");
      return base(cmd);
    });

    await act(async () => {
      await connectionPanelProps.onSwitchTo(CFG_B);
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", expect.objectContaining({ configPath: CFG_B }));
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  it("WR-02: a fresh window connect superseded by a disconnect never stamps", async () => {
    await mountWithActiveA();
    const base = twoConfigInvoke();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_connect") return { spawned: false, reason: "superseded" };
      return base(cmd);
    });

    await act(async () => {
      await connectionPanelProps.onSwitchTo(CFG_B);
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  // WR-01 (03.1 round 3): ONE rule for every path in the window that starts a connect of config X:
  // arm `pendingLastUsedStampRef` with X and let the status effect settle it. The card's fresh
  // connect is covered above; these pin the rest — the status panel's «Подключить», Ctrl+Shift+C
  // (the same handler), save-and-reconnect, and the launch auto-connect.
  //
  // They start from the state a failed card connect leaves behind: the active pointer is B and
  // the manifest marker is still A. Before the fix none of these paths ever moved the marker, so
  // B stayed unmarked however many times it connected.

  it("WR-01: a status-panel connect stamps «last used» once `connected` arrives, not on accept", async () => {
    await mountWithPointer(CFG_B);
    // The status panel is mounted on the About tab.
    await act(async () => {
      fireEvent.keyDown(window, { key: "5", ctrlKey: true });
    });

    await act(async () => {
      screen.getByTestId("status-panel-connect").click();
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", expect.objectContaining({ configPath: CFG_B }));
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());

    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-b" });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-a" });
  });

  it("WR-01: Ctrl+Shift+C connects the active config through the same rule and stamps it on `connected`", async () => {
    await mountWithPointer(CFG_B);

    await act(async () => {
      fireEvent.keyDown(window, { code: "KeyC", ctrlKey: true, shiftKey: true });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", expect.objectContaining({ configPath: CFG_B }));
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  it("WR-01: a status-panel connect that ends in `error` leaves the previous marker untouched", async () => {
    await mountWithPointer(CFG_B);
    await act(async () => {
      fireEvent.keyDown(window, { key: "5", ctrlKey: true });
    });

    await act(async () => {
      screen.getByTestId("status-panel-connect").click();
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "error", error: "connect-timeout" });
    });
    // A later, unrelated connect reaches `connected`: the dead B must not be stamped by it.
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  // IN-01 (03.1 round 4): the retry «Подключить» after a failure starts from `error`. A rejected
  // `vpn_connect` then goes `error` → `connecting` → `error` inside one batch: no status edge, the
  // status effect never runs, and only an explicit drop in `handleConnect`'s catch stops the armed
  // stamp from lingering until a later `connected`.
  it("IN-01: a status-panel connect refused from `error` (no status edge) never stamps, not even at a later `connected`", async () => {
    await mountWithPointer(CFG_B);
    await act(async () => {
      emitEvent("vpn-status", { status: "error", error: "connect-timeout" });
    });
    await act(async () => {
      fireEvent.keyDown(window, { key: "5", ctrlKey: true });
    });
    const base = twoConfigInvoke();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_connect") throw new Error("connect failed");
      return base(cmd);
    });

    await act(async () => {
      screen.getByTestId("status-panel-connect").click();
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", expect.objectContaining({ configPath: CFG_B }));
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  // The drop is bound to the config the rejected connect armed. A newer connect that armed another
  // config while the refusal was still in flight (here a tray connect of A) keeps its own stamp. The
  // whole exchange runs in ONE act so the refusal produces no status edge that would settle the
  // stamp on its own: only the drop's path check decides.
  it("IN-01: a refused connect never drops the stamp a newer connect of another config armed", async () => {
    await mountWithPointer(CFG_B);
    await act(async () => {
      emitEvent("vpn-status", { status: "error", error: "connect-timeout" });
    });
    await act(async () => {
      fireEvent.keyDown(window, { key: "5", ctrlKey: true });
    });
    const base = twoConfigInvoke();
    let rejectConnect: ((e: Error) => void) | null = null;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_connect") {
        return new Promise((_resolve, reject) => {
          rejectConnect = reject;
        });
      }
      return base(cmd);
    });

    await act(async () => {
      screen.getByTestId("status-panel-connect").click();
      // Let B's connect reach `vpn_connect` (it awaits the ping push first).
      for (let i = 0; i < 50 && !rejectConnect; i += 1) await Promise.resolve();
      expect(rejectConnect).not.toBeNull();
      // While B's connect is still pending, the tray starts a connect of A and the window adopts it.
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_A });
      rejectConnect!(new Error("connect failed"));
      for (let i = 0; i < 20; i += 1) await Promise.resolve();
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-a" });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  it("WR-01: save-and-reconnect stamps the config it reconnected once `connected` arrives", async () => {
    await mountWithPointer(CFG_B);
    // A live tunnel on B: nothing is pending, so reaching `connected` stamps nothing yet.
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());

    let reconnect: Promise<void> | undefined;
    await act(async () => {
      reconnect = connectionPanelProps.onReconnect();
    });
    // The teardown's `disconnected` releases the wait; the reconnect then calls vpn_connect.
    await act(async () => {
      emitEvent("vpn-status", { status: "disconnected" });
    });
    await act(async () => {
      await reconnect;
    });
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", expect.objectContaining({ configPath: CFG_B }));
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());

    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-b" });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-a" });
  });

  it("WR-01: the launch auto-connect stamps the config it connected once `connected` arrives", async () => {
    // Pointer B, marker A: the auto-connect follows the pointer (WR-05), so it connects B.
    await mountWithPointer(CFG_B, { autoConnect: true });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", expect.objectContaining({ configPath: CFG_B }));
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());

    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-b" });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-a" });
  });

  it("WR-01: a launch auto-connect that ends in `error` leaves the previous marker untouched", async () => {
    await mountWithPointer(CFG_B, { autoConnect: true });
    const base = twoConfigInvoke();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "vpn_connect") throw new Error("connect failed");
      return base(cmd);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    // A later, unrelated connect reaches `connected`: the dead B must not be stamped by it.
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-b" });
  });

  it("G-03.1-5: a tray connect announced in the verbatim spelling stamps the card that holds the plain spelling on `connected`", async () => {
    await mountWindowsSpelled(WIN_A);

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: WIN_B_VERBATIM });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });

    // The id is resolved from the manifest by path; before the fix the `\\?\` string matched
    // no manifest entry, so the stamp was silently skipped.
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("set_last_used", { id: "id-b" });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", { id: "id-a" });
  });

  // ─── G-03.1-5: a pointer 3.0.0 persisted in the verbatim spelling is healed ───
  //
  // 3.0.0's tray door wrote the canonical `\\?\` form into tt_config_path. Comparisons already
  // treat it as the same file; the heal only stops the stale spelling travelling further (into
  // vpn_connect's stored pointer and back out through the tray). It touches ONLY the verbatim
  // spelling — separator/case differences are left as stored, because useAutoConnect passes the
  // app's own spelling to vpn_connect and that behaviour is pinned.

  it("G-03.1-5: rewrites a persisted `\\\\?\\` pointer to the manifest's own spelling once the list loads", async () => {
    await mountWindowsSpelled(WIN_B_VERBATIM);

    expect(connectionPanelProps.activeConfigPath).toBe(WIN_B);
    expect(localStorage.getItem("tt_config_path")).toBe(WIN_B);
  });

  it("G-03.1-5: leaves a pointer without the verbatim prefix byte-for-byte as stored", async () => {
    await mountWindowsSpelled("C:/cfg/b.toml");

    expect(connectionPanelProps.activeConfigPath).toBe("C:/cfg/b.toml");
    expect(localStorage.getItem("tt_config_path")).toBe("C:/cfg/b.toml");
  });

  it("G-03.1-5: leaves a verbatim pointer that matches no listed config as stored", async () => {
    const gone = "\\\\?\\C:\\cfg\\gone.toml";
    await mountWindowsSpelled(gone);

    expect(connectionPanelProps.activeConfigPath).toBe(gone);
    expect(localStorage.getItem("tt_config_path")).toBe(gone);
  });

  it("WR-06: stamps nothing when there is no pointer to adopt", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover" });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  it("WR-06: stamps nothing for an unrecognised origin", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "something-else", configPath: CFG_B });
    });

    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  it("ignores an unrecognised origin", async () => {
    await mountWithActiveA();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "something-else", configPath: CFG_B });
    });

    expect(connectionPanelProps.activeConfigPath).toBe(CFG_A);
    expect(localStorage.getItem("tt_config_path")).toBe(CFG_A);
  });
});

// UI-04 / E-03 — «Сохранить и переподключить» requests made while a connect, reconnect or
// recovery is already in flight must not be dropped (the old guard returned silently) and must not
// double up: exactly one more reconnect runs once the status is `connected`, otherwise none.
describe("App — coalesced reconnect requests (UI-04, E-03)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.useFakeTimers({ shouldAdvanceTime: true });
    i18n.changeLanguage("ru");
    localStorage.clear();
    listenCallbacks = {};
    refreshCalls.count = 0;
    connectionPanelProps = {};
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    vi.mocked(listen).mockImplementation(async (eventName: string, callback: any) => {
      if (!listenCallbacks[eventName]) listenCallbacks[eventName] = [];
      listenCallbacks[eventName].push(callback);
      return () => {};
    });
    vi.mocked(getVersion).mockResolvedValue("3.0.0");
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  const calls = (cmd: string) => vi.mocked(invoke).mock.calls.filter((c) => c[0] === cmd).length;
  const emitStatus = async (status: string) => {
    await act(async () => {
      emitEvent("vpn-status", { status });
    });
  };

  /** A live tunnel on B with the first save-and-reconnect flow started and not yet torn down. */
  async function startFirstReconnect() {
    await mountWithPointer(CFG_B);
    await emitStatus("connected");
    vi.mocked(invoke).mockClear();
    let first: Promise<void> | undefined;
    await act(async () => {
      first = connectionPanelProps.onReconnect();
    });
    expect(calls("vpn_disconnect")).toBe(1);
    // Boxed: returning the bare promise from an async function would wait for the teardown.
    return { first: first as Promise<void> };
  }

  async function finishFirstReconnect(first: Promise<void>) {
    await emitStatus("disconnected");
    await act(async () => {
      await first;
    });
    expect(calls("vpn_connect")).toBe(1);
  }

  async function finishReconnect(flow: Promise<void>) {
    await emitStatus("disconnected");
    await act(async () => {
      await flow;
    });
  }

  it("a request made during the in-flight reconnect is held, then runs once when `connected`", async () => {
    const { first } = await startFirstReconnect();

    await act(async () => {
      await connectionPanelProps.onReconnect();
      await connectionPanelProps.onReconnect();
    });
    // Held, not started: still the first teardown only.
    expect(calls("vpn_disconnect")).toBe(1);

    await finishFirstReconnect(first);
    await emitStatus("connecting");
    expect(calls("vpn_disconnect")).toBe(1);
    await emitStatus("connected");

    // The held request (two clicks, one request) starts exactly one more teardown.
    expect(calls("vpn_disconnect")).toBe(2);
    await emitStatus("disconnected");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(50);
    });
    expect(calls("vpn_connect")).toBe(2);

    await emitStatus("connecting");
    await emitStatus("connected");
    expect(calls("vpn_disconnect")).toBe(2);
  });

  it("a held request is dropped when the flow ends in `error`", async () => {
    const { first } = await startFirstReconnect();
    await act(async () => {
      await connectionPanelProps.onReconnect();
    });

    await finishFirstReconnect(first);
    await emitStatus("error");
    await emitStatus("connecting");
    await emitStatus("connected");

    expect(calls("vpn_disconnect")).toBe(1);
    expect(calls("vpn_connect")).toBe(1);
  });

  it("a held request is dropped when the flow ends `disconnected`", async () => {
    const { first } = await startFirstReconnect();
    await act(async () => {
      await connectionPanelProps.onReconnect();
    });

    await finishFirstReconnect(first);
    await emitStatus("disconnected");
    await emitStatus("connecting");
    await emitStatus("connected");

    expect(calls("vpn_disconnect")).toBe(1);
    expect(calls("vpn_connect")).toBe(1);
  });

  it("a request made during a backend recovery waits for `connected` and reconnects once", async () => {
    await mountWithPointer(CFG_B);
    await emitStatus("connected");
    await emitStatus("recovering");
    vi.mocked(invoke).mockClear();

    await act(async () => {
      await connectionPanelProps.onReconnect();
    });
    expect(calls("vpn_disconnect")).toBe(0);

    await emitStatus("connected");

    expect(calls("vpn_disconnect")).toBe(1);
  });

  // FE-03 / FE-08: a `before` step runs only when the reconnect really starts, ahead of the teardown.
  it("a request with a before step runs it ahead of the teardown", async () => {
    await mountWithPointer(CFG_B);
    await emitStatus("connected");
    vi.mocked(invoke).mockClear();
    const seen: number[] = [];
    const before = vi.fn(async () => {
      seen.push(calls("vpn_disconnect"));
    });

    let flow: Promise<void> | undefined;
    await act(async () => {
      flow = connectionPanelProps.onReconnect(undefined, before);
    });
    expect(before).toHaveBeenCalledTimes(1);
    expect(seen).toEqual([0]);
    expect(calls("vpn_disconnect")).toBe(1);

    await finishReconnect(flow as Promise<void>);
  });

  // R3-01: the drop is told to the caller (a rejection with a code), so it can say the setting
  // applies on the next connect. A resolved promise would look the same as a DNS question still open.
  it("a request with a before step made during a flow in flight is dropped unrun, never held, and says so", async () => {
    const { first } = await startFirstReconnect();
    const before = vi.fn(async () => {});

    let outcome: unknown = "resolved";
    await act(async () => {
      await connectionPanelProps.onReconnect(undefined, before).catch((e: unknown) => {
        outcome = e;
      });
    });
    expect(before).not.toHaveBeenCalled();
    expect((outcome as Error).message).toBe("RECONNECT_BUSY");

    await finishFirstReconnect(first);
    await emitStatus("connecting");
    await emitStatus("connected");

    // Not held: no second teardown, and the step never ran.
    expect(before).not.toHaveBeenCalled();
    expect(calls("vpn_disconnect")).toBe(1);
    expect(calls("vpn_connect")).toBe(1);
  });

  it("a before step that rejects leaves the session alone: no teardown, no reconnect", async () => {
    await mountWithPointer(CFG_B);
    await emitStatus("connected");
    vi.mocked(invoke).mockClear();
    const before = vi.fn(async () => {
      throw new Error("BEFORE_STEP_FAILED");
    });

    await act(async () => {
      // Whether the rejection reaches the caller depends on the DNS gate; the owner of the step
      // reports its own failure, so it is not asserted here.
      await connectionPanelProps.onReconnect(undefined, before).catch(() => {});
    });

    expect(before).toHaveBeenCalledTimes(1);
    expect(calls("vpn_disconnect")).toBe(0);
    expect(calls("vpn_connect")).toBe(0);
  });

  // R2-02: the guard passed, then `before` took long enough for a backend recovery to start. The
  // recovery owns the session now: no teardown, no second flow, the step's undo runs and a plain
  // sentence says why nothing happened.
  it("a before step that outlasts the start of a backend recovery tears nothing down and says so", async () => {
    await mountWithPointer(CFG_B);
    await emitStatus("connected");
    vi.mocked(invoke).mockClear();
    let release: () => void = () => {};
    const undo = vi.fn(async () => {});
    const before = vi.fn(
      () =>
        new Promise<() => Promise<void>>((resolve) => {
          release = () => resolve(undo);
        }),
    );

    let outcome: unknown = "resolved";
    let flow: Promise<void> | undefined;
    await act(async () => {
      flow = connectionPanelProps.onReconnect(undefined, before).catch((e: unknown) => {
        outcome = e;
      });
    });
    expect(before).toHaveBeenCalledTimes(1);
    await emitStatus("recovering");
    await act(async () => {
      release();
      await flow;
    });

    expect(undo).toHaveBeenCalledTimes(1);
    expect(calls("vpn_disconnect")).toBe(0);
    expect(calls("vpn_connect")).toBe(0);
    // The DNS-gated path hands no error back (the gate does not wait for the reconnect), which is
    // why App itself says what happened; a direct path rejects with the code.
    if (outcome !== "resolved") expect((outcome as Error).message).toBe("RECONNECT_SUPERSEDED");
    // The snackbar fades in, so presence is asserted (the same as the other App snackbar tests).
    expect(await screen.findByText(i18n.t("messages.reconnect_superseded"))).toBeInTheDocument();
  });

  // R3-02: the Tauri `recovering` event can reach the listener just ahead of the reply to `before`,
  // so the render has not committed it and the render-time mirror still says `connected`. The
  // backend holds the newer status, so the re-check asks it.
  it("a before step re-checks the backend status, not only the render-time mirror", async () => {
    await mountWithPointer(CFG_B);
    await emitStatus("connected");
    const base = twoConfigInvoke();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "check_vpn_status_full") return { status: "recovering", error: null };
      return base(cmd);
    });
    vi.mocked(invoke).mockClear();
    const undo = vi.fn(async () => {});
    const before = vi.fn(async () => undo);

    let outcome: unknown = "resolved";
    await act(async () => {
      await connectionPanelProps.onReconnect(undefined, before).catch((e: unknown) => {
        outcome = e;
      });
    });

    expect(before).toHaveBeenCalledTimes(1);
    expect(undo).toHaveBeenCalledTimes(1);
    expect(calls("vpn_disconnect")).toBe(0);
    expect(calls("vpn_connect")).toBe(0);
    if (outcome !== "resolved") expect((outcome as Error).message).toBe("RECONNECT_SUPERSEDED");
    expect(await screen.findByText(i18n.t("messages.reconnect_superseded"))).toBeInTheDocument();
  });

  it("a before step goes on when the backend status agrees the session is live", async () => {
    await mountWithPointer(CFG_B);
    await emitStatus("connected");
    const base = twoConfigInvoke();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "check_vpn_status_full") return { status: "connected", error: null };
      return base(cmd);
    });
    vi.mocked(invoke).mockClear();
    const before = vi.fn(async () => {});

    let flow: Promise<void> | undefined;
    await act(async () => {
      flow = connectionPanelProps.onReconnect(undefined, before);
    });

    expect(calls("vpn_disconnect")).toBe(1);
    await finishReconnect(flow as Promise<void>);
  });

  it("a before step goes on when the backend status cannot be read", async () => {
    await mountWithPointer(CFG_B);
    await emitStatus("connected");
    const base = twoConfigInvoke();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "check_vpn_status_full") throw new Error("ipc down");
      return base(cmd);
    });
    vi.mocked(invoke).mockClear();
    const before = vi.fn(async () => {});

    let flow: Promise<void> | undefined;
    await act(async () => {
      flow = connectionPanelProps.onReconnect(undefined, before);
    });

    expect(calls("vpn_disconnect")).toBe(1);
    await finishReconnect(flow as Promise<void>);
  });

  // R2-01: the client verbose switch announces its restart as the `before` step, so a reconnect the
  // DNS question cancels must leave that step unrun: no `note_planned_restart`, no teardown.
  it("a cancelled DNS question leaves the before step unrun: nothing announced, no teardown", async () => {
    await mountWithPointer(CFG_B);
    await emitStatus("connected");
    const base = twoConfigInvoke();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_dns_warning") return "no-dns";
      return base(cmd);
    });
    vi.mocked(invoke).mockClear();
    const before = vi.fn(async () => {
      await invoke("note_planned_restart", { kind: "client-verbose" });
    });

    await act(async () => {
      await connectionPanelProps.onReconnect(undefined, before);
    });
    expect(await screen.findByText(i18n.t("dnsWarning.title"))).toBeVisible();
    await act(async () => {
      fireEvent.keyDown(document, { key: "Escape" });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(50);
    });

    expect(before).not.toHaveBeenCalled();
    expect(calls("note_planned_restart")).toBe(0);
    expect(calls("vpn_disconnect")).toBe(0);
    expect(calls("vpn_connect")).toBe(0);
  });
});

// 37-12 (D-15, E-04, Scope of D-16 and D-17): Routing reloads its rules when the active path moves, so
// a failover or tray move writes the pending edits first. Routing itself is a double here; a fake
// coordinator source stands in for it and records which path was active when it was asked to save.
describe("App — an automatic server change saves Routing first (37-12)", () => {
  const DIRTY = { dirty: true, affectsTunnel: true, invalid: false } as const;
  const AUTO_SAVED = "Изменения сохранены автоматически: подключение переключено на другой сервер";
  const callsTo = (cmd: string) => vi.mocked(invoke).mock.calls.filter((c) => c[0] === cmd).length;
  let unregister: (() => void) | null = null;
  let pathAtSave: string[] = [];

  async function emitStatusText(status: string) {
    await act(async () => {
      emitEvent("vpn-status", { status });
    });
  }

  // A Routing source that is dirty until it saves; "hold" keeps the save open until it is released.
  function routingSource(opts: { hold?: Promise<void>; fail?: boolean } = {}) {
    const saver = vi.fn<() => Promise<PeerResult>>(async () => {
      pathAtSave.push(connectionPanelProps.activeConfigPath);
      if (opts.hold) await opts.hold;
      if (opts.fail) return { ok: false, error: new Error("disk full") };
      publishUnsaved("routing", null);
      return { ok: true, saved: true };
    });
    unregister = registerPeerSave("routing", saver);
    publishUnsaved("routing", DIRTY);
    return saver;
  }

  beforeEach(() => {
    vi.clearAllMocks();
    vi.useFakeTimers({ shouldAdvanceTime: true });
    i18n.changeLanguage("ru");
    localStorage.clear();
    listenCallbacks = {};
    refreshCalls.count = 0;
    connectionPanelProps = {};
    controlPanelProps = {};
    pathAtSave = [];
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    vi.mocked(listen).mockImplementation(async (eventName: string, callback: any) => {
      if (!listenCallbacks[eventName]) listenCallbacks[eventName] = [];
      listenCallbacks[eventName].push(callback);
      return () => {};
    });
    vi.mocked(getVersion).mockResolvedValue("3.0.0");
  });

  afterEach(() => {
    unregister?.();
    unregister = null;
    publishUnsaved("routing", null);
    vi.useRealTimers();
  });

  it("a failover connect to another server saves first, then moves the pointer, and never reconnects", async () => {
    await mountWithActiveA();
    let release!: () => void;
    const saver = routingSource({ hold: new Promise<void>((resolve) => (release = resolve)) });
    vi.mocked(invoke).mockClear();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover", configPath: CFG_B });
    });

    // The write is running and the active path has not moved yet.
    expect(saver).toHaveBeenCalledTimes(1);
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_A);
    expect(localStorage.getItem("tt_config_path")).toBe(CFG_A);

    await act(async () => {
      release();
    });

    expect(pathAtSave).toEqual([CFG_A]);
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_B);
    expect(localStorage.getItem("tt_config_path")).toBe(CFG_B);
    expect(await screen.findByText(AUTO_SAVED)).toBeInTheDocument();
    // E-04: the walk is already connecting; the save must not start a second connect or teardown.
    expect(callsTo("vpn_connect")).toBe(0);
    expect(callsTo("vpn_disconnect")).toBe(0);
    expect(saver).toHaveBeenCalledTimes(1);
  });

  it("a tray connect to another server saves first too", async () => {
    await mountWithActiveA();
    const saver = routingSource();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });

    expect(saver).toHaveBeenCalledTimes(1);
    expect(pathAtSave).toEqual([CFG_A]);
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_B);
    expect(await screen.findByText(AUTO_SAVED)).toBeInTheDocument();
  });

  it("the same event for the already active server saves nothing and says nothing", async () => {
    await mountWithActiveA();
    const saver = routingSource();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover", configPath: CFG_A });
    });

    expect(saver).not.toHaveBeenCalled();
    expect(screen.queryByText(AUTO_SAVED)).not.toBeInTheDocument();
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_A);
  });

  it("a failed automatic save still moves the pointer (the tunnel already moved) and shows the error", async () => {
    await mountWithActiveA();
    const saver = routingSource({ fail: true });

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover", configPath: CFG_B });
    });

    expect(saver).toHaveBeenCalledTimes(1);
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_B);
    expect(await screen.findByText("Не удалось сохранить настройки")).toBeInTheDocument();
    expect(screen.queryByText(AUTO_SAVED)).not.toBeInTheDocument();
  });

  it("handles a disconnect that follows a connect only after the connect adopted its pointer (WR-02)", async () => {
    await mountWithActiveA();
    let release!: () => void;
    routingSource({ hold: new Promise<void>((resolve) => (release = resolve)) });
    vi.mocked(invoke).mockClear();

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
      emitEvent("vpn-flow", { action: "disconnect", origin: "tray" });
    });
    // The connect is still waiting for the save; the disconnect must wait behind it.
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_A);

    await act(async () => {
      release();
    });
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_B);

    // The disconnect ran last, so it dropped the stamp the connect armed.
    await act(async () => {
      emitEvent("vpn-status", { status: "connecting" });
    });
    await act(async () => {
      emitEvent("vpn-status", { status: "connected" });
    });
    expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("set_last_used", expect.anything());
  });

  it("adopts the pointer after 3 s even when the save is still running (WR-02)", async () => {
    await mountWithActiveA();
    let release!: () => void;
    const saver = routingSource({ hold: new Promise<void>((resolve) => (release = resolve)) });

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "tray", configPath: CFG_B });
    });
    expect(saver).toHaveBeenCalledTimes(1);
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_A);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2900);
    });
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_A);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_B);
    expect(localStorage.getItem("tt_config_path")).toBe(CFG_B);

    // The save was not cancelled: it finishes in the background.
    await act(async () => {
      release();
    });
  });

  it("a failover adoption mounts neither the connection panel nor the control panel again", async () => {
    await mountWithActiveA();
    routingSource();
    const before = { ...mounts };

    await act(async () => {
      emitEvent("vpn-flow", { action: "connect", origin: "failover", configPath: CFG_B });
    });

    expect(connectionPanelProps.activeConfigPath).toBe(CFG_B);
    expect(mounts).toEqual(before);
  });

  it("an exported config that changes the active path saves Routing first", async () => {
    await mountWithActiveA();
    const saver = routingSource();

    await act(async () => {
      controlPanelProps.onConfigExported(CFG_B);
    });

    expect(saver).toHaveBeenCalledTimes(1);
    expect(pathAtSave).toEqual([CFG_A]);
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_B);
    // An export switches no connection, so the failover wording would be false here (WR-03).
    expect(await screen.findByText("Изменения маршрутизации сохранены.")).toBeInTheDocument();
    expect(screen.queryByText(AUTO_SAVED)).not.toBeInTheDocument();
  });

  it("a card switch with Routing dirty asks first; cancel starts no connect and keeps the server and the edits", async () => {
    await mountWithPointer(CFG_A);
    await emitStatusText("connected");
    const saver = routingSource();
    vi.mocked(invoke).mockClear();

    await act(async () => {
      connectionPanelProps.onSwitchTo(CFG_B);
    });

    expect(await screen.findByText("Сохранить изменения?")).toBeInTheDocument();
    expect(callsTo("vpn_connect")).toBe(0);
    expect(callsTo("vpn_disconnect")).toBe(0);

    fireEvent.click(screen.getByRole("button", { name: "Отмена" }));

    expect(saver).not.toHaveBeenCalled();
    expect(callsTo("vpn_connect")).toBe(0);
    expect(connectionPanelProps.activeConfigPath).toBe(CFG_A);
  });

  it("a card switch with Routing dirty and the answer «Сохранить» saves once, then makes exactly one switch", async () => {
    await mountWithPointer(CFG_A);
    await emitStatusText("connected");
    const saver = routingSource();
    vi.mocked(invoke).mockClear();

    await act(async () => {
      connectionPanelProps.onSwitchTo(CFG_B);
    });
    await screen.findByText("Сохранить изменения?");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Сохранить" }));
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(50);
    });

    // The save wrote once and started nothing by itself; only the switch the user asked for tears the
    // live tunnel down, once.
    expect(saver).toHaveBeenCalledTimes(1);
    expect(callsTo("vpn_disconnect")).toBe(1);
    expect(callsTo("vpn_connect")).toBe(0);

    await emitStatusText("disconnected");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(50);
    });

    // One reconnect only: a single disconnect and a single connect, to the chosen server.
    expect(callsTo("vpn_disconnect")).toBe(1);
    expect(callsTo("vpn_connect")).toBe(1);
    expect(vi.mocked(invoke)).toHaveBeenCalledWith("vpn_connect", expect.objectContaining({ configPath: CFG_B }));
    expect(saver).toHaveBeenCalledTimes(1);
  });
});
