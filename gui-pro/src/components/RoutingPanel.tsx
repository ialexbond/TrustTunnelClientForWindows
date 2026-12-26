import { useState, useEffect, useRef } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import {
  Loader2, GitBranch,
  Zap, Shield, Route,
} from "lucide-react";
import type { VpnStatus } from "../shared/types";
import { Card } from "../shared/ui/Card";
import { PanelHeader } from "../shared/ui/PanelHeader";
import { Button } from "../shared/ui/Button";
import { useConfirm } from "../shared/ui/useConfirm";
import { useErrorReporter } from "../shared/ui/SnackBarContext";
import StatusPanel from "./StatusPanel";
import { useRoutingState } from "./routing/useRoutingState";
import type { RouteAction } from "./routing/useRoutingState";
import { GeoDataStatusCard } from "./routing/GeoDataStatus";
import { PresetGrid } from "./routing/PresetGrid";
import { RoutingBlockCard } from "./routing/RoutingBlockCard";
import type { RoutingBlockCardHandle } from "./routing/RoutingBlockCard";
import { ProcessFilterSection } from "./routing/ProcessFilterSection";
import { ExportImportButtons } from "./routing/ExportImportButtons";
import { RoutingRulesUnreadable } from "./routing/RoutingRulesUnreadable";

interface RoutingPanelProps {
  configPath: string;
  status: VpnStatus;
  connectedSince: Date | null;
  vpnError: string | null;
  onConnect: () => void;
  onDisconnect: () => void;
  onReconnect: () => Promise<void>;
  vpnMode?: string;
  onVpnModeChange?: (mode: string) => void;
  // F4 (BUG-A2 fix-all-paths): the Routing tab renders its OWN StatusPanel, so it must thread
  // the SAME switching/connectPending props App gives the shell StatusPanel — otherwise the Routing
  // status strip shows a DEAD live «Отмена» during a switch's `connecting` leg (handler inert) and can
  // render two buttons during the switch's transient `disconnected` window (F3). App owns both.
  isSwitching?: boolean;
  connectPending?: boolean;
  /** D-06: «Ввести пароль» under this tab's error banner — App opens the editor on the password field. */
  onEnterPassword?: (path: string) => void;
  /** D-06: changes after the active profile was saved, so this strip asks about the password again. */
  passwordCheckKey?: number;
  /** This tab's error banner offers HTTP/3, as the shell strip does. */
  offersHttp3?: boolean;
  onTryHttp3?: (path: string) => void;
}

function RoutingPanel({ configPath, status, connectedSince, vpnError, onConnect, onDisconnect, onReconnect, vpnMode = "general", onVpnModeChange, isSwitching = false, connectPending = false, onEnterPassword, passwordCheckKey, offersHttp3, onTryHttp3 }: RoutingPanelProps) {
  const { t } = useTranslation();
  const state = useRoutingState({ configPath, status, vpnMode, onReconnect, onVpnModeChange });
  const confirm = useConfirm();
  const reportError = useErrorReporter();
  const directRevealRef = useRef<RoutingBlockCardHandle>(null);
  const proxyRevealRef = useRef<RoutingBlockCardHandle>(null);

  // Both typed rules and presets share this user-add path. Passive loading and
  // unrelated list changes never request a scroll.
  const handleAddEntry = (action: RouteAction, value: string) => {
    const previousIds = new Set(state.rules[action].map((entry) => entry.id));
    const result = state.addEntry(action, value);
    if (result === null) {
      const pending = action === "direct" ? directRevealRef : proxyRevealRef;
      pending.current?.revealAddedEntry(previousIds);
    }
    return result;
  };

  // D-02 (30.1 blocker 2): the reset destroys every rule the user ever typed, so it asks first.
  // The confirmation lives HERE rather than inside the hook because the dialog is a UI concern and
  // because a hook that demanded a dialog provider would be untestable without one.
  //
  // «Сбросить», never «Повторить»: re-reading a file that will not parse changes nothing, which is
  // the same reasoning `ConfigEditView` records for a corrupt config (it offers «Закрыть» and
  // deliberately no retry).
  const handleResetRules = async () => {
    const ok = await confirm({
      title: t("routing.unreadable.confirm_title"),
      message: t("routing.unreadable.confirm_body"),
      variant: "danger",
      confirmText: t("routing.unreadable.confirm_cta"),
    });
    if (ok) await state.resetRules();
  };

  // VPN mode change handler — writes to TOML config, marks dirty, notifies parent
  const handleVpnModeChange = async (mode: string) => {
    if (!configPath) return;
    try {
      await invoke("update_vpn_mode", { configPath, mode });
      onVpnModeChange?.(mode);
    } catch (e) {
      // The switch stays where it was; without a word that looked like a click that did nothing.
      reportError(e, "errors.action.save_settings");
    }
  };

  // Uptime ticker
  const [, setTick] = useState(0);
  const isConnected = status === "connected";
  useEffect(() => {
    if (!isConnected || !connectedSince) return;
    const iv = setInterval(() => setTick((n) => n + 1), 1000);
    return () => clearInterval(iv);
  }, [isConnected, connectedSince]);

  if (!configPath) {
    return (
      <div
        className="flex-1 flex flex-col items-center justify-center gap-2"
        style={{ color: "var(--color-text-muted)" }}
      >
        <GitBranch className="w-8 h-8" />
        <p className="text-xs">{t("routing.no_config_selected")}</p>
        <p className="text-xs">{t("routing.configure_in_settings")}</p>
      </div>
    );
  }

  if (state.loading) {
    return (
      <div className="flex-1 flex items-center justify-center">
        <Loader2
          className="w-6 h-6 animate-spin"
          style={{ color: "var(--color-accent-fg)" }}
        />
      </div>
    );
  }

  // D-02 (30.1 milestone review, blocker 2) — BROKEN IS NOT EMPTY. Falling through to the ordinary
  // body here rendered zero entries in every block, which is exactly what a user with no rules
  // sees. See `RoutingRulesUnreadable` for the full reasoning and the shape of the way out.
  if (state.loadFailed) {
    return <RoutingRulesUnreadable onReset={handleResetRules} />;
  }

  return (
    <div className="h-full flex flex-col overflow-hidden">
      <StatusPanel
        status={status}
        error={vpnError}
        connectedSince={connectedSince}
        onConnect={onConnect}
        onDisconnect={onDisconnect}
        // F4: thread the same switch/pending flags the shell StatusPanel gets so the Routing
        // status strip's live «Отмена» is hidden during a switch's connecting leg (handler inert) and
        // its control branches stay mutually exclusive during the switch's transient disconnected window.
        switching={isSwitching}
        connectPending={connectPending}
        // D-06: this strip shows the missing-password sentence too, so it offers the same way out.
        activeConfigPath={configPath}
        onEnterPassword={onEnterPassword}
        passwordCheckKey={passwordCheckKey}
        offersHttp3={offersHttp3}
        onTryHttp3={onTryHttp3}
      />

      {/* The floating unsaved-changes bar (UnsavedChangesHost in App) covers the bottom of this list.
          The variable is 0px whenever the bar is not mounted, so the reserve equals the old 12 px
          bottom padding and only grows while the bar is up; scroll padding keeps a focused row
          scrolled clear of it (UI-09). */}
      <div
        className="flex-1 scroll-overlay py-3 px-4 space-y-4"
        style={{
          paddingBottom: "calc(var(--unsaved-bar-height, 0px) + var(--space-3))",
          scrollPaddingBottom: "calc(var(--unsaved-bar-height, 0px) + var(--space-3))",
        }}
      >
        {/* VPN Mode selector — canon: FIRST section (Phase-20 flagship order) */}
        <Card padding="md">
          {/* Shared `PanelHeader` — same header as the «Настройки» cards, so the glyph is a tinted
              chip on the title line instead of a bare accent icon. The card had no caption of its
              own, only the per-mode help text under the buttons, which left the heading looking
              unfinished; the description says what the card governs, the help text below still says
              what the CURRENTLY selected mode does. Two levels, same split as Settings uses between
              a card description and a row description. */}
          <PanelHeader
            icon={<Route className="w-4 h-4" />}
            title={t("labels.vpn_mode")}
            description={t("routing.vpnModeDescription")}
          />
          <div className="grid grid-cols-2 gap-1.5">
            <Button
              variant={vpnMode === "general" ? "primary" : "secondary"}
              size="sm"
              icon={<Shield className="w-3.5 h-3.5" />}
              onClick={() => handleVpnModeChange("general")}
            >
              {t("vpn_modes.general")}
            </Button>
            <Button
              variant={vpnMode === "selective" ? "primary" : "secondary"}
              size="sm"
              icon={<Zap className="w-3.5 h-3.5" />}
              onClick={() => handleVpnModeChange("selective")}
            >
              {t("vpn_modes.selective")}
            </Button>
          </div>
          <p className="text-xs mt-1" style={{ color: "var(--color-text-muted)" }}>
            {vpnMode === "general" ? t("help_text.vpn_mode_general") : t("help_text.vpn_mode_selective")}
          </p>
        </Card>

        {/* GeoData Status */}
        <GeoDataStatusCard
          status={state.geodataStatus}
          downloading={state.geodataDownloading}
          // Any write in flight — including the background scheduler's — disables the card's
          // button. Without this it stayed pressable and the click came back refused.
          busy={state.geodataBusy}
          onDownload={state.downloadGeoData}
        />

        {/* Быстрые пресеты — one-click named groups (T-25 / D-01). Canon section order: sits between
            the geodata card and the routing blocks. Each tile lands its group at a smart-default block
            via addEntry; iplist backings fetch their cache on add; geosite tiles gate on
            geodata-downloaded (Pitfall #3). */}
        <PresetGrid
          rules={state.rules}
          onAdd={handleAddEntry}
          ensureGroupCache={state.ensureGroupCache}
          geodataDownloaded={state.geodataStatus.downloaded}
        />

        {/* Routing Blocks */}
        <RoutingBlockCard
          action="direct"
          vpnMode={vpnMode}
          entries={state.rules.direct}
          geodataStatus={state.geodataStatus}
          geodataCategories={state.geodataCategories}
          iplistGroups={state.iplistGroups}
          onAdd={handleAddEntry}
          ref={directRevealRef}
          onRemove={state.removeEntry}
          onMove={state.moveEntry}
          onEnsureGroupCache={state.ensureGroupCache}
        />

        <RoutingBlockCard
          action="proxy"
          vpnMode={vpnMode}
          entries={state.rules.proxy}
          geodataStatus={state.geodataStatus}
          geodataCategories={state.geodataCategories}
          iplistGroups={state.iplistGroups}
          onAdd={handleAddEntry}
          ref={proxyRevealRef}
          onRemove={state.removeEntry}
          onMove={state.moveEntry}
          onEnsureGroupCache={state.ensureGroupCache}
        />

        {/* Сюда до 2026-09-03 приходила третья карточка — «Заблокировать», спрятанная за
            экспериментальным тумблером. Блокировка сайтов по домену не работала и не могла заработать
            без правки замороженного C++-ядра или фильтрующего DNS на сервере пользователя, поэтому вся
            функция удалена (решение владельца). Карточки нет, тумблера нет, секции
            «Экспериментальные функции» нет — см. `useRoutingState.RouteAction`. */}

        {/* Фильтрация по процессам */}
        <ProcessFilterSection
          processMode={state.rules.process_mode}
          processes={state.rules.processes}
          processList={state.processList}
          processListLoading={state.processListLoading}
          processListError={state.processListError}
          onModeChange={state.setProcessMode}
          onAdd={state.addProcess}
          onRemove={state.removeProcess}
          onLoadProcesses={state.loadProcessList}
        />

        {/* Export/Import — standalone bottom strip (canon, Phase-20 flagship). The inline save button
            that used to sit beside them is gone: the floating bar (UnsavedChangesHost in App)
            replaced it (Phase 37 D-10). Export/import wire the reshaped ExportImportButtons to the
            existing FUNCTIONAL state.exportRules/importRules (real file I/O). */}
        <div className="flex justify-end gap-2">
          <ExportImportButtons
            onExport={state.exportRules}
            onImport={state.importRules}
            disabled={state.saving || state.applying}
          />
        </div>
      </div>

    </div>
  );
}

export default RoutingPanel;
