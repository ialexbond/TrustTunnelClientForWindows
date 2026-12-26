import type { VpnStatus } from "../types";

// A session that is up or being (re)established: «Сохранить и переподключить» asks for a reconnect
// in all of these. The app coalesces a request made mid-flow (App.tsx reconnectPendingRef).
// Shared with ConfigEditView so every save-and-reconnect surface uses the same rule (WR-09).
//
// Phase 37 D-02: this is the one "VPN on" definition. While it is true, edits wait for the user's
// choice (no auto-save); while it is false, edits save themselves. `error` counts as off: the
// tunnel is down, so there is nothing to reconnect and nothing to protect.
export function isLiveStatus(status: VpnStatus): boolean {
  return (
    status === "connected" ||
    status === "connecting" ||
    status === "reconnecting" ||
    status === "recovering"
  );
}
