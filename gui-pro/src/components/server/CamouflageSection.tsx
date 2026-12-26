import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Globe } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { CamouflageModal } from "./CamouflageModal";
import { deriveCamouflageView, type CamouflageView } from "./camouflageView";
import { ServiceCard } from "./ServiceCard";
import type { CamouflageState } from "./useCamouflageState";

/**
 * CamouflageSection — Phase 39 (CAM-02, D-14; 39-UI-SPEC B1).
 *
 * The «Маскировка под сайт» card of the Service tab, right after the MTProto card: glyph, title,
 * status dot and one subtitle that tells the state, and a single «Настроить» button on the right,
 * like the MTProto card. The card shows the state; the window holds every action (owner rule 1,
 * 2026-11-12), so the card has no switch, no body and no button that repeats a window button
 * (owner rule 2). «Настроить» is never disabled: the window explains and acts in every state,
 * also a locked one, so the card cannot become a dead end (T-39-180).
 */

interface CamouflageSectionProps {
  state: CamouflageState;
}

// Amber means "work in progress or needs a look"; the dot pulses while the state is read and while
// the server is changing.
const INDICATOR: Record<CamouflageView, "success" | "warning" | "info" | "neutral"> = {
  loading: "neutral",
  applying: "warning",
  unknown: "neutral",
  pending: "warning",
  needs_restore: "warning",
  off: "neutral",
  unavailable: "neutral",
  on_builtin: "success",
  on_custom: "success",
  manual: "info",
  failed_restored: "warning",
  failed_not_restored: "warning",
};

const SUBTITLE_KEY: Partial<Record<CamouflageView, string>> = {
  loading: "server.service.camouflage.card.checking",
  unknown: "server.service.camouflage.card.unknown",
  pending: "server.service.camouflage.card.pending",
  needs_restore: "server.service.camouflage.card.needs_restore",
  off: "server.service.camouflage.card.off",
  unavailable: "server.service.camouflage.card.unavailable",
  on_builtin: "server.service.camouflage.card.on_builtin",
  on_custom: "server.service.camouflage.card.on_custom",
  manual: "server.service.camouflage.card.manual_line",
  failed_restored: "server.service.camouflage.card.failed_restored",
  failed_not_restored: "server.service.camouflage.card.needs_check",
};

export function CamouflageSection({ state }: CamouflageSectionProps) {
  const { t } = useTranslation();
  // The window stays mounted (the Modal animates its own exit), so only this flag changes.
  const [settingsOpen, setSettingsOpen] = useState(false);

  const { busy, operationLabel } = state;
  const view = deriveCamouflageView(state);
  // During a change the subtitle names the operation, so a running change is never invisible.
  const subtitle = view === "applying" ? (operationLabel ?? "") : t(SUBTITLE_KEY[view] ?? "");

  return (
    <>
      <ServiceCard
        data-testid="camouflage-section-card"
        aria-busy={busy || undefined}
        icon={<Globe aria-hidden="true" />}
        title={t("server.service.camouflage.card.title")}
        subtitle={subtitle}
        indicator={{
          variant: INDICATOR[view],
          // The moving dot is the sign of life while the state is read (it replaces the old bar, G-39-17).
          pulse: view === "loading" || view === "applying" || view === "pending",
          label: subtitle,
        }}
        action={
          <Button variant="secondary" size="sm" onClick={() => setSettingsOpen(true)}>
            {t("server.service.camouflage.card.configure")}
          </Button>
        }
      />
      <CamouflageModal
        isOpen={settingsOpen}
        onClose={() => {
          setSettingsOpen(false);
          // The preview and the chosen file belong to one visit of the window (UI-IN-04).
          state.clearInspection();
        }}
        state={state}
      />
    </>
  );
}
