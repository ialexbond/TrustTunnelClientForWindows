/* eslint-disable react-refresh/only-export-components -- the provider and its hooks are co-located by design */
import { createContext, useContext } from "react";
import type { VpnStatus } from "../types";

/**
 * The `before` step of a reconnect (FE-03, FE-08). It may hand back an undo: what it changed for
 * this reconnect alone (the planned-restart announcement). R2-02: the undo runs when the session
 * left `connected` / `connecting` while the step ran, so the reconnect stops before its teardown.
 */
export type ReconnectBefore = () => Promise<void | (() => Promise<void>)>;

/**
 * R2-02: the reconnect stopped after its `before` step because the session left `connected` /
 * `connecting` while the step ran (a backend recovery or another flow took it over). Nothing was
 * torn down. Never shown as is: App turns it into a sentence. Lives here, next to the contract that
 * rejects with it, so a component does not import it from a hook module.
 */
export const RECONNECT_SUPERSEDED = "RECONNECT_SUPERSEDED";

/**
 * R3-01: a request that carries a `between` or `before` step was dropped, unrun, because another
 * connection flow is busy. Such a request is never held (a held one would run later without its
 * step), so the caller is told with this code and says what it needs to. A request the DNS question
 * still holds resolves instead: its step may yet run. Never shown as is.
 */
export const RECONNECT_BUSY = "RECONNECT_BUSY";

export interface VpnContextValue {
  status: VpnStatus;
  connectedSince: Date | null;
  configPath: string;
  vpnMode: string;
  onConnect: () => Promise<void>;
  onDisconnect: () => Promise<void>;
  /**
   * Save-and-reconnect to the same server. `between` is one optional server-side step run while
   * the session is down (D-18); when it fails the reconnect still happens and the returned
   * promise rejects with the step's error. It is not run when the reconnect does not start.
   *
   * `before` (FE-03, FE-08) is the step that must change something only when the reconnect really
   * starts, such as the planned-restart announcement. It runs ahead of the
   * teardown, never when the request is dropped or the DNS question is cancelled, and when it
   * rejects nothing else happens. A request that carries it is never held for later.
   *
   * R2-02: when the session leaves `connected` / `connecting` while `before` runs (a backend recovery
   * started), nothing is torn down, the step's undo runs and App says so in a snackbar; the promise
   * then rejects with `RECONNECT_SUPERSEDED`.
   *
   * R3-01: a request with a `between` or `before` step made while another connection flow is busy
   * is dropped unrun and rejects with `RECONNECT_BUSY`.
   */
  onReconnect: (between?: () => Promise<void>, before?: ReconnectBefore) => Promise<void>;
}

const VpnContext = createContext<VpnContextValue | null>(null);

export const VpnProvider = VpnContext.Provider;

export function useVpn(): VpnContextValue {
  const ctx = useContext(VpnContext);
  if (!ctx) throw new Error("useVpn must be used within VpnProvider");
  return ctx;
}

/**
 * The VPN context when there is one, `null` otherwise. For components that also render without the
 * provider (tests and Storybook stories) and must degrade to "no live connection" instead of
 * throwing like `useVpn`.
 */
export function useOptionalVpn(): VpnContextValue | null {
  return useContext(VpnContext);
}
