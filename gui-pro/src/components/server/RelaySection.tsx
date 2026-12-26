import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Waypoints } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { RelayModal } from "./RelayModal";
import { deriveRelayView, type RelayView } from "./relayView";
import { ServiceCard } from "./ServiceCard";
import type { RelayOperation, RelayState } from "./useRelayState";

/**
 * RelaySection — Phase 42 (RELAY-02, D-06).
 *
 * The «Релей» card of the Service tab, after the camouflage card and in the same layout: glyph,
 * title, status dot, one line with the state and one «Настроить». Every action lives in the window.
 */

interface RelaySectionProps {
  state: RelayState;
}

const INDICATOR: Record<RelayView, "success" | "warning" | "danger" | "neutral"> = {
  loading: "neutral",
  applying: "warning",
  unread: "neutral",
  off: "neutral",
  on: "success",
  unfinished: "warning",
  unavailable: "neutral",
  relay_silent: "danger",
  main_silent: "danger",
  bad_certificate: "danger",
  foreign_certificate: "danger",
  no_tunnel: "danger",
  unknown: "neutral",
};

const SUBTITLE_KEY: Record<Exclude<RelayView, "applying">, string> = {
  loading: "server.service.relay.card.checking",
  unread: "server.service.relay.card.unread",
  off: "server.service.relay.card.off",
  on: "server.service.relay.card.on",
  unfinished: "server.service.relay.card.unfinished",
  unavailable: "server.service.relay.card.unavailable",
  relay_silent: "server.service.relay.card.relay_silent",
  main_silent: "server.service.relay.card.main_silent",
  bad_certificate: "server.service.relay.card.bad_certificate",
  foreign_certificate: "server.service.relay.card.foreign_certificate",
  no_tunnel: "server.service.relay.card.no_tunnel",
  unknown: "server.service.relay.card.unknown",
};

const OPERATION_KEY: Record<RelayOperation, string> = {
  setup: "server.service.relay.card.setting_up",
  repair: "server.service.relay.card.repairing",
  remove: "server.service.relay.card.removing",
};

export function RelaySection({ state }: RelaySectionProps) {
  const { t } = useTranslation();
  // The window stays mounted (the Modal animates its own exit), so only this flag changes.
  const [open, setOpen] = useState(false);
  const { operation, status, busy } = state;
  const view = deriveRelayView(state);
  const subtitle =
    view === "applying"
      ? t(OPERATION_KEY[operation ?? "setup"])
      : t(SUBTITLE_KEY[view], { domain: status?.domain ?? "" });

  return (
    <>
      <ServiceCard
        data-testid="relay-section-card"
        aria-busy={busy || undefined}
        icon={<Waypoints aria-hidden="true" />}
        title={t("server.service.relay.title")}
        subtitle={subtitle}
        indicator={{
          variant: INDICATOR[view],
          pulse: view === "loading" || view === "applying",
          label: subtitle,
        }}
        action={
          <Button variant="secondary" size="sm" onClick={() => setOpen(true)}>
            {t("server.service.relay.configure")}
          </Button>
        }
      />
      <RelayModal
        isOpen={open}
        onClose={() => {
          setOpen(false);
          state.clearFailure();
        }}
        state={state}
      />
    </>
  );
}
