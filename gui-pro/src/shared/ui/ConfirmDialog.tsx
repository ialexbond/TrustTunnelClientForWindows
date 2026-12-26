import { useRef } from "react";
import { useTranslation } from "react-i18next";
import { Modal } from "./Modal";
import { ActionRow } from "./ActionRow";

interface ConfirmDialogProps {
  isOpen?: boolean;
  /** @deprecated Use isOpen */
  open?: boolean;
  title: string;
  message: string;
  confirmText?: string;
  confirmLabel?: string;
  /**
   * SSH host-key question only (owner exemption, 2026-11-12): «Отклонить» is a security answer,
   * not a cancel; every other confirmation shows «Отмена». A source test in ConfirmDialog.test.tsx
   * fails if any other file passes it.
   */
  cancelLabel?: string;
  variant?: "danger" | "warning";
  onConfirm: () => void;
  onCancel: () => void;
  loading?: boolean;
  /**
   * Phase 14 (FAB-05): disable the confirm button WITHOUT the loading spinner. Used when the
   * confirmed action becomes unsafe while the dialog is open (e.g. a config-switch started, so a
   * delete would race the swap). Cancel stays enabled so the user can still dismiss the dialog.
   */
  confirmDisabled?: boolean;
  /** Modal size (default: "md"). Use "sm" for very short confirmations. */
  size?: "sm" | "md" | "lg";
  /**
   * Optional third answer between cancel and confirm (for example «Позже»). Cancel, Escape, a
   * backdrop click and the close cross still mean «do nothing», so a dialog with three answers
   * never turns a dismissal into a choice the user did not make.
   */
  secondaryLabel?: string;
  onSecondary?: () => void;
}

export function ConfirmDialog({
  isOpen,
  open,
  title,
  message,
  confirmText,
  confirmLabel,
  cancelLabel,
  variant = "danger",
  onConfirm,
  onCancel,
  loading,
  confirmDisabled,
  size = "md",
  secondaryLabel,
  onSecondary,
}: ConfirmDialogProps) {
  const { t } = useTranslation();
  const isVisible = isOpen ?? open ?? false;
  const resolvedConfirmText = confirmLabel ?? confirmText ?? t("confirmDialog.confirm");
  const resolvedCancelText = cancelLabel ?? t("buttons.cancel");
  // The cross sits first in the tab order, but the safe answer should hold the first focus.
  const declineRef = useRef<HTMLButtonElement>(null);

  return (
    <Modal
      isOpen={isVisible}
      onClose={loading ? undefined : onCancel}
      closeOnBackdrop={!loading}
      closeOnEscape={!loading}
      size={size}
      showCloseButton
      closeButtonDisabled={loading}
      initialFocusRef={declineRef}
    >
      {/* DELMODAL (16-12): the reset/uninstall confirm rendered its title, body AND
          buttons CENTERED, which read as off-pattern vs the app's other confirms.
          Use the standard modal layout: title + body LEFT-aligned, action buttons
          in a RIGHT-aligned footer row (Отмена secondary + danger action on the
          right). Same copy/behavior, just the alignment. */}
      <div className="space-y-[var(--space-4)]">
        <h3
          className="text-base font-semibold text-left"
          style={{
            color:
              variant === "danger"
                ? "var(--color-danger-fg)"
                : "var(--color-warning-title)",
          }}
        >
          {title}
        </h3>
        <p
          className="text-sm text-left leading-relaxed text-[var(--color-text-secondary)] whitespace-pre-line"
        >
          {message}
        </p>
        {/* UI-19: the buttons keep their labels whole; when they do not fit one row they stack full
            width with the primary on top (ActionRow surface dialog). */}
        <ActionRow
          surface="dialog"
          actions={[
            {
              key: "cancel",
              label: resolvedCancelText,
              variant: "ghost",
              onClick: onCancel,
              disabled: loading,
              buttonRef: declineRef,
            },
            ...(secondaryLabel && onSecondary
              ? [
                  {
                    key: "secondary",
                    label: secondaryLabel,
                    variant: "secondary" as const,
                    onClick: onSecondary,
                    disabled: loading,
                  },
                ]
              : []),
            {
              key: "confirm",
              label: resolvedConfirmText,
              variant: variant === "danger" ? "danger" : "primary",
              onClick: onConfirm,
              loading,
              disabled: loading || confirmDisabled,
            },
          ]}
        />
      </div>
    </Modal>
  );
}
