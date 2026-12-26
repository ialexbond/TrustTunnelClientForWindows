import type { CamouflageState } from "./useCamouflageState";

/**
 * The one state the camouflage card and the settings window both show. Deriving it in one place
 * keeps the two surfaces from drifting apart (39-56, 39-57).
 */
export type CamouflageView =
  | "loading"
  | "applying"
  | "unknown"
  | "pending"
  | "needs_restore"
  | "off"
  | "unavailable"
  | "on_builtin"
  | "on_custom"
  | "manual"
  | "failed_restored"
  | "failed_not_restored";

export function deriveCamouflageView(
  state: Pick<CamouflageState, "loading" | "busy" | "failure" | "status">,
): CamouflageView {
  const { loading, busy, failure, status } = state;
  if (loading) return "loading";
  if (busy) return "applying";
  // What the server reports comes first: an unfinished change keeps its own view (and its way
  // back) even when the last attempt to restore it failed again.
  if (status?.status === "needs_restore") return "needs_restore";
  if (status?.status === "pending") return "pending";
  if (failure?.kind === "not_restored" || failure?.kind === "connection_lost") {
    return "failed_not_restored";
  }
  if (status?.status === "broken") return "failed_not_restored";
  // Only a switch-on that was undone reads as "did not turn on". An undone switch-off or
  // replacement leaves the site as it was, so the status row stays the truth and the banner explains.
  if (failure?.kind === "restored" && failure.operation === "enable") return "failed_restored";
  if (!status) return "unknown";
  return status.status;
}
