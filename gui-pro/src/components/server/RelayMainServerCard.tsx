import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Eye, EyeOff, Server } from "lucide-react";
import { IconButton } from "../../shared/ui/IconButton";
import { MaskedAddress } from "./MaskedAddress";
import { OverviewCard } from "./OverviewCard";
import { OverviewCardTitle } from "./OverviewCardTitle";
import type { RelaySelf } from "./useServerState";

/** On a relay: the server it passes the connections on to, and by which address it answers now. */
export function RelayMainServerCard({ relay }: { relay: RelaySelf }) {
  const { t } = useTranslation();
  const [revealed, setRevealed] = useState(false);

  return (
    <OverviewCard style={{ flex: "1 1 320px" }} data-testid="relay-main-server-card">
      <OverviewCardTitle
        icon={<Server className="w-5 h-5" />}
        text={t("server.overview.cards.mainServer")}
        action={
          <IconButton
            icon={revealed ? <Eye className="w-4 h-4" /> : <EyeOff className="w-4 h-4" />}
            aria-label={t(revealed ? "server.overview.relay.hide" : "server.overview.relay.show")}
            onClick={() => setRevealed((shown) => !shown)}
          />
        }
      />
      <div className="space-y-2">
        {relay.targets.map(({ address, answers }) => (
          <div key={address} className="flex items-start justify-between gap-3 text-sm">
            <span className="min-w-0" style={{ color: "var(--color-text-primary)" }}>
              <MaskedAddress value={address} revealed={revealed} wrap />
            </span>
            <span
              className="shrink-0"
              style={{ color: answers ? "var(--color-success-fg)" : "var(--color-danger-fg)" }}
            >
              {t(answers ? "server.overview.relay.answers" : "server.overview.relay.silent")}
            </span>
          </div>
        ))}
        <p className="text-xs" style={{ color: "var(--color-text-muted)" }}>
          {t(relay.active ? "server.overview.relay.hint" : "server.overview.relay.hint_stopped")}
        </p>
      </div>
    </OverviewCard>
  );
}
