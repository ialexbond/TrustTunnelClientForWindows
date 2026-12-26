import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Check, CircleAlert, Copy } from "lucide-react";
import { copyText } from "../utils/copyText";
import { Button } from "./Button";
import { IconButton } from "./IconButton";

/** How long the inline copy result («скопировано» / «не удалось») stays in the item. */
const COPY_FEEDBACK_MS = 3000;

export interface CopyDetailsButtonProps {
  detail: string;
  /**
   * `button` (default): a text button with the result written beside it, for banners with room
   * under the message. `icon`: a copy icon whose glyph and title show the result, for the
   * one-row snackbar, where the text button overflowed onto the close button (owner UAT,
   * build sibzw8).
   */
  variant?: "button" | "icon";
}

/**
 * «Скопировать подробности»: puts the redacted raw error text on the clipboard and says
 * whether that worked, inside the same item (a rejected clipboard write must not look like
 * success, and must not raise a second snackbar).
 */
export function CopyDetailsButton({ detail, variant = "button" }: CopyDetailsButtonProps) {
  const { t } = useTranslation();
  const [result, setResult] = useState<"copied" | "failed" | null>(null);
  const resetRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  // The clipboard promise can settle after the item is gone (the snackbar or banner closed
  // while the write was pending); a late result must not set state or arm a new timer.
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (resetRef.current) clearTimeout(resetRef.current);
    };
  }, []);

  const show = (next: "copied" | "failed") => {
    if (!mountedRef.current) return;
    setResult(next);
    if (resetRef.current) clearTimeout(resetRef.current);
    resetRef.current = setTimeout(() => setResult(null), COPY_FEEDBACK_MS);
  };

  const copy = () => {
    void copyText(detail).then((copied) => show(copied ? "copied" : "failed"));
  };

  const resultText =
    result === "copied"
      ? t("errors.details_copied")
      : result === "failed"
        ? t("errors.copy_details_failed")
        : "";

  if (variant === "icon") {
    return (
      <>
        <IconButton
          aria-label={t("errors.copy_details")}
          title={resultText || t("errors.copy_details")}
          className="shrink-0"
          onClick={copy}
          icon={
            result === "copied" ? (
              <Check className="w-4 h-4" style={{ color: "var(--color-status-connected)" }} />
            ) : result === "failed" ? (
              <CircleAlert className="w-4 h-4" style={{ color: "var(--color-status-error)" }} />
            ) : (
              <Copy className="w-4 h-4" />
            )
          }
        />
        {/* Always mounted, so screen readers announce the result; the icon shows it on screen. */}
        <span role="status" aria-live="polite" className="sr-only">
          {resultText}
        </span>
      </>
    );
  }

  return (
    <>
      <Button variant="ghost" size="sm" onClick={copy}>
        {t("errors.copy_details")}
      </Button>
      {/* Always mounted: a live region is only announced when its content changes, so a
          region created together with its text would stay silent for screen readers. */}
      <span role="status" aria-live="polite" className="shrink-0 text-xs">
        {resultText}
      </span>
    </>
  );
}
