import { useSyncExternalStore } from "react";
import type { VpnStatus } from "../types";
import { useAdguardWait } from "./useAdguardWait";

// AUTOCONNECT-NO-NET-01: after a PC start the automatic connect can wait for a network that comes
// late. Only this window waits for it (`useAutoConnect`), so unlike the wait for AdGuard there is no
// event of the backend to follow: one module-level flag is enough.

let waitsForNetwork = false;
const subscribers = new Set<() => void>();

export function setNetworkWait(active: boolean) {
  if (waitsForNetwork === active) return;
  waitsForNetwork = active;
  for (const notify of [...subscribers]) notify();
}

function subscribe(onChange: () => void): () => void {
  subscribers.add(onChange);
  return () => {
    subscribers.delete(onChange);
  };
}

/** What the connect on the screen waits for right now, as the key of its line; null for nothing. */
export function useConnectWait(
  status: VpnStatus,
): "status.network_wait" | "status.adguard_wait" | null {
  const network = useSyncExternalStore(subscribe, () => waitsForNetwork);
  const adguard = useAdguardWait(status);
  if (network && status === "connecting") return "status.network_wait";
  return adguard ? "status.adguard_wait" : null;
}

/** Test-only: forget the flag between tests. */
export function __resetNetworkWaitForTests() {
  waitsForNetwork = false;
  subscribers.clear();
}
