/**
 * saveCoordinator — awaitable "save every panel, then reconnect" (UI-04, D-12).
 *
 * «Сохранить и переподключить» used to fire a window event and call its own save in the same tick,
 * so the reconnect could start before the sibling panel finished writing (stale rules in force) and
 * a failed sibling save went unnoticed. Each panel with editable state now registers a saver here;
 * `saveAndReconnect` awaits all of them in a fixed order and reconnects only when every save
 * succeeded. Module-level registry like dirtyTracker: the panels are siblings with no shared parent
 * state, and the registry holds functions only, never user data.
 *
 * Phase 37 (D-04, D-09, D-11): the same registry also saves WITHOUT reconnecting (`saveAll`),
 * returns every panel to its saved state (`discardAll`) and keeps a small store of which sources
 * hold unsaved edits (`publishUnsaved` / `getUnsavedSnapshot`) that the floating bar, the
 * server-switch guard and the quit guard read. Only `saveAndReconnect` ever touches the VPN.
 */

export type PeerId = "settings" | "routing";

/**
 * `saved: false` means the panel had nothing unsaved and wrote nothing; omitting it counts as a
 * write. A failed result carries the raw error for the caller to present (D-09).
 */
export type PeerResult = { ok: true; saved?: boolean } | { ok: false; error: unknown };

export type SaveOutcome =
  | { kind: "ok" }
  | { kind: "save_failed"; error: unknown }
  | { kind: "reconnect_failed"; error?: unknown };

export interface SaveAndReconnectOptions {
  reconnect: () => Promise<void>;
  /**
   * Read after the reconnect settles: a reconnect that fails goes through the status machinery
   * (status becomes "error") instead of throwing, so the rejection alone does not tell.
   */
  reconnectFailed?: () => boolean;
}

type Saver = () => Promise<PeerResult>;

// Settings first, then routing. Rust serializes writes to the same profile, so the order only
// makes the outcome and the first reported failure deterministic.
const PEER_ORDER: readonly PeerId[] = ["settings", "routing"];

// Per id, the registrations in order; the newest one is the active saver (IN-04).
const peers = new Map<PeerId, Saver[]>();

/**
 * Register a panel's silent save. A newer registration of an id takes over from the earlier
 * saver. The returned function removes this registration only: a stale unregister never drops a
 * newer saver, and when the newer one ends the earlier saver is active again (IN-04: the editor's
 * one-save registration used to delete the main settings panel's saver).
 */
export function registerPeerSave(id: PeerId, save: Saver): () => void {
  const stack = peers.get(id) ?? [];
  stack.push(save);
  peers.set(id, stack);
  return () => {
    const current = peers.get(id);
    if (!current) return;
    const i = current.lastIndexOf(save);
    if (i >= 0) current.splice(i, 1);
    if (current.length === 0) peers.delete(id);
  };
}

// One macrotask: lets React commit the status the reconnect just set before it is read back.
function settle(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

interface CycleResult {
  outcome: SaveOutcome;
  /** The reconnect step ran (or was already covered) and the cycle ended ok. */
  reconnected: boolean;
}

// A "save" cycle only writes (D-11); a "reconnect" cycle writes and then reconnects.
type CycleSpec = { kind: "save" } | { kind: "reconnect"; opts: SaveAndReconnectOptions };

/**
 * `skipRedundantReconnect` is set for the one coalesced extra cycle when the cycle before it
 * reconnected: if no panel had anything left to write, that reconnect already used the newest
 * files and a second one would only tear the tunnel down again.
 */
async function runCycle(spec: CycleSpec, skipRedundantReconnect: boolean): Promise<CycleResult> {
  let saved = false;
  for (const id of PEER_ORDER) {
    const stack = peers.get(id);
    const save = stack ? stack[stack.length - 1] : undefined;
    if (!save) continue;
    let result: PeerResult;
    try {
      result = await save();
    } catch (error) {
      result = { ok: false, error };
    }
    if (!result.ok) {
      // D-12: a failed save never reconnects; the VPN stays as it was and the edits stay on screen.
      return { outcome: { kind: "save_failed", error: result.error }, reconnected: false };
    }
    if (result.saved !== false) saved = true;
  }

  // A save-only cycle never reconnects, so a saveAndReconnect queued behind it is never skipped
  // as redundant (reconnected stays false).
  if (spec.kind === "save") return { outcome: { kind: "ok" }, reconnected: false };
  const opts = spec.opts;

  if (skipRedundantReconnect && !saved) return { outcome: { kind: "ok" }, reconnected: true };

  try {
    await opts.reconnect();
  } catch (error) {
    return { outcome: { kind: "reconnect_failed", error }, reconnected: false };
  }
  if (opts.reconnectFailed) {
    await settle();
    // A check that throws counts as a failed reconnect: a cycle must always resolve, or one bad
    // read would reject every call queued behind it.
    let failed: boolean;
    try {
      failed = opts.reconnectFailed();
    } catch {
      failed = true;
    }
    if (failed) return { outcome: { kind: "reconnect_failed" }, reconnected: false };
  }
  return { outcome: { kind: "ok" }, reconnected: true };
}

// Single flight (E-03, E-02). A call made while a cycle runs does not start a parallel one and is
// not dropped: every such call shares ONE extra cycle that starts when the running one ends, so
// the newest edits are written (and reconnected) exactly once more. A cycle that rejects never
// blocks the next one: the queued cycle runs either way. State lives in module variables, not
// React state, because two sibling panels share it.
interface QueuedCycle {
  kind: CycleSpec["kind"];
  promise: Promise<SaveOutcome>;
}

let activeCycle: Promise<CycleResult> | null = null;
let queuedCycle: QueuedCycle | null = null;

async function execute(spec: CycleSpec, previousReconnected: boolean): Promise<SaveOutcome> {
  const cycle = runCycle(spec, previousReconnected);
  activeCycle = cycle;
  try {
    return (await cycle).outcome;
  } finally {
    if (activeCycle === cycle) activeCycle = null;
  }
}

/** `wait` settles with whether the cycle before this one reconnected; it never rejects. */
function enqueue(spec: CycleSpec, wait: Promise<boolean>): QueuedCycle {
  const entry: QueuedCycle = {
    kind: spec.kind,
    promise: wait.then((previousReconnected) => {
      // A later call may have replaced this entry with a reconnect cycle chained behind it; only
      // clear the slot when it is still ours.
      if (queuedCycle === entry) queuedCycle = null;
      return execute(spec, previousReconnected);
    }),
  };
  queuedCycle = entry;
  return entry;
}

function afterActive(): Promise<boolean> {
  return (activeCycle as Promise<CycleResult>).then(
    (previous) => previous.reconnected,
    () => false,
  );
}

/**
 * Save every registered source without reconnecting (D-11). A call that arrives while a cycle is
 * queued joins it (a queued reconnect cycle saves as well); one that arrives while only a cycle
 * is running queues a single save-only cycle behind it.
 */
export function saveAll(): Promise<SaveOutcome> {
  if (queuedCycle) return queuedCycle.promise;
  if (activeCycle) return enqueue({ kind: "save" }, afterActive()).promise;
  return execute({ kind: "save" }, false);
}

export function saveAndReconnect(opts: SaveAndReconnectOptions): Promise<SaveOutcome> {
  const spec: CycleSpec = { kind: "reconnect", opts };
  if (queuedCycle) {
    if (queuedCycle.kind === "reconnect") return queuedCycle.promise;
    // A save-only cycle is queued: the reconnect must still happen, so chain its own cycle behind
    // that one and let later callers join this one.
    return enqueue(
      spec,
      queuedCycle.promise.then(
        () => false,
        () => false,
      ),
    ).promise;
  }
  if (activeCycle) return enqueue(spec, afterActive()).promise;
  return execute(spec, false);
}

// ─── Discard (Phase 37, D-09) ─────────────────────────────────────────────────────

export type DiscardOutcome = { kind: "ok" } | { kind: "discard_failed"; error: unknown };

// Same stack semantics as the savers: the newest registration of an id is the active one.
const discarders = new Map<PeerId, Saver[]>();

/**
 * Register how a panel returns to what is on disk. The result type is the saver's: `ok: false`
 * carries the error, and a panel with nothing to revert simply answers `{ ok: true }`.
 */
export function registerPeerDiscard(id: PeerId, discard: Saver): () => void {
  const stack = discarders.get(id) ?? [];
  stack.push(discard);
  discarders.set(id, stack);
  return () => {
    const current = discarders.get(id);
    if (!current) return;
    const i = current.lastIndexOf(discard);
    if (i >= 0) current.splice(i, 1);
    if (current.length === 0) discarders.delete(id);
  };
}

/**
 * Return every registered source to its saved state. It waits for a queued or running write first
 * (a discard racing a write would revert edits that are being saved), ignoring how that cycle
 * ended, then stops at the first failure like a save does.
 */
export async function discardAll(): Promise<DiscardOutcome> {
  const pending = queuedCycle ? queuedCycle.promise : activeCycle;
  if (pending) {
    try {
      await pending;
    } catch {
      // A rejected cycle is its caller's business; the discard still runs.
    }
  }
  for (const id of PEER_ORDER) {
    const stack = discarders.get(id);
    const discard = stack ? stack[stack.length - 1] : undefined;
    if (!discard) continue;
    let result: PeerResult;
    try {
      result = await discard();
    } catch (error) {
      result = { ok: false, error };
    }
    if (!result.ok) return { kind: "discard_failed", error: result.error };
  }
  return { kind: "ok" };
}

// ─── Unsaved-changes store (Phase 37) ─────────────────────────────────────────────

/** What one source reports about its draft. Booleans only: never rule text or profile fields (D-29). */
export interface UnsavedInfo {
  dirty: boolean;
  affectsTunnel: boolean;
  invalid: boolean;
}

export interface UnsavedSnapshot {
  dirty: boolean;
  affectsTunnel: boolean;
  invalid: boolean;
  /** Dirty sources, in PEER_ORDER. */
  sources: readonly PeerId[];
}

const unsavedInfos = new Map<PeerId, UnsavedInfo>();
const unsavedListeners = new Set<() => void>();
const CLEAN_SNAPSHOT: UnsavedSnapshot = {
  dirty: false,
  affectsTunnel: false,
  invalid: false,
  sources: [],
};
// useSyncExternalStore compares snapshots by reference, so this object is rebuilt only when a
// publish actually changes a value.
let unsavedSnapshot: UnsavedSnapshot = CLEAN_SNAPSHOT;

function rebuildUnsavedSnapshot(): boolean {
  const sources = PEER_ORDER.filter((id) => unsavedInfos.has(id));
  let affectsTunnel = false;
  let invalid = false;
  for (const id of sources) {
    const info = unsavedInfos.get(id)!;
    affectsTunnel = affectsTunnel || info.affectsTunnel;
    invalid = invalid || info.invalid;
  }
  const current = unsavedSnapshot;
  const unchanged =
    current.dirty === (sources.length > 0) &&
    current.affectsTunnel === affectsTunnel &&
    current.invalid === invalid &&
    current.sources.length === sources.length &&
    current.sources.every((id, i) => id === sources[i]);
  if (unchanged) return false;
  unsavedSnapshot = sources.length === 0 ? CLEAN_SNAPSHOT : { dirty: true, affectsTunnel, invalid, sources };
  return true;
}

/** Report (or, with null / dirty false, clear) the unsaved state of one source. */
export function publishUnsaved(id: PeerId, info: UnsavedInfo | null): void {
  if (info && info.dirty) {
    unsavedInfos.set(id, {
      dirty: true,
      affectsTunnel: info.affectsTunnel,
      invalid: info.invalid,
    });
  } else {
    unsavedInfos.delete(id);
  }
  if (!rebuildUnsavedSnapshot()) return;
  for (const listener of [...unsavedListeners]) listener();
}

export function subscribeUnsaved(listener: () => void): () => void {
  unsavedListeners.add(listener);
  return () => {
    unsavedListeners.delete(listener);
  };
}

export function getUnsavedSnapshot(): UnsavedSnapshot {
  return unsavedSnapshot;
}

export function hasUnsavedChanges(): boolean {
  return unsavedSnapshot.dirty;
}
