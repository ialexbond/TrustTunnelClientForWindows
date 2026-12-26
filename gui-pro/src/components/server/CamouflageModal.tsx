import { useId, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { ExternalLink, Globe, Upload } from "lucide-react";
import { Modal } from "../../shared/ui/Modal";
import { SettingsRow } from "../../shared/ui/SettingsRow";
import { Button } from "../../shared/ui/Button";
import { ActionRow, type ActionRowItem } from "../../shared/ui/ActionRow";
import { ProgressBar } from "../../shared/ui/ProgressBar";
import { StatusIndicator } from "../../shared/ui/StatusIndicator";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { useOpenExternalLink } from "../../shared/utils/openExternalLink";
import { deriveCamouflageView } from "./camouflageView";
import { ChangeSteps } from "./ChangeSteps";
import type { CamouflageState } from "./useCamouflageState";

/**
 * CamouflageModal — Phase 39 (CAM-02, CAM-03, D-14, D-16, D-17; 39-UI-SPEC B10).
 *
 * The window of the «Маскировка под сайт» card holds the whole service (owner rule 1, 2026-11-12):
 * the on/off action in the footer, the short description, the page and own-site rows, the stages of
 * a running change with its cancel, and one message for a failure. The card keeps only a status
 * line and «Настроить», so nothing here is repeated there (owner rule 2).
 *
 * No preview frame (owner override of the D-16 preview, 39-UAT G-39-39, 39-UI-SPEC C4): after a
 * pick the check line and the two buttons are all that shows, and nothing reserves empty space.
 *
 * D-29 invariant: the chosen file's name and path never appear here. The verdict is a count and
 * a size, an error is a mapped sentence, and the activity log is not touched at all.
 *
 * T-03 invariant (Modal lifecycle): never `if (!isOpen) return null` in front of <Modal>; the
 * primitive owns its exit animation.
 */

export interface CamouflageModalProps {
  isOpen: boolean;
  onClose: () => void;
  state: CamouflageState;
}

const KIB = 1024;
const MIB = 1024 * 1024;

/**
 * The size for the verdict line, from the integer byte count: КБ below 1 MiB, МБ from 1 MiB, at
 * most one decimal. Only the display is rounded; every limit compares integer bytes in the
 * backend (CAM-03 precision edge).
 */
function formatSize(
  bytes: number,
  language: string,
  t: (key: string, options: { value: string }) => string,
): string {
  const number = new Intl.NumberFormat(language, { maximumFractionDigits: 1 });
  // 1 048 575 bytes would round to "1 024 КБ"; it reads better as 1 МБ.
  if (bytes < MIB && Number((bytes / KIB).toFixed(1)) < KIB) {
    return t("server.service.camouflage.modal.size_kb", { value: number.format(bytes / KIB) });
  }
  return t("server.service.camouflage.modal.size_mb", { value: number.format(bytes / MIB) });
}

/** The step whose running row carries the note about the slow web-server download. */
const SLOW_STEP = "install_web_server";

export function CamouflageModal({ isOpen, onClose, state }: CamouflageModalProps) {
  const { t, i18n } = useTranslation();
  const openLink = useOpenExternalLink();
  // The line that explains the footer button: the restart note, or the certificate reason.
  const hintId = useId();

  const {
    status,
    busy,
    locked,
    steps,
    failure,
    inspection,
    inspectError,
    inspecting,
    operation,
    cancellable,
    cancelling,
  } = state;
  const view = deriveCamouflageView(state);

  const isBuiltin = status?.status === "on_builtin";
  const isCustom = status?.status === "on_custom";
  const domain = status?.domain ?? null;
  const certMissing = status?.status === "unavailable";

  const caption = (text: string, id?: string) => (
    <p id={id} className="text-caption break-words" style={{ color: "var(--color-text-muted)" }}>
      {text}
    </p>
  );

  // One message at a time (owner rule, 2026-11-12): the reason for the last change that did not
  // finish, or the standing "needs a check" line for a status the app could not repair. A file
  // that failed its check owns the message slot under the own-site row instead, because it is the
  // newer attempt. A pending change has its own note, so it never gets a banner.
  let banner: ReactNode = null;
  if (view !== "pending" && view !== "loading" && !busy && !(inspectError && !inspecting)) {
    if (failure) {
      banner = (
        <ErrorBanner
          variant={failure.kind === "not_restored" ? "error" : "warning"}
          message={failure.message}
          detail={failure.detail}
          data-testid="camouflage-modal-failure"
        />
      );
    } else if (status?.status === "broken" || status?.status === "needs_restore") {
      banner = (
        <ErrorBanner
          variant="error"
          message={t("server.service.camouflage.errors.CAMOUFLAGE_ROLLBACK_FAILED")}
          data-testid="camouflage-modal-failure"
        />
      );
    } else if (view === "unknown") {
      // The window has no subtitle, so a status that could not be read says so in the one banner
      // and claims no state.
      banner = (
        <ErrorBanner
          variant="warning"
          message={t("server.service.camouflage.card.unknown")}
          data-testid="camouflage-modal-failure"
        />
      );
    }
  }

  // Built only for a running change: nothing reads the step rows of a window at rest.
  const stepList =
    view !== "applying" ? null : (
      <ChangeSteps
        steps={steps}
        note={
          steps.some((s) => s.key === SLOW_STEP && s.status === "running")
            ? t("server.service.camouflage.card.slow_web_server")
            : undefined
        }
        statusLabels={{
          done: t("server.service.camouflage.card.step_state.done"),
          running: t("server.service.camouflage.card.step_state.running"),
          pending: t("server.service.camouflage.card.step_state.pending"),
          failed: t("server.service.camouflage.card.step_state.failed"),
        }}
        aria-label={t("server.service.camouflage.card.steps_label")}
      />
    );

  // A switch-on or a replacement can be stopped until the restart; after that the button stays,
  // disabled, so the point of no return is visible (T-39-178, the MTProto cancel-install pattern).
  const cancelable = view === "applying" && (operation === "enable" || operation === "replace");

  const enableAction = (disabled: boolean): ActionRowItem => ({
    key: "enable",
    label: t("server.service.camouflage.modal.enable"),
    variant: "primary",
    disabled,
    describedBy: hintId,
    onClick: () => void state.enable(),
    testId: "camouflage-enable-button",
  });
  // Switching off warns about real consequences, so the hook asks first, and it reads as the
  // dangerous action it is, like «Удалить MTProto» (39-UI-SPEC C6). While another change runs (or a
  // file is being checked) it is dimmed like every other action of the window.
  const disableAction: ActionRowItem = {
    key: "disable",
    label: t("server.service.camouflage.modal.disable"),
    variant: "danger-outline",
    loading: operation === "disable",
    disabled: busy || inspecting,
    onClick: () => void state.disable(),
    testId: "camouflage-disable-button",
  };
  const retryAction: ActionRowItem = {
    key: "retry",
    label: t("buttons.retry"),
    variant: "secondary",
    disabled: state.loading,
    onClick: () => void state.refresh(),
    testId: "camouflage-retry-button",
  };

  // The rows of a site that is switched on: the page, the own site (the check line, publish and
  // discard under it) and, for the user's site, the way back. Every row centres its control (C1:
  // a one- or two-line description). The block under the own-site row reserves no height: it only
  // grows downward, and the next row's separator or the footer border gives the usual gap (C5).
  const rows = (
    <>
      <SettingsRow
        label={t("server.service.camouflage.modal.page_label")}
        description={
          isCustom
            ? t("server.service.camouflage.modal.page_custom")
            : t("server.service.camouflage.modal.page_builtin")
        }
        control={
          domain ? (
            // The one «Открыть сайт» of the whole feature (owner rule 2, 2026-11-12).
            <Button
              variant="ghost"
              size="sm"
              disabled={busy}
              onClick={() => void openLink(`https://${domain}/`)}
            >
              <ExternalLink className="w-3.5 h-3.5 mr-1" aria-hidden="true" />
              {t("server.service.camouflage.card.open_site")}
            </Button>
          ) : null
        }
      />

      <SettingsRow
        separated
        label={t("server.service.camouflage.modal.custom_title")}
        description={t("server.service.camouflage.modal.site_hint")}
        control={
          <Button
            variant="secondary"
            size="sm"
            icon={<Upload className="w-3.5 h-3.5" aria-hidden="true" />}
            loading={inspecting}
            disabled={busy || locked}
            onClick={() => void state.pickAndInspect()}
          >
            {t("control.browse")}
          </Button>
        }
      />

      {/* Polite region for the check result: always in the DOM so a result is announced, empty and
          size-less until there is one. */}
      <div aria-live="polite" data-testid="camouflage-site-result">
        {inspection && !inspecting && (
          <div className="flex items-center gap-2 pb-[var(--space-2)]">
            <StatusIndicator status="success" size="sm" />
            <p className="text-body-sm break-words">
              {t("server.service.camouflage.modal.checked", {
                count: inspection.fileCount,
                size: formatSize(inspection.totalBytes, i18n.language, t),
              })}
            </p>
          </div>
        )}
        {inspectError && !inspecting && (
          <div className="pb-[var(--space-3)]">
            <ErrorBanner variant="warning" message={inspectError} />
          </div>
        )}
      </div>

      {inspection && (
        // Owner rule 4 (2026-11-12): the pair sits on the right, under the check line.
        <div className="flex flex-wrap justify-end gap-[var(--space-2)] pb-[var(--space-3)]">
          <Button
            variant="primary"
            size="sm"
            loading={operation === "publish"}
            disabled={busy || inspecting || locked}
            onClick={() => void state.publishCustom()}
          >
            {t("server.service.camouflage.modal.publish")}
          </Button>
          <Button variant="ghost" size="sm" disabled={busy || locked} onClick={state.clearInspection}>
            {t("server.service.camouflage.modal.discard")}
          </Button>
        </div>
      )}

      {isCustom && (
        <SettingsRow
          separated
          label={t("server.service.camouflage.modal.builtin_title")}
          description={t("server.service.camouflage.modal.builtin_line")}
          control={
            <Button
              variant="secondary"
              size="sm"
              aria-label={t("server.service.camouflage.modal.restore")}
              loading={operation === "restore_builtin"}
              disabled={busy || locked}
              onClick={() => void state.restoreBuiltin()}
            >
              {t("server.service.camouflage.modal.restore_action")}
            </Button>
          }
        />
      )}
    </>
  );

  const footerActions: ActionRowItem[] = [];
  let body: ReactNode;

  switch (view) {
    case "loading":
      // No action while the state is read: nothing may be started on a guessed state.
      body = (
        <ProgressBar
          indeterminate
          value={0}
          size="sm"
          color="accent"
          label={t("server.service.camouflage.card.checking")}
        />
      );
      break;
    case "off":
    case "failed_restored":
      // A switch-on that was undone (or a refusal that left the site off) explains itself above
      // the same captions; the server may meanwhile have lost its certificate.
      footerActions.push(enableAction(certMissing));
      body = (
        <div className="flex flex-col gap-[var(--space-2)] py-[var(--space-2)]">
          {banner}
          {certMissing ? (
            caption(t("server.service.camouflage.modal.unavailable_line"), hintId)
          ) : (
            <>
              {caption(t("server.service.camouflage.modal.off_hint"))}
              {caption(t("server.service.camouflage.modal.restart_note"), hintId)}
            </>
          )}
        </div>
      );
      break;
    case "unavailable":
      // D-25: no real certificate, so the switch-on is disabled and the line says why.
      footerActions.push(enableAction(true));
      body = (
        <div className="flex flex-col gap-[var(--space-2)] py-[var(--space-2)]">
          {banner}
          {caption(t("server.service.camouflage.modal.unavailable_line"), hintId)}
        </div>
      );
      break;
    case "applying": {
      if (cancelable) {
        footerActions.push({
          key: "cancel",
          label: cancelling
            ? t("server.service.camouflage.card.cancelling")
            : operation === "replace"
              ? t("server.service.camouflage.card.cancel_replace")
              : t("server.service.camouflage.card.cancel_enable"),
          variant: "danger-outline",
          loading: cancelling,
          disabled: !cancelling && !cancellable,
          onClick: () => void state.cancel(),
          testId: "camouflage-cancel-button",
        });
      } else if (operation === "retry_restore") {
        footerActions.push({
          key: "retry_restore",
          label: t("server.service.camouflage.card.retry_restore"),
          variant: "primary",
          loading: true,
          testId: "camouflage-restore-button",
        });
      } else {
        footerActions.push(disableAction);
      }
      // Publishing and going back keep the rows, so the pressed button stays where it was.
      const keepsRows = (operation === "publish" || operation === "restore_builtin") && (isBuiltin || isCustom);
      body = (
        <div className="flex flex-col gap-[var(--space-3)]">
          {keepsRows && <div className="flex flex-col">{rows}</div>}
          <div className="flex flex-col gap-[var(--space-3)] py-[var(--space-2)]">
            {stepList}
            {cancelling && caption(t("server.service.camouflage.card.cancelling_caption"))}
          </div>
        </div>
      );
      break;
    }
    case "on_builtin":
    case "on_custom":
      footerActions.push(disableAction);
      body = (
        <div className="flex flex-col">
          {banner && <div className="pb-[var(--space-3)]">{banner}</div>}
          {rows}
        </div>
      );
      break;
    case "manual":
      footerActions.push({
        key: "replace",
        label: t("server.service.camouflage.card.replace_manual"),
        variant: "primary",
        onClick: () => void state.replaceManual(),
        testId: "camouflage-replace-button",
      });
      body = (
        <div className="flex flex-col gap-[var(--space-2)] py-[var(--space-2)]">
          {banner}
          {caption(t("server.service.camouflage.card.manual_line"))}
        </div>
      );
      break;
    case "pending":
      // The server finishes or undoes the change by itself; the window only re-reads it (every
      // 15 seconds for 5 minutes) and can be asked to read now. No banner: this note is the message.
      footerActions.push({
        key: "check_now",
        label: t("server.service.camouflage.card.check_now"),
        variant: "secondary",
        disabled: state.loading,
        onClick: () => void state.checkNow(),
        testId: "camouflage-check-now-button",
      });
      body = (
        <div className="py-[var(--space-2)]">
          {caption(
            state.recheckStopped
              ? t("server.service.camouflage.card.pending_stopped")
              : t("server.service.camouflage.modal.pending_line"),
          )}
        </div>
      );
      break;
    case "needs_restore":
      // The explicit way back for a change that was left unfinished; it asks first (the hook).
      footerActions.push({
        key: "retry_restore",
        label: t("server.service.camouflage.card.retry_restore"),
        variant: "primary",
        onClick: () => void state.retryRestore(),
        testId: "camouflage-restore-button",
      });
      body = <div className="flex flex-col gap-[var(--space-2)] py-[var(--space-2)]">{banner}</div>;
      break;
    case "unknown":
    case "failed_not_restored":
      // The window draws no control that could change the server while its state is unverified
      // (D-17); the one way out is to read it again, so no state needs a tab switch (R2-UI-WR-03).
      footerActions.push(retryAction);
      body = <div className="flex flex-col gap-[var(--space-2)] py-[var(--space-2)]">{banner}</div>;
      break;
  }

  return (
    <Modal
      isOpen={isOpen}
      onClose={onClose}
      size="md"
      showCloseButton
      // The same in-flight pattern as the MTProto window: the corner × stays visible but disabled,
      // and the backdrop and Escape are gated too, so the window cannot be abandoned while the
      // server is being changed (T-39-176).
      closeButtonDisabled={busy}
      closeOnBackdrop={!busy}
      closeOnEscape={!busy}
      footer={footerActions.length > 0 ? <ActionRow surface="dialog" actions={footerActions} /> : null}
      header={
        <div className="flex items-center gap-2 pr-[var(--space-7)]">
          <Globe
            className="w-5 h-5 shrink-0"
            style={{ color: "var(--color-accent-interactive)" }}
            aria-hidden="true"
          />
          <h2 className="text-title">{t("server.service.camouflage.modal.title")}</h2>
        </div>
      }
    >
      <div aria-busy={busy || undefined}>{body}</div>
    </Modal>
  );
}
