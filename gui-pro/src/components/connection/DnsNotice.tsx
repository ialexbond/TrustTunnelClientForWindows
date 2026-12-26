import { useTranslation } from "react-i18next";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { hideDnsNotice, useDnsFlags } from "../../shared/hooks/useDnsFlags";
import type { VpnStatus } from "../../shared/types";

export interface DnsNoticeProps {
  /** The notice rides a connected session only: any other status hides it and forgets it. */
  status: VpnStatus;
  className?: string;
}

/**
 * «DNS не отвечает: сайты могут не открываться» (38-25, G-38-12).
 *
 * The connect gate raises it when the tunnel passed its traffic probe but no name lookup was
 * answered before the readiness budget ended. The app still shows «Подключено»; the notice stays
 * until the backend watcher gets an answer and sends the all-clear, or until the user closes it,
 * which closes it on every panel. When AdGuard runs, the words also say what to switch off
 * (CONN-DNS-03): only "if it is on", because the app cannot see AdGuard's settings. When the whole
 * budget passed without any answer through the VPN, the same notice says that instead. The payload
 * is only flags: no host, address or DNS server ever reaches the screen or a log (D-29).
 */
export function DnsNotice({ status, className }: DnsNoticeProps) {
  const { t } = useTranslation();
  const { silent, adguardRuns, noAnswer } = useDnsFlags(status);

  if (!silent && !noAnswer) return null;
  const message = noAnswer
    ? "dns_notice.message_no_answer"
    : adguardRuns
      ? "dns_notice.message_adguard"
      : "dns_notice.message";
  return (
    <ErrorBanner
      variant="warning"
      message={t(message)}
      onDismiss={hideDnsNotice}
      className={className}
    />
  );
}
