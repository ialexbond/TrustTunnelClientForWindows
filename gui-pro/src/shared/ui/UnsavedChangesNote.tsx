import { CircleAlert } from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../lib/cn";

export type UnsavedNoteMode = "pending" | "invalid" | "locked";

interface UnsavedChangesNoteProps {
  /** pending: dot + unsaved text. invalid: alert icon + fix-the-error text. locked: pending text + wait hint. */
  mode: UnsavedNoteMode;
  /** Flex basis chosen by the host (basis-56 in the bar, basis-48 in footers); decides where the note wraps. */
  basis?: string;
  /** Id of the locked hint line, so the host can point aria-describedby at it. */
  hintId?: string;
}

/**
 * The marker and text shared by the unsaved-changes bar and every pinned modal footer. The marker is
 * a warning-coloured dot, never the accent colour (accent already means "update available").
 * The text wraps and is never truncated.
 */
export function UnsavedChangesNote({ mode, basis = "basis-48", hintId }: UnsavedChangesNoteProps) {
  const { t } = useTranslation();
  const invalid = mode === "invalid";
  return (
    <div className={cn("flex min-w-0 flex-1 flex-col", basis)}>
      <div className="flex items-center gap-[var(--space-1)]">
        {invalid ? (
          <CircleAlert size={16} aria-hidden="true" className="shrink-0 text-[var(--color-danger-fg)]" />
        ) : (
          <span
            data-testid="unsaved-note-dot"
            aria-hidden="true"
            className="h-2 w-2 shrink-0 rounded-full bg-[var(--color-warning-marker)]"
          />
        )}
        <span
          className={cn(
            "text-sm font-medium",
            invalid ? "text-[var(--color-danger-fg)]" : "text-[var(--color-text-primary)]",
          )}
        >
          {invalid ? t("unsaved.invalid") : t("unsaved.note")}
        </span>
      </div>
      {mode === "locked" && (
        <span id={hintId} className="text-xs font-medium text-[var(--color-text-secondary)]">
          {t("unsaved.first_connect_hint")}
        </span>
      )}
    </div>
  );
}
