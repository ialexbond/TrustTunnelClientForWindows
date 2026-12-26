import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { open } from "@tauri-apps/plugin-shell";
import { useSnackBar } from "../ui/SnackBarContext";

// Mirrors the shell plugin scope in tauri.conf.json (https only, no whitespace). The scope
// stays the final gate; this check lets the user be told why a link did not open.
const HTTPS_LINK_RE = /^https:\/\/[^\s]+$/i;

/**
 * Why a link did not open: `scheme` = not a valid https:// link (nothing was tried),
 * `open_failed` = a valid https link whose browser launch failed (IN-06).
 */
export type BlockedReason = "scheme" | "open_failed";

/**
 * The single door from the webview to the system browser (SEC-01, E-04).
 *
 * Only a trimmed https:// link is handed to the shell plugin. Anything else calls
 * `onBlocked("scheme")`; a link the plugin's scope or the system refuses calls
 * `onBlocked("open_failed")`. Both resolve false. The URL is never logged: it can come from
 * remote text and may carry secrets (D-29).
 */
export async function openExternalLink(
  href: string | null | undefined,
  onBlocked: (reason: BlockedReason) => void,
): Promise<boolean> {
  const link = typeof href === "string" ? href.trim() : "";
  if (!HTTPS_LINK_RE.test(link)) {
    onBlocked("scheme");
    return false;
  }
  try {
    await open(link);
    return true;
  } catch {
    onBlocked("open_failed");
    return false;
  }
}

/**
 * Hook form: a link that did not open raises one short error notice (no detail, it
 * auto-dismisses). The notice names the real reason: a non-https link is «only secure links»,
 * a valid https link that failed to launch is «could not open in the browser».
 */
export function useOpenExternalLink(): (href?: string | null) => Promise<boolean> {
  const { t } = useTranslation();
  const push = useSnackBar();
  return useCallback(
    (href) =>
      openExternalLink(href, (reason) =>
        push(
          reason === "scheme" ? t("errors.link_blocked") : t("errors.link_open_failed"),
          "error",
        ),
      ),
    [push, t],
  );
}
