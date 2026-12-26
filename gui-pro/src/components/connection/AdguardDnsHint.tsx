import { useTranslation } from "react-i18next";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { hideAdguardHint, useDnsFlags } from "../../shared/hooks/useDnsFlags";
import type { VpnStatus } from "../../shared/types";

export interface AdguardDnsHintProps {
  /** The hint rides a connected session only: any other status hides it and forgets it. */
  status: VpnStatus;
  className?: string;
}

/**
 * «DNS-защита AdGuard отвечает вместо VPN» (CONN-DNS-03).
 *
 * The backend raises it when the core saw none of the names it was asked for in the first minute
 * and AdGuard runs, and takes it back when the core sees names again. Sites work meanwhile, so this
 * is advice and not a warning, and closing it on one panel closes it everywhere for good. The
 * payload is only a flag (D-29).
 */
export function AdguardDnsHint({ status, className }: AdguardDnsHintProps) {
  const { t } = useTranslation();
  const { adguardAnswers } = useDnsFlags(status);

  if (!adguardAnswers) return null;
  return (
    <ErrorBanner
      variant="info"
      message={t("adguard_dns_hint.message")}
      onDismiss={hideAdguardHint}
      className={className}
    />
  );
}
