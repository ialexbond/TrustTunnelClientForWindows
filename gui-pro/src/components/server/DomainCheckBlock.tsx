import { useTranslation } from "react-i18next";
import { Button } from "../../shared/ui/Button";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { Radio } from "../../shared/ui/Radio";
import { Skeleton } from "../../shared/ui/Skeleton";
import { StatusIndicator } from "../../shared/ui/StatusIndicator";

/**
 * DomainCheckBlock — Phase 39 (D-05, MTP-02).
 *
 * Says whether the proxy's Fake-TLS domain works for iPhone (X25519MLKEM768).
 *  - `install`: below the port field of the install flow. Unsupported offers the recommended
 *    domain (preselected) or keeping the typed one; "could not check" never blocks the install.
 *  - `existing`: configured view of an app-installed proxy. The domain is written into every
 *    tg:// link, so the only offer is the reinstall with another domain, which the owner of the
 *    state asks to confirm first. Nothing is shown while checking or when the domain works.
 *
 * `danger` is not used: an unsupported domain is not an app error (warning / info / success).
 * Domains stay in memory and on screen only; nothing here writes them to the activity log (D-29).
 */

export type DomainCheckBlockResult = "checking" | "supported" | "unsupported" | "unknown";

export interface DomainCheckBlockProps {
  result: DomainCheckBlockResult;
  domain: string;
  suggestedDomain: string;
  choice: "suggested" | "keep";
  onChoiceChange: (choice: "suggested" | "keep") => void;
  onRetry: () => void;
  mode: "install" | "existing";
  /** Existing mode: opens the confirm of the clean reinstall with the suggested domain. */
  onChangeDomain?: () => void;
  /** Existing mode: the reinstall is running (the button shows its loading state). */
  busy?: boolean;
  /** Another server change runs: the controls are off (the running one keeps `busy`). */
  disabled?: boolean;
}

// A long domain inside a sentence breaks where it must, normal words keep their breaks.
const SENTENCE = "text-body-sm [overflow-wrap:anywhere]";

export function DomainCheckBlock({
  result,
  domain,
  suggestedDomain,
  choice,
  onChoiceChange,
  onRetry,
  mode,
  onChangeDomain,
  busy = false,
  disabled = false,
}: DomainCheckBlockProps) {
  const { t } = useTranslation();

  if (mode === "existing") {
    if (result === "checking" || result === "supported") return null;
    return (
      <div className="space-y-2" data-testid="domain-check-existing">
        <div
          className="flex items-center justify-between gap-3 py-2 border-b"
          style={{ borderColor: "var(--color-border)" }}
        >
          <span className="text-body-sm" style={{ color: "var(--color-text-secondary)" }}>
            {t("server.service.mtproto.domain.existing.row")}
          </span>
          <span
            className="text-mono-sm break-all text-right"
            style={{ color: "var(--color-text-primary)" }}
            data-testid="domain-check-domain"
          >
            {domain}
          </span>
        </div>
        {result === "unsupported" ? (
          <>
            <ErrorBanner
              variant="warning"
              message={t("server.service.mtproto.domain.existing.unsupported", { domain })}
              data-testid="domain-check-warning"
            />
            <Button
              variant="secondary"
              size="sm"
              loading={busy}
              disabled={disabled}
              onClick={onChangeDomain}
            >
              {t("server.service.mtproto.domain.change.button")}
            </Button>
          </>
        ) : (
          <>
            <ErrorBanner
              variant="info"
              message={t("server.service.mtproto.domain.existing.unknown")}
              data-testid="domain-check-info"
            />
            <Button variant="ghost" size="sm" onClick={onRetry}>
              {t("server.service.mtproto.domain.retry")}
            </Button>
          </>
        )}
      </div>
    );
  }

  if (result === "checking") {
    return (
      <div
        className="space-y-1"
        aria-busy="true"
        aria-live="polite"
        data-testid="domain-check-checking"
      >
        <Skeleton variant="line" width="60%" height={14} data-testid="domain-check-skeleton" />
        <p className="text-caption" style={{ color: "var(--color-text-muted)" }}>
          {t("server.service.mtproto.domain.checking")}
        </p>
      </div>
    );
  }

  if (result === "supported") {
    return (
      <div className="flex items-start gap-2" data-testid="domain-check-supported">
        <StatusIndicator
          status="success"
          size="sm"
          label={t("server.service.mtproto.domain.supported", { domain })}
          className="mt-1.5 shrink-0"
        />
        <p className={SENTENCE} style={{ color: "var(--color-text-secondary)" }}>
          {t("server.service.mtproto.domain.supported", { domain })}
        </p>
      </div>
    );
  }

  if (result === "unknown") {
    return (
      <div className="space-y-2" data-testid="domain-check-unknown">
        <ErrorBanner variant="info" message={t("server.service.mtproto.domain.unknown_install")} />
        <Button variant="ghost" size="sm" onClick={onRetry}>
          {t("server.service.mtproto.domain.retry")}
        </Button>
      </div>
    );
  }

  return (
    <div className="space-y-2" data-testid="domain-check-unsupported">
      <ErrorBanner
        variant="warning"
        message={t("server.service.mtproto.domain.unsupported_install", { domain })}
      />
      <div
        role="radiogroup"
        aria-label={t("server.service.mtproto.domain.choice_group")}
        className="flex flex-col gap-2"
      >
        <label className="flex items-start gap-2 cursor-pointer">
          <Radio
            name="mtproto-domain-choice"
            className="mt-0.5"
            checked={choice === "suggested"}
            disabled={disabled}
            onChange={() => onChoiceChange("suggested")}
          />
          <span className={SENTENCE} style={{ color: "var(--color-text-primary)" }}>
            {t("server.service.mtproto.domain.choice_suggested", { suggested: suggestedDomain })}
          </span>
        </label>
        <label className="flex items-start gap-2 cursor-pointer">
          <Radio
            name="mtproto-domain-choice"
            className="mt-0.5"
            checked={choice === "keep"}
            disabled={disabled}
            onChange={() => onChoiceChange("keep")}
          />
          <span className={SENTENCE} style={{ color: "var(--color-text-primary)" }}>
            {t("server.service.mtproto.domain.choice_keep", { domain })}
          </span>
        </label>
      </div>
    </div>
  );
}
