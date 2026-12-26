import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { AlertTriangle, X } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { IconButton } from "../../shared/ui/IconButton";
import { errorBannerVariants } from "../../shared/ui/ErrorBanner";
import { CopyDetailsButton } from "../../shared/ui/CopyDetailsButton";
import { cn } from "../../shared/lib/cn";
import { formatError } from "../../shared/utils/formatError";
import type { ConfigSummary } from "../../shared/hooks/useConfigList";
import {
  buildWalkReportDetail,
  distinctServerCount,
  type WalkReport,
} from "../../shared/utils/walkReport";

export interface FailoverExhaustedNoticeProps {
  report: WalkReport;
  /** The saved servers, to turn the report's ids into the names the user typed. */
  configs: ConfigSummary[];
  /** Called after the backend accepted «Повторить»; the status leaves `error` on its own. */
  onRetried?: () => void;
  onDismiss?: () => void;
  className?: string;
}

// The two refusals plan 36-12's `retry_failover_walk` can return; anything else is unexpected.
const REFUSAL_KEYS: Record<string, string> = {
  RETRY_SESSION_LIVE: "failover.retry_refused_live",
  RETRY_NOT_AVAILABLE: "failover.retry_refused_unavailable",
};

/**
 * The plate shown after a failover walk tried every server and none answered (D-15, FAIL-05):
 * how many servers were tried, «Повторить», and a copyable line per server with the reason.
 *
 * Server names live only here, on screen and in the copied text. Nothing in this component
 * writes to the activity log or the console (E-16, D-29).
 */
export function FailoverExhaustedNotice({
  report,
  configs,
  onRetried,
  onDismiss,
  className,
}: FailoverExhaustedNoticeProps) {
  const { t } = useTranslation();
  const [pending, setPending] = useState(false);
  const [refusal, setRefusal] = useState<string | null>(null);
  // State updates lag a render; the ref is what stops a fast second press from sending twice.
  const inFlightRef = useRef(false);

  const count = distinctServerCount(report);
  const detail = buildWalkReportDetail(report, configs, t);

  const retry = () => {
    if (inFlightRef.current) return;
    inFlightRef.current = true;
    setPending(true);
    setRefusal(null);
    invoke("retry_failover_walk")
      .then(() => onRetried?.())
      .catch((e: unknown) => {
        // A refusal is shown as its sentence; a code this build does not know gets the generic one.
        setRefusal(t(REFUSAL_KEYS[formatError(e)] ?? "errors.action.generic"));
      })
      .finally(() => {
        inFlightRef.current = false;
        setPending(false);
      });
  };

  return (
    <div
      role="alert"
      aria-live="assertive"
      className={cn(errorBannerVariants({ variant: "error" }), className)}
    >
      <AlertTriangle className="w-4 h-4 shrink-0" aria-hidden="true" />
      <div className="flex-1 min-w-0 flex flex-col items-start gap-2">
        <span className="w-full break-words">
          {report.steps.length === 0
            ? t("failover.exhausted_none")
            : count === 1
              ? // A Russian count of 1 would read as an ungrammatical «из 1 сервера»; the plural keys stay
                // correct for 21, 31 …
                t("failover.exhausted_title_single")
              : t("failover.exhausted_title", { count })}
        </span>
        {refusal && <span className="w-full break-words text-xs">{refusal}</span>}
        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="primary"
            size="sm"
            onClick={retry}
            loading={pending}
            aria-busy={pending}
          >
            {t("failover.retry")}
          </Button>
          {detail && <CopyDetailsButton detail={detail} />}
        </div>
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
