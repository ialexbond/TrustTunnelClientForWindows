import { useTranslation } from "react-i18next";
import { Network } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { ServiceCard } from "./ServiceCard";
import type { Ipv6State } from "./useIpv6State";

/**
 * Ipv6Section — Phase 40 (D-23a, R-08; 40-UI-SPEC S7).
 *
 * The «Доступ по IPv6» card of the Service tab, directly after the BBR card. It exists only for a
 * server that can do both protocols: a server without usable IPv6 (or whose detection is pending
 * or failed) gets no card, no placeholder and no warning. The card has no switch-off control
 * (owner, UI-SPEC assumption 6); switching off stays with the config editor.
 *
 * The button keeps its footprint between «offer» and «applying»: the loading state adds a 16 px
 * spinner and its gap (92 px idle, 114 px loading), so a fixed minimum width (7.5rem) fits both
 * and the header row does not move (same fix as the BBR toggle, Plan 09-21).
 */

interface Ipv6SectionProps {
  state: Ipv6State;
}

export function Ipv6Section({ state }: Ipv6SectionProps) {
  const { t } = useTranslation();

  if (state.state === "hidden") return null;

  const applying = state.state === "applying";
  const subtitle = t(
    state.state === "on"
      ? "server.service.ipv6.status_on"
      : applying
        ? "server.service.ipv6.status_applying"
        : "server.service.ipv6.status_ipv4_only",
  );

  return (
    <ServiceCard
      data-testid="ipv6-card"
      aria-busy={applying || undefined}
      icon={<Network aria-hidden="true" />}
      title={t("server.service.ipv6.title")}
      subtitle={subtitle}
      indicator={{
        variant: state.state === "on" ? "success" : applying ? "warning" : "neutral",
        pulse: applying,
        label: subtitle,
      }}
      action={
        state.state === "on" ? undefined : (
          <Button
            variant="secondary"
            size="sm"
            loading={applying}
            className="min-w-[7.5rem] justify-center"
            onClick={() => void state.requestEnable()}
          >
            {t("server.service.ipv6.enable")}
          </Button>
        )
      }
    />
  );
}
