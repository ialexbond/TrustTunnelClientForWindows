import { useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { VPN_HELD_EVENT } from "../ipc/events";
import type { VpnStatus } from "../types";

// 40-12 (K6, R-02): the Kill Switch hold is a flag beside the status, not a status of its own.
// Every consumer (the card, the status panel, quiet-mode hooks) reads it through this one hook so
// they cannot drift. One module-level store owns a single `vpn-held` listener and a single
// `check_vpn_status_full` snapshot request, however many components subscribe.

export interface VpnHeldState {
  held: boolean;
}

let state: VpnHeldState = { held: false };
const subscribers = new Set<() => void>();
let unlistenPromise: Promise<() => void> | null = null;
// A live event is strictly newer than a snapshot: once one arrived, a late snapshot is dropped
// (same rule as `sawLiveStatusEventRef` in useVpnStatusSnapshot).
let sawLive = false;
// Bumped on stop/reset so a callback from an earlier start cannot write into a later one.
let generation = 0;

/** Anything but an explicit boolean `true` reads as not held (T-40-33). */
export function parseVpnHeldPayload(value: unknown): boolean {
  if (typeof value !== "object" || value === null) return false;
  return (value as { held?: unknown }).held === true;
}

function setHeld(held: boolean) {
  if (state.held === held) return;
  state = { held };
  for (const notify of [...subscribers]) notify();
}

function start() {
  const mine = ++generation;
  sawLive = false;
  unlistenPromise = listen<unknown>(VPN_HELD_EVENT, (event) => {
    if (mine !== generation) return;
    sawLive = true;
    setHeld(parseVpnHeldPayload(event.payload));
  });
  // A failed listener registration leaves the flag false; the snapshot below still seeds it.
  unlistenPromise.catch(() => {});
  invoke<{ held?: unknown } | null>("check_vpn_status_full")
    .then((snapshot) => {
      if (mine !== generation || sawLive) return;
      setHeld(snapshot?.held === true);
    })
    .catch(() => {});
}

function stop() {
  generation++;
  sawLive = false;
  state = { held: false };
  const pending = unlistenPromise;
  unlistenPromise = null;
  void pending?.then((unlisten) => unlisten()).catch(() => {});
}

function subscribe(onChange: () => void): () => void {
  subscribers.add(onChange);
  if (subscribers.size === 1) start();
  return () => {
    subscribers.delete(onChange);
    if (subscribers.size === 0) stop();
  };
}

function getSnapshot(): VpnHeldState {
  return state;
}

/** Whether the Kill Switch block is being held right now. Shared by every caller. */
export function useVpnHeld(): VpnHeldState {
  return useSyncExternalStore(subscribe, getSnapshot);
}

/**
 * The held layout shows only on a status that is already trying to get the link back. A stale
 * flag on a connected, connecting, disconnected or error card never shows it (T-40-33, K4).
 */
export function heldView(held: boolean, status: VpnStatus): boolean {
  return held && (status === "reconnecting" || status === "recovering");
}

/** Test-only: forget the store between tests without calling unlisten. */
export function __resetVpnHeldStoreForTests() {
  generation++;
  sawLive = false;
  state = { held: false };
  subscribers.clear();
  unlistenPromise = null;
}
