import { useCallback, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { VpnStatus } from "../types";
import { useSnackBar } from "../ui/SnackBarContext";
import { UnsavedChangesDialog } from "../ui/UnsavedChangesDialog";
import { usePresentError } from "../utils/presentError";
import { discardAll, getUnsavedSnapshot, hasUnsavedChanges, saveAll } from "../utils/saveCoordinator";
import { unsavedBarState } from "./useUnsavedChanges";

interface ServerSwitchGuardOptions {
  status: VpnStatus;
  activeConfigPath: string;
  samePath: (a: string, b: string) => boolean;
}

/** Why Routing is saved without a question: the connection moved on its own, or a config was exported. */
export type AutomaticSwitchReason = "failover" | "tray" | "export";

interface ServerSwitchGuard {
  /** A switch the user chose: runs `proceed` now, or after the user answered the save question. */
  requestSwitch: (path: string, proceed: () => void) => void;
  /**
   * A switch that already happened (failover, tray) or an export that re-points the active path:
   * write the pending edits before the active path moves. Resolves false when the save failed; the
   * caller moves on either way. `reason` picks the message, since an export switches no connection.
   */
  saveBeforeAutomaticSwitch: (reason: AutomaticSwitchReason) => Promise<boolean>;
  dialog: ReactNode;
}

/**
 * Keeps Routing edits from being dropped when the active server changes (Phase 37, D-15).
 *
 * Routing reloads its rules when the config path changes, so edits still pending at that moment
 * would be lost. A switch the user chose asks first (save, discard or cancel); one that already
 * happened saves the edits and says so.
 *
 * Only the save coordinator's sources are touched here. An open editor window (connection, user,
 * Fail2ban) keeps its own draft: an automatic switch must never save it, because that would send a
 * server edit the user did not confirm.
 */
export function useServerSwitchGuard({ status, activeConfigPath, samePath }: ServerSwitchGuardOptions): ServerSwitchGuard {
  const { t } = useTranslation();
  const pushSnack = useSnackBar();
  const presentErr = usePresentError();

  const [open, setOpen] = useState(false);
  const [saving, setSaving] = useState(false);
  const pendingRef = useRef<(() => void) | null>(null);
  // A silent save or a dialog action in flight: a second request or click does nothing (E-02).
  // A ref, because several clicks inside one tick all see the same rendered state.
  const busyRef = useRef(false);

  // Handlers are stable and read the latest values when they run, so a handler captured by a memoized
  // callback in the app never judges against a stale status or path.
  const statusRef = useRef(status);
  statusRef.current = status;
  const activePathRef = useRef(activeConfigPath);
  activePathRef.current = activeConfigPath;
  const samePathRef = useRef(samePath);
  samePathRef.current = samePath;

  const pushError = useCallback(
    (error: unknown, actionKey: string) => {
      const presented = presentErr(error, actionKey);
      pushSnack(presented.text, "error", presented.detail ? { detail: presented.detail } : undefined);
    },
    [presentErr, pushSnack],
  );

  const requestSwitch = useCallback(
    (path: string, proceed: () => void) => {
      if (samePathRef.current(path, activePathRef.current) || !hasUnsavedChanges()) {
        proceed();
        return;
      }
      if (busyRef.current || pendingRef.current) return;

      if (unsavedBarState(getUnsavedSnapshot(), statusRef.current) === "hidden") {
        // VPN off: edits save themselves after a short delay (D-03). Do not make the user wait for
        // it or answer a question; write now, then switch.
        busyRef.current = true;
        void (async () => {
          try {
            const outcome = await saveAll();
            if (outcome.kind === "ok") proceed();
            else if (outcome.kind === "save_failed") pushError(outcome.error, "errors.action.save_settings");
          } finally {
            busyRef.current = false;
          }
        })();
        return;
      }

      pendingRef.current = proceed;
      setOpen(true);
    },
    [pushError],
  );

  const close = () => {
    pendingRef.current = null;
    setOpen(false);
  };

  const handleSave = async () => {
    if (busyRef.current) return;
    busyRef.current = true;
    setSaving(true);
    try {
      const outcome = await saveAll();
      if (outcome.kind === "ok") {
        const proceed = pendingRef.current;
        close();
        proceed?.();
      } else if (outcome.kind === "save_failed") {
        // The dialog stays and the edits stay: the user can fix the cause, discard or cancel.
        pushError(outcome.error, "errors.action.save_settings");
      }
    } finally {
      busyRef.current = false;
      setSaving(false);
    }
  };

  const handleDiscard = async () => {
    if (busyRef.current) return;
    busyRef.current = true;
    try {
      const outcome = await discardAll();
      // The user chose not to keep the edits, so a revert that could not read the disk still lets
      // the switch through; the failure is shown.
      if (outcome.kind === "discard_failed") pushError(outcome.error, "errors.action.load_settings");
      const proceed = pendingRef.current;
      close();
      proceed?.();
    } finally {
      busyRef.current = false;
    }
  };

  const handleCancel = () => {
    if (busyRef.current) return;
    close();
  };

  const saveBeforeAutomaticSwitch = useCallback(async (reason: AutomaticSwitchReason): Promise<boolean> => {
    if (!hasUnsavedChanges()) return true;
    // saveAll only, never save-and-reconnect (E-04): the walk or the tray is already connecting, and
    // a reconnect from here would tear that connection down again.
    const outcome = await saveAll();
    if (outcome.kind === "ok") {
      pushSnack(t(reason === "export" ? "unsaved.auto_saved" : "unsaved.auto_saved_on_failover"));
      return true;
    }
    if (outcome.kind === "save_failed") pushError(outcome.error, "errors.action.save_settings");
    return false;
  }, [pushSnack, pushError, t]);

  const dialog = (
    <UnsavedChangesDialog
      isOpen={open}
      variant="switch"
      saving={saving}
      onSave={() => void handleSave()}
      onDiscard={() => void handleDiscard()}
      onCancel={handleCancel}
    />
  );

  return { requestSwitch, saveBeforeAutomaticSwitch, dialog };
}
