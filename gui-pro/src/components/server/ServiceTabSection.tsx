/**
 * ServiceTabSection — Phase 19 Plan 19-04 rename (formerly UtilitiesTabSection).
 *
 * 5-block layout (per CONTROL-PANEL-SPEC.md §4.6 + UI-SPEC §Mount Location):
 *   1. BBR Toggle Card             (D-4.2 — plain Card, no Modal)
 *   1b. IPv6 access card           (Phase 40, D-23a — only for a server with usable IPv6)
 *   2. MTProto Card+Modal          (Plan 17-04 — Card preview + MtProtoModal trigger)
 *   2b. Camouflage Card+Modal      (Phase 39, D-14)
 *   2c. Relay Card+Modal           (Phase 42, D-06)
 *   3. Benchmark Card+Modal        (Plan 17-03 — Card preview + BenchmarkModal trigger)
 *   4. ProtocolUpdateSection Card  (Phase 19 Plan 19-03 — dropdown + Install + Refresh)
 *   5. Logs Card+Modal             (Plan 17-05 — Card preview + LogsViewerModal trigger)
 *   6. Danger Zone Accordion       (D-4.3 — closed by default, DangerZoneSection inside)
 *
 * Service Controls Card REMOVED (B6/SSOT): Restart lives in OverviewSection «Сервер»
 * card per CONTROL-PANEL-SPEC.md §4.1 (Phase 17 D-3.1). W5 test-id anti-presence:
 * data-testid="overview-restart-service-button" MUST NOT appear here.
 *
 * Phase 19 rename:
 *   - File `UtilitiesTabSection.tsx` → `ServiceTabSection.tsx` (via `git mv`,
 *     preserves history per researcher §Open Decision §6).
 *   - Component export `UtilitiesTabSection` → `ServiceTabSection`.
 *   - i18n namespace `server.utilities.*` → `server.service.*` (Wave 1 Plan 19-02).
 *   - Tab id `"utilities"` → `"service"` (ServerTabId in shared/types.ts).
 *
 * Block 4 (ProtocolUpdateSection) takes the installed version and what the app can install from the
 * panel's own probe (`state.serverInfo`).
 */
import { useCallback, useEffect, useRef } from "react";
import { useTranslation } from "react-i18next";
import { AlertTriangle, Zap } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import { Toggle } from "../../shared/ui/Toggle";
import { Accordion } from "../../shared/ui/Accordion";
import { isOfficialBuild } from "../../shared/utils/serverVersion";
import type { ServerState } from "./useServerState";
import { useBbrState } from "./useBbrState";
import { proxyUnread, useMtProtoState, webKnown } from "./useMtProtoState";
import { MtProtoSection } from "./MtProtoSection";
import { useCamouflageState } from "./useCamouflageState";
import { CamouflageSection } from "./CamouflageSection";
import type { RelayState } from "./useRelayState";
import { RelaySection } from "./RelaySection";
import { hasRelay } from "./relayView";
import { useIpv6State } from "./useIpv6State";
import { Ipv6Section } from "./Ipv6Section";
import { BenchmarkSection } from "./BenchmarkSection";
import { LogsSection } from "./LogsSection";
import { DangerZoneSection } from "./DangerZoneSection";
import { ProtocolUpdateSection } from "./ProtocolUpdateSection";

interface Props {
  state: ServerState;
  /**
   * Is the Service tab the visible one? The tabs stay mounted, so `ServerTabs` says so. Sections
   * that read server state each time they are shown (the journal level, E-02) use it. Defaults to
   * shown.
   */
  active?: boolean;
  /** Phase 42 (RELAY-02): the relay in front of this server. `ServerTabs` holds it, the Users tab reads it too. */
  relay?: RelayState;
}

export function ServiceTabSection({
  state,
  active = true,
  relay,
}: Props) {
  const { t } = useTranslation();
  const { sshParams, pushSuccess } = state;

  const bbr = useBbrState(sshParams, pushSuccess);
  const { unread: bbrUnread, detect: detectBbr } = bbr;
  // Phase 40 (D-23a): the IPv6 card shows only for a server that can do both protocols.
  const ipv6 = useIpv6State(sshParams, pushSuccess);
  // Phase 39 (D-07): after an upgrade the server info reloads silently, so the Overview mark
  // (39-18) disappears without a manual refresh. WEB of the proxy may also have put the website on
  // the server (phase 47); its card is read again then.
  const reloadSiteRef = useRef<() => void>(() => {});
  const mtproto = useMtProtoState(sshParams, pushSuccess, (changed) => {
    void state.loadServerInfo(true);
    if (changed?.site) reloadSiteRef.current();
  });
  const { load: loadMtProto } = mtproto;
  const mtprotoUnread = proxyUnread(mtproto);
  // WEB stands on our build of the server program, so under an official one it cannot be on.
  const webSeen = webKnown(mtproto);
  const proxyWeb =
    webSeen === "unknown" && isOfficialBuild(state.serverInfo?.version ?? "") ? "off" : webSeen;

  // What the server did not answer is asked again when the tab is shown again, as the camouflage
  // and relay cards are.
  const unreadRef = useRef({ bbr: bbrUnread, mtproto: mtprotoUnread });
  useEffect(() => {
    unreadRef.current = { bbr: bbrUnread, mtproto: mtprotoUnread };
  }, [bbrUnread, mtprotoUnread]);
  useEffect(() => {
    if (!active) return;
    if (unreadRef.current.bbr) void detectBbr();
    if (unreadRef.current.mtproto) void loadMtProto();
  }, [active, detectBbr, loadMtProto]);

  // Phase 39 (CAM-02, D-14): the site camouflage card. `active` lets a locked card read the
  // server again when the tab is shown again.
  const reloadMtProto = useCallback(() => void loadMtProto({ silent: true }), [loadMtProto]);
  const camouflage = useCamouflageState(sshParams, pushSuccess, active, {
    proxyWeb,
    onChanged: reloadMtProto,
  });
  const { reload: reloadSite } = camouflage;
  useEffect(() => {
    reloadSiteRef.current = () => void reloadSite();
  }, [reloadSite]);

  // ─── After-update version refresh ───────────────────────────────────────
  //
  // The installed version comes from the panel's probe, so after `update_sidecar` the panel probes
  // again: otherwise Overview Card #8 and this tab keep showing the version from before.
  //
  // 0ms + 2500ms two-shot: the time `trusttunnel_endpoint` needs to restart.
  //
  // The returned promise settles with the first read: the progress window waits for it, so the
  // card never comes back with the version that was just replaced (owner, build z3nkip).
  //
  // WEB of the Telegram proxy stands on the program, so the proxy is read again too.
  const handleAppliedWithRefresh = useCallback(() => {
    const firstRead = state.loadServerInfo(true);
    window.setTimeout(() => {
      void state.loadServerInfo(true);
      reloadMtProto();
    }, 2500);
    return firstRead;
  }, [state, reloadMtProto]);

  return (
    <div aria-live="polite" className="space-y-4">
      {/* Block 1 — BBR Toggle Card (D-4.2: single boolean switch, no Modal) */}
      <Card data-testid="bbr-card">
        <div className="flex items-center justify-between gap-3">
          <div className="flex items-center gap-3 flex-1 min-w-0">
            <Zap
              className="w-5 h-5 shrink-0"
              style={{ color: "var(--color-accent-interactive)" }}
              aria-hidden="true"
            />
            <div className="flex-1 min-w-0">
              <h3 className="text-subtitle">{t("server.service.bbr.label")}</h3>
              <p className="text-caption" style={{ color: "var(--color-text-muted)" }}>
                {bbr.loading
                  ? t("server.service.bbr.detecting")
                  : bbrUnread
                    ? t("server.service.bbr.unread")
                    : t("server.service.bbr.description")}
              </p>
            </div>
          </div>
          {/* B-2.5/A-1 (Plan 09-21): single shared Toggle with `loading` — the
              spinner lives INSIDE the thumb, so the switch keeps its position
              across the loading transition (no unmount). The former
              Loader2/Toggle swap removed the switch and dropped a differently
              sized/positioned spinner in its place → a visible flicker/jump on
              every toggle. While loading the Toggle is non-interactive and
              reports aria-busy.
              A switch whose state is not known cannot be switched, so «Повторить» stands in its
              place until the server has answered. */}
          {bbrUnread ? (
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void detectBbr()}
              loading={bbr.loading}
              data-testid="bbr-retry-button"
            >
              {t("server.service.bbr.retry")}
            </Button>
          ) : (
            <Toggle
              checked={bbr.enabled}
              loading={bbr.loading}
              onChange={() => void bbr.toggle()}
              aria-label={t("server.service.bbr.label")}
            />
          )}
        </div>
      </Card>

      {/* Block 1b — IPv6 access card (Phase 40, D-23a): hidden unless the server can do IPv6 */}
      <Ipv6Section state={ipv6} />

      {/* Block 2 — MTProto Card+Modal (Plan 17-04, D-4.1) */}
      <MtProtoSection state={mtproto} sshParams={sshParams} />

      {/* Block 2b — Site camouflage card (Phase 39, D-14): directly after MTProto */}
      <CamouflageSection state={camouflage} />

      {/* Block 2c — Relay card (Phase 42, D-06): after the camouflage card */}
      {relay && <RelaySection state={relay} />}

      {/* Block 3 — Benchmark Card+Modal (Plan 17-03) */}
      <BenchmarkSection sshParams={sshParams} />

      {/* Block 4 — ProtocolUpdateSection (Phase 19 Plan 19-03 + 19-04 wire-up).
          Mounted between Benchmark and Logs per UI-SPEC §Mount Location. */}
      <ProtocolUpdateSection
        sshParams={sshParams}
        currentVersion={state.serverInfo?.version || "unknown"}
        shippedVersions={state.serverInfo?.shippedVersions}
        proxyWeb={proxyWeb}
        onSidecarUpdateApplied={handleAppliedWithRefresh}
      />

      {/* Block 5 — Logs Card+Modal (Plan 17-05, D-2.4) */}
      <LogsSection state={state} active={active} />

      {/* Block 6 — Danger Zone Accordion (D-4.3: closed by default) */}
      <Accordion
        defaultOpen={[]}
        items={[
          {
            id: "danger-zone",
            title: (
              <span
                className="flex items-center gap-2 text-sm font-semibold"
                style={{ color: "var(--color-danger-fg)" }}
              >
                <AlertTriangle className="w-3.5 h-3.5" />
                {t("server.danger.title")}
              </span>
            ),
            content: <DangerZoneSection state={state} hasRelay={hasRelay(relay?.status)} />,
          },
        ]}
      />
    </div>
  );
}
