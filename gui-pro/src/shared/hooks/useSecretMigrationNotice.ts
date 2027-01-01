import { useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../i18n";
import { useActivityLog } from "./useActivityLog";

/** The snackbar push the app already uses (`useSnackBar()`), reduced to what this hook needs. */
type PushWarning = (msg: string, type: "warning", options?: { detail?: string }) => void;

const CODE_HEAD = "SECRET_MIGRATION_INCOMPLETE";

/**
 * Whitelist of the one string the backend may hand over (38-09):
 * `SECRET_MIGRATION_INCOMPLETE|vpn=<n>,ssh=<n>,cause=<CODE>[,os=<n>]`. Anything else is not shown or
 * logged beyond the code head (SAFETY-01 style: accept the known shape, never filter the rest).
 */
const WARNING_FORMAT =
  /^SECRET_MIGRATION_INCOMPLETE\|vpn=\d+,ssh=\d+,cause=[A-Z][A-Z0-9_]*(,os=\d+)?$/;

/**
 * The backend could not look into the old Windows password store. That says nothing about a
 * password: most often there is none left to move.
 */
const COULD_NOT_LOOK =
  /^SECRET_MIGRATION_INCOMPLETE\|vpn=0,ssh=\d+,cause=SECRET_CM_LIST_FAILED(,os=\d+)?$/;

/** SECRETS-NOTICE-01: the store refused only within seconds of the sign-in to Windows. */
export const SECOND_LOOK_AFTER_MS = 75_000;

/** Set while the last start of the app could not look into the old store at either try. */
export const UNREAD_KEY = "tt_old_password_store_unread";

/**
 * Fire-once hook: asks the backend whether moving saved passwords into the protected store
 * failed during this start and, if so, shows one calm warning (D-05). Connections keep working
 * because the plain-text copy is kept when the store fails (D-04); the user is told so, and
 * gets the details to copy for support.
 *
 * A password that was found and stayed is told at once. When the old store could not even be read,
 * the backend looks a second time a little later, and the user hears of it only after two starts in
 * a row at which both tries failed (SECRETS-NOTICE-01).
 *
 * D-29: only a string of the fixed format reaches the activity log and the snackbar detail (E-10);
 * otherwise the code head alone.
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

    /** Asks and reports. Returns the detail when the old store could not be read, null otherwise. */
    const look = async (command: string, attempt: 1 | 2): Promise<string | null> => {
      const warning = await invoke<string | null>(command);
      const failed = typeof warning === "string" && warning.length > 0;
      const detail = failed && WARNING_FORMAT.test(warning) ? warning : CODE_HEAD;
      if (failed) activityLog("STATE", `secrets.migration.failed code=${detail} try=${attempt}`);
      if (COULD_NOT_LOOK.test(detail)) return detail;
      localStorage.removeItem(UNREAD_KEY);
      if (failed) push(i18n.t("secrets.migration_failed"), "warning", { detail });
      else if (attempt === 2) activityLog("STATE", "secrets.migration.second_look_ok");
      return null;
    };

    const lookTwice = async () => {
      if (!(await look("take_secret_migration_warning", 1))) return;
      await new Promise((resolve) => setTimeout(resolve, SECOND_LOOK_AFTER_MS));
      const detail = await look("retry_ssh_secret_migration", 2);
      if (!detail) return;
      if (localStorage.getItem(UNREAD_KEY)) {
        push(i18n.t("secrets.old_store_unread"), "warning", { detail });
      }
      localStorage.setItem(UNREAD_KEY, "true");
    };

    lookTwice().catch(() => {
      activityLog("ERROR", "secrets.migration.check_failed");
    });
  }, [push, activityLog]);
}
