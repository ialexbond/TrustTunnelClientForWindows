import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import {
  registerPeerSave,
  saveAndReconnect,
  saveAll,
  registerPeerDiscard,
  discardAll,
  publishUnsaved,
  subscribeUnsaved,
  getUnsavedSnapshot,
  hasUnsavedChanges,
  type PeerResult,
} from "./saveCoordinator";

function delayed<T>(ms: number, value: T): Promise<T> {
  return new Promise((resolve) => setTimeout(() => resolve(value), ms));
}

describe("saveCoordinator (UI-04, D-12)", () => {
  const unregister: Array<() => void> = [];

  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    while (unregister.length) unregister.pop()!();
    vi.useRealTimers();
  });

  function register(id: "settings" | "routing", save: () => Promise<PeerResult>) {
    unregister.push(registerPeerSave(id, save));
  }

  it("reconnects only after the slowest peer save has resolved", async () => {
    const order: string[] = [];
    register("settings", async () => {
      order.push("settings");
      return { ok: true, saved: true };
    });
    register("routing", async () => {
      await delayed(200, null);
      order.push("routing");
      return { ok: true, saved: true };
    });
    const reconnect = vi.fn(async () => {
      order.push("reconnect");
    });

    const pending = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(199);
    expect(reconnect).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1);
    const outcome = await pending;

    expect(outcome).toEqual({ kind: "ok" });
    expect(order).toEqual(["settings", "routing", "reconnect"]);
  });

  it("stops at a peer that reports a failed save and never reconnects (D-12)", async () => {
    const error = new Error("disk full");
    const routingSave = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    register("settings", async () => ({ ok: false, error }));
    register("routing", routingSave);
    const reconnect = vi.fn(async () => {});

    const outcome = await saveAndReconnect({ reconnect });

    expect(outcome).toEqual({ kind: "save_failed", error });
    expect(reconnect).not.toHaveBeenCalled();
    expect(routingSave).not.toHaveBeenCalled();
  });

  it("treats a throwing peer as a failed save", async () => {
    const error = new Error("boom");
    register("routing", async () => {
      throw error;
    });
    const reconnect = vi.fn(async () => {});

    const outcome = await saveAndReconnect({ reconnect });

    expect(outcome).toEqual({ kind: "save_failed", error });
    expect(reconnect).not.toHaveBeenCalled();
  });

  it("reconnects when no panel is registered", async () => {
    const reconnect = vi.fn(async () => {});

    const outcome = await saveAndReconnect({ reconnect });

    expect(outcome).toEqual({ kind: "ok" });
    expect(reconnect).toHaveBeenCalledTimes(1);
  });

  it("reports reconnect_failed when the reconnect rejects", async () => {
    register("settings", async () => ({ ok: true, saved: true }));
    const error = new Error("spawn refused");

    const outcome = await saveAndReconnect({
      reconnect: async () => {
        throw error;
      },
    });

    expect(outcome).toEqual({ kind: "reconnect_failed", error });
  });

  it("reports reconnect_failed when the status machinery ends in error", async () => {
    register("settings", async () => ({ ok: true, saved: true }));
    const reconnect = vi.fn(async () => {});

    const pending = saveAndReconnect({ reconnect, reconnectFailed: () => true });
    await vi.runAllTimersAsync();

    expect(await pending).toEqual({ kind: "reconnect_failed" });
    expect(reconnect).toHaveBeenCalledTimes(1);
  });

  it("an unregistered peer is no longer called", async () => {
    const save = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    const off = registerPeerSave("routing", save);
    off();

    await saveAndReconnect({ reconnect: async () => {} });

    expect(save).not.toHaveBeenCalled();
  });

  it("re-registering an id replaces the earlier saver, and the stale unregister keeps the new one", async () => {
    const first = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    const second = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    const offFirst = registerPeerSave("routing", first);
    unregister.push(registerPeerSave("routing", second));
    offFirst();

    await saveAndReconnect({ reconnect: async () => {} });

    expect(first).not.toHaveBeenCalled();
    expect(second).toHaveBeenCalledTimes(1);
  });

  // IN-04 (whole-phase review): a panel that registers the same id for one save (the editor
  // with autoSave off) must hand the slot back to the main panel's saver when it unregisters.
  it("restores the earlier saver when the newer registration of the same id ends", async () => {
    const main = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    const temporary = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    unregister.push(registerPeerSave("settings", main));
    const offTemporary = registerPeerSave("settings", temporary);
    offTemporary();

    await saveAndReconnect({ reconnect: async () => {} });

    expect(temporary).not.toHaveBeenCalled();
    expect(main).toHaveBeenCalledTimes(1);
  });
});

describe("saveCoordinator coalescing (E-03)", () => {
  const unregister: Array<() => void> = [];

  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    while (unregister.length) unregister.pop()!();
    vi.useRealTimers();
  });

  it("three calls during a running cycle run exactly one more cycle and all resolve", async () => {
    const settingsSave = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    const routingSave = vi.fn(async (): Promise<PeerResult> => {
      await delayed(200, null);
      return { ok: true, saved: true };
    });
    unregister.push(registerPeerSave("settings", settingsSave));
    unregister.push(registerPeerSave("routing", routingSave));
    const reconnect = vi.fn(async () => {
      await delayed(50, null);
    });

    const first = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(10);
    const second = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(10);
    const third = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(2000);

    await expect(first).resolves.toEqual({ kind: "ok" });
    await expect(second).resolves.toEqual({ kind: "ok" });
    await expect(third).resolves.toEqual({ kind: "ok" });
    expect(settingsSave).toHaveBeenCalledTimes(2);
    expect(routingSave).toHaveBeenCalledTimes(2);
    expect(reconnect).toHaveBeenCalledTimes(2);
  });

  it("two clicks with no new edit give one save per panel and one reconnect", async () => {
    let dirty = true;
    const save = vi.fn(async (): Promise<PeerResult> => {
      if (!dirty) return { ok: true, saved: false };
      await delayed(100, null);
      dirty = false;
      return { ok: true, saved: true };
    });
    unregister.push(registerPeerSave("routing", save));
    const reconnect = vi.fn(async () => {});

    const first = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(10);
    const second = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(1000);

    await expect(first).resolves.toEqual({ kind: "ok" });
    await expect(second).resolves.toEqual({ kind: "ok" });
    expect(reconnect).toHaveBeenCalledTimes(1);
    // The coalesced cycle asked the panel and found nothing to write.
    expect(save.mock.calls.length).toBe(2);
  });

  it("an edit made during the first cycle is saved and reconnected by the extra cycle", async () => {
    let unsaved = 1;
    unregister.push(
      registerPeerSave("routing", async (): Promise<PeerResult> => {
        if (unsaved === 0) return { ok: true, saved: false };
        await delayed(100, null);
        unsaved -= 1;
        return { ok: true, saved: true };
      }),
    );
    const reconnect = vi.fn(async () => {});

    const first = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(10);
    unsaved += 1; // a newer edit lands while the first save is in flight
    const second = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(1000);

    await first;
    await second;
    expect(unsaved).toBe(0);
    expect(reconnect).toHaveBeenCalledTimes(2);
  });

  it("a call after the cycles ended starts a fresh cycle", async () => {
    const reconnect = vi.fn(async () => {});

    await saveAndReconnect({ reconnect });
    await saveAndReconnect({ reconnect });

    expect(reconnect).toHaveBeenCalledTimes(2);
  });

  it("a coalesced caller gets the failed outcome of the extra cycle (D-12)", async () => {
    let calls = 0;
    const error = new Error("second write failed");
    unregister.push(
      registerPeerSave("routing", async (): Promise<PeerResult> => {
        calls += 1;
        await delayed(100, null);
        return calls === 1 ? { ok: true, saved: true } : { ok: false, error };
      }),
    );
    const reconnect = vi.fn(async () => {});

    const first = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(10);
    const second = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(1000);

    await expect(first).resolves.toEqual({ kind: "ok" });
    await expect(second).resolves.toEqual({ kind: "save_failed", error });
    expect(reconnect).toHaveBeenCalledTimes(1);
  });
});

describe("saveCoordinator recovery after a failing cycle (WR-11)", () => {
  const unregister: Array<() => void> = [];

  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    while (unregister.length) unregister.pop()!();
    vi.useRealTimers();
  });

  it("a throwing reconnectFailed check resolves to reconnect_failed instead of rejecting", async () => {
    const reconnect = vi.fn(async () => {});
    const pending = saveAndReconnect({
      reconnect,
      reconnectFailed: () => {
        throw new Error("status read failed");
      },
    });
    await vi.advanceTimersByTimeAsync(10);

    await expect(pending).resolves.toEqual({ kind: "reconnect_failed" });
    expect(reconnect).toHaveBeenCalledTimes(1);
  });

  it("a call queued behind a throwing cycle still runs its own save and reconnect", async () => {
    const save = vi.fn(async (): Promise<PeerResult> => {
      await delayed(100, null);
      return { ok: true, saved: true };
    });
    unregister.push(registerPeerSave("routing", save));
    const firstReconnect = vi.fn(async () => {});
    const secondReconnect = vi.fn(async () => {});

    const first = saveAndReconnect({
      reconnect: firstReconnect,
      reconnectFailed: () => {
        throw new Error("status read failed");
      },
    });
    await vi.advanceTimersByTimeAsync(10);
    const second = saveAndReconnect({ reconnect: secondReconnect });
    await vi.advanceTimersByTimeAsync(2000);

    await expect(first).resolves.toEqual({ kind: "reconnect_failed" });
    await expect(second).resolves.toEqual({ kind: "ok" });
    expect(save).toHaveBeenCalledTimes(2);
    expect(secondReconnect).toHaveBeenCalledTimes(1);
  });

  it("a call made after a failed cycle starts a fresh cycle with save and reconnect", async () => {
    const save = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    unregister.push(registerPeerSave("routing", save));

    const failed = saveAndReconnect({
      reconnect: async () => {},
      reconnectFailed: () => {
        throw new Error("status read failed");
      },
    });
    await vi.advanceTimersByTimeAsync(10);
    await expect(failed).resolves.toEqual({ kind: "reconnect_failed" });

    const reconnect = vi.fn(async () => {});
    const next = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(10);

    await expect(next).resolves.toEqual({ kind: "ok" });
    expect(save).toHaveBeenCalledTimes(2);
    expect(reconnect).toHaveBeenCalledTimes(1);
  });
});

describe("saveCoordinator save-only cycles (D-11, E-01, E-02)", () => {
  const unregister: Array<() => void> = [];

  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    while (unregister.length) unregister.pop()!();
    vi.useRealTimers();
  });

  it("saveAll runs the saver and resolves ok", async () => {
    const save = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    unregister.push(registerPeerSave("routing", save));

    await expect(saveAll()).resolves.toEqual({ kind: "ok" });
    expect(save).toHaveBeenCalledTimes(1);
  });

  it("saveAll runs every registered source in PEER_ORDER", async () => {
    const order: string[] = [];
    unregister.push(
      registerPeerSave("routing", async () => {
        order.push("routing");
        return { ok: true, saved: true };
      }),
    );
    unregister.push(
      registerPeerSave("settings", async () => {
        order.push("settings");
        return { ok: true, saved: true };
      }),
    );

    await saveAll();

    expect(order).toEqual(["settings", "routing"]);
  });

  it("saveAll reports a failing saver as save_failed and stops there (E-01)", async () => {
    const error = new Error("disk full");
    const routing = vi.fn(async (): Promise<PeerResult> => ({ ok: true, saved: true }));
    unregister.push(registerPeerSave("settings", async () => ({ ok: false, error })));
    unregister.push(registerPeerSave("routing", routing));

    await expect(saveAll()).resolves.toEqual({ kind: "save_failed", error });
    expect(routing).not.toHaveBeenCalled();
  });

  it("five saveAll calls while one cycle runs produce at most two write cycles (E-02)", async () => {
    const save = vi.fn(async (): Promise<PeerResult> => {
      await delayed(100, null);
      return { ok: true, saved: true };
    });
    unregister.push(registerPeerSave("routing", save));

    const all = [saveAll()];
    await vi.advanceTimersByTimeAsync(10);
    for (let i = 0; i < 4; i += 1) all.push(saveAll());
    await vi.advanceTimersByTimeAsync(2000);

    for (const p of all) await expect(p).resolves.toEqual({ kind: "ok" });
    expect(save.mock.calls.length).toBeLessThanOrEqual(2);
  });

  it("a saveAndReconnect requested during a save-only cycle runs after it and reconnects once", async () => {
    const save = vi.fn(async (): Promise<PeerResult> => {
      await delayed(100, null);
      return { ok: true, saved: true };
    });
    unregister.push(registerPeerSave("routing", save));
    const reconnect = vi.fn(async () => {});

    const first = saveAll();
    await vi.advanceTimersByTimeAsync(10);
    const second = saveAndReconnect({ reconnect });
    const third = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(2000);

    await expect(first).resolves.toEqual({ kind: "ok" });
    await expect(second).resolves.toEqual({ kind: "ok" });
    await expect(third).resolves.toEqual({ kind: "ok" });
    expect(save).toHaveBeenCalledTimes(2);
    expect(reconnect).toHaveBeenCalledTimes(1);
  });

  it("a saveAndReconnect chained behind a queued save-only cycle still reconnects once", async () => {
    const save = vi.fn(async (): Promise<PeerResult> => {
      await delayed(100, null);
      return { ok: true, saved: true };
    });
    unregister.push(registerPeerSave("routing", save));
    const reconnect = vi.fn(async () => {});

    const running = saveAll();
    await vi.advanceTimersByTimeAsync(10);
    const queuedSave = saveAll();
    const withReconnect = saveAndReconnect({ reconnect });
    await vi.advanceTimersByTimeAsync(3000);

    await expect(running).resolves.toEqual({ kind: "ok" });
    await expect(queuedSave).resolves.toEqual({ kind: "ok" });
    await expect(withReconnect).resolves.toEqual({ kind: "ok" });
    expect(reconnect).toHaveBeenCalledTimes(1);
  });

  it("repeated saveAndReconnect calls reconnect at most once per coalesced cycle (UI-02)", async () => {
    const save = vi.fn(async (): Promise<PeerResult> => {
      await delayed(100, null);
      return { ok: true, saved: true };
    });
    unregister.push(registerPeerSave("routing", save));
    const reconnect = vi.fn(async () => {});

    const calls = [saveAndReconnect({ reconnect })];
    await vi.advanceTimersByTimeAsync(10);
    for (let i = 0; i < 4; i += 1) calls.push(saveAndReconnect({ reconnect }));
    await vi.advanceTimersByTimeAsync(3000);

    for (const p of calls) await expect(p).resolves.toEqual({ kind: "ok" });
    expect(reconnect.mock.calls.length).toBeLessThanOrEqual(2);
  });
});

describe("saveCoordinator unsaved store (D-29, E-03)", () => {
  afterEach(() => {
    publishUnsaved("settings", null);
    publishUnsaved("routing", null);
  });

  it("starts clean", () => {
    expect(getUnsavedSnapshot()).toEqual({
      dirty: false,
      affectsTunnel: false,
      invalid: false,
      sources: [],
    });
    expect(hasUnsavedChanges()).toBe(false);
  });

  it("publishes a dirty source and returns a stable reference between reads", () => {
    publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: false });

    const a = getUnsavedSnapshot();
    const b = getUnsavedSnapshot();
    expect(a).toEqual({ dirty: true, affectsTunnel: true, invalid: false, sources: ["routing"] });
    expect(Object.is(a, b)).toBe(true);
    expect(hasUnsavedChanges()).toBe(true);
  });

  it("publishing null clears the source", () => {
    publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: false });
    publishUnsaved("routing", null);

    expect(getUnsavedSnapshot()).toEqual({
      dirty: false,
      affectsTunnel: false,
      invalid: false,
      sources: [],
    });
  });

  it("a dirty:false info removes the source as well", () => {
    publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: false });
    publishUnsaved("routing", { dirty: false, affectsTunnel: true, invalid: false });

    expect(getUnsavedSnapshot().sources).toEqual([]);
  });

  it("lists every dirty source in PEER_ORDER and ORs the flags", () => {
    publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: false });
    publishUnsaved("settings", { dirty: true, affectsTunnel: false, invalid: true });

    expect(getUnsavedSnapshot()).toEqual({
      dirty: true,
      affectsTunnel: true,
      invalid: true,
      sources: ["settings", "routing"],
    });
  });

  it("notifies subscribers only when the snapshot changes, and stops after unsubscribe", () => {
    const listener = vi.fn();
    const off = subscribeUnsaved(listener);

    publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: false });
    publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: false });
    expect(listener).toHaveBeenCalledTimes(1);

    off();
    publishUnsaved("routing", null);
    expect(listener).toHaveBeenCalledTimes(1);
  });

  it("stores booleans and ids only (T-37-01)", () => {
    publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: false });

    const snap = getUnsavedSnapshot();
    expect(Object.keys(snap).sort()).toEqual(["affectsTunnel", "dirty", "invalid", "sources"]);
    for (const key of ["dirty", "affectsTunnel", "invalid"] as const) {
      expect(typeof snap[key]).toBe("boolean");
    }
    expect(snap.sources.every((s) => s === "routing" || s === "settings")).toBe(true);
  });
});

describe("saveCoordinator discardAll (D-09, E-01)", () => {
  const unregister: Array<() => void> = [];

  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    while (unregister.length) unregister.pop()!();
    vi.useRealTimers();
  });

  it("runs the registered discard once and resolves ok", async () => {
    const discard = vi.fn(async (): Promise<PeerResult> => ({ ok: true }));
    unregister.push(registerPeerDiscard("routing", discard));

    await expect(discardAll()).resolves.toEqual({ kind: "ok" });
    expect(discard).toHaveBeenCalledTimes(1);
  });

  it("runs every source in PEER_ORDER", async () => {
    const order: string[] = [];
    unregister.push(
      registerPeerDiscard("routing", async () => {
        order.push("routing");
        return { ok: true };
      }),
    );
    unregister.push(
      registerPeerDiscard("settings", async () => {
        order.push("settings");
        return { ok: true };
      }),
    );

    await discardAll();

    expect(order).toEqual(["settings", "routing"]);
  });

  it("resolves discard_failed for a discard that returns ok:false and stops there", async () => {
    const error = new Error("unreadable");
    const routing = vi.fn(async (): Promise<PeerResult> => ({ ok: true }));
    unregister.push(registerPeerDiscard("settings", async () => ({ ok: false, error })));
    unregister.push(registerPeerDiscard("routing", routing));

    await expect(discardAll()).resolves.toEqual({ kind: "discard_failed", error });
    expect(routing).not.toHaveBeenCalled();
  });

  it("resolves discard_failed for a discard that throws", async () => {
    const error = new Error("boom");
    unregister.push(
      registerPeerDiscard("routing", async () => {
        throw error;
      }),
    );

    await expect(discardAll()).resolves.toEqual({ kind: "discard_failed", error });
  });

  it("a newer registration wins and the stale unregister keeps it", async () => {
    const first = vi.fn(async (): Promise<PeerResult> => ({ ok: true }));
    const second = vi.fn(async (): Promise<PeerResult> => ({ ok: true }));
    const offFirst = registerPeerDiscard("routing", first);
    unregister.push(registerPeerDiscard("routing", second));
    offFirst();

    await discardAll();

    expect(first).not.toHaveBeenCalled();
    expect(second).toHaveBeenCalledTimes(1);
  });

  it("waits for a running save cycle before it discards", async () => {
    const order: string[] = [];
    unregister.push(
      registerPeerSave("routing", async () => {
        await delayed(100, null);
        order.push("save");
        return { ok: true, saved: true };
      }),
    );
    unregister.push(
      registerPeerDiscard("routing", async () => {
        order.push("discard");
        return { ok: true };
      }),
    );

    const saving = saveAll();
    await vi.advanceTimersByTimeAsync(10);
    const discarding = discardAll();
    await vi.advanceTimersByTimeAsync(1000);

    await saving;
    await expect(discarding).resolves.toEqual({ kind: "ok" });
    expect(order).toEqual(["save", "discard"]);
  });
});
