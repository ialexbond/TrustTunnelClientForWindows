import { useState, useEffect, useCallback, useRef } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { Copy, Download } from "lucide-react";
import { QRCodeSVG } from "qrcode.react";
import { Modal } from "../../shared/ui/Modal";
import { Button } from "../../shared/ui/Button";
import { Skeleton } from "../../shared/ui/Skeleton";
import { Tooltip } from "../../shared/ui/Tooltip";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { SegmentedControl } from "../../shared/ui/SegmentedControl";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { useActivityLog } from "../../shared/hooks/useActivityLog";
import {
  errorLogCode,
  usePresentError,
  type PresentedError,
} from "../../shared/utils/presentError";
import { cn } from "../../shared/lib/cn";
import { buildConfigFileName } from "../../shared/utils/configFileName";
import { saveFileDialog } from "../../shared/utils/saveFileDialog";
import { COPY_FAILED_LOG_CODE, copyText } from "../../shared/utils/copyText";
import { readCachedCountryCode } from "./useServerGeoIp";
import { exportUserLink, hasAddressLimit } from "./userLink";
import type { RelayForLinks } from "./relayView";

/**
 * UserConfigModal — Phase 14 Plan 04 production implementation.
 *
 * Used from two entry points (D-07):
 *   1. Click on the FileText icon in a user row (UsersSection).
 *   2. Automatic open after a successful add_server_user invoke.
 *
 * Flow:
 *   - On open: invoke("server_export_config_deeplink") to fetch the tt:// URL.
 *   - QR is displayed for scanning; clicking it copies the tt:// link as TEXT (D-09).
 *     The image-clipboard path was removed — it did not work in the WebView2.
 *   - Read-only deeplink input + inline Copy icon writes text via
 *     navigator.clipboard.writeText.
 *   - Download button: fetch_server_config → save() dialog → copy_file →
 *     delete_staged_temp_file (CR-01: the staged export carries the endpoint
 *     password, so it is removed from the protected staging folder (E-08) on every exit,
 *     not just the happy one).
 *
 * Close policy (D-10): backdrop click + Escape + X icon. No "Done" CTA.
 *
 * Security invariants (D-29):
 *   - Password values and deeplink content NEVER appear in activityLog payloads.
 *   - No user name, password or link content reaches activityLog (D-29); lines carry fixed
 *     text and codes only.
 *
 * Storybook-only props `_deeplinkOverride`, `_forceLoading`, `_forceError`
 * are escape hatches so stories can demonstrate every state without a
 * backend. Production call sites never pass these.
 */
export interface UserConfigModalProps {
  isOpen: boolean;
  username: string | null;
  sshParams: {
    host: string;
    port: number;
    user: string;
    password: string;
    keyPath?: string;
  };
  onClose: () => void;
  /**
   * FIX-W: skip the backend fetch and show this deeplink directly. Used when
   * the caller already produced a deeplink (e.g. UserModal handleSave
   * regenerated it with edited TLV params) and we need to surface THAT exact
   * one — fetching again via `server_export_config_deeplink` would return
   * the basic deeplink without the session-scoped TLV additions.
   */
  preloadedDeeplink?: string;
  /**
   * Phase 42 (D-12): the relay in front of this server. With it the window offers both ways, the
   * relay first; the link, the QR code and the file follow the choice. While it is still being read
   * the window waits, so the choice never appears over a link that is already shown.
   */
  relay?: RelayForLinks;
  /** Storybook-only: bypass backend deeplink fetch. */
  _deeplinkOverride?: string;
  /** Storybook-only: force the loading state (spinner). */
  _forceLoading?: boolean;
  /**
   * Storybook-only: force the error state. A string renders the sentence only; a
   * PresentedError also renders its copy-details button.
   */
  _forceError?: string | PresentedError;
}

export function UserConfigModal({
  isOpen,
  username,
  sshParams,
  onClose,
  preloadedDeeplink,
  relay: relayState = null,
  _deeplinkOverride,
  _forceLoading,
  _forceError,
}: UserConfigModalProps) {
  const { t } = useTranslation();
  const pushSuccess = useSnackBar();
  const { log: activityLog } = useActivityLog();
  const presentErr = usePresentError();
  // IN-21: fetchDeeplink re-runs only when the user or SSH parameters change, so it reads the
  // presenter through a ref; a language switch then reaches its next error sentence.
  const presentErrRef = useRef(presentErr);
  presentErrRef.current = presentErr;

  const [deeplink, setDeeplink] = useState<string | null>(null);
  const [deeplinkLoading, setDeeplinkLoading] = useState(false);
  const [deeplinkError, setDeeplinkError] = useState<PresentedError | null>(null);
  const [isDownloading, setIsDownloading] = useState(false);


  // ── Shared deeplink fetch (used by effect + Retry) — WR-04 deduplication. ──
  // WR-05: depend on primitives (host/port/user) rather than the sshParams object
  // reference, so non-memoized parents don't trigger extra fetches. Parent
  // currently memoizes sshParams in useServerState, but this is defense in depth.
  // WR-06: the cancelled-flag helper is closed over by useEffect to drop stale
  // replies when username/sshParams change mid-flight.
  const { host: sshHost, port: sshPort, user: sshUser, password: sshPassword, keyPath: sshKeyPath } = sshParams;
  // WR-16: every fetch takes a number; a reply that is not the newest is dropped, so a Retry
  // that lands after the modal moved to another user cannot put the old user's link in the QR.
  const fetchSeqRef = useRef(0);
  const fetchDeeplink = useCallback(
    async (cancelledByEffect?: () => boolean) => {
      if (!username) return;
      const seq = ++fetchSeqRef.current;
      const isCancelled = () => seq !== fetchSeqRef.current || cancelledByEffect?.() === true;
      setDeeplinkLoading(true);
      setDeeplinkError(null);
      try {
        // FIX-NN: the link carries the parameters saved for this user (see exportUserLink).
        const link = await exportUserLink(
          { host: sshHost, port: sshPort, user: sshUser, password: sshPassword, keyPath: sshKeyPath },
          username,
        );
        if (!isCancelled()) setDeeplink(link);
      } catch (e) {
        if (!isCancelled()) setDeeplinkError(
            presentErrRef.current(e, "errors.action.load_user_link", {
              secrets: [sshPassword, sshHost, sshUser, username],
            }),
          );
      } finally {
        if (!isCancelled()) setDeeplinkLoading(false);
      }
    },
    [username, sshHost, sshPort, sshUser, sshPassword, sshKeyPath],
  );

  // ── Fetch deeplink when opening ──
  // NOTE: on close (!isOpen) we DO NOT clear state — Modal primitive runs a
  // 200ms exit animation and the content must stay rendered during it.
  // A delayed reset is triggered in the cleanup effect below.
  useEffect(() => {
    if (!isOpen || !username) return;
    // Storybook escape hatches short-circuit the invoke path.
    if (_forceLoading || _forceError !== undefined) {
      setDeeplinkLoading(false);
      return;
    }
    if (_deeplinkOverride !== undefined) {
      setDeeplink(_deeplinkOverride);
      setDeeplinkError(null);
      setDeeplinkLoading(false);
      return;
    }
    // FIX-W: caller already handed us a deeplink (e.g. post-Edit regenerate).
    // Skip the backend roundtrip — fetching would return the BASIC deeplink
    // without the edited TLV params and overwrite what the user actually
    // came here to see.
    if (preloadedDeeplink) {
      setDeeplink(preloadedDeeplink);
      setDeeplinkError(null);
      setDeeplinkLoading(false);
      return;
    }
    let cancelled = false;
    void fetchDeeplink(() => cancelled);
    return () => {
      cancelled = true;
    };
  }, [
    isOpen,
    username,
    preloadedDeeplink,
    _deeplinkOverride,
    _forceLoading,
    _forceError,
    fetchDeeplink,
  ]);

  // ── The same link through the relay (Phase 42, D-12) ──
  const relay = relayState === "reading" ? null : relayState;
  const relayDomain = relay?.domain;
  const relayAddress = relay?.address;
  const relayPort = relay?.port;
  const [route, setRoute] = useState<"relay" | "direct">("relay");
  const throughRelay = relayDomain !== undefined && route === "relay";
  // The direct link it was made of stays beside it, so the link of another user is never shown.
  const [relayLink, setRelayLink] = useState<{ of: string; link: string | null } | null>(null);
  useEffect(() => {
    if (!isOpen || !deeplink || relayDomain === undefined) return;
    let cancelled = false;
    const settle = (link: string | null) => {
      if (!cancelled) setRelayLink({ of: deeplink, link });
    };
    invoke<string>("relay_link", {
      link: deeplink,
      domain: relayDomain,
      address: relayAddress,
      port: relayPort,
    }).then(settle, () => settle(null));
    return () => {
      cancelled = true;
    };
  }, [isOpen, deeplink, relayDomain, relayAddress, relayPort]);
  const currentRelayLink = relayLink !== null && relayLink.of === deeplink ? relayLink : null;
  /** What the window shows, copies and draws as a QR code. */
  const shownLink = throughRelay ? (currentRelayLink?.link ?? null) : deeplink;

  // ── A limit by IP address ──
  // A user with one gets in only directly (see hasAddressLimit). Asked only when there is a relay,
  // and before a link is shown.
  const [limit, setLimit] = useState<{ of: string; limited: boolean } | null>(null);
  useEffect(() => {
    if (!isOpen || !username || relayDomain === undefined) return;
    let cancelled = false;
    const settle = (limited: boolean) => {
      if (cancelled) return;
      setLimit({ of: username, limited });
      if (limited) setRoute("direct");
    };
    const ssh = { host: sshHost, port: sshPort, user: sshUser, password: sshPassword, keyPath: sshKeyPath };
    // Not known: both ways stay as they are.
    hasAddressLimit(ssh, username).then(settle, () => settle(false));
    return () => {
      cancelled = true;
    };
  }, [isOpen, username, relayDomain, sshHost, sshPort, sshUser, sshPassword, sshKeyPath]);
  const currentLimit = limit !== null && limit.of === username ? limit : null;

  // ── Delayed cleanup after close ──
  // Runs 200ms after isOpen flips to false — matches Modal exit animation.
  // Keeps deeplink+loading+error rendered during the fade-out so the modal
  // doesn't empty itself while transitioning away.
  useEffect(() => {
    if (isOpen) return;
    const timer = setTimeout(() => {
      setDeeplink(null);
      setRelayLink(null);
      setLimit(null);
      setRoute("relay");
      setDeeplinkError(null);
      setDeeplinkLoading(false);
    }, 200);
    return () => clearTimeout(timer);
  }, [isOpen]);

  // ── Initial focus is now owned by the Modal primitive (09-05): on open it
  // focuses the first focusable inside the content box (the canonical close
  // button). The hand-rolled auto-focus effect + ref were removed in 09-23 when
  // this modal adopted Modal's showCloseButton. ──

  // ── Retry deeplink fetch after an error (WR-04 dedup). ──
  const handleRetry = () => {
    void fetchDeeplink();
  };

  // ── Copy deeplink text (D-23) ──
  const handleCopyLink = async () => {
    if (!shownLink || !username) return;
    if (await copyText(shownLink)) {
      activityLog("USER", "user.config.link_copied");
      pushSuccess(t("server.users.link_copied"));
    } else {
      activityLog("ERROR", `user.config.link_copy_failed code=${COPY_FAILED_LOG_CODE}`);
      pushSuccess(t("errors.copy_failed"), "error");
    }
  };

  // ── Click the QR → copy the deeplink as TEXT (D-09). The QR image-clipboard path was
  //    removed: neither the web ClipboardItem nor the native writeImage worked reliably in
  //    the Tauri WebView2 (owner UAT: it kept copying the link anyway), so clicking the QR
  //    copies the link — the QR stays on screen for scanning. D-29: the activity log never
  //    carries the link payload. ──
  const handleCopyQr = async () => {
    if (!shownLink || !username) return;
    if (await copyText(shownLink)) {
      activityLog("USER", "user.config.link_copied");
      pushSuccess(t("server.users.link_copied"));
    } else {
      activityLog("ERROR", `user.config.qr_copy_failed code=${COPY_FAILED_LOG_CODE}`);
      pushSuccess(t("errors.copy_failed"), "error");
    }
  };

  // ── Download .toml file (D-27) ──
  const handleDownload = async () => {
    if (!username) return;
    setIsDownloading(true);
    activityLog("USER", "user.config.download_initiated");
    // CR-01: the file `fetch_server_config` stages in the protected staging folder (E-08) carries
    // the endpoint PASSWORD (ssh/server/server_config.rs says so at the write itself). Remember
    // its path the moment it exists, so the `finally` below can delete it down ALL THREE exits of
    // this flow — the copy succeeded, the user cancelled Save-As (dest === null, copy_file never
    // runs), or the copy failed. Before this, every download left a plaintext VPN credential in
    // %TEMP% (where builds before 38-11 staged it) under a predictable name, and Windows never
    // clears it.
    let stagedPath: string | null = null;
    try {
      const path = await invoke<string>("fetch_server_config", {
        ...sshParams,
        clientName: username,
        // #22: the Users-tab download does not render the wizard deploy progress UI, so it
        // passes the unstamped generation (0 = "accept everywhere", no listener impact).
        opId: 0,
        // Brand the on-disk config `[<CC>_]TrustTunnel_<username>.toml` consistently with
        // the Save-As default below, so the file fetch_server_config writes carries the
        // country prefix too. Best-effort cached GeoIP (undefined when unknown).
        countryCode: readCachedCountryCode(sshHost) || undefined,
        // Phase 19 UAT: the download is a SAVE action, not "add to app" — stage the fetched config
        // into the protected staging folder (E-08), NOT the app data dir, so the folder-as-truth
        // adoption scan never turns it into an unwanted Connection-tab card and it can't
        // overwrite a tracked config. The flag keeps its name from when it staged in %TEMP%.
        stageToTemp: true,
      });
      stagedPath = path;
      if (throughRelay) {
        await invoke("relay_config_file", {
          path,
          domain: relayDomain,
          address: relayAddress,
          port: relayPort,
        });
      }
      // UAT (06-uat fix 14): branded, consistent default name
      // `[COUNTRY_]TrustTunnel_<username>.toml` (matching the wizard DoneStep save).
      // The country prefix is BEST-EFFORT — read synchronously from the already-cached
      // GeoIP for this host (no fetch, never blocks the save); omitted gracefully when
      // not readily available.
      const country = readCachedCountryCode(sshHost);
      // T-41: `saveFileDialog`, not the plugin's bare `save()`. A rejection from the
      // dialog (plugin missing, OS refusing to show it) carries no code, so it used to
      // slip past BOTH translators below and land in the snackbar as the plugin's own
      // English sentence. The wrapper stamps SAVE_DIALOG_FAILED on it so the chain can
      // localize it — cancelling still resolves `null` and is still silent.
      const dest = await saveFileDialog({
        // The two files of one user must not overwrite each other.
        defaultPath: buildConfigFileName(throughRelay ? `${username}_relay` : username, country),
        filters: [{ name: t("common.toml_file"), extensions: ["toml"] }],
      });
      if (dest) {
        await invoke("copy_file", { source: path, destination: dest });
        activityLog("STATE", "user.config.downloaded");
        pushSuccess(t("server.users.config_saved", { user: username }));
      }
      // dest === null → user cancelled save dialog — silently return.
    } catch (e) {
      // Phase 25 (FLOW-01 / D-05): the log line and the snackbar deliberately carry
      // DIFFERENT text — do not "simplify" them back into one value.
      //   • The log keeps the machine code (`copy_file` fails with stable COPY_* codes,
      //     the SSH export with SSH_* codes): a code is greppable and pins the rejected
      //     branch. D-29: only the code, never the error text.
      //   • The user gets a Russian sentence. presentError tries the path vocabulary and
      //     then the SSH vocabulary (the two code families are disjoint by prefix); an
      //     unknown error names the action, and its raw text is only on the copy button.
      activityLog("ERROR", `user.config.download_failed code=${errorLogCode(e)}`);
      const presented = presentErr(e, "errors.action.download_user_config", {
        secrets: [sshPassword, sshHost, sshUser, username],
      });
      pushSuccess(
        presented.text,
        "error",
        presented.detail ? { detail: presented.detail } : undefined,
      );
    } finally {
      // CR-01: best-effort credential cleanup, on every exit. Deliberately NOT reported to the
      // user — the file they asked for is already saved, and a failed temp delete must never
      // turn a successful download into a red snackbar. It IS logged, so a cleanup that starts
      // failing is visible in diagnostics instead of silent. The backend command refuses any
      // path outside the protected staging folder and the OS temp root (accepted only for
      // exports staged by earlier builds) and refuses the app data dir outright, so this can
      // never reach the wizard's live config even if `stagedPath` were something unexpected.
      if (stagedPath) {
        try {
          await invoke("delete_staged_temp_file", { path: stagedPath });
        } catch (cleanupError) {
          activityLog(
            "ERROR",
            `user.config.staged_cleanup_failed code=${errorLogCode(cleanupError)}`,
          );
        }
      }
      setIsDownloading(false);
    }
  };

  // ── Storybook state overrides (props take priority over runtime state) ──
  const effectiveLoading =
    _forceLoading ??
    (deeplinkLoading ||
      relayState === "reading" ||
      (relayDomain !== undefined && currentLimit === null) ||
      (throughRelay && deeplink !== null && currentRelayLink === null));
  const effectiveError: PresentedError | null =
    _forceError === undefined
      ? (deeplinkError ??
        (throughRelay && currentRelayLink?.link === null
          ? { text: t("server.service.relay.errors.RELAY_LINK_FAILED") }
          : null))
      : typeof _forceError === "string"
        ? _forceError
          ? { text: _forceError }
          : null
        : _forceError;
  const effectiveDeeplink = effectiveError ? null : (shownLink ?? "");

  // NOTE: no early `return null` on !isOpen — Modal primitive manages its own
  // mounted/animating lifecycle (200ms exit animation). Returning null here
  // would unmount the tree instantly and kill the exit transition.
  // Block all close paths while download is in flight — user triggered a
  // mutating server action (fetch_server_config + save dialog + copy_file)
  // and must wait for its completion/error before dismissing the modal.
  // (Read-only deeplink copy doesn't block — it's clipboard-only, no server state change.)
  return (
    <Modal
      isOpen={isOpen}
      onClose={isDownloading ? undefined : onClose}
      closeOnBackdrop={!isDownloading}
      closeOnEscape={!isDownloading}
      size="md"
      showCloseButton
      // D-10, D-11: close via X / backdrop / Escape, all blocked while a config
      // download is in flight (a half-finished export must not be dismissable).
      closeButtonDisabled={isDownloading}
      header={
        relay ? (
          <div className="pb-[var(--space-3)] pr-[var(--space-7)]">
            <SegmentedControl
              aria-label={t("server.service.relay.link.label")}
              value={route}
              onChange={(next) => setRoute(next === "direct" ? "direct" : "relay")}
              disabled={isDownloading}
              options={[
                { value: "relay", label: t("server.service.relay.link.relay") },
                { value: "direct", label: t("server.service.relay.link.direct") },
              ]}
            />
            {currentLimit?.limited && (
              <ErrorBanner
                variant="warning"
                message={t("server.service.relay.link.limited")}
                className="mt-[var(--space-3)]"
              />
            )}
          </div>
        ) : undefined
      }
    >
      {effectiveLoading ? (
        // Skeleton, отражающий финальный layout (QR + caption + deeplink + download).
        // Модалка всегда показывает одни и те же 4 блока, поэтому скелетон
        // статически повторяет их пропорции — предотвращает CLS при догрузке.
        <div aria-busy="true" aria-label={t("common.loading")}>
          <div className="flex justify-center">
            <Skeleton
              variant="card"
              width={240}
              height={240}
              data-testid="qr-skeleton"
            />
          </div>
          <div className="flex justify-center mt-[var(--space-2)]">
            <Skeleton width={180} height={14} data-testid="caption-skeleton" />
          </div>
          <Skeleton
            className="mt-[var(--space-4)] w-full"
            height={32}
            data-testid="deeplink-skeleton"
          />
          <Skeleton
            className="mt-[var(--space-4)] w-full"
            height={36}
            data-testid="download-skeleton"
          />
        </div>
      ) : effectiveError ? (
        // Owner UAT: the Retry action is full-width (like the Download button),
        // not a centred content-width button — banner + button align as one column.
        <div className="flex flex-col gap-[var(--space-3)] py-4">
          <ErrorBanner
            variant="error"
            message={effectiveError.text}
            detail={effectiveError.detail}
            className="w-full"
          />
          <Button variant="secondary" fullWidth onClick={handleRetry}>
            {t("buttons.retry")}
          </Button>
        </div>
      ) : effectiveDeeplink ? (
        <>
          {/* QR code — clickable, copies PNG to clipboard (D-09). */}
          <div className="flex justify-center">
            <button
              type="button"
              aria-label={t("server.users.qr_click_to_copy")}
              onClick={() => void handleCopyQr()}
              className={cn(
                "rounded-md p-2 transition-transform cursor-pointer",
                "active:scale-[0.98]",
                "focus-visible:shadow-[var(--focus-ring)] outline-none",
              )}
            >
              <div>
                <QRCodeSVG
                  value={effectiveDeeplink}
                  size={240}
                  bgColor="transparent"
                  fgColor="currentColor"
                  level="M"
                  style={{ color: "var(--color-text-primary)" }}
                />
              </div>
            </button>
          </div>

          {/* Caption under QR. */}
          <p className="text-sm text-center mt-[var(--space-2)] text-[var(--color-text-muted)]">
            {t("server.export.scan_qr")}
          </p>

          {/* Deeplink read-only input with Copy icon. */}
          <div className="relative mt-[var(--space-4)]">
            <input
              type="text"
              readOnly
              value={effectiveDeeplink}
              aria-label={t("server.users.deeplink_aria")}
              onFocus={(e) => e.currentTarget.select()}
              className={cn(
                "h-8 w-full pl-3 pr-10 text-sm font-mono rounded-[var(--radius-md)]",
                "border border-[var(--color-input-border)]",
                "bg-[var(--color-input-bg)]",
                "text-[var(--color-text-primary)]",
                "outline-none",
                "focus-visible:border-[var(--color-input-focus)] focus-visible:shadow-[var(--focus-ring)]",
              )}
            />
            <div className="absolute right-2 top-1/2 -translate-y-1/2 flex items-center leading-none">
              <Tooltip text={t("server.users.copy_deeplink_tooltip")}>
                <button
                  type="button"
                  aria-label={t("server.users.copy_deeplink_tooltip")}
                  onClick={() => void handleCopyLink()}
                  className={cn(
                    "p-1 rounded flex items-center",
                    "text-[var(--color-text-muted)] hover:text-[var(--color-text-primary)]",
                    "focus-visible:shadow-[var(--focus-ring)] outline-none",
                    "transition-[color,transform] duration-[var(--transition-fast)]",
                    "active:scale-[0.92]"
                  )}
                >
                  <Copy className="w-3.5 h-3.5" />
                </button>
              </Tooltip>
            </div>
          </div>

          {/* Download button. Button primitive itself renders a Loader2 when loading=true. */}
          <Button
            variant="primary"
            fullWidth
            icon={<Download className="w-3.5 h-3.5" />}
            loading={isDownloading}
            disabled={isDownloading}
            onClick={() => void handleDownload()}
            className="mt-[var(--space-4)]"
          >
            {t("server.users.download_config")}
          </Button>
        </>
      ) : null}
    </Modal>
  );
}
