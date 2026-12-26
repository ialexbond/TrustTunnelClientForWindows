import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import type { ConfigSummary } from "./useConfigList";
import type { ConfigPing } from "../../components/connection/ConfigPingPill";
import type { PingTarget } from "./usePerConfigPing";

// useConfigPingSource composes useConfigList + usePerConfigPing. Mock the two child hooks (so we control
// the list + can capture the ping targets). The pure helpers (dedupeConfigsByIdentity,
// configPingToReading) stay real — the whole point is to verify the REAL freeze logic.
//
// F26: there is NO live tunnel probe anymore (a reference-host probe does not honestly traverse the
// tunnel from this process). While connected EVERY card — active included — is frozen at its pre-connect
// reachability. These tests pin that.

const CONFIGS: ConfigSummary[] = [
  { id: "a", name: "A", host: "a.win", display_host: "a.win", user: "ua", path: "/cfg/a.toml", order: 0, last_used: true },
  { id: "b", name: "B", host: "b.win", display_host: "b.win", user: "ub", path: "/cfg/b.toml", order: 1, last_used: false },
];

vi.mock("./useConfigList", () => ({
  useConfigList: () => ({ configs: CONFIGS, reload: vi.fn(), refresh: vi.fn(), loading: false }),
}));

// The mock records the last `targets` it received so a test can assert the loop probed NOTHING while
// connected, and returns a controllable live-ping map keyed by id (only for the ids in `targets`).
let lastTargets: PingTarget[] = [];
let liveMap: Record<string, ConfigPing> = {};
// One function for the life of the hook, like the real one.
const dropPing = (path: string) => {
  const target = lastTargets.find((t) => t.path === path);
  if (target) delete liveMap[target.id];
};
vi.mock("./usePerConfigPing", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./usePerConfigPing")>();
  return {
    ...actual, // keep PING_* / helpers / types real
    // The hook now returns { pings, refreshPings, pinging }. The mock still records the targets it
    // received (so a test can assert the loop probed NOTHING while connected) and derives the band map
    // from the controllable liveMap — no auto ping, no interval to fake.
    usePerConfigPing: (targets: PingTarget[]) => {
      lastTargets = targets;
      const out: Record<string, ConfigPing> = {};
      for (const t of targets) if (liveMap[t.id]) out[t.id] = liveMap[t.id];
      return { pings: out, refreshPings: async () => {}, pinging: false, dropPing };
    },
  };
});

// Imported AFTER the mocks are registered.
import { useConfigPingSource } from "./useConfigPingSource";

describe("useConfigPingSource — F24/F26 freeze (no live probe while connected)", () => {
  beforeEach(() => {
    lastTargets = [];
    liveMap = { a: { band: "green", valueMs: 70 }, b: { band: "green", valueMs: 85 } };
  });

  it("while DISCONNECTED probes every config directly and shows live readings", () => {
    const { result } = renderHook(() => useConfigPingSource("/cfg/a.toml", "disconnected"));
    // Both configs are probed (nothing excluded while down).
    expect(lastTargets.map((t) => t.id).sort()).toEqual(["a", "b"]);
    // Cards show the live direct pings; candidate B carries the live reading.
    expect(result.current.pings.a).toEqual({ band: "green", valueMs: 70 });
    expect(result.current.pings.b).toEqual({ band: "green", valueMs: 85 });
    const candB = result.current.candidates.find((c) => c.path === "/cfg/b.toml");
    expect(candB?.reading).toEqual({ status: "ok", ms: 85 });
  });

  it("BUG-B B2: while CONNECTED the target set INCLUDES the active card; with no manual refresh both cards freeze at the pre-connect band and the engine reads the frozen band", () => {
    // First render DISCONNECTED so the pre-connect readings fill lastGoodByPath (the freeze source).
    const { result, rerender } = renderHook(
      ({ status }: { status: "disconnected" | "connected" }) =>
        useConfigPingSource("/cfg/a.toml", status),
      { initialProps: { status: "disconnected" } as { status: "disconnected" | "connected" } },
    );
    expect(result.current.pings.a).toEqual({ band: "green", valueMs: 70 });
    expect(result.current.pings.b).toEqual({ band: "green", valueMs: 85 });

    // CONNECT. Ping is MANUAL-only, so simulate NO manual refresh yet → no fresh live values. BUG-B B2:
    // the ACTIVE card (A) is now IN the target set while connected too (the D-02 exclusion is removed) so
    // «Обновить пинг» can measure it on demand. Without a manual refresh both cards freeze on their
    // retained pre-connect band.
    liveMap = {};
    rerender({ status: "connected" });
    expect(lastTargets.map((t) => t.id).sort()).toEqual(["a", "b"]);

    // Without a manual refresh BOTH cards freeze at their pre-connect band (A active = 70, B = 85).
    expect(result.current.pings.a).toEqual({ band: "green", valueMs: 70 });
    expect(result.current.pings.b).toEqual({ band: "green", valueMs: 85 });
    // The engine candidate for B reads the SAME stable frozen value.
    const candB = result.current.candidates.find((c) => c.path === "/cfg/b.toml");
    expect(candB?.reading).toEqual({ status: "ok", ms: 85 });
  });

  it("BUG-B B2: a NUMERIC manual refresh while CONNECTED shows the live number on BOTH active + inactive cards; the engine stays on the frozen band", () => {
    const { result, rerender } = renderHook(
      ({ status }: { status: "disconnected" | "connected" }) =>
        useConfigPingSource("/cfg/a.toml", status),
      { initialProps: { status: "disconnected" } as { status: "disconnected" | "connected" } },
    );
    // Pre-connect fills the freeze cache (a:70, b:85).
    expect(result.current.pings.b).toEqual({ band: "green", valueMs: 85 });

    // Connect, then a manual «Обновить пинг». BUG-B B2: the ACTIVE endpoint (A) is now IN the target set,
    // so the mocked usePerConfigPing returns a live value for it too. A NUMERIC live reading shows on the
    // active card (the owner wants to see a real on-demand number).
    liveMap = { a: { band: "yellow", valueMs: 210 }, b: { band: "yellow", valueMs: 260 } };
    rerender({ status: "connected" });
    expect(lastTargets.map((t) => t.id).sort()).toEqual(["a", "b"]);

    // The ACTIVE card A now surfaces the live NUMERIC manual measurement (210) — owner wants it visible.
    // The INACTIVE card B surfaces its live number (260) as before.
    expect(result.current.pings.a).toEqual({ band: "yellow", valueMs: 210 });
    expect(result.current.pings.b).toEqual({ band: "yellow", valueMs: 260 });
    // The engine candidate STAYS on the frozen pre-connect band (85), NOT the tunnel-routed 260 — so a
    // manual refresh never poisons an auto-switch decision.
    const candB = result.current.candidates.find((c) => c.path === "/cfg/b.toml");
    expect(candB?.reading).toEqual({ status: "ok", ms: 85 });
  });

  it("BUG-B B2: an UNREACHABLE manual refresh of the ACTIVE card while CONNECTED falls back to the retained band (never «Недоступен»); the engine stays frozen", () => {
    const { result, rerender } = renderHook(
      ({ status }: { status: "disconnected" | "connected" }) =>
        useConfigPingSource("/cfg/a.toml", status),
      { initialProps: { status: "disconnected" } as { status: "disconnected" | "connected" } },
    );
    // Pre-connect fills the freeze cache (a active = 70, b = 85).
    expect(result.current.pings.a).toEqual({ band: "green", valueMs: 70 });

    // Connect + a manual refresh that reads the ACTIVE endpoint (A) as Unreachable through its own tunnel
    // (timeout, no valueMs) while B reads a live number. The user IS connected to A, so its card must
    // NEVER regress to «Недоступен» — it falls back to the retained honest 70.
    liveMap = { a: { band: "timeout" }, b: { band: "yellow", valueMs: 140 } };
    rerender({ status: "connected" });
    expect(lastTargets.map((t) => t.id).sort()).toEqual(["a", "b"]);

    // The active card keeps its frozen honest band, NOT the Unreachable live reading.
    expect(result.current.pings.a).toEqual({ band: "green", valueMs: 70 });
    expect(result.current.pings.a.band).not.toBe("timeout");
    // The inactive card B surfaces its live number.
    expect(result.current.pings.b).toEqual({ band: "yellow", valueMs: 140 });
    // The engine candidate for B stays on the frozen band (the auto-switch decision is never poisoned).
    const candB = result.current.candidates.find((c) => c.path === "/cfg/b.toml");
    expect(candB?.reading).toEqual({ status: "ok", ms: 85 });
  });

  // The core measures the round trip at every connect; the card takes that number on every path.
  describe("the ping of the session", () => {
    const answers = (answer: () => Promise<unknown>) => {
      vi.mocked(invoke).mockImplementation(async (cmd: string) =>
        cmd === "session_ping" ? answer() : null,
      );
    };
    const mount = async (first: "disconnected" | "connecting" | "connected") => {
      const hook = renderHook(
        ({ status }: { status: "disconnected" | "connecting" | "connected" }) =>
          useConfigPingSource("/cfg/a.toml", status),
        { initialProps: { status: first } as { status: "disconnected" | "connecting" | "connected" } },
      );
      await act(async () => {});
      return hook;
    };

    beforeEach(() => {
      vi.mocked(invoke).mockReset();
      liveMap = {};
    });

    it("lands on the card of the connected server with nothing measured before", async () => {
      answers(async () => ({ path: "/cfg/a.toml", ms: 62 }));
      const { result, rerender } = await mount("connecting");
      expect(result.current.pings.a).toBeUndefined();
      expect(vi.mocked(invoke)).not.toHaveBeenCalledWith("session_ping");

      rerender({ status: "connected" });
      await act(async () => {});

      expect(result.current.pings.a).toEqual({ band: "green", valueMs: 62 });
      expect(result.current.activeReading).toEqual({ status: "ok", ms: 62 });
    });

    it("lands in a window that opens while the VPN is connected", async () => {
      answers(async () => ({ path: "/cfg/a.toml", ms: 62 }));
      const { result } = await mount("connected");

      expect(result.current.pings.a).toEqual({ band: "green", valueMs: 62 });
    });

    it("replaces an older number, and belongs to the profile it names", async () => {
      // The numbers of the round before the connect are still there, as in the app.
      liveMap = { a: { band: "green", valueMs: 120 }, b: { band: "yellow", valueMs: 260 } };
      answers(async () => ({ path: "/cfg/a.toml", ms: 86 }));
      const { result, rerender } = await mount("disconnected");

      rerender({ status: "connected" });
      await act(async () => {});

      expect(result.current.pings.a).toEqual({ band: "green", valueMs: 86 });
      expect(result.current.pings.b).toEqual({ band: "yellow", valueMs: 260 });

      // It stays after the disconnect, and a round of the user is newer again.
      rerender({ status: "disconnected" });
      expect(result.current.pings.a).toEqual({ band: "green", valueMs: 86 });
      liveMap = { ...liveMap, a: { band: "green", valueMs: 91 } };
      rerender({ status: "disconnected" });
      expect(result.current.pings.a).toEqual({ band: "green", valueMs: 91 });
    });

    it.each([
      ["the core gave none", async () => null],
      [
        "the call fails",
        async () => {
          throw new Error("unknown command");
        },
      ],
    ])("keeps the number the card has when %s", async (_name, answer) => {
      liveMap = { a: { band: "green", valueMs: 70 } };
      answers(answer);
      const { result, rerender } = await mount("disconnected");
      liveMap = {};

      rerender({ status: "connected" });
      await act(async () => {});

      expect(result.current.pings.a).toEqual({ band: "green", valueMs: 70 });
    });
  });
});
