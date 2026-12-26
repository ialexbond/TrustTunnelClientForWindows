import { useState, useEffect, useCallback } from "react";
import { useTranslation } from "react-i18next";
import { Send, Trash2, Loader2, Play, Square, Copy, ExternalLink } from "lucide-react";
import { Modal } from "../../shared/ui/Modal";
import { ActionRow, type ActionRowItem } from "../../shared/ui/ActionRow";
import { Tooltip } from "../../shared/ui/Tooltip";
import { cn } from "../../shared/lib/cn";
import { NumberInput, RowToggle, SettingsRow, Skeleton } from "../../shared/ui";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { CopyDetailsButton } from "../../shared/ui/CopyDetailsButton";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { useActivityLog } from "../../shared/hooks/useActivityLog";
import { copyText } from "../../shared/utils/copyText";
import { useOpenExternalLink } from "../../shared/utils/openExternalLink";
import { DomainCheckBlock } from "./DomainCheckBlock";
import { MtProtoUpgradeNoticeConnected } from "./MtProtoUpgradeNotice";
import { isForeignProxy, proxyUnread, type MtProtoState } from "./useMtProtoState";

/**
 * MtProtoModal — Phase 17 Plan 04 (D-4.1).
 *
 * Modal compound для MTProto Proxy (аналог FirewallModal из Phase 16).
 * Принимает `state: MtProtoState` (hook instance с install/uninstall/retry/steps).
 *
 * Two visual states:
 *   — Install flow (`!installed`): port input (NumberInput) + Install button +
 *     полоса этапов когда installing.
 *   — Configured view (`installed`): port + proxy_link (mono) + Copy + Uninstall.
 *
 * T-03 invariants (Modal lifecycle):
 *   — НИКОГДА не делать `if (!isOpen) return null` перед <Modal> — Modal
 *     primitive управляет 200ms exit animation сам.
 *   — Cleanup локального state через setTimeout(200) — после exit animation.
 *
 * D-29 invariant (security):
 *   — sshParams.password НИКОГДА не попадает в activityLog.
 *   — proxy_link (содержит MTProto secret) НИКОГДА не попадает в activityLog.
 *   — Логируем только metadata: port number (not secret). Введённый host в журнал не пишется.
 */

export interface MtProtoModalProps {
  isOpen: boolean;
  onClose: () => void;
  state: MtProtoState;
  /** Unused since WR-19 (the modal logs no typed SSH value); optional until the callers drop it. */
  sshParams?: {
    host: string;
    port: number;
    user: string;
    password: string;
    keyPath?: string;
    keyData?: string;
  };
}

// `sshParams` stays in the props for the callers (the section and stories pass it), but
// nothing here reads it: the modal logs no typed SSH value (D-29, WR-19).
// MTP-04 / D-12: the fixed https address of the method the connection fix is adapted from.
const MEKO_REPOSITORY_URL = "https://github.com/Mekotofeuka/MTPROTO_FIX_By_MEKO";

/** Linear step bar shared by the install flow and the domain reinstall / proxy replacement. */
function StepBar({ step, steps }: { step: number; steps: { key: string; label: string }[] }) {
  const percent = Math.round((step / Math.max(steps.length - 1, 1)) * 100);
  const label = steps[step]?.label ?? "";
  return (
    <div className="flex flex-col gap-2">
      <div
        className="relative w-full overflow-hidden rounded-full"
        role="progressbar"
        aria-valuenow={percent}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-label={label}
        style={{
          height: 8,
          background: "var(--color-bg-surface)",
          border: "1px solid var(--color-border)",
        }}
      >
        <span
          className="absolute top-0 bottom-0 left-0 transition-all duration-500"
          style={{
            width: `${percent}%`,
            background: "var(--color-accent-interactive)",
            borderRadius: "inherit",
          }}
        />
      </div>
      <div className="flex items-center justify-between gap-2">
        <p className="text-caption" style={{ color: "var(--color-text-secondary)" }}>
          {label}
        </p>
        <p className="text-caption text-right" style={{ color: "var(--color-text-muted)" }}>
          {percent}%
        </p>
      </div>
    </div>
  );
}

export function MtProtoModal({ isOpen, onClose, state }: MtProtoModalProps) {
  const { t } = useTranslation();
  const { log } = useActivityLog();
  const pushSnack = useSnackBar();
  const openExternalLink = useOpenExternalLink();

  // ── Local form state ──
  const [portInput, setPortInput] = useState<string>("");
  const [portError, setPortError] = useState<string | null>(null);
  // UAT 2026-05-20 — `cancelling` is local UX state that flips to true the
  // moment the user clicks «Отменить», BEFORE waiting for the backend to
  // observe the cancel flag at its next checkpoint. Without this the button
  // looks dead for as long as the current `exec_command` keeps running
  // (apt-get install can easily take 30–60s). It resets to false when
  // state.installing flips off (cancel observed, install done, or error).
  const [cancelling, setCancelling] = useState(false);

  // ── T-03: cleanup delayed by 200ms after close (matches Modal exit animation) ──
  useEffect(() => {
    if (isOpen) return;
    const timer = setTimeout(() => {
      setPortInput("");
      setPortError(null);
      setCancelling(false);
    }, 200);
    return () => clearTimeout(timer);
  }, [isOpen]);

  // Reset local cancelling state when install loop exits (cancel observed,
  // install completed, or error). Prevents «Отменяем…» from getting stuck
  // if the user reopens the modal during the same session.
  useEffect(() => {
    if (!state.installing) setCancelling(false);
  }, [state.installing]);

  // ── Default port on first open when not installed ──
  // Phase 17.1 (D-2.3 / D-2.4): default 8443 per mtproto-org/proxy guide.
  // 443 занят sidecar TrustTunnel; 8443 — стандартный TLS-camouflage port для telemt.
  // Пользователь может ввести свой port (validation 1024-65535 в backend).
  // portInput excluded from deps intentionally — fires only when isOpen/installed flips
  // (the "initialize on open" pattern). Including portInput would re-fire on every keystroke.
  useEffect(() => {
    if (isOpen && !state.status?.installed && portInput === "") {
      setPortInput("8443");
    }
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isOpen, state.status?.installed]);

  // ── Handlers ──

  // Extract optional-chain reads to a local const so the React Compiler
  // dep inference matches the manually-specified useCallback deps below.
  // Mirrors commit 586110cf (`fix(lint): MtProtoSection — extract proxyLink
  // to match React Compiler dep`) which solved the exact same
  // `react-hooks/preserve-manual-memoization` conflict in the section.
  // Keeps the deps array a single token list (`[proxyLink, ...]`) instead
  // of the chain `[state.status?.proxy_link, ...]`.
  const proxyLink = state.status?.proxy_link;

  // E-14 (09-08): shared port-range guard. Returns the validated port number,
  // or null after setting portError. Both the install path AND the retry path
  // MUST go through this — previously retry called
  // state.retry(parseInt(portInput,10) || 0), which sent port 0 on an empty
  // field, bypassing this validation.
  const validatePort = useCallback((): number | null => {
    const parsed = parseInt(portInput, 10);
    if (isNaN(parsed) || parsed < 1024 || parsed > 65535) {
      setPortError(t("server.service.mtproto.port_validation_error"));
      return null;
    }
    setPortError(null);
    return parsed;
  }, [portInput, t]);

  const handleInstall = useCallback(async () => {
    const parsed = validatePort();
    if (parsed === null) return;
    // D-29: log only metadata (port number) — NEVER password, secret or the typed host
    log("STATE", `mtproto.install.start port=${parsed}`);
    await state.install(parsed);
  }, [validatePort, state, log]);

  const handleRetry = useCallback(() => {
    // E-14: validate before retrying — never pass parseInt(...) || 0.
    const parsed = validatePort();
    if (parsed === null) return;
    void state.retry(parsed);
  }, [validatePort, state]);

  const handleUninstall = useCallback(async () => {
    // D-29: log only the event — NEVER password or the typed host
    log("STATE", "mtproto.uninstall.start");
    await state.requestUninstall();
  }, [state, log]);

  const handleCopy = useCallback(async () => {
    if (!proxyLink) return;
    if (await copyText(proxyLink)) {
      // D-29: log only event metadata — NEVER log proxy_link (contains MTProto secret)
      log("USER", "mtproto.link.copied");
      pushSnack(t("server.users.link_copied"));
    } else {
      // IN-13: a failed copy says so instead of doing nothing.
      pushSnack(t("errors.copy_failed"), "error");
    }
  }, [proxyLink, log, pushSnack, t]);

  const installed = state.status?.installed ?? false;

  // D-05: the domain check runs once per open — for a new install, and for a proxy the app
  // installed (its domain is fixed by the links). A proxy the app did not install is left alone.
  // While the first status read is still pending nothing is checked, so one open is one check.
  const managedByUs = state.status?.managedByUs ?? false;
  // D-09: installed, but not by the app (and not just a remembered guess).
  const foreign = isForeignProxy(state.status);
  const statusPending = state.statusSettled === false;
  // Nothing here is known about the proxy before the server answers: a remembered link says only that
  // there was one, so the window neither calls it stopped nor offers to start it.
  const remembered = Boolean(state.status?.fromCache);
  const unread = proxyUnread(state) || remembered;
  const checking = statusPending || state.loading;
  const domainMode: "install" | "existing" | null = !isOpen || statusPending || unread
    ? null
    : !installed
      ? "install"
      : managedByUs
        ? "existing"
        : null;
  const checkDomain = state.checkDomain;
  useEffect(() => {
    if (domainMode !== null) void checkDomain();
  }, [domainMode, checkDomain]);

  // Any running server change (install, uninstall, start/stop, fix switch, upgrade, domain change,
  // replacement) holds the window open and turns the other server-changing controls off.
  const serverBusy = state.anyBusy;

  // D-06 / D-07: the connection fix is shown only for a proxy the app installed and whose state
  // file it can read. An old proxy without that file gets the fix through the upgrade, not here.
  const fixState = state.status?.fixState ?? "unknown";
  const showFix = (state.status?.managedByUs ?? false) && fixState !== "unknown";
  const fixReason = state.status?.fixReason ?? null;

  // 18-UAT (point of no return): the install is cancelable ONLY up to — but not including —
  // the `start_service` step. Once the telemt service is starting/started the proxy is committed
  // and the backend no longer honors cancel (STEP 5/6 just finish an already-working proxy).
  // `committing` = past that point → the «Отмена» button goes DISABLED (not hidden), same as the
  // corner × (the app's canonical in-flight pattern). To remove the proxy afterward the user uses
  // «Отключить/Удалить».
  const startServiceIdx = state.steps.findIndex((s) => s.key === "start_service");
  const committing =
    state.installing && startServiceIdx >= 0 && state.currentStep >= startServiceIdx;

  // Pinned footer (Phase 37, D-18): the window actions never scroll away. Modal-footer standard
  // (09-25, owner §6):
  //   - installed (configured view): left→right [Удалить (danger-outline)] then the primary slot
  //     [Stop/Start]. «Остановить» = secondary (a reversible action), «Запустить» = solid primary
  //     (teal) — both real actions, sharing one slot (owner §6.4). «Удалить» is the window's only
  //     red control (39-UAT G-39-13). The corner × replaces the old labeled «Закрыть».
  //   - foreign (a proxy the app did not install, G-39-46): «Заменить прокси» alone, primary, on the
  //     right like the footers of other windows. Stop, Start and Delete are not offered for a
  //     proxy the app did not set up; the replacement goes through the hook's probe and confirm.
  //   - !installed: Install/Retry primary; the cancel-install danger-outline stays while installing —
  //     a real action, not a redundant close.
  //   - unread: «Повторить» alone, because every other action depends on what the server says.
  const footerActions: ActionRowItem[] = unread
    ? [
        {
          key: "read-again",
          label: t("server.service.mtproto.retry"),
          variant: "primary",
          loading: checking,
          onClick: () => void state.load(),
          testId: "mtproto-read-again-button",
        },
      ]
    : foreign
    ? [
        // D-09 / G-39-46: disabled while any change runs (owner rule 9); the pressed one keeps its
        // spinner (Button dims loading and disabled alike).
        {
          key: "replace-foreign",
          label: t("server.service.mtproto.foreign.button"),
          variant: "primary",
          loading: state.foreignBusy,
          disabled: state.anyBusy,
          onClick: () => void state.replaceForeign(),
          testId: "mtproto-replace-foreign-button",
        },
      ]
    : installed
    ? [
        {
          key: "uninstall",
          label: t("server.service.mtproto.uninstall"),
          variant: "danger-outline",
          icon: <Trash2 className="w-3.5 h-3.5" />,
          loading: state.uninstalling,
          disabled: state.anyBusy,
          onClick: () => void handleUninstall(),
        },
        state.status?.active
          ? {
              key: "stop",
              label: t("server.service.mtproto.stop"),
              variant: "secondary",
              icon: <Square className="w-3.5 h-3.5" />,
              loading: state.toggling,
              disabled: state.anyBusy,
              onClick: () => void state.stop(),
              testId: "mtproto-stop-button",
            }
          : {
              key: "start",
              label: t("server.service.mtproto.start"),
              variant: "primary",
              icon: <Play className="w-3.5 h-3.5" />,
              loading: state.toggling,
              disabled: state.anyBusy,
              onClick: () => void state.start(),
              testId: "mtproto-start-button",
            },
      ]
    : [
        ...(!state.installing
          ? [
              {
                key: "install",
                label: state.error
                  ? t("server.service.mtproto.retry")
                  : t("server.service.mtproto.install"),
                variant: "primary" as const,
                disabled: statusPending,
                onClick: () => {
                  if (state.error) {
                    handleRetry();
                  } else {
                    void handleInstall();
                  }
                },
                testId: "mtproto-install-button",
              },
            ]
          : []),
        // «Отмена» stays VISIBLE for the whole install but goes DISABLED once past the point
        // of no return (start_service) — the proxy is up and cancel is no longer honored. Same
        // disable pattern as the corner ×; no separate label (18-UAT «отменяем, и не отменяет»
        // fix — the button never offers a cancel it cannot perform).
        ...(state.installing
          ? [
              {
                key: "cancel-install",
                label: cancelling
                  ? t("server.service.mtproto.cancelling")
                  : t("server.service.mtproto.cancel_install"),
                variant: "danger-outline" as const,
                disabled: cancelling || committing,
                icon: cancelling ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : undefined,
                onClick: () => {
                  setCancelling(true);
                  void state.cancelInstall();
                },
                testId: "mtproto-cancel-install-button",
              },
            ]
          : []),
      ];

  // D-12 / MTP-04: credit for the method, one line (owner rule 5, 2026-11-12: the long
  // «неофициальная адаптация» sentence was a lecture). «Модифицированный» keeps the wording clear
  // of presenting this as an official MEKO release, which the method's licence requires. In the
  // configured view it closes the body below the domain row; the install view ends with it too.
  const creditNote = (
    <p
      className="text-caption"
      style={{ color: "var(--color-text-muted)" }}
      data-testid="mtproto-credit"
    >
      {t("server.service.mtproto.credit_line_before")}
      <button
        type="button"
        aria-label={t("server.service.mtproto.credit_link_aria")}
        onClick={() => void openExternalLink(MEKO_REPOSITORY_URL)}
        className={cn(
          "inline-flex items-center gap-[var(--space-1)] rounded-[var(--radius-sm)]",
          "text-[var(--color-accent-fg)] hover:underline",
          "outline-none focus-visible:shadow-[var(--focus-ring)]",
        )}
      >
        MEKO
        <ExternalLink className="w-3 h-3" aria-hidden="true" />
      </button>
      {t("server.service.mtproto.credit_line_after")}
    </p>
  );

  // T-03: NEVER `if (!isOpen) return null` — Modal primitive owns 200ms exit animation
  return (
    <Modal
      isOpen={isOpen}
      onClose={onClose}
      size="md"
      showCloseButton
      // 18-UAT: keep the corner × VISIBLE but DISABLED during install — the app's canonical
      // in-flight pattern (UserConfigModal's SSH download, UserModal submit). Backdrop-click +
      // Escape are also gated so the window can't be silently abandoned while the backend install
      // keeps running on the server.
      closeButtonDisabled={serverBusy}
      closeOnBackdrop={!serverBusy}
      closeOnEscape={!serverBusy}
      // Pinned layout (Phase 37): the header and the footer stay in view, only the body scrolls.
      // The corner × comes from Modal (showCloseButton, 09-25); the header keeps the icon + title.
      header={
        <div className="flex items-center gap-2 pr-[var(--space-7)]">
          <Send
            className="w-5 h-5 shrink-0"
            style={{ color: "var(--color-accent-interactive)" }}
            aria-hidden="true"
          />
          <h2 className="text-title">
            {installed
              ? t("server.service.mtproto.modal_title_configure")
              : unread
                ? t("server.service.mtproto.card.title")
                : t("server.service.mtproto.modal_title_install")}
          </h2>
        </div>
      }
      footer={<ActionRow surface="dialog" actions={footerActions} />}
    >

      {unread && (
        <ErrorBanner
          variant="info"
          message={t(checking ? "server.service.mtproto.card.checking" : "server.service.mtproto.card.unread")}
          className={cn("w-full", installed && "mb-3")}
          data-testid="mtproto-unread"
        />
      )}

      {/* Install flow — shown when !installed */}
      {!installed && !unread && (
        <div className="space-y-3">
          <p className="text-body-sm" style={{ color: "var(--color-text-secondary)" }}>
            {t("server.service.mtproto.empty_hint")}
          </p>

          <div>
            <label
              className="text-caption block mb-1"
              style={{ color: "var(--color-text-muted)" }}
            >
              {t("server.service.mtproto.port_label")}
            </label>
            <NumberInput
              value={portInput}
              onChange={setPortInput}
              min={1024}
              max={65535}
              placeholder={t("server.service.mtproto.port_placeholder")}
              disabled={state.installing}
              aria-label={t("server.service.mtproto.port_label")}
            />
            {portError && (
              <p
                className="text-caption mt-1"
                style={{ color: "var(--color-status-error)" }}
                role="alert"
              >
                {portError}
              </p>
            )}
          </div>

          {/* D-05: does the proxy domain work for iPhone? The result never blocks the install; the
              user's choice (recommended domain or their own) is read by the hook at install. */}
          {state.domainCheck && !state.installing && (
            <DomainCheckBlock
              mode="install"
              result={state.domainCheck.result}
              domain={state.domainCheck.domain}
              suggestedDomain={state.domainCheck.suggestedDomain}
              choice={state.domainChoice}
              onChoiceChange={state.setDomainChoice}
              onRetry={() => void state.checkDomain()}
              disabled={state.installing}
            />
          )}

          {/* Install progress — horizontal bar that advances with each stage
              (UAT 2026-05-20: a bar instead of dots). */}
          {state.installing && <StepBar step={state.currentStep} steps={state.steps} />}

          {/* Error state — show a friendly localized message (mapped from the backend code), not
              the raw «TELEMT_DOWNLOAD_FAILED» token; retry is folded into the footer button. */}
          {!state.installing && state.error && (
            <div className="flex flex-wrap items-center gap-2">
              <p
                className="text-body-sm"
                style={{ color: "var(--color-status-error)" }}
              >
                {state.error.text}
              </p>
              {state.error.detail && <CopyDetailsButton detail={state.error.detail} />}
            </div>
          )}
        </div>
      )}

      {/* Configured view — shown when installed */}
      {installed && (
        <div className="space-y-3">
          {/* Status notices first (owner rule 5, 2026-11-12): the copy link is the first row of the
              window, so only a notice about the proxy's state may sit above it. Phase 39 (D-07): the
              upgrade offer renders nothing for an up-to-date, foreign or fix-off proxy. */}
          <MtProtoUpgradeNoticeConnected state={state} />

          {/* D-05 / D-09: progress of the clean reinstall (new domain) or of the proxy replacement. */}
          {(state.domainBusy || state.foreignBusy) && state.reinstallStep !== null && (
            <StepBar step={state.reinstallStep} steps={state.steps} />
          )}

          {/* D-09 / G-39-46: a proxy the app did not install. One short notice; the replacement is
              the footer's only action, so no lone button floats under the notice. The window shows
              only what belongs to that proxy: the notice, its port and its running state. The probe
              and the confirm live in the hook action. */}
          {foreign && (
            <ErrorBanner
              variant="info"
              message={
                state.status?.legacyMtproxy
                  ? t("server.service.mtproto.foreign.legacy.notice")
                  : t("server.service.mtproto.foreign.notice")
              }
              className="w-full"
              data-testid="mtproto-foreign"
            />
          )}

          {/* Stopped proxy: one line, not a lecture. The footer offers «Запустить» for the app's own
              proxy only; a foreign one is replaced, not started (G-39-46). */}
          {!state.status?.active && !remembered && (
            <div
              className="flex items-start gap-2 p-3 rounded-[var(--radius-md)] text-body-sm"
              style={{
                backgroundColor: "var(--color-warning-tint-08)",
                border: "1px solid var(--color-status-connecting-border)",
                color: "var(--color-text-secondary)",
              }}
              data-testid="mtproto-stopped-banner"
            >
              <Square
                className="w-4 h-4 shrink-0 mt-0.5"
                style={{ color: "var(--color-warning-fg)" }}
                aria-hidden="true"
              />
              <span>{t("server.service.mtproto.stopped_line")}</span>
            </div>
          )}

          {/* Proxy link display — Phase 17.1 post-UAT 2026-05-21:
              clickable area, click → copy + snackbar. Copy button removed.
              Если ссылка ещё не получена (telemt подтягивает IP) — skeleton
              с подсказкой, фоновый polling в useMtProtoState подхватит её. */}
          {/* G-39-46 (T-39-222): a foreign proxy has no link row; the app never reads its secret. */}
          {(state.status?.active || (remembered && proxyLink)) && !foreign && (
            <div>
              <p
                className="text-caption mb-1"
                style={{ color: "var(--color-text-muted)" }}
              >
                {t("server.service.mtproto.proxy_link_label")}
              </p>
              {proxyLink ? (
                // Owner UAT: single-line read-only field + a copy ICON button,
                // reusing the canonical copyable-link pattern from UserConfigModal
                // (deeplink field) verbatim — readonly <input> that selects all on
                // focus, with an absolutely-positioned Copy button in the right
                // slot. Replaces the old multi-line click-anywhere <code> block.
                <div className="relative">
                  <input
                    type="text"
                    readOnly
                    value={proxyLink}
                    aria-label={t("server.service.mtproto.proxy_link_label")}
                    onFocus={(e) => e.currentTarget.select()}
                    className={cn(
                      "h-8 w-full pl-3 pr-10 text-sm font-mono rounded-[var(--radius-md)]",
                      "border border-[var(--color-input-border)]",
                      "bg-[var(--color-input-bg)]",
                      "text-[var(--color-text-primary)]",
                      "outline-none",
                      "focus-visible:border-[var(--color-input-focus)] focus-visible:shadow-[var(--focus-ring)]",
                    )}
                    data-testid="mtproto-proxy-link"
                  />
                  <div className="absolute right-2 top-1/2 -translate-y-1/2 flex items-center leading-none">
                    <Tooltip text={t("server.service.mtproto.copy")}>
                      <button
                        type="button"
                        aria-label={t("server.service.mtproto.copy")}
                        onClick={() => void handleCopy()}
                        className={cn(
                          "p-1 rounded flex items-center",
                          "text-[var(--color-text-muted)] hover:text-[var(--color-text-primary)]",
                          "focus-visible:shadow-[var(--focus-ring)] outline-none",
                          "transition-[color,transform] duration-[var(--transition-fast)]",
                          "active:scale-[0.92]",
                        )}
                      >
                        <Copy className="w-3.5 h-3.5" />
                      </button>
                    </Tooltip>
                  </div>
                </div>
              ) : (
                <div
                  className="block py-2 px-3 rounded-[var(--radius-md)] space-y-1.5"
                  style={{ backgroundColor: "var(--color-bg-secondary)" }}
                  data-testid="mtproto-proxy-link-skeleton"
                  aria-busy="true"
                  aria-live="polite"
                >
                  <Skeleton variant="line" width="92%" height={14} />
                  <Skeleton variant="line" width="78%" height={14} />
                  <p
                    className="text-caption mt-1"
                    style={{ color: "var(--color-text-muted)" }}
                  >
                    {t("server.service.mtproto.fetching_link")}
                  </p>
                </div>
              )}
            </div>
          )}

          {/* Connection fix (D-06, G-39-13): one row, the switch in plain sight. A fix that was not
              applied says why in the row's own description line; the switch turns it on again.
              The domain row (D-05, only when the domain does not work for iPhone) follows. */}
          {showFix && (
            <div data-testid="mtproto-fix-row">
              <SettingsRow
                label={t("server.service.mtproto.fix.row")}
                description={
                  fixState === "not_applied" && fixReason
                    ? t(`server.service.mtproto.fix.reason_row.${fixReason}`)
                    : t("server.service.mtproto.fix.summary")
                }
                control={
                  <RowToggle
                    checked={fixState === "on"}
                    onChange={(enabled) => void state.setFixEnabled(enabled)}
                    busy={state.fixBusy}
                    disabled={state.anyBusy && !state.fixBusy}
                    aria-label={t("server.service.mtproto.fix.row")}
                  />
                }
              />
            </div>
          )}

          {/* Port row. D-10 / G-39-13: no server setting helps when the port or IP is blocked, so the
              row's own description line says so in one sentence and points at the one thing that
              helps (a new port). Always visible, plain text, no port-change control by design. Both
              rows have a one- or two-line description, so the switch and the value are centred on the
              text block (39-UI-SPEC C1, C2). A foreign proxy shows the port alone: the hint is advice
              about the app's own install (39-UI-SPEC C7). */}
          <SettingsRow
            label={t("server.service.mtproto.port_label")}
            description={foreign ? undefined : t("server.service.mtproto.port_hint_line")}
            control={
              <span className="text-mono-sm" style={{ color: "var(--color-text-primary)" }}>
                {state.status?.port}
              </span>
            }
          />

          {managedByUs && state.domainCheck && (
            <DomainCheckBlock
              mode="existing"
              result={state.domainCheck.result}
              domain={state.domainCheck.domain}
              suggestedDomain={state.domainCheck.suggestedDomain}
              choice={state.domainChoice}
              onChoiceChange={state.setDomainChoice}
              onRetry={() => void state.checkDomain()}
              onChangeDomain={() => void state.reinstallWithDomain()}
              busy={state.domainBusy}
              disabled={state.anyBusy && !state.domainBusy}
            />
          )}

          {!foreign && creditNote}
        </div>
      )}

      {/* D-12 / MTP-04: the same credit closes the install view. */}
      {!installed && !unread && <div className="mt-3">{creditNote}</div>}
    </Modal>
  );
}
