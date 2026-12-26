import { useSyncExternalStore } from "react";
import type { VpnStatus } from "../types";
import {
  getUnsavedSnapshot,
  subscribeUnsaved,
  type UnsavedSnapshot,
} from "../utils/saveCoordinator";
import { isLiveStatus } from "../utils/vpnStatus";

/** Every editor that registered with the coordinator, merged into one snapshot. */
export function useUnsavedChanges(): UnsavedSnapshot {
  return useSyncExternalStore(subscribeUnsaved, getUnsavedSnapshot);
}

export type UnsavedBarState = "hidden" | "pending" | "locked" | "invalid";

/**
 * What the floating bar shows. The order matters:
 * not dirty -> nothing to say; connecting -> locked (D-05, a tunnel being built is not touched);
 * invalid draft -> shown even with the VPN off (D-14); VPN on -> the user chooses (pending);
 * otherwise the VPN is off and edits save themselves (D-01), so no bar.
 */
export function unsavedBarState(snapshot: UnsavedSnapshot, status: VpnStatus): UnsavedBarState {
  if (!snapshot.dirty) return "hidden";
  if (status === "connecting") return "locked";
  if (snapshot.invalid) return "invalid";
  if (isLiveStatus(status)) return "pending";
  return "hidden";
}

/**
 * «Сохранить и переподключить» is offered only on a settled tunnel (connected) with an edit that
 * changes what the tunnel does (D-08). A reconnecting or recovering tunnel is already restarting.
 */
export function canOfferReconnect(snapshot: UnsavedSnapshot, status: VpnStatus): boolean {
  return (
    unsavedBarState(snapshot, status) === "pending" &&
    status === "connected" &&
    snapshot.affectsTunnel
  );
}
