import { useId, useRef } from "react";
import { useTranslation } from "react-i18next";
import { Modal } from "./Modal";
import { ActionRow } from "./ActionRow";

export interface UnsavedChangesDialogProps {
  isOpen: boolean;
  /** "switch": before changing the active connection. "quit": before closing the app while the VPN is on. */
  variant: "switch" | "quit";
  /** A save is running: the save button shows loading, the other two are disabled, Esc and backdrop do nothing. */
  saving?: boolean;
  onSave: () => void;
  onDiscard: () => void;
  onCancel: () => void;
}

/**
 * Three-way "save changes?" question (Phase 37, D-15, D-16).
 *
 * The dialog never closes itself: the caller owns `isOpen`. After a failed save the caller keeps it
 * open with `saving` back to false, so the edits stay and the error shows through the usual
 * snackbar boundary. Esc and a backdrop click mean "Отмена" only, so a stray key can neither
 * discard nor save (T-37-11).
 */
export function UnsavedChangesDialog({
  isOpen,
  variant,
  saving = false,
  onSave,
  onDiscard,
  onCancel,
}: UnsavedChangesDialogProps) {
  const { t } = useTranslation();
  const titleId = useId();
  // The safe, expected answer is a save, so focus starts there rather than on the first button.
  const saveRef = useRef<HTMLButtonElement>(null);
  const prefix = variant === "quit" ? "unsaved.quit" : "unsaved.switch";

  return (
    <Modal
      isOpen={isOpen}
      onClose={saving ? undefined : onCancel}
      closeOnBackdrop={!saving}
      closeOnEscape={!saving}
      size="md"
      role="dialog"
      ariaLabelledby={titleId}
      initialFocusRef={saveRef}
    >
      <div className="space-y-[var(--space-4)]">
        <h3 id={titleId} className="text-base font-semibold text-left" style={{ color: "var(--color-warning-title)" }}>
          {t(`${prefix}.title`)}
        </h3>
        <p className="text-sm text-left leading-relaxed text-[var(--color-text-secondary)] whitespace-pre-line">
          {t(`${prefix}.message`)}
        </p>
        {/* UI-19: three labels that do not fit one row stack full width with the primary on top. */}
        <ActionRow
          surface="dialog"
          actions={[
            { key: "cancel", label: t("buttons.cancel"), variant: "ghost", onClick: onCancel, disabled: saving },
            {
              key: "discard",
              label: t(`${prefix}.discard`),
              variant: "secondary",
              onClick: onDiscard,
              disabled: saving,
            },
            {
              key: "save",
              label: variant === "quit" ? t("unsaved.quit.save") : t("buttons.save"),
              variant: "primary",
              onClick: onSave,
              loading: saving,
              buttonRef: saveRef,
            },
          ]}
        />
      </div>
    </Modal>
  );
}
