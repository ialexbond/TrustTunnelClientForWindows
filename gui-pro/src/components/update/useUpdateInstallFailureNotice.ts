import { useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import { useSnackBar } from "../../shared/ui/SnackBarContext";

/**
 * The fixed code behind the notice, offered through «Скопировать подробности». An error snackbar
 * with a detail stays until the person closes it (E-09), which this one needs: it appears while
 * the app is still starting, when a three-second message is easy to miss.
 */
const UPDATE_INSTALL_FAILED_CODE = "UPDATE_INSTALL_FAILED";

/**
 * 38-16 (owner, 2026-11-10): after an in-app update whose installer exited with an error, say so
 * once at the next start.
 *
 * The installer checks every file it replaces before replacing the first one; when a program file
 * stays in use it replaces nothing and exits non-zero. The update batch then records that next to
 * its run folder and starts the app again, which is still the old build. Without this notice the
 * update simply looked like it had not happened. `take_update_install_failure` reads and removes
 * the record in the same call, so the notice shows once.
 *
 * Asked once per app start: the ref keeps a re-run of the effect (StrictMode in development, a
 * language switch) from asking again. A command that fails or answers anything but `true` shows
 * nothing.
 */
export function useUpdateInstallFailureNotice(): void {
  const { t } = useTranslation();
  const pushSnack = useSnackBar();
  const asked = useRef(false);

  useEffect(() => {
    if (asked.current) return;
    asked.current = true;
    invoke<boolean>("take_update_install_failure")
      .then((failed) => {
        if (failed === true) {
          pushSnack(t("about.update_not_installed"), "error", {
            detail: UPDATE_INSTALL_FAILED_CODE,
          });
        }
      })
      .catch(() => {});
  }, [t, pushSnack]);
}
