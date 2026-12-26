import { NO_KEY, type SshAuthMode, type SshKeyInput } from "./sshKey";
import type { RelayAccess, RelayState, RelayStateKind, RelayStatus } from "./useRelayState";

/** The one state the relay card and its window both show, so the two cannot drift apart. */
export type RelayView = "loading" | "applying" | "unread" | RelayStateKind;

export function deriveRelayView(state: Pick<RelayState, "loading" | "busy" | "failure" | "status">): RelayView {
  const { loading, busy, failure, status } = state;
  if (busy) return "applying";
  // A later read keeps the last state on screen: the window must not jump while it runs.
  if (status) return status.state;
  return loading && !failure ? "loading" : "unread";
}

/** States with a relay that does not work, although its setup was finished. */
export function isBroken(view: RelayView): boolean {
  return (
    view === "relay_silent" ||
    view === "main_silent" ||
    view === "bad_certificate" ||
    view === "foreign_certificate" ||
    view === "no_tunnel"
  );
}

/** Where a connection enters the relay. */
export interface RelayEntry {
  domain: string;
  address: string;
  port: number;
}

/** What the links of the users know about the relay; "reading" until the first answer is there. */
export type RelayForLinks = RelayEntry | null | "reading";

/** The states in which nobody is sent to the relay. A silent one is no such state: that can pass. */
const NO_ENTRY: readonly RelayStateKind[] = ["off", "unfinished", "unavailable", "foreign_certificate"];

/** The entry of a relay that is set up, for the links of the users. */
export function relayEntry(status: RelayStatus | null): RelayEntry | null {
  if (!status || NO_ENTRY.includes(status.state)) return null;
  const { domain, address, port } = status;
  return domain && address && port ? { domain, address, port } : null;
}

/** Whether the server's relay, finished or not, would be left behind by an uninstall. */
export function hasRelay(status: RelayStatus | null | undefined): boolean {
  return !!status && status.state !== "off" && status.state !== "unavailable";
}

/** The fields of the relay's SSH access, as typed. */
export interface RelayAccessDraft {
  host: string;
  port: string;
  user: string;
  auth: SshAuthMode;
  password: string;
  sshKey: SshKeyInput;
}

export const EMPTY_ACCESS: RelayAccessDraft = {
  host: "",
  port: "22",
  user: "root",
  auth: "password",
  password: "",
  sshKey: NO_KEY,
};

/** A typed port, or `null` when it is none; an empty field means `fallback`. */
export function typedPort(value: string, fallback: number): number | null {
  const port = value.trim() === "" ? fallback : Number(value);
  return Number.isInteger(port) && port >= 1 && port <= 65535 ? port : null;
}

/** The access the fields hold, or `null` while something is missing. */
export function typedAccess(draft: RelayAccessDraft): RelayAccess | null {
  const port = typedPort(draft.port, 22);
  const host = draft.host.trim();
  const user = draft.user.trim();
  const byKey = draft.auth === "key";
  const { path, text } = byKey ? draft.sshKey : NO_KEY;
  if (port === null || !host || !user || !(byKey ? path || text : draft.password)) return null;
  return {
    host,
    port,
    user,
    password: byKey ? "" : draft.password,
    keyPath: path || null,
    keyData: text || null,
  };
}
