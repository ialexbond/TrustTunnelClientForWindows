import { useEffect, useRef } from "react";
import { listen } from "@tauri-apps/api/event";
import i18n from "../i18n";
import { IMPORT_SITES_LEFT_OUT_EVENT } from "../ipc/events";

/** The snackbar push the app already uses (`useSnackBar()`), reduced to what this hook needs. */
type PushWarning = (msg: string, type: "warning") => void;

/** Several files dropped at once are one import for the user, so they get one notice. */
const ONE_IMPORT_MS = 5_000;

/**
 * Says that the list of sites of an added profile was not taken over. The app has one set of rules
 * for all profiles; without a word the user would believe that his list still decides.
 */
export function useImportSitesNotice(push: PushWarning) {
  const pushRef = useRef(push);
  useEffect(() => {
    pushRef.current = push;
  });

  useEffect(() => {
    let shownAt = -Infinity;
    const unlisten = listen(IMPORT_SITES_LEFT_OUT_EVENT, () => {
      const now = performance.now();
      if (now - shownAt < ONE_IMPORT_MS) return;
      shownAt = now;
      pushRef.current(i18n.t("connection.snackbar.sites_left_out"), "warning");
    });
    return () => {
      unlisten.then((stop) => stop());
    };
  }, []);
}
