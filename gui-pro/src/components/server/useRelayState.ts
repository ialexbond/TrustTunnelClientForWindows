import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useLeftRef } from "../../shared/hooks/useLeftRef";
import { formatError } from "../../shared/utils/formatError";
import { redactErrorDetail, usePresentError } from "../../shared/utils/presentError";
import { hostKeyProblem, type HostKeyProblem } from "../../shared/utils/sshRetry";
import { useConfirm } from "../../shared/ui/useConfirm";
import { useAppSettings } from "../../shared/hooks/useAppSettings";
import type { ConfigSummary } from "../../shared/hooks/useConfigList";
import type { ChangeStep, ChangeStepStatus } from "./ChangeSteps";
import { relayEntry } from "./relayView";
import { exportUserLink, hasAddressLimit } from "./userLink";

/**
 * useRelayState — Phase 42 (RELAY-02, RELAY-03).
 *
 * State and actions of the «Релей» card: the state as the main server and the way through the
 * relay show it, the setup (also the repair), the removal and the connection on this PC. Progress
 * arrives as `relay-step` events. The relay's password goes into the IPC arguments and nowhere
 * else (D-29); a saved one never comes back, only the fact that there is one.
 */

export type RelayStateKind =
  | "off"
  | "on"
  /** A setup that was cut off: finish it or take it away. */
  | "unfinished"
  /** The main server has no VPN settings to read. */
  | "unavailable"
  | "relay_silent"
  | "main_silent"
  | "bad_certificate"
  /** A valid certificate for the relay's name that is not the main server's: somebody can read along. */
  | "foreign_certificate"
  | "no_tunnel"
  /** There is a relay, but the way through it could not be tried. */
  | "unknown";

/** Mirrors the Rust `RelayStatus`. */
export interface RelayStatus {
  state: RelayStateKind;
  domain: string | null;
  address: string | null;
  port: number | null;
}

/** The SSH access of the relay's server, as typed. */
export interface RelayAccess {
  host: string;
  port: number;
  user: string;
  password: string;
  keyPath: string | null;
  /** The text of a pasted key. */
  keyData: string | null;
}

/** A saved access; the password and a pasted key stay in the protected store. */
export type RelaySavedAccess = Omit<RelayAccess, "password" | "keyData">;

/** The access a change ran with. A typed one carries its secrets, so they can be taken out of a message. */
type UsedAccess = RelaySavedAccess & Partial<Pick<RelayAccess, "password" | "keyData">>;

export type RelayOperation = "setup" | "repair" | "remove";

export interface RelayFailure {
  operation: RelayOperation;
  message: string;
  detail?: string;
  /** The app could not get into the relay's server, so its access has to be asked for. */
  needsAccess: boolean;
  /** The key of the relay's server is the reason, and for which server. */
  hostKey?: { problem: HostKeyProblem; host: string; port: number };
}

export interface RelaySshParams {
  host: string;
  port: number;
  user: string;
  password: string;
  keyPath?: string;
}

type PushSnack = (
  msg: string,
  type?: "success" | "error",
  options?: { detail?: string },
) => void;

const SETUP_STEPS = ["check", "install", "certificate", "connect", "verify"] as const;
const REMOVE_STEPS = ["clean_relay", "clean_main"] as const;
/** From here on a cancel would waste a certificate, and Let's Encrypt gives only a few a week. */
const POINT_OF_NO_RETURN = "certificate";

const DEFAULT_PORT = 443;

const ACTION_ERROR_KEYS: Record<RelayOperation | "add", string> = {
  setup: "server.service.relay.snack.setup_error",
  repair: "server.service.relay.snack.repair_error",
  remove: "server.service.relay.snack.remove_error",
  add: "server.service.relay.snack.add_error",
};

const CODE_RE = /^RELAY_[A-Z0-9_]+$/;
const REASON_RE = /^[a-z0-9]+$/;

/**
 * The connections the app itself took out of the automatic switching, by main server: a removal of
 * the relay puts exactly these back, not the ones the user took out.
 */
const EXCLUDED_KEY = "tt_relay_direct_ids";

function readExcluded(): Record<string, string[]> {
  try {
    const value: unknown = JSON.parse(localStorage.getItem(EXCLUDED_KEY) ?? "{}");
    return value && typeof value === "object" ? (value as Record<string, string[]>) : {};
  } catch {
    return {};
  }
}

export function useRelayState(
  sshParams: RelaySshParams,
  users: string[],
  pushSnack: PushSnack,
  /** Is the Service tab the visible one? The tabs stay mounted, so the tab says so. */
  active = true,
  /** Reads the main server again: a change that failed can leave its VPN stopped. */
  readServer?: (silent: boolean) => Promise<void>,
) {
  const { t } = useTranslation();
  const confirm = useConfirm();
  const presentErr = usePresentError();
  const { setFailoverExcludedIds } = useAppSettings();
  const { host, port, user, password, keyPath } = sshParams;

  const [status, setStatus] = useState<RelayStatus | null>(null);
  const [saved, setSaved] = useState<RelaySavedAccess | null>(null);
  // True from the first render: the card never shows a guessed state.
  const [loading, setLoading] = useState(true);
  const [operation, setOperation] = useState<RelayOperation | null>(null);
  const [stepStatuses, setStepStatuses] = useState<Record<string, ChangeStepStatus>>({});
  const [cancelling, setCancelling] = useState(false);
  const [adding, setAdding] = useState(false);
  const [failure, setFailure] = useState<RelayFailure | null>(null);
  // Set before a confirm opens, so a second click cannot queue a second change.
  const inFlight = useRef(false);
  // The panel may move to another server while a read runs; the late answer is dropped.
  const readNumber = useRef(0);

  const leftRef = useLeftRef();
  /** Gives the state it read; undefined when nobody waits for this answer any more. */
  const load = useCallback(async (): Promise<RelayStatus | null | undefined> => {
    if (leftRef.current) return undefined;
    const mine = ++readNumber.current;
    setLoading(true);
    const [state, access] = await Promise.allSettled([
      invoke<RelayStatus | undefined>("relay_get_status", { host, port, user, password, keyPath, look: true }),
      invoke<RelaySavedAccess | null>("relay_saved_access", { host }),
    ]);
    if (leftRef.current || mine !== readNumber.current) return undefined;
    const seen = state.status === "fulfilled" ? (state.value ?? null) : null;
    setStatus(seen);
    setSaved(access.status === "fulfilled" ? (access.value ?? null) : null);
    setLoading(false);
    return seen;
  }, [host, port, user, password, keyPath, leftRef]);

  useEffect(() => {
    void load();
  }, [load]);

  /**
   * The check by hand; the message of the last failed change goes with it. The answer is always
   * said: a state that stays the same changes nothing in the window, and the button looked dead.
   */
  const refresh = useCallback(async () => {
    setFailure(null);
    const seen = await load();
    if (seen === undefined) return;
    const text = t(`server.service.relay.card.${seen?.state ?? "unread"}`);
    if (seen?.state === "on") pushSnack(t("server.service.relay.snack.ready"));
    // Another PC may have removed the relay: an answer, not a fault.
    else if (seen?.state === "off" || seen?.state === "unavailable") pushSnack(text);
    else pushSnack(text, "error");
  }, [load, pushSnack, t]);

  // A state that could not be read is read again when the tab is shown again.
  const wasActive = useRef(active);
  const idle = operation === null && !loading;
  useEffect(() => {
    const shownAgain = active && !wasActive.current;
    wasActive.current = active;
    if (shownAgain && status === null && idle) void load();
  }, [active, status, idle, load]);

  const describe = useCallback(
    (e: unknown, op: RelayOperation | "add", access: UsedAccess | null): Omit<RelayFailure, "operation"> => {
      const raw = formatError(e).trim();
      const secrets = [password, host, user, access?.password, access?.keyData, access?.host, access?.user];
      const restored = raw.endsWith("|restored");
      const [code, ...parts] = raw.split("|").filter((part) => part !== "restored");
      const detail = redactErrorDetail(raw, secrets) || undefined;

      if (code === "RELAY_SSH") {
        const inner = parts.join("|");
        const problem = hostKeyProblem(inner);
        return {
          // The changed key has its own sentence: the shared one names another screen.
          message:
            problem === "hostKeyChanged" || problem === "hostKeysUnreadable"
              ? t(`server.service.relay.ssh.${problem}`)
              : t("server.service.relay.ssh.failed", {
                  reason: presentErr(new Error(inner), ACTION_ERROR_KEYS[op], { secrets }).text,
                }),
          detail,
          needsAccess: true,
          hostKey:
            problem && problem !== "hostKeyNotAccepted" && access
              ? { problem, host: access.host, port: access.port }
              : undefined,
        };
      }

      let message: string | null = null;
      if (CODE_RE.test(code)) {
        const base = `server.service.relay.errors.${code}`;
        // Reasons are words of the app's own vocabulary; a port or a program goes into the text.
        const reason = parts[0] ?? "";
        const keys = REASON_RE.test(reason) ? [`${base}_${reason}`, base] : [base];
        for (const key of keys) {
          const text = t(key, { port: parts[0], program: parts[1] || t("server.service.relay.another_program") });
          if (text !== key) {
            message = text;
            break;
          }
        }
      }
      if (message === null) {
        const presented = presentErr(e, ACTION_ERROR_KEYS[op], { secrets });
        return { message: presented.text, detail: presented.detail, needsAccess: false };
      }
      return {
        message: restored ? `${message} ${t("server.service.relay.restored")}` : message,
        // A bare code says nothing the sentence does not.
        detail: parts.length > 0 ? detail : undefined,
        needsAccess: code === "RELAY_ACCESS_MISSING",
      };
    },
    [t, presentErr, password, host, user],
  );

  const run = useCallback(
    async (op: RelayOperation, command: string, args: Record<string, unknown>, access: UsedAccess | null) => {
      setOperation(op);
      setFailure(null);
      setCancelling(false);
      setStepStatuses({});
      let unlisten: (() => void) | null = null;
      try {
        // Progress is cosmetic: without a listener the action still runs.
        unlisten = await listen<{ step: string; status: string }>("relay-step", ({ payload }) => {
          const { step, status: next } = payload;
          if (next === "running" || next === "done" || next === "failed") {
            setStepStatuses((prev) => ({ ...prev, [step]: next }));
          }
        });
      } catch {
        // no listener: the first step stays the running one
      }
      try {
        const next = await invoke<RelayStatus>(command, { host, port, user, password, keyPath, ...args });
        setStatus(next);
        setSaved(await invoke<RelaySavedAccess | null>("relay_saved_access", { host }).catch(() => null));
        return true;
      } catch (e) {
        if (formatError(e).startsWith("RELAY_CANCELLED")) {
          pushSnack(t("server.service.relay.snack.cancelled"));
        } else {
          setFailure({ operation: op, ...describe(e, op, access) });
        }
        // What the server holds now decides what the window and the panel offer next.
        void load();
        void readServer?.(true);
        return false;
      } finally {
        unlisten?.();
        setOperation(null);
        setCancelling(false);
        setStepStatuses({});
      }
    },
    [host, port, user, password, keyPath, describe, load, readServer, pushSnack, t],
  );

  const guarded = useCallback(async (work: () => Promise<void>) => {
    if (inFlight.current) return;
    inFlight.current = true;
    try {
      await work();
    } finally {
      inFlight.current = false;
    }
  }, []);

  /** Sets the relay up, or finishes a setup that was cut off. */
  const setup = useCallback(
    (access: RelayAccess, domain: string, relayPort: number) =>
      guarded(async () => {
        const done = await run("setup", "relay_enable", { relay: access, domain, relayPort }, access);
        if (done) pushSnack(t("server.service.relay.snack.ready"));
      }),
    [guarded, run, pushSnack, t],
  );

  /** Runs the setup again over a relay that stopped working; without `access` the saved one is used. */
  const repair = useCallback(
    (access: RelayAccess | null) =>
      guarded(async () => {
        const args = { relay: access, domain: status?.domain ?? "", relayPort: status?.port ?? DEFAULT_PORT };
        const done = await run("repair", "relay_enable", args, access ?? saved);
        if (done) pushSnack(t("server.service.relay.snack.repaired"));
      }),
    [guarded, run, status, saved, pushSnack, t],
  );

  /** Removes the relay; with `mainOnly` its own server is left alone, because it is gone. */
  const remove = useCallback(
    (access: RelayAccess | null, mainOnly = false) =>
      guarded(async () => {
        const configs = await invoke<ConfigSummary[]>("list_configs").catch(() => []);
        const names = configs
          .filter((config) => status?.domain && config.host.toLowerCase() === status.domain)
          .map((config) => `«${config.name}»`);
        // The way to both servers would break off in the middle of the removal.
        const live = await invoke<boolean>("server_session_is_live_on", { host: status?.domain ?? "" }).catch(
          () => false,
        );
        if (live) {
          setFailure({ operation: "remove", ...describe("RELAY_IN_USE", "remove", null) });
          return;
        }
        const agreed = await confirm({
          title: t("server.service.relay.dialogs.remove.title"),
          message: [
            mainOnly
              ? t("server.service.relay.dialogs.remove.main_only")
              : t("server.service.relay.dialogs.remove.message"),
            names.length > 0 ? t("server.service.relay.dialogs.remove.connections", { names: names.join(", ") }) : "",
          ]
            .filter(Boolean)
            .join(" "),
          confirmText: t("server.service.relay.dialogs.remove.confirm"),
          variant: "danger",
        });
        if (!agreed) return;
        const done = await run("remove", "relay_disable", { relay: access, mainOnly }, access ?? saved);
        if (!done) return;
        const { [host]: ours = [], ...others } = readExcluded();
        if (ours.length > 0) {
          setFailoverExcludedIds((current) => current.filter((id) => !ours.includes(id)));
          localStorage.setItem(EXCLUDED_KEY, JSON.stringify(others));
        }
        pushSnack(t("server.service.relay.snack.removed"));
      }),
    [guarded, confirm, run, describe, status, saved, host, setFailoverExcludedIds, pushSnack, t],
  );

  const cancellable = operation === "setup" && !cancelling && stepStatuses[POINT_OF_NO_RETURN] === undefined;

  /** Asks the backend to stop before the next step. */
  const cancel = useCallback(async () => {
    if (!cancellable) return;
    setCancelling(true);
    try {
      await invoke("relay_cancel");
    } catch {
      // The run ends on its own terms.
    }
  }, [cancellable]);

  /** The relay's connection of `client` on this PC; the direct ones leave the automatic switching (D-02). */
  const addConnection = useCallback(
    (client: string) =>
      guarded(async () => {
        const entry = relayEntry(status);
        if (!entry) return;
        setAdding(true);
        try {
          // Not known is no limit: the link tells whether the server answers.
          if (await hasAddressLimit(sshParams, client).catch(() => false)) {
            pushSnack(t("server.service.relay.link.limited"), "error");
            return;
          }
          const link = await exportUserLink(sshParams, client);
          const result = await invoke<{ added: boolean; directIds: string[] }>("relay_add_connection", {
            ...entry,
            link,
            name: t("server.service.relay.connection_name", { user: client }),
          });
          const stored = readExcluded();
          let fresh: string[] = [];
          setFailoverExcludedIds((current) => {
            fresh = result.directIds.filter((id) => !current.includes(id));
            return [...current, ...fresh];
          });
          if (fresh.length > 0) {
            const mine = [...new Set([...(stored[host] ?? []), ...fresh])];
            localStorage.setItem(EXCLUDED_KEY, JSON.stringify({ ...stored, [host]: mine }));
          }
          const added = result.added
            ? t("server.service.relay.snack.added")
            : t("server.service.relay.snack.already_added");
          pushSnack(fresh.length > 0 ? `${added} ${t("server.service.relay.snack.direct_excluded")}` : added);
        } catch (e) {
          const { message, detail } = describe(e, "add", null);
          pushSnack(message, "error", detail ? { detail } : undefined);
        } finally {
          setAdding(false);
        }
      }),
    [guarded, status, sshParams, host, setFailoverExcludedIds, describe, pushSnack, t],
  );

  const keys: readonly string[] =
    operation === null ? [] : operation === "remove" ? REMOVE_STEPS : SETUP_STEPS;
  const steps: ChangeStep[] = keys.map((key, index) => ({
    key,
    label: t(`server.service.relay.steps.${key}`),
    // Opening the two SSH sessions comes before the first report; it belongs to the first step.
    status: stepStatuses[key] ?? (index === 0 ? "running" : "pending"),
  }));

  return {
    status,
    saved,
    users,
    loading,
    operation,
    busy: operation !== null,
    steps,
    cancellable,
    cancelling,
    cancel,
    adding,
    failure,
    clearFailure: useCallback(() => setFailure(null), []),
    refresh,
    setup,
    repair,
    remove,
    addConnection,
  };
}

export type RelayState = ReturnType<typeof useRelayState>;
