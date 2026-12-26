import { useSyncExternalStore } from "react";
import { listen } from "@tauri-apps/api/event";
import { ADGUARD_WAIT_EVENT, type AdguardWaitEvent } from "../ipc/events";
import type { VpnStatus } from "../types";

// CONN-DNS-04: a connect can wait for an AdGuard that is still starting. The automatic connect waits
// in this window before any core runs, and the backend waits between two cores. Both set this one
// flag, so the panels can say what the time goes on. One module-level store (the shape of useVpnHeld).

let waiting = false;
const subscribers = new Set<() => void>();
let unlisten: Promise<() => void> | null = null;
// Bumped on stop/reset so a callback from an earlier start cannot write into a later one.
let generation = 0;

/** Also called by the window's own wait (`useAutoConnect`), which must end it on every way out. */
export function setAdguardWait(active: boolean) {
  if (waiting === active) return;
  waiting = active;
  for (const notify of [...subscribers]) notify();
}

function start() {
  const mine = ++generation;
  unlisten = listen<AdguardWaitEvent>(ADGUARD_WAIT_EVENT, (event) => {
    if (mine === generation) setAdguardWait(event.payload?.active === true);
  });
  // A failed registration leaves only the general words on the screen.
  unlisten.catch(() => {});
}

function stop() {
  generation++;
  void unlisten?.then((off) => off()).catch(() => {});
  unlisten = null;
}

function subscribe(onChange: () => void): () => void {
  subscribers.add(onChange);
  if (subscribers.size === 1) start();
  return () => {
    subscribers.delete(onChange);
    if (subscribers.size === 0) stop();
  };
}

/** Is the connect on the screen waiting for AdGuard right now? */
export function useAdguardWait(status: VpnStatus): boolean {
  const current = useSyncExternalStore(subscribe, () => waiting);
  return current && status === "connecting";
}

/** Test-only: forget the store between tests without calling unlisten. */
export function __resetAdguardWaitForTests() {
  generation++;
  waiting = false;
  subscribers.clear();
  unlisten = null;
}
