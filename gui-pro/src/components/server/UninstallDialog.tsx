import { useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { AlertTriangle, Loader2 } from "lucide-react";
import { Modal } from "../../shared/ui/Modal";
import { ActionRow } from "../../shared/ui/ActionRow";
import { Checkbox } from "../../shared/ui/Checkbox";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { usePresentError, type PresentedError } from "../../shared/utils/presentError";
import {
  useUninstallSelection,
  type UninstallSshParams,
  type UninstallSelection,
} from "./useUninstallSelection";

interface UninstallDialogProps {
  open: boolean;
  sshParams: UninstallSshParams;
  onClose: () => void;
  /** Called after a successful uninstall (clear server info + success snackbar). */
  onSuccess: () => void;
  /** Called with the presented error (sentence plus copyable detail) on failure; the dialog stays open. */
  onError: (error: PresentedError) => void;
  /** Reflect the in-flight state on the section button (DangerZone loader). */
  onLoadingChange?: (loading: boolean) => void;
  /** Phase 42: the server has a relay. Only this server knows of it, so afterwards the app cannot remove it. */
  hasRelay?: boolean;
}

// The selection fields, in render order (ufw/fail2ban/bbr/mtproto). ufw/fail2ban may carry
// the snapshot-gated «package also removed» note. There is NO user-accounts field — users
// are part of the protocol and are ALWAYS removed with it (18-UAT, owner decision).
type FieldKey = keyof UninstallSelection;

/**
 * UN-1 «Удалить протокол» component picker (Phase 18, plan 18-06).
 *
 * Replaces the plain confirm with a Modal checkbox list of exactly the extra components the
 * server has (D-01), defaulting to a full restore-to-pre-install (D-03). The protocol itself
 * (and its server-side user accounts) is always removed — shown as the fixed disabled row.
 * There is NO separate preview screen — the checkboxes plus the danger footer ARE the control
 * surface (D-08). The MTProto row is ownership-gated on the pre-install snapshot / markers
 * (D-05). Package purge stays backend-gated (D-07); its on-screen caption was removed (18-UAT).
 */
export function UninstallDialog({
  open,
  sshParams,
  onClose,
  onSuccess,
  onError,
  onLoadingChange,
  hasRelay = false,
}: UninstallDialogProps) {
  const { t } = useTranslation();
  const presentErr = usePresentError();
  const { loading: detecting, detected, incomplete, selection, setSelection } =
    useUninstallSelection(sshParams, open);
  const [submitting, setSubmitting] = useState(false);

  const setField = (key: FieldKey, value: boolean) =>
    setSelection((prev) => ({ ...prev, [key]: value }));

  const handleConfirm = async () => {
    setSubmitting(true);
    onLoadingChange?.(true);
    try {
      // Ownership-gated selection crosses IPC to the tested backend, which independently
      // re-gates the package purge + the telemt/BBR folds against the snapshot (defence
      // in depth — T-18-19). camelCase keys map to Rust UninstallSelection.
      await invoke("uninstall_server", { ...sshParams, selection });
      onSuccess();
      onClose();
    } catch (e) {
      // Surface the failure translated; keep the dialog open so the user can retry or
      // cancel. Every typed value is scrubbed by exact match before the log line and detail (D-29).
      onError(
        presentErr(e, "errors.action.uninstall_server", {
          secrets: [sshParams.password, sshParams.host, sshParams.user],
        }),
      );
    } finally {
      setSubmitting(false);
      onLoadingChange?.(false);
    }
  };

  return (
    <Modal
      isOpen={open}
      // INSTALL-LOCK: block close (backdrop + X) while the destructive op runs so it
      // can't be interrupted mid-flight (reuse ConfirmDialog loading-lock semantics).
      onClose={submitting ? undefined : onClose}
      closeOnBackdrop={!submitting}
      closeButtonDisabled={submitting}
      showCloseButton
      size="md"
      title={t("server.uninstall.title")}
      // Danger footer (Phase 37, D-18): Cancel (left) + destructive «Удалить» (right) stay in view
      // below a long checklist; same lock semantics as ConfirmDialog (loading + disabled in flight).
      footer={
        <ActionRow
          surface="dialog"
          actions={[
            {
              key: "cancel",
              label: t("buttons.cancel"),
              variant: "ghost",
              onClick: onClose,
              disabled: submitting,
            },
            {
              key: "confirm",
              label: t("server.uninstall.confirm"),
              variant: "danger",
              icon: <AlertTriangle className="w-3.5 h-3.5" />,
              loading: submitting,
              disabled: submitting || detecting,
              onClick: () => void handleConfirm(),
            },
          ]}
        />
      }
    >
      <div className="flex flex-col gap-[var(--space-4)]">
        <p className="text-xs leading-relaxed" style={{ color: "var(--color-text-muted)" }}>
          {t("server.uninstall.description")}
        </p>

        {hasRelay && <ErrorBanner variant="warning" message={t("server.uninstall.relay_first")} />}

        {incomplete && !detecting && (
          <ErrorBanner variant="warning" message={t("server.uninstall.check_incomplete")} />
        )}

        {detecting ? (
          <div className="flex items-center justify-center py-8">
            <Loader2
              className="w-5 h-5 animate-spin"
              style={{ color: "var(--color-accent-fg)" }}
              aria-hidden="true"
            />
            <span className="sr-only">{t("server.uninstall.detecting")}</span>
          </div>
        ) : (
          <div className="flex flex-col gap-[var(--space-3)]">
            {/* Protocol — always removed (D-01). Fixed, disabled checked row so the user
                sees it is part of the revert but can't uncheck it. No caption (owner: the
                grey sub-notes were removed as clutter — 18-UAT). */}
            <Checkbox
              checked
              disabled
              onChange={() => {}}
              label={t("server.uninstall.components.protocol")}
            />

            {/* Site camouflage (Phase 39, D-21) — part of the protocol, so a fixed, disabled,
                checked row like the one above. Shown only when the app manages the site; a
                hand-made site is never listed and never touched. */}
            {detected.site && (
              <Checkbox
                checked
                disabled
                onChange={() => {}}
                label={t("server.uninstall.components.site")}
              />
            )}

            {/* ufw — shown when detected. The package purge is still ownership-gated in the
                backend; the on-screen «package also removed» caption was removed (18-UAT). */}
            {detected.ufw && (
              <Checkbox
                checked={selection.ufw}
                onChange={(v) => setField("ufw", v)}
                label={t("server.uninstall.components.ufw")}
              />
            )}

            {/* fail2ban — same shape as ufw. */}
            {detected.fail2ban && (
              <Checkbox
                checked={selection.fail2ban}
                onChange={(v) => setField("fail2ban", v)}
                label={t("server.uninstall.components.fail2ban")}
              />
            )}

            {/* BBR — shown when currently on; the backend reverts only when the snapshot
                proves it was off before us. */}
            {detected.bbr && (
              <Checkbox
                checked={selection.bbr}
                onChange={(v) => setField("bbr", v)}
                label={t("server.uninstall.components.bbr")}
              />
            )}

            {/* The Telegram proxy — offered ONLY when detected AND ours (D-05). One with WEB alone
                cannot stay without the protocol, so its row is fixed (phase 47). */}
            {detected.mtproto && (
              <Checkbox
                checked={detected.web === "alone" || selection.mtproto}
                disabled={detected.web === "alone"}
                onChange={(v) => setField("mtproto", v)}
                label={t(
                  detected.web === "with_mtproto"
                    ? "server.uninstall.components.mtproto_with_web"
                    : detected.web === "unread"
                      ? "server.uninstall.components.mtproto_web_unread"
                      : "server.uninstall.components.mtproto",
                )}
              />
            )}
          </div>
        )}
      </div>
    </Modal>
  );
}
