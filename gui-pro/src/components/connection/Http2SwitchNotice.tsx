import { useTranslation } from "react-i18next";
import { Info, X } from "lucide-react";
import { IconButton } from "../../shared/ui/IconButton";
import { errorBannerVariants } from "../../shared/ui/ErrorBanner";
import { cn } from "../../shared/lib/cn";
import type { Http2Reason } from "../../shared/hooks/useSessionOverrides";

export interface Http2SwitchNoticeProps {
  /** Why the live session runs HTTP/2; the notice is not drawn for "none". */
  reason: Http2Reason;
  onDismiss: () => void;
  className?: string;
}

/**
 * A calm note that the session runs HTTP/2 instead of the profile's HTTP/3 (owner UAT 2026-10-28):
 * a fact, not an error, so the info tone and no action. The lead card's name line already says
 * «· HTTP/2»; this explains why, once, until the user closes it.
 */
export function Http2SwitchNotice({ reason, onDismiss, className }: Http2SwitchNoticeProps) {
  const { t } = useTranslation();
  // Both in-session switches (the app's HTTP/2 step and the core's own recovery) read the same.
  if (reason === "none") return null;

  return (
    <div
      role="status"
      aria-live="polite"
      data-testid="http2-switch-notice"
      className={cn(errorBannerVariants({ variant: "info" }), className)}
    >
      <Info className="w-4 h-4 shrink-0" aria-hidden="true" />
      {/* Only the icon keeps the info blue: blue body text read as cheap (owner UAT 2026-10-28). */}
      <div className="flex-1 min-w-0 break-words">
        <p className="font-medium text-[var(--color-text-primary)]">
          {t("connection.http2_notice.switched_title")}
        </p>
        <p className="text-xs text-[var(--color-text-secondary)]">{t("connection.http2_notice.switched_body")}</p>
      </div>
      <IconButton
        onClick={onDismiss}
        className="shrink-0 -mr-1 -mt-1 h-6 w-6"
        aria-label={t("connection.http2_notice.dismiss_aria")}
        tooltip={t("connection.http2_notice.dismiss_aria")}
        icon={<X className="w-3.5 h-3.5" />}
      />
    </div>
  );
}
