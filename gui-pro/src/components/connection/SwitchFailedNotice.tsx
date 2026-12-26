import { useTranslation } from "react-i18next";
import { Info, X } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { IconButton } from "../../shared/ui/IconButton";
import { errorBannerVariants } from "../../shared/ui/ErrorBanner";
import { http3MayHelp, reasonKey } from "../../shared/hooks/vpnEventHelpers";
import { cn } from "../../shared/lib/cn";

/** What the card of the restored server says about the server that did not connect. */
export interface RevertNotice {
  /** The server that did not connect; null when the list no longer holds it. */
  failedName: string | null;
  /** Its profile, for the button only: never shown (D-29). */
  failedPath: string;
  /** The server the app came back to. */
  name: string;
  /** The reason as the backend sent it: a code, or a text this build does not know. */
  reason: string | null;
}

export interface SwitchFailedNoticeProps {
  notice: RevertNotice;
  /** «Включить HTTP/3 и подключиться» for the server that did not connect. */
  onTryHttp3?: (path: string) => void;
  /** The restored session is not settled, so another switch would be refused. */
  disabled?: boolean;
  onDismiss?: () => void;
  className?: string;
}

/**
 * A switch that failed and came back to the previous server. The connection works again, so the tone
 * is calm; but the user asked for another server, so the notice says which one did not answer and
 * why, and offers HTTP/3 when only HTTP/2 failed.
 *
 * A text without a sentence of its own is left out: it can be English or name a file (D-29).
 */
export function SwitchFailedNotice({ notice, onTryHttp3, disabled, onDismiss, className }: SwitchFailedNoticeProps) {
  const { t } = useTranslation();
  const reason = notice.reason === null ? null : reasonKey(notice.reason);

  return (
    <div
      role="status"
      aria-live="polite"
      data-testid="switch-failed-notice"
      className={cn(errorBannerVariants({ variant: "info" }), className)}
    >
      <Info className="w-4 h-4 shrink-0" aria-hidden="true" />
      {/* Only the icon keeps the info blue, as in Http2SwitchNotice. */}
      <div className="flex-1 min-w-0 flex flex-col items-start gap-2">
        <div className="w-full break-words">
          <p className="font-medium text-[var(--color-text-primary)]">
            {notice.failedName === null
              ? t("connection.revert.title_unnamed")
              : t("connection.revert.title", { name: notice.failedName })}
          </p>
          {/* Right under the title: after the line about the other server «Сервер не отвечает» would
              read as if it spoke of that one. */}
          {reason && <p className="text-xs text-[var(--color-text-secondary)]">{t(reason)}</p>}
          <p className="text-xs text-[var(--color-text-secondary)]">
            {t("connection.revert.body", { name: notice.name })}
          </p>
        </div>
        {onTryHttp3 && http3MayHelp(notice.reason) && (
          <Button variant="primary" size="sm" onClick={() => onTryHttp3(notice.failedPath)} disabled={disabled}>
            {t("connection.enable_http3")}
          </Button>
        )}
      </div>
      {onDismiss && (
        <IconButton
          onClick={onDismiss}
          className="shrink-0 -mr-1 -mt-1 h-6 w-6"
          aria-label={t("buttons.close")}
          tooltip={t("buttons.close")}
          icon={<X className="w-3.5 h-3.5" />}
        />
      )}
    </div>
  );
}
