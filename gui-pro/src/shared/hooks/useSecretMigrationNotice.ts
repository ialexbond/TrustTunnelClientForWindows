import { useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../i18n";
import { useActivityLog } from "./useActivityLog";

/** The snackbar push the app already uses (`useSnackBar()`), reduced to what this hook needs. */
type PushWarning = (msg: string, type: "warning", options?: { detail?: string }) => void;

const CODE_HEAD = "SECRET_MIGRATION_INCOMPLETE";

/**
 * Whitelist of the one string the backend may hand over (38-09):
 * `SECRET_MIGRATION_INCOMPLETE|vpn=<n>,ssh=<n>,cause=<CODE>`. Anything else is not shown or
 * logged beyond the code head (SAFETY-01 style: accept the known shape, never filter the rest).
 */
const WARNING_FORMAT = /^SECRET_MIGRATION_INCOMPLETE\|vpn=\d+,ssh=\d+,cause=[A-Z][A-Z0-9_]*$/;

/**
 * Fire-once hook: asks the backend whether moving saved passwords into the protected store
 * failed during this start and, if so, shows one calm warning (D-05). Connections keep working
 * because the plain-text copy is kept when the store fails (D-04); the user is told so, and
 * gets the details to copy for support.
 *
 * D-29: only the fixed code head reaches the activity log, and the snackbar detail is the
 * backend string only when it matches the fixed format (E-10); otherwise the code head alone.
 *
 * The `didRunRef` guard keeps React.StrictMode from asking twice; the backend clears its
 * counters on take, so a second window or a remount gets nothing.
 */
export function useSecretMigrationNotice(push: PushWarning) {
  const { log: activityLog } = useActivityLog();
  const didRunRef = useRef(false);

  useEffect(() => {
    if (didRunRef.current) return;
    didRunRef.current = true;
    invoke<string | null>("take_secret_migration_warning")
      .then((warning) => {
        if (typeof warning !== "string" || warning.length === 0) return;
        const detail = WARNING_FORMAT.test(warning) ? warning : CODE_HEAD;
        push(i18n.t("secrets.migration_failed"), "warning", { detail });
        activityLog("STATE", `secrets.migration.failed code=${CODE_HEAD}`);
      })
      .catch(() => {
        activityLog("ERROR", "secrets.migration.check_failed");
      });
  }, [push, activityLog]);
}
