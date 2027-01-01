import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useLeftRef } from "../../shared/hooks/useLeftRef";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import { formatError } from "../../shared/utils/formatError";
import {
  redactErrorDetail,
  usePresentError,
  type PresentedError,
} from "../../shared/utils/presentError";
import { useConfirm } from "../../shared/ui/useConfirm";
import type { WebKnown } from "./useMtProtoState";

/**
 * useCamouflageState — Phase 39 (CAM-02, D-14, D-17, D-18, D-21).
 *
 * State and actions of the «Маскировка под сайт» card in the Service tab: the status read from
 * the server, the verified enable, the disable and the replacement of a hand-made site. Every
 * action that restarts the endpoint asks first (T-39-48). The settings window adds the user's own
 * site (CAM-03, D-16): pick and inspect a file, publish it (no restart, no confirm) and go back to
 * the built-in page (asks first). The chosen local path lives only in a ref and in the IPC
 * arguments: it is never rendered, logged or put into a message (D-29, T-39-73). Progress arrives as `camouflage-step`
 * events. Failures are mapped to plain sentences; neither the raw code nor the domain is shown
 * or logged (D-29): the log line carries the code only, the copyable detail is redacted.
 */

export type CamouflageStatusKind =
  | "off"
  | "on_builtin"
  | "on_custom"
  | "manual"
  | "unavailable"
  | "broken"
  // A change is still running on the server, or one was left unfinished (39-22). Both lock the card.
  | "pending"
  | "needs_restore";

/** Mirrors the Rust `CamouflageStatus` (camelCase). */
export interface CamouflageStatus {
  status: CamouflageStatusKind;
  domain: string | null;
  managedByUs: boolean;
}

/** What `camouflage_inspect_site` returns: counts and a script-free preview, never names. */
export interface SiteInspection {
  fileCount: number;
  totalBytes: number;
  previewSrcdoc: string;
}

export type CamouflageOperation =
  | "enable"
  | "disable"
  | "replace"
  | "publish"
  | "restore_builtin"
  // The explicit way back for a server whose change was left unfinished (39-22).
  | "retry_restore";

/**
 * The operations that delete or replace something the user may not expect, so they ask first.
 * Switching on only restarts the server for a few seconds (the window says so), so it does not.
 */
type ConfirmedOperation = Exclude<CamouflageOperation, "publish" | "enable">;

/**
 * Why an action did not finish.
 *  - `restored`: a step failed and the server is back as it was (`<CODE>|restored`).
 *  - `not_restored`: even the way back failed; the server needs a check (D-17).
 *  - `connection_lost`: the session dropped twice; the server's own guard restores it.
 *  - `other`: nothing was changed (a refusal before the first change, or an SSH error).
 */
export interface CamouflageFailure {
  kind: "restored" | "not_restored" | "connection_lost" | "other";
  operation: CamouflageOperation;
  code: string;
  message: string;
  detail?: string;
}

export interface CamouflageStepInfo {
  key: string;
  label: string;
}

export type CamouflageStepStatus = "done" | "running" | "pending" | "failed";

/** One row of the step list a running change shows (G-39-9). */
export interface CamouflageStepRow extends CamouflageStepInfo {
  status: CamouflageStepStatus;
}

export interface CamouflageSshParams {
  host: string;
  port: number;
  user: string;
  password: string;
  keyPath?: string;
  [key: string]: unknown;
}

type PushSuccess = (
  msg: string,
  type?: "success" | "error",
  options?: { detail?: string },
) => void;

interface StepEvent {
  step: string;
  status: string;
}

// The steps each action reports, in order (39-UI-SPEC S5). Progress is the index of the running
// step over the total.
const ENABLE_STEPS = [
  "preflight",
  "install_web_server",
  "prepare_page",
  "connect_site",
  "restart",
  "verify_site",
  "verify_vpn",
] as const;
const DISABLE_STEPS = ["restore_settings", "restart", "remove_page"] as const;
const REPLACE_STEPS = ["save_manual", ...ENABLE_STEPS] as const;
// Publishing and going back share one verified swap that never restarts the endpoint.
const SWAP_STEPS = ["prepare_page", "connect_site", "verify_site", "verify_vpn"] as const;
const RETRY_RESTORE_STEPS = ["restore_settings", "restart", "verify_vpn"] as const;

const STEPS: Record<CamouflageOperation, readonly string[]> = {
  enable: ENABLE_STEPS,
  disable: DISABLE_STEPS,
  replace: REPLACE_STEPS,
  publish: SWAP_STEPS,
  restore_builtin: SWAP_STEPS,
  retry_restore: RETRY_RESTORE_STEPS,
};

// Switching off also checks that the VPN still answers; that check has no label of its own and
// reads as part of the restart.
const STEP_ALIASES: Record<CamouflageOperation, Record<string, string>> = {
  enable: {},
  disable: { verify_vpn: "restart" },
  replace: {},
  publish: {},
  restore_builtin: {},
  retry_restore: {},
};

const COMMANDS: Record<CamouflageOperation, string> = {
  enable: "camouflage_enable",
  disable: "camouflage_disable",
  replace: "camouflage_replace_manual",
  publish: "camouflage_publish_custom",
  restore_builtin: "camouflage_restore_builtin",
  retry_restore: "camouflage_retry_restore",
};

const SUCCESS_KEYS: Record<CamouflageOperation, string> = {
  enable: "server.service.camouflage.snack.enabled",
  disable: "server.service.camouflage.snack.disabled",
  replace: "server.service.camouflage.snack.enabled",
  publish: "server.service.camouflage.snack.published",
  restore_builtin: "server.service.camouflage.snack.restored_builtin",
  retry_restore: "server.service.camouflage.snack.retry_restored",
};

// A run the user cancelled ends with a success note, never a failure: the server is back as it was.
const CANCELLED_KEYS: Partial<Record<CamouflageOperation, string>> = {
  enable: "server.service.camouflage.snack.enable_cancelled",
  replace: "server.service.camouflage.snack.replace_cancelled",
};

// The sentence that names the running operation under the card title.
const APPLYING_KEYS: Record<CamouflageOperation, string> = {
  enable: "server.service.camouflage.card.applying.enable",
  disable: "server.service.camouflage.card.applying.disable",
  replace: "server.service.camouflage.card.applying.replace",
  publish: "server.service.camouflage.card.applying.publish",
  restore_builtin: "server.service.camouflage.card.applying.restore_builtin",
  retry_restore: "server.service.camouflage.card.applying.retry_restore",
};

// A change still running on the server is re-read on its own: 20 reads, 15 s apart, are the
// owner's 5-minute cap on any wait (T-39-148).
const RECHECK_INTERVAL_MS = 15_000;
const RECHECK_MAX_READS = 20;

function isReportedStatus(status: string): status is "running" | "done" | "failed" {
  return status === "running" || status === "done" || status === "failed";
}

// The last step the backend can still stop before (39-37): the restart is the point of no return.
const POINT_OF_NO_RETURN = "restart";

const ERROR_ACTION_KEYS: Record<CamouflageOperation, string> = {
  enable: "server.service.camouflage.snack.enable_error",
  disable: "server.service.camouflage.snack.disable_error",
  replace: "server.service.camouflage.snack.replace_error",
  publish: "server.service.camouflage.snack.publish_error",
  restore_builtin: "server.service.camouflage.snack.restore_builtin_error",
  retry_restore: "server.service.camouflage.snack.retry_restore_error",
};

// Whitelist-first: free server prose must never reach the i18n lookup, where ":" and "." are
// namespace/key separators and would resolve to a fragment of the sentence.
const CODE_RE = /^[A-Z][A-Z0-9_]*$/;

function lookupError(
  translate: (key: string) => string,
  code: string,
  operation: CamouflageOperation,
): string | null {
  if (!CODE_RE.test(code)) return null;
  // Switching off and going back to the built-in page have their own wording where the enable or
  // publish sentence would be untrue.
  const candidates =
    operation === "disable"
      ? [`server.service.camouflage.errors_disable.${code}`, `server.service.camouflage.errors.${code}`]
      : operation === "restore_builtin"
        ? [
            `server.service.camouflage.errors_restore_builtin.${code}`,
            `server.service.camouflage.errors.${code}`,
          ]
        : [`server.service.camouflage.errors.${code}`];
  for (const key of candidates) {
    const translated = translate(key);
    if (translated !== key) return translated;
  }
  return null;
}

/**
 * The bar position a step event stands for. The bar only ever moves forward during one action
 * (the caller keeps the highest value), because an aliased step may report an earlier slot after a
 * later one was done.
 */
function progressOf(op: CamouflageOperation, event: StepEvent): number {
  const steps = STEPS[op];
  const index = steps.indexOf(STEP_ALIASES[op][event.step] ?? event.step);
  if (index < 0) return 0;
  return (index + (event.status === "done" ? 1 : 0)) / steps.length;
}

/** A status the card must not guess past: a failed read keeps it (D-17, D-25). */
function holdsLock(status: CamouflageStatus | null): boolean {
  return status?.status === "broken" || status?.status === "pending" || status?.status === "needs_restore";
}

function failureKind(code: string, parts: string[]): CamouflageFailure["kind"] {
  if (code === "CAMOUFLAGE_ROLLBACK_FAILED") return "not_restored";
  if (code === "CAMOUFLAGE_CONNECTION_LOST") return "connection_lost";
  return parts.includes("restored") ? "restored" : "other";
}

/** WEB of the Telegram proxy looks like this website from outside, so the two depend on each other. */
interface ProxyOnSite {
  /** Switching the website off ends a WEB that is on. */
  proxyWeb?: WebKnown;
  /** Called when a change of the website is over, however it ended. */
  onChanged?: () => void;
}

export function useCamouflageState(
  sshParams: CamouflageSshParams,
  pushSuccess: PushSuccess,
  /** Is the Service tab the visible one? The tabs stay mounted, so the tab says so. */
  active = true,
  { proxyWeb = "off", onChanged }: ProxyOnSite = {},
) {
  const { t } = useTranslation();
  const confirm = useConfirm();
  const presentErr = usePresentError();
  const { host, port, user, password, keyPath } = sshParams;
  // The latest callback without making every action depend on the caller's closure.
  const onChangedRef = useRef(onChanged);
  useEffect(() => {
    onChangedRef.current = onChanged;
  }, [onChanged]);

  const [status, setStatus] = useState<CamouflageStatus | null>(null);
  // True from the first render: the card never shows a guessed state before the probe answers.
  const [loading, setLoading] = useState(true);
  const [operation, setOperation] = useState<CamouflageOperation | null>(null);
  const [stepEvent, setStepEvent] = useState<StepEvent | null>(null);
  // The highest bar position reached during the running action (never moves backwards).
  const [reached, setReached] = useState(0);
  // True from the click on «Отменить» until the run ends; the backend stops at the end of the
  // current step, so the card waits and says so.
  const [cancelling, setCancelling] = useState(false);
  const cancelRequested = useRef(false);
  // What each step of the running action last reported, keyed by the step the row stands for.
  const [stepStatuses, setStepStatuses] = useState<Record<string, "running" | "done" | "failed">>({});
  // The automatic re-check of a pending change: reads made in this window and whether it ended.
  const recheckReads = useRef(0);
  const [recheckEnded, setRecheckEnded] = useState(false);
  const [recheckTick, setRecheckTick] = useState(0);
  // Set before the confirm opens and cleared when the action ends: a second activation that
  // arrives while a confirm is open (or an action runs) must not queue a second server change.
  const inFlight = useRef(false);
  const [failure, setFailure] = useState<CamouflageFailure | null>(null);
  // The user's own site (CAM-03): the verdict of the last inspected file. The path itself stays in
  // a ref so no render, log line or message can reach it (D-29).
  const [inspection, setInspection] = useState<SiteInspection | null>(null);
  const [inspectError, setInspectError] = useState<string | null>(null);
  const [inspecting, setInspecting] = useState(false);
  const chosenPath = useRef<string | null>(null);
  // Counts the visits to the site window: closing it bumps the number, so the answer of a file
  // check that started in an earlier visit can tell it is late and drop itself (R2-UI-WR-02).
  const visit = useRef(0);

  const present = useCallback(
    (e: unknown, op: CamouflageOperation): PresentedError => {
      const raw = formatError(e);
      const secrets = [password, host, user];
      const base = presentErr(e, ERROR_ACTION_KEYS[op], { secrets });
      const known = lookupError((k) => t(k), raw.trim().split("|")[0], op);
      if (known === null) return base;
      // A bare code says nothing the sentence does not; a payload is worth copying.
      const detail = raw.trim() === raw.trim().split("|")[0] ? undefined : redactErrorDetail(raw, secrets);
      return detail ? { text: known, detail } : { text: known };
    },
    [presentErr, t, password, host, user],
  );

  const leftRef = useLeftRef();
  /** Resolves to true while the server still reports an unfinished change (or could not be asked). */
  const load = useCallback(
    async (silent = false, clearFailure = false): Promise<boolean> => {
      if (leftRef.current) return false;
      if (!silent) setLoading(true);
      try {
        const s = await invoke<CamouflageStatus | undefined>("camouflage_get_status", {
          host,
          port,
          user,
          password,
          keyPath,
        });
        setStatus(s ?? null);
        // Only a successful read releases the failure that locked the card.
        if (clearFailure) setFailure(null);
        const stillPending = s?.status === "pending";
        if (!stillPending) {
          // The next unfinished change gets a fresh window.
          recheckReads.current = 0;
          setRecheckEnded(false);
        }
        return stillPending;
      } catch {
        // The state of the server is unknown; the card says so instead of guessing. A silent
        // re-read keeps what was known, and a locked card keeps its lock message.
        setStatus((previous) => (silent || holdsLock(previous) ? previous : null));
        return true;
      } finally {
        setLoading(false);
      }
    },
    [host, port, user, password, keyPath, leftRef],
  );

  useEffect(() => {
    void load();
  }, [load]);

  /** Reads the server again; a successful read also clears a failure (how the locked states are released). */
  const refresh = useCallback(async () => {
    // A read the user asked for also opens a new window of automatic re-checks.
    recheckReads.current = 0;
    setRecheckEnded(false);
    await load(false, true);
  }, [load]);

  /** Reads the server again without a word: the website was changed from another card. */
  const reload = useCallback(() => load(true, true), [load]);

  // A failure that left the server unchecked locks the switch "until refresh". The tab stays
  // mounted, so showing it again is the refresh the message asks for.
  const wasActive = useRef(active);
  // D-17: while the server's state is unverified (or its own guard is still working) no new change
  // starts from any entry. Enforced here, so the card and the settings window cannot bypass it.
  const locked =
    failure?.kind === "not_restored" ||
    failure?.kind === "connection_lost" ||
    status?.status === "broken" ||
    status?.status === "pending" ||
    status?.status === "needs_restore";
  // A status that could not be read at all is re-read the same way.
  const needsRead = locked || status === null;
  const idle = operation === null && !loading;
  const pending = status?.status === "pending";
  useEffect(() => {
    const shownAgain = active && !wasActive.current;
    wasActive.current = active;
    if (shownAgain && needsRead && idle) void refresh();
  }, [active, needsRead, idle, refresh]);

  // The unfinished change is read again by itself, silently (no «Проверка состояния…» flash), while
  // the tab is visible and nothing else runs. One timer at a time; cleanup clears it (T-39-148).
  useEffect(() => {
    if (!pending || !active || !idle || recheckEnded) return;
    const timer = window.setTimeout(() => {
      recheckReads.current += 1;
      const lastRead = recheckReads.current >= RECHECK_MAX_READS;
      void load(true, true).then((stillPending) => {
        if (lastRead && stillPending) setRecheckEnded(true);
        else setRecheckTick((n) => n + 1);
      });
    }, RECHECK_INTERVAL_MS);
    return () => window.clearTimeout(timer);
  }, [pending, active, idle, recheckEnded, recheckTick, load]);

  const run = useCallback(
    async (op: CamouflageOperation, extra: Record<string, unknown> = {}) => {
      setOperation(op);
      setFailure(null);
      setStepEvent(null);
      setReached(0);
      setCancelling(false);
      cancelRequested.current = false;
      setStepStatuses({});
      let unlisten: (() => void) | null = null;
      try {
        // Registered before the call so no early step is missed. Progress is cosmetic: if the
        // listener cannot be set up the action still runs.
        const un = await listen<StepEvent>("camouflage-step", (event) => {
          const next = { step: event.payload.step, status: event.payload.status };
          setStepEvent(next);
          setReached((prev) => Math.max(prev, progressOf(op, next)));
          const key = STEP_ALIASES[op][next.step] ?? next.step;
          if (STEPS[op].includes(key) && isReportedStatus(next.status)) {
            const reported = next.status;
            setStepStatuses((prev) => ({ ...prev, [key]: reported }));
          }
        });
        unlisten = typeof un === "function" ? un : null;
      } catch {
        // no listener: the bar stays at its first step
      }
      try {
        const s = await invoke<CamouflageStatus>(COMMANDS[op], {
          host,
          port,
          user,
          password,
          keyPath,
          ...extra,
        });
        setStatus(s);
        // The file is live now; nothing is left to publish.
        if (op === "publish") {
          chosenPath.current = null;
          setInspection(null);
          setInspectError(null);
        }
        pushSuccess(t(SUCCESS_KEYS[op]));
      } catch (e) {
        const raw = formatError(e);
        const [code, ...parts] = raw.trim().split("|");
        const cancelledKey = CANCELLED_KEYS[op];
        if (code === "CAMOUFLAGE_CANCELLED" && cancelledKey) {
          // Restored or not marked, the backend only reports a cancel once the server is as before;
          // a failed way back arrives as CAMOUFLAGE_ROLLBACK_FAILED instead.
          pushSuccess(t(cancelledKey));
          void load(true, true);
          return;
        }
        const presented = present(e, op);
        const kind = failureKind(code, parts);
        setFailure({
          kind,
          operation: op,
          code: CODE_RE.test(code) ? code : "UNMAPPED",
          message: presented.text,
          detail: presented.detail,
        });
        // A refusal before any change may mean the card showed an outdated state.
        if (kind === "other") void load(true);
      } finally {
        unlisten?.();
        setStepEvent(null);
        setStepStatuses({});
        setCancelling(false);
        cancelRequested.current = false;
        setOperation(null);
        onChangedRef.current?.();
      }
    },
    [host, port, user, password, keyPath, pushSuccess, t, present, load],
  );

  // Literal keys on purpose: the dead-key gate (i18n:check) sees them.
  const ask = useCallback(
    async (op: ConfirmedOperation): Promise<boolean> => {
      const copy = {
        disable: {
          title: t("server.service.camouflage.dialogs.disable.title"),
          message: [
            t("server.service.camouflage.dialogs.disable.message"),
            ...(proxyWeb === "on" ? [t("server.service.camouflage.dialogs.disable.web_note")] : []),
            ...(proxyWeb === "unknown" ? [t("server.service.camouflage.dialogs.disable.web_note_unknown")] : []),
          ].join(" "),
          confirmText: t("server.service.camouflage.dialogs.disable.confirm"),
        },
        replace: {
          title: t("server.service.camouflage.dialogs.replace.title"),
          message: t("server.service.camouflage.dialogs.replace.message"),
          confirmText: t("server.service.camouflage.dialogs.replace.confirm"),
        },
        retry_restore: {
          title: t("server.service.camouflage.dialogs.retry_restore.title"),
          message: t("server.service.camouflage.dialogs.retry_restore.message"),
          confirmText: t("server.service.camouflage.dialogs.retry_restore.confirm"),
        },
        restore_builtin: {
          title: t("server.service.camouflage.dialogs.restore_builtin.title"),
          message: t("server.service.camouflage.dialogs.restore_builtin.message"),
          confirmText: t("server.service.camouflage.dialogs.restore_builtin.confirm"),
        },
      }[op];
      // Switching off and going back to the built-in page both remove something the user set up
      // (the camouflage, or their own files), so they ask the strong way (39-UI-SPEC C6).
      return confirm({ ...copy, variant: op === "disable" || op === "restore_builtin" ? "danger" : "warning" });
    },
    [confirm, t, proxyWeb],
  );

  // The shared start of every server change: the lock, the running action and the synchronous
  // in-flight ref stop a second activation (a double click) from queuing a second change.
  const guarded = useCallback(
    async (op: ConfirmedOperation | "enable", start: () => Promise<void>) => {
      // The one action a locked card allows is the explicit way back, and only for a server that
      // reported an unfinished change.
      const isRetry = op === "retry_restore";
      if (isRetry ? status?.status !== "needs_restore" : locked) return;
      if (operation !== null || inFlight.current) return;
      inFlight.current = true;
      try {
        await start();
      } finally {
        inFlight.current = false;
      }
    },
    [operation, locked, status],
  );

  const act = useCallback(
    (op: ConfirmedOperation) =>
      guarded(op, async () => {
        if (!(await ask(op))) return;
        await run(op);
      }),
    [guarded, ask, run],
  );

  // Switching on asks nothing: it only restarts the server for a few seconds, which the window
  // states next to the button, and the backend rolls back any failed check. The others warn about
  // deleted or replaced files, so they still ask.
  const enable = useCallback(() => guarded("enable", () => run("enable")), [guarded, run]);
  const disable = useCallback(() => act("disable"), [act]);
  const replaceManual = useCallback(() => act("replace"), [act]);
  const restoreBuiltin = useCallback(() => act("restore_builtin"), [act]);
  const retryRestore = useCallback(() => act("retry_restore"), [act]);

  /** Opens the system file dialog, then has the backend check the file (counts only, no names). */
  const pickAndInspect = useCallback(async () => {
    if (operation !== null || inspecting || inFlight.current || locked) return;
    inFlight.current = true;
    const mine = visit.current;
    try {
      let picked: string | string[] | null;
      try {
        picked = await openFileDialog({
          multiple: false,
          filters: [
            { name: t("server.service.camouflage.modal.file_filter"), extensions: ["html", "htm", "zip"] },
          ],
        });
      } catch {
        // The dialog could not be opened; there is nothing to check and nothing to show.
        return;
      }
      const path = Array.isArray(picked) ? (picked[0] ?? null) : picked;
      // Cancelling the dialog resolves to null: the previous verdict stays as it was.
      if (!path) return;
      // The window was closed while the dialog was open: this pick belongs to a finished visit.
      if (mine !== visit.current) return;
      chosenPath.current = null;
      setInspection(null);
      setInspectError(null);
      // A new attempt retires the message of the last publish or restore.
      setFailure((f) => (f?.operation === "publish" || f?.operation === "restore_builtin" ? null : f));
      setInspecting(true);
      try {
        const result = await invoke<SiteInspection>("camouflage_inspect_site", { path });
        // Closed meanwhile: the file is forgotten, so its verdict must not come back (D-16).
        if (mine !== visit.current) return;
        chosenPath.current = path;
        setInspection(result);
      } catch (e) {
        if (mine !== visit.current) return;
        const code = formatError(e).trim().split("|")[0];
        // Whitelist-first: an unknown answer reads as an unreadable file, never as raw text.
        setInspectError(
          lookupError((k) => t(k), code, "publish") ?? t("server.service.camouflage.errors.SITE_UNREADABLE"),
        );
      } finally {
        setInspecting(false);
      }
    } finally {
      inFlight.current = false;
    }
  }, [operation, inspecting, locked, t]);

  /** Forgets the chosen file; nothing was changed on the server, so nothing is called. */
  const clearInspection = useCallback(() => {
    visit.current += 1;
    chosenPath.current = null;
    setInspection(null);
    setInspectError(null);
  }, []);

  /** Publishes the inspected file. No confirm: the endpoint is not restarted (D-16, D-17). */
  const publishCustom = useCallback(async () => {
    const path = chosenPath.current;
    if (operation !== null || inspecting || inFlight.current || locked || !path || !inspection) return;
    inFlight.current = true;
    try {
      await run("publish", { path });
    } finally {
      inFlight.current = false;
    }
  }, [operation, inspecting, locked, inspection, run]);

  // A cancel is offered for a switch-on or a replacement until the restart step is reported.
  let cancellable = false;
  if ((operation === "enable" || operation === "replace") && !cancelling) {
    cancellable = stepStatuses[POINT_OF_NO_RETURN] === undefined;
  }

  /** Asks the backend to stop at the end of the current step. Ignored once it cannot be stopped. */
  const cancel = useCallback(async () => {
    if (!cancellable || cancelRequested.current) return;
    cancelRequested.current = true;
    setCancelling(true);
    try {
      await invoke("camouflage_cancel");
    } catch {
      // A failed request changes nothing on the server; the run ends on its own terms.
    }
  }, [cancellable]);

  // The step the running action reports, mapped to the label of the bar; its position is the
  // highest one reached so far.
  let step: CamouflageStepInfo | null = null;
  let progress = 0;
  if (operation !== null) {
    const steps = STEPS[operation];
    const reported = stepEvent ? (STEP_ALIASES[operation][stepEvent.step] ?? stepEvent.step) : null;
    const index = reported ? steps.indexOf(reported) : -1;
    const key = index >= 0 ? steps[index] : steps[0];
    step = { key, label: t(`server.service.camouflage.steps.${key}`) };
    progress = reached;
  }

  const steps: CamouflageStepRow[] =
    operation === null
      ? []
      : STEPS[operation].map((key) => ({
          key,
          label: t(`server.service.camouflage.steps.${key}`),
          status: stepStatuses[key] ?? "pending",
        }));

  return {
    status,
    loading,
    busy: operation !== null,
    steps,
    operationLabel: operation === null ? null : t(APPLYING_KEYS[operation]),
    // The window ends only for a change that is still pending; a read that moved on hides the notice.
    recheckStopped: recheckEnded && pending,
    checkNow: refresh,
    operation,
    cancellable,
    cancelling,
    cancel,
    step,
    progress,
    failure,
    locked,
    refresh,
    reload,
    enable,
    disable,
    replaceManual,
    inspection,
    inspectError,
    inspecting,
    pickAndInspect,
    clearInspection,
    publishCustom,
    restoreBuiltin,
    retryRestore,
  };
}

export type CamouflageState = ReturnType<typeof useCamouflageState>;
