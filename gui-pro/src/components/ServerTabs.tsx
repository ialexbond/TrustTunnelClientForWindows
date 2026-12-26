import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { useActivityLog } from "../shared/hooks/useActivityLog";
import {
  LayoutDashboard,
  Users,
  SlidersHorizontal,
  Shield,
  Wrench,
  LogOut,
} from "lucide-react";
import { cn } from "../shared/lib/cn";
import { Divider } from "../shared/ui/Divider";
import { Tooltip } from "../shared/ui/Tooltip";
import { IconButton } from "../shared/ui/IconButton";
import { ICON } from "../shared/ui/iconScale";
import { Skeleton } from "../shared/ui/Skeleton";
import { useConfirm } from "../shared/ui/useConfirm";
import type { ServerState } from "./server/useServerState";
import { OverviewSection } from "./server/OverviewSection";
import { UsersSection } from "./server/UsersSection";
import { ConfigurationTab } from "./server/ConfigurationTab";
import { SecurityTabSection } from "./server/SecurityTabSection";
import { ServiceTabSection } from "./server/ServiceTabSection";
import { useRelayState } from "./server/useRelayState";
import { relayEntry } from "./server/relayView";
import { ServerUnavailablePlate } from "./server/ServerUnavailablePlate";
import type { ServerTabId } from "../shared/types";

type TabId = ServerTabId;

/**
 * localStorage key для persist активного таба (CLAUDE.md — `tt_active_tab`).
 *
 * Регрессия: ServerPanel имеет early returns (loading / error / not-installed),
 * и когда state.loading становится true (например, после `loadServerInfo()`),
 * ServerTabs unmount'ится. После resolve state.loading=false тейк re-mount
 * терял `activeTab` в пользу default "overview".
 *
 * M-04 refresh при активации таба Users ускорил это — клик по Users
 * отправлял loadServerInfo и юзера «выкидывало» обратно на Overview.
 *
 * Persist решает сразу и регрессию, и общий UX: при reload app юзер
 * возвращается на тот же таб. Значение validируется против whitelist
 * чтобы malformed storage не сломал tabs.
 */
const ACTIVE_TAB_STORAGE_KEY = "tt_active_tab";
const VALID_TAB_IDS: readonly TabId[] = [
  "overview",
  "users",
  "configuration",
  "security",
  "service",
];
function loadActiveTab(): TabId {
  try {
    const raw = localStorage.getItem(ACTIVE_TAB_STORAGE_KEY);
    // Phase 19 migration: legacy "utilities" persisted value → "service".
    // H-08: write the canonical value back IMMEDIATELY rather than relying on a
    // future tab switch. Previously a user who landed on the migrated service tab
    // and never switched left "utilities" rotting in storage indefinitely.
    if (raw === "utilities") {
      saveActiveTab("service");
      return "service";
    }
    if (raw && (VALID_TAB_IDS as readonly string[]).includes(raw)) {
      return raw as TabId;
    }
  } catch {
    /* privacy / quota — fall back to default */
  }
  return "overview";
}
function saveActiveTab(id: TabId): void {
  try {
    localStorage.setItem(ACTIVE_TAB_STORAGE_KEY, id);
  } catch {
    /* ignore */
  }
}

interface Tab {
  id: TabId;
  labelKey: string;
  fallback: string;
  icon: React.ReactNode;
}

const tabs: Tab[] = [
  { id: "overview",       labelKey: "tabs.overview",       fallback: "Обзор",         icon: <LayoutDashboard className="w-4 h-4" /> },
  { id: "users",          labelKey: "tabs.users",          fallback: "Пользователи",  icon: <Users className="w-4 h-4" /> },
  { id: "configuration",  labelKey: "tabs.configuration",  fallback: "Конфигурация",  icon: <SlidersHorizontal className="w-4 h-4" /> },
  { id: "security",       labelKey: "tabs.security",       fallback: "Безопасность",  icon: <Shield className="w-4 h-4" /> },
  { id: "service",        labelKey: "tabs.service",        fallback: "Сервис",        icon: <Wrench className="w-4 h-4" /> },
];

/** A relay has no users, no settings and no VPN of its own: those are in the main server's panel. */
const RELAY_TAB_IDS: readonly TabId[] = ["overview", "security"];

interface ServerTabsProps {
  state: ServerState;
  /** The dot on the «Сервис» pill; it hides while the user is on that tab. */
  hasSidecarUpdate?: boolean;
  /** The arrow next to the version on Overview Card #8. */
  sidecarAvailable?: boolean;
  /**
   * One-shot: fires on Service tab first mount with sidecar update available.
   * Parent flips `tt_dismissed_update_<version>` so the bottom-tab pill dot
   * stops nagging after the user has already seen the indication.
   */
  onSidecarUpdateSeen?: () => void;
}

export function ServerTabs({
  state,
  hasSidecarUpdate = false,
  sidecarAvailable,
  onSidecarUpdateSeen,
}: ServerTabsProps) {
  const { t } = useTranslation();
  const { log: activityLog } = useActivityLog();
  const confirm = useConfirm();
  const [chosenTab, setActiveTabState] = useState<TabId>(() => loadActiveTab());
  const shownTabs = state.serverInfo?.relay ? tabs.filter(({ id }) => RELAY_TAB_IDS.includes(id)) : tabs;
  const activeTab = shownTabs.some(({ id }) => id === chosenTab) ? chosenTab : "overview";
  const setActiveTab = (id: TabId) => {
    setActiveTabState(id);
    saveActiveTab(id);
  };

  const handleDisconnect = async () => {
    activityLog("USER", "server.disconnect.initiated", "ServerTabs.LogOutIcon");

    const ok = await confirm({
      title: t("server.disconnect.confirm_title"),
      message: t("server.disconnect.confirm_message"),
      variant: "danger",
      confirmText: t("buttons.confirm"),
    });
    if (ok) {
      activityLog("USER", "server.disconnect.confirmed", "ConfirmDialog");
      state.onDisconnect();
    } else {
      activityLog("USER", "server.disconnect.cancelled", "ConfirmDialog");
    }
  };

  // E-15 (Plan 09-13) — dismiss the «Сервис» update-dot on VISIT, not on mount.
  //
  // Prime-suspect bug: ServerTabs mounts all five panels at once (cross-fade
  // pattern below), so ServiceTabSection's mount-effect fired `onSidecarUpdateSeen`
  // the instant the panel mounted — even while the user was still on Overview —
  // and the dot never got a chance to nag. The dismissal now lives here, gated on
  // the user ACTUALLY being on the «Сервис» tab (`activeTab === "service"`), which
  // is exactly the "now they can see it" moment. `hasSidecarUpdate` mirrors the
  // dot's own visibility condition, so we only dismiss when there is something to
  // dismiss. The effect is keyed on both signals, so StrictMode's double-invoke is
  // harmless (the parent's dismiss handler is idempotent — it writes the same
  // `tt_dismissed_update_<version>=true`).
  const mtprotoFixPending = state.serverInfo?.mtprotoFixAvailable === true;

  useEffect(() => {
    if (activeTab === "service" && hasSidecarUpdate) {
      onSidecarUpdateSeen?.();
    }
  }, [activeTab, hasSidecarUpdate, onSidecarUpdateSeen]);

  // Phase 42: the relay in front of this server. Two tabs need it: «Сервис» sets it up, «Пользователи»
  // offers its links (RELAY-02, RELAY-03).
  const relay = useRelayState(
    state.sshParams,
    state.serverInfo?.users ?? [],
    state.pushSuccess,
    activeTab === "service",
    state.loadServerInfo,
  );

  const relayLinks = relay.loading && relay.status === null ? "reading" : relayEntry(relay.status);

  // WAI-ARIA Tabs manual activation (Phase 12.5, D-19):
  // Arrow / Home / End move FOCUS only — activation requires Enter/Space/click.
  // This prevents accidental activation of heavy SSH tabs while navigating.
  const handleTabKeyDown = (e: React.KeyboardEvent, currentIndex: number) => {
    const lastIndex = shownTabs.length - 1;
    let nextIndex: number | null = null;
    if (e.key === "ArrowRight") nextIndex = currentIndex < lastIndex ? currentIndex + 1 : 0;
    else if (e.key === "ArrowLeft") nextIndex = currentIndex > 0 ? currentIndex - 1 : lastIndex;
    else if (e.key === "Home") nextIndex = 0;
    else if (e.key === "End") nextIndex = lastIndex;
    if (nextIndex !== null) {
      e.preventDefault();
      // Manual activation: move focus only, do NOT call setActiveTab.
      // user-navigation: an arrow key in a tab strip is the user walking the tabs himself.
      document.getElementById(`tab-${shownTabs[nextIndex].id}`)?.focus();
    }
  };

  return (
    <div className="flex-1 flex flex-col overflow-hidden">
      {/* Tab bar — separator (border-bottom) constrained to button extent (BUG-05) */}
      <div className="px-6 shrink-0">
      {/* H-07: the tablist and the disconnect action share one flex row, but the
          disconnect button sits OUTSIDE role="tablist" (WAI-ARIA 1.2 §3.24: a
          tablist must contain only role=tab children). The border-bottom + flex
          layout move to this wrapper so the visual row is unchanged. */}
      <div
        className="flex items-center gap-1"
        style={{ borderBottom: "1px solid var(--color-border)", paddingTop: "4px", paddingBottom: "4px" }}
      >
      <div
        role="tablist"
        aria-label={t("tabs.server_tabs", "Серверные вкладки")}
        className="flex flex-1 items-center gap-1"
      >
        {shownTabs.map((tab, idx) => {
          // Phase 19 — dot indicator on «Сервис» pill (UI-SPEC §Block 1 §A.2).
          // Visible when sidecar update detected AND user not currently on the
          // «Сервис» tab (D-DECISION-UI-2.1: 10% accent rule — dot disappears
          // once the user navigates here, since they already see the
          // ProtocolUpdateSection Badge inside).
          // D-07 (MTP-03): the same dot also marks a pending MTProto fix. The seen-dismissal
          // (effect above) stays tied to the sidecar cause only; the fix mark clears when the
          // fix is applied and the server info reloads.
          const showSidecarDot =
            (hasSidecarUpdate || mtprotoFixPending) && tab.id === "service" && activeTab !== "service";
          // Both causes pending: the protocol text names the update the user can act on first.
          const serviceDotLabel = hasSidecarUpdate
            ? t("server.service.tab_update_available_aria")
            : t("tabs.service_mtproto_fix_dot");
          return (
            <button
              key={tab.id}
              role="tab"
              id={`tab-${tab.id}`}
              aria-selected={activeTab === tab.id}
              aria-controls={`panel-${tab.id}`}
              tabIndex={activeTab === tab.id ? 0 : -1}
              onClick={() => {
                setActiveTab(tab.id);
                activityLog("USER", `tab.switch target="${tab.id}"`, "ServerTabs");
              }}
              onKeyDown={(e) => handleTabKeyDown(e, idx)}
              className={cn(
                "relative flex-1 flex items-center justify-center gap-1.5 py-2 text-xs font-medium transition-colors rounded-[var(--radius-md)]",
                "focus-visible:shadow-[var(--focus-ring)] outline-none",
                activeTab === tab.id
                  ? "bg-[var(--color-bg-elevated)] text-[var(--color-text-primary)] shadow-[var(--shadow-xs)]"
                  : "text-[var(--color-text-muted)] hover:text-[var(--color-text-secondary)] hover:bg-[var(--color-bg-hover)]"
              )}
            >
              {tab.icon}
              <span>{t(tab.labelKey, tab.fallback)}</span>
              {showSidecarDot && (
                <span
                  className="absolute top-2 right-2 w-2 h-2 rounded-full"
                  style={{ backgroundColor: "var(--color-accent-interactive)" }}
                  role="status"
                  aria-label={serviceDotLabel}
                  data-testid="service-tab-update-dot"
                />
              )}
            </button>
          );
        })}
      </div>

        {/* Separator + Disconnect icon (semi-destructive action — hover красным).
            Sibling of the tablist (H-07) — reachable via Tab, not Arrow keys.
            A-1 (09-24): adopted the shared IconButton. The danger hover
            (red text + danger tint) is passed via `className` (IconButton merges
            with cn), per the must-have. The outer <Tooltip position="bottom"> is
            KEPT (and IconButton is used WITHOUT its own `tooltip` prop) so the tip
            still opens BELOW the button — placing it above would collide with the
            titlebar. Single tooltip, no double-wrap. Icon = ICON.md (16px === the
            previous w-4 h-4, pixel-identical, ICON-01). */}
        <Divider orientation="vertical" className="shrink-0 mx-2 my-1.5" />
        <Tooltip text={t("control.disconnect")} position="bottom">
          <IconButton
            onClick={handleDisconnect}
            aria-label={t("control.disconnect")}
            className="shrink-0 hover:text-[var(--color-destructive)] hover:bg-[var(--color-danger-tint-08)]"
            icon={<LogOut size={ICON.md} />}
          />
        </Tooltip>
      </div>
      </div>

      {/* Tab content — cross-fade with visibility+opacity: mount once, fade between tabs */}
      <div className="flex-1 min-h-0 overflow-hidden relative">
        {shownTabs.map((tab) => (
          <div
            key={tab.id}
            role="tabpanel"
            id={`panel-${tab.id}`}
            aria-labelledby={`tab-${tab.id}`}
            className="h-full flex flex-col overflow-hidden scroll-overlay py-4 px-6 space-y-4"
            style={{
              position: activeTab === tab.id ? "relative" : "absolute",
              inset: activeTab === tab.id ? undefined : 0,
              opacity: activeTab === tab.id ? 1 : 0,
              visibility: activeTab === tab.id ? ("visible" as const) : ("hidden" as const),
              transition: "opacity var(--transition-fast)",
            }}
            aria-hidden={activeTab !== tab.id}
          >
            {state.loading ? (
              <div className="space-y-4">
                <Skeleton variant="card" height={100} />
                <Skeleton variant="line" width="60%" height={14} />
                <Skeleton variant="line" width="40%" height={14} />
                <Skeleton variant="card" height={80} />
              </div>
            ) : state.error ? (
              // D-05: when the managed server is unreachable, every sub-tab shows
              // the SAME reusable «сервер недоступен» plate instead of the raw
              // `state.error` string + per-tab cards. Showing the raw error text
              // (e.g. "Connection refused") or greyed-out cards would read as
              // stale/live data and lie about the connection — the plate replaces
              // the whole tab body so nothing misleading remains. The «Повторить»
              // control re-runs loadServerInfo, same retry action as before.
              // See memory/v3/screens/control-panel-overview.md + 07-UI-SPEC §D-05.
              <ServerUnavailablePlate
                onRetry={() => state.loadServerInfo()}
                hostKeyProblem={state.hostKeyProblem}
                loginRefusal={state.loginRefusal}
                host={state.host}
                port={Number.isNaN(state.sshParams.port) ? null : state.sshParams.port}
              />
            ) : (
              <>
                {tab.id === "overview" && (
                  <OverviewSection
                    state={state}
                    activeServerTab={activeTab}
                    sidecarAvailable={sidecarAvailable}
                    onNavigate={(nextTab) => {
                      setActiveTab(nextTab);
                      activityLog(
                        "USER",
                        `tab.switch target="${nextTab}" source="overview-drilldown"`,
                        "OverviewSection",
                      );
                    }}
                  />
                )}
                {tab.id === "users" && <UsersSection state={state} activeServerTab={activeTab} relay={relayLinks} />}
                {tab.id === "configuration" && (
                  <ConfigurationTab
                    sshParams={state.sshParams}
                    onNavigateToTab={setActiveTab}
                    // UAT-F01: bumped by UsersSection on user add/delete so the
                    // Configuration tab re-reads credentials.toml + rules.toml live.
                    configEpoch={state.configEpoch}
                  />
                )}
                {tab.id === "security" && <SecurityTabSection state={state} />}
                {tab.id === "service" && (
                  <ServiceTabSection
                    relay={relay}
                    state={state}
                    active={activeTab === "service"}
                  />
                )}
              </>
            )}
          </div>
        ))}
      </div>

    </div>
  );
}
