import { useState, useRef, useMemo, useCallback, useEffect, type CSSProperties, type Dispatch, type SetStateAction } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { TitleBar } from "./components/layout/TitleBar";
import { TabNavigation } from "./components/layout/TabNavigation";
import { UnsavedChangesHost } from "./components/layout/UnsavedChangesHost";
import { WindowControls } from "./components/layout/WindowControls";
import StatusPanel from "./components/StatusPanel";
import LogPanel from "./components/LogPanel";
import { ControlPanelPage } from "./components/ControlPanelPage";
import { ControlPanelShownProvider } from "./shared/context/ControlPanelShownContext";
import SetupWizard from "./components/SetupWizard";
import {
  ConnectionPanel as MultiConfigConnectionPanel,
  type ConnectionPanelHandle,
} from "./components/connection/ConnectionPanel";
import RoutingPanel from "./components/RoutingPanel";
import AboutPanel from "./components/AboutPanel";
import AppSettingsPanel from "./components/AppSettingsPanel";
import { VPN_FLOW_EVENT, type VpnFlowEvent } from "./shared/ipc/events";
import { PanelErrorBoundary } from "./shared/ui/PanelErrorBoundary";
import { VpnProvider, RECONNECT_BUSY, RECONNECT_SUPERSEDED, type ReconnectBefore } from "./shared/context/VpnContext";
import { useKeyboardShortcuts } from "./shared/hooks/useKeyboardShortcuts";
import { useTheme } from "./shared/hooks/useTheme";
import { useLanguage } from "./shared/hooks/useLanguage";
import { useVpnEvents } from "./shared/hooks/useVpnEvents";
import { isHttp2AloneError, isProfilePasswordMissingError } from "./shared/hooks/vpnEventHelpers";
import { useSnackBar } from "./shared/ui/SnackBarContext";
import { useUpdateChecker } from "./shared/hooks/useUpdateChecker";
import { useUpdateInstallFailureNotice } from "./components/update/useUpdateInstallFailureNotice";
import { useVpnActions } from "./shared/hooks/useVpnActions";
import { useFileDrop } from "./shared/hooks/useFileDrop";
import { useHostKeyVerification } from "./shared/hooks/useHostKeyVerification";
import { useDeepLinkImport } from "./shared/hooks/useDeepLinkImport";
import { unsavedBarState, useUnsavedChanges } from "./shared/hooks/useUnsavedChanges";
import { useConfigLifecycle } from "./shared/hooks/useConfigLifecycle";
import { useAutoConnect } from "./shared/hooks/useAutoConnect";
import { useConfigPingSource } from "./shared/hooks/useConfigPingSource";
import { useDnsWarningGate } from "./shared/hooks/useDnsWarningGate";
import { useQuitGuard } from "./shared/hooks/useQuitGuard";
import { useServerSwitchGuard } from "./shared/hooks/useServerSwitchGuard";
import { useTabPersistence } from "./shared/hooks/useTabPersistence";
import { useActivityLog } from "./shared/hooks/useActivityLog";
import { useActivityLogStartup } from "./shared/hooks/useActivityLogStartup";
import { useSecretMigrationNotice } from "./shared/hooks/useSecretMigrationNotice";
import { useImportSitesNotice } from "./shared/hooks/useImportSitesNotice";
import { useAppShellActions } from "./shared/hooks/useAppShellActions";
import { useTrayNavigate } from "./shared/hooks/useTrayNavigate";
import { useNavigateToTab } from "./shared/hooks/useNavigateToTab";
import { placeFocus } from "./shared/hooks/usePointerPresence";
import { runViewTransition } from "./shared/utils/viewTransition";
import { samePath } from "./shared/utils/samePath";
import { useOpenExternalLink } from "./shared/utils/openExternalLink";
import { DropOverlay } from "./shared/ui/DropOverlay";
import { ConfirmDialog, ConfirmDialogProvider } from "./shared/ui";
import { ImportModal, type SeededPartial } from "./components/connection/ImportModal";
import { DnsWarningDialog } from "./components/connection/DnsWarningDialog";
import type { RevertNotice } from "./components/connection/SwitchFailedNotice";
import { shouldActivateConfig } from "./components/wizard/shouldActivateConfig";
import { WelcomeTour, type WelcomeTourIntent } from "./components/welcome/WelcomeTour";
import { useWelcomeTour } from "./shared/hooks/useWelcomeTour";
import { Terminal, X } from "lucide-react";
import type { AppTab, VpnStatus, VpnConfig, LogEntry, ReconnectProgress } from "./shared/types";

// Phase 14 (FAB-02 / D-14): the SWITCH SETTLE BACKSTOP. After B's process spawns (switchTo resolves
// ok:true) performSwitch waits for the REAL terminal `vpn-status` edge — `connected` (success) or
// `error` (silent revert). But a spawned B can wedge without emitting EITHER (a stuck connect that
// never terminates). This timer bounds each wait tick.
const SWITCH_SETTLE_TIMEOUT_MS = 15_000;
// F-1 (review): with 3.8 delay-green a HEALTHY B on http3 honestly stays «Подключение» for
// ~30-55s (real traffic-readiness — the delayed `connected` edge), far past the old flat 15s. So the
// backstop is now status-AWARE and RE-ARMS: a 15s tick with the Rust status STILL "connecting" means
// B is alive + warming (connected/error both flip the status AND resolve the park), so we keep the
// amber park instead of a phantom revert. This ceiling caps the total re-arms so a truly wedged B
// (no terminal edge ever) still reverts eventually. 5 × 15s = 75s sits ABOVE the 60s connect-timeout
// watchdog, so in practice the watchdog's `error` edge resolves the park first — this is a last
// resort. Before F-1 the flat 15s timed out every slow-warmup switch → phantom revert into an
// R8-active session (red «уже запущено») → green landing on the WRONG active card.
const SWITCH_SETTLE_MAX_TICKS = 5;

// Stable arrays: TabNavigation receives a new prop value only when the dot really changes.
const ROUTING_DOT_TABS = ["routing"] as const;
const NO_DOT_TABS: readonly ("connection" | "routing")[] = [];

/**
 * Longest an automatic server change waits for the Routing save before it adopts the new active
 * pointer (WR-02). The tray announces a connect while it still holds the lifecycle lock for the
 * whole connect body, and the save's policy resolve takes the same lock, so an unbounded wait would
 * hold the pointer behind the connect. The save itself is not cancelled: it finishes in the
 * background and reports through the guard's own snackbar.
 */
const AUTOMATIC_SWITCH_SAVE_LIMIT_MS = 3000;

/** Resolves when `work` settles or after `limitMs`, whichever comes first. Never rejects. */
function settleWithin(work: Promise<unknown>, limitMs: number): Promise<void> {
  return new Promise<void>((resolve) => {
    const timer = setTimeout(resolve, limitMs);
    const done = () => {
      clearTimeout(timer);
      resolve();
    };
    work.then(done, done);
  });
}

function App() {
  // ─── Theme & Language ───
  const { themeMode, handleThemeChange, toggleTheme } = useTheme();
  const { i18n, handleLanguageChange, toggleLanguage } = useLanguage();

  // ─── Navigation ───
  const [activeTab, setActiveTab] = useState<AppTab>(() => {
    const savedConfig = localStorage.getItem("tt_config_path");
    return savedConfig ? "connection" : "control";
  });

  // Broadcast a tab change so portaled overlays can close themselves. The routing geo-autocomplete
  // and the shared OverflowMenu render via createPortal to document.body, and the tab panels are
  // hidden-not-unmounted (IN-11), so switching tabs does NOT unmount them. A mouse click on the tab
  // bar happens to fire their outside-mousedown close, but keyboard (Ctrl+1..5), tray and deep-link
  // navigation go straight through setActiveTab with no such DOM event — the dropdown would then float
  // over the newly shown tab. Every nav channel funnels through activeTab, so one broadcast here fixes
  // all of them (and both offenders) at once. Fires once harmlessly on mount when nothing is open.
  useEffect(() => {
    window.dispatchEvent(new CustomEvent("app:tabchange"));
  }, [activeTab]);

  // ─── Core VPN state ───
  const [status, setStatus] = useState<VpnStatus>("disconnected");
  const [config, setConfig] = useState<VpnConfig>(() => {
    const savedPath = localStorage.getItem("tt_config_path") || "";
    const savedLevel = localStorage.getItem("tt_log_level") || "info";
    return { configPath: savedPath, logLevel: savedLevel };
  });
  // The error as the user reads it (already localized), plus what the app can offer for it: the
  // D-06 «Ввести пароль», or HTTP/3 when only HTTP/2 failed. Both flags are decided when the error
  // is set, in the language the text was written in, so switching the UI language while the error is
  // shown cannot take the way out away. Every setter goes through `setError`, which keeps all parts
  // in step.
  const [errorState, setErrorState] = useState<{
    text: string | null;
    isPasswordMissing: boolean;
    offersHttp3: boolean;
  }>({ text: null, isPasswordMissing: false, offersHttp3: false });
  const error = errorState.text;
  const setError = useCallback<Dispatch<SetStateAction<string | null>>>(
    (next) => {
      setErrorState((prev) => {
        const text = typeof next === "function" ? next(prev.text) : next;
        if (text === prev.text) return prev;
        return {
          text,
          isPasswordMissing: isProfilePasswordMissingError(text, i18n),
          offersHttp3: isHttp2AloneError(text, i18n),
        };
      });
    },
    [i18n],
  );
  // 02-20: per-attempt «Попытка N/3» reconnect progress, surfaced by useVpnEvents from
  // the vpn-status payload (server-lost auto-retry only). Lifted here so StatusPanel can
  // render the counter; null whenever no per-attempt retry is live.
  const [reconnectProgress, setReconnectProgress] = useState<ReconnectProgress | null>(null);
  const [vpnMode, setVpnMode] = useState<string>("general");
  // D-12: while the user is on another tab, the Routing tab carries a dot when its edits wait for a
  // choice. Only Routing: the Connection tab never shows it and the server «Конфигурация» view is read-only.
  const unsavedSnapshot = useUnsavedChanges();
  const unsavedTabs =
    activeTab !== "routing" &&
    unsavedBarState(unsavedSnapshot, status) !== "hidden" &&
    unsavedSnapshot.sources.includes("routing")
      ? ROUTING_DOT_TABS
      : NO_DOT_TABS;
  // vpnLogs is the live vpn-log stream collected by useVpnEvents (setVpnLogs).
  // Previously prefixed `_vpnLogs` (collected-but-unused) because LogPanel was
  // not rendered anywhere. It is now surfaced through the in-window LogPanel
  // overlay below (toggled by the title-bar Terminal button).
  const [vpnLogs, setVpnLogs] = useState<LogEntry[]>([]);
  // In-window log overlay visibility. This is a normal React overlay rendered
  // inside the main window — NOT a second OS WebviewWindow. A removed earlier
  // approach (a separate `open_log_window` webview) froze the whole app; an
  // in-window panel structurally cannot block the main window's event loop.
  const [showLogs, setShowLogs] = useState(false);
  // The overlay covers every tab, so a tab the user picks closes it: the click used to change the
  // tab underneath and look dead.
  // The same goes for a tour that was opened again from «О программе».
  const [manualWelcomeTour, setManualWelcomeTour] = useState(false);
  const tourOpenerRef = useRef<HTMLElement | null>(null);
  const goToTab = useCallback((tab: AppTab) => {
    setManualWelcomeTour(false);
    tourOpenerRef.current = null;
    setActiveTab(tab);
  }, []);
  const pickTab = useCallback(
    (tab: string) => {
      setShowLogs(false);
      goToTab(tab as AppTab);
    },
    [goToTab],
  );
  const [connectedSince, setConnectedSince] = useState<Date | null>(() => {
    const saved = localStorage.getItem("tt_connected_since");
    return saved ? new Date(saved) : null;
  });

  // ─── Panel remount keys ───
  const [wizardKey, setWizardKey] = useState(0);
  // UAT 2026-05-20 — `controlKey` is now writable so SetupWizard's
  // onSetupComplete can bump it. Remounting ControlPanelPage forces
  // `useServerState.loadServerInfo()` to re-run with the existing
  // sshParams — otherwise the cached `installed=false` from the pre-
  // install panel load sticks around and the user sees the «Установить
  // / Выйти» screen even after a successful deploy.
  const [controlKey, setControlKey] = useState(0);
  // Phase 11: the old single-config ConnectionPanel (which consumed `connectionKey` as a
  // remount key) is gone — the multi-config ConnectionPanel refreshes via its ref instead.
  // The setter is kept because several hooks/handlers (useConfigLifecycle, useAppShellActions,
  // the wizard/import paths) still signal a "config changed" remount through it; the value
  // itself is no longer read by any panel.
  const [, setConnectionKey] = useState(0);
  const [routingKey, setRoutingKey] = useState(0);

  // ─── Setup wizard overlay (UAT 2026-05-20) ───
  // Mounted as fullscreen overlay when user clicks «Установить» on the
  // not-installed screen. Wizard reads `trusttunnel_wizard` localStorage
  // for initial step (set by ServerPanel install handler to step="endpoint",
  // mode="deploy").
  const [wizardActive, setWizardActive] = useState(false);
  // UAT (06-uat fix 9): which tab LAUNCHED the wizard. The overlay is a fixed,
  // full-band layer; previously it rendered on `wizardActive` alone, so it covered
  // EVERY tab and a running install blocked the user on all sections. We now record
  // the launch tab and only make the overlay VISIBLE on that tab — but the
  // SetupWizard stays MOUNTED while wizardActive (hidden via CSS, never unmounted),
  // so the deploy-step listener stays alive and a running install keeps going in the
  // background while the user browses other tabs. The × still fully closes.
  const [wizardLaunchTab, setWizardLaunchTab] = useState<AppTab>("control");
  // INSTALL-LOCK (16-12): true while the wizard is in a must-not-interrupt step
  // (deploying / uninstalling). Fed by SetupWizard's onBusyChange and OR-ed into
  // the bottom TabNavigation `locked` prop so the user cannot switch tabs and
  // corrupt a running install/reset («установка не завершена»). Reset to false
  // when the wizard leaves those steps or the overlay closes.
  const [wizardBusy, setWizardBusy] = useState(false);

  // ─── Connection import (D-06) ───
  // The import entry lives on the «Подключение» tab — the empty-state CTA and the «Добавить
  // конфиг» button both call ConnectionPanel's onImport, which opens the production
  // ImportModal (Phase 11, 11-06). `importOpen` mounts that modal. The «Забрать с сервера»
  // (fetch) choice was removed end-to-end — fetching an existing user's config is done from
  // the Control Panel (per-user QR/Link).
  const [importOpen, setImportOpen] = useState(false);
  // 19-04 (Q3 / D-09): a drag-drop config batch that partly fails opens the ImportModal DIRECTLY into
  // its rich partial view, seeded with this outcome (failed list + «Повторить»). null = a normal
  // (picker / deep-link) open. Cleared whenever the modal opens for a normal import or closes, so a
  // later manual open is never stale-seeded.
  const [seededPartial, setSeededPartial] = useState<SeededPartial | null>(null);
  // WR-05 (19-fix): mirror the ImportModal's in-flight batch state so the document-level drop
  // handler (useFileDrop) can GATE new drops while a picker/link/retry batch is running — a drop
  // landing mid-batch would interleave two pipelines whose finishBatch results overwrite each other.
  // A drop while the modal is merely OPEN (resting or a settled partial) is still allowed; a second
  // partial drop MERGES into the existing partial view rather than wiping the retained retry items.
  const [importLoading, setImportLoading] = useState(false);
  // C-22 / D-14 — a clicked tt:// / trusttunnel:// deep-link pre-fills the import
  // modal. The URL survives `consume()` here so it can be passed as the modal's
  // `initialUrl`; it is cleared on modal close/import so a later MANUAL open is not
  // pre-filled with a stale URL.
  const [deepLinkUrl, setDeepLinkUrl] = useState<string | null>(null);

  // ─── Welcome onboarding tour (Phase 18, REQ-18-ONBOARDING-01..04) ───
  // A new user (no `tt_welcome_completed`) sees the tour once. Whoever has logged in to a server
  // before or has a config is not interrupted by it — Pitfall 8. The login is read once, on mount.
  const { completed: welcomeCompleted, complete: completeWelcome } = useWelcomeTour();
  const loggedInBefore = useMemo(() => Boolean(localStorage.getItem("tt_ssh_last_host")), []);
  // A config answers the tour's question for good, also one that the program found by itself (the
  // servers moved over from an older version come without the browser's storage). Deleting it later
  // must not bring the tour up.
  useEffect(() => {
    if (config.configPath) completeWelcome();
  }, [completeWelcome, config.configPath]);
  // Manual re-trigger of the welcome tour (About → «Приветственный тур»). The
  // auto-show path above stays gated on the existing-user auto-skip (a configured
  // user is not interrupted on startup); this lets such a user explicitly re-open
  // the tour at any time. Signalled via a window CustomEvent so AboutPanel —
  // rendered deep in the shell — doesn't prop-drill the trigger up to this overlay.
  useEffect(() => {
    const onShow = () => {
      tourOpenerRef.current = document.activeElement as HTMLElement | null;
      setManualWelcomeTour(true);
    };
    window.addEventListener("tt-show-welcome-tour", onShow);
    return () => window.removeEventListener("tt-show-welcome-tour", onShow);
  }, []);
  const endWelcomeTour = useCallback(() => {
    setManualWelcomeTour(false);
    completeWelcome();
  }, [completeWelcome]);
  // The last step of the tour is a choice, and every answer opens the place where it is done.
  const focusServerAddressRef = useRef(false);
  const handleWelcomeComplete = useCallback(
    (intent: WelcomeTourIntent) => {
      endWelcomeTour();
      setShowLogs(false);
      if (intent !== "close") tourOpenerRef.current = null;
      if (intent === "import") {
        setActiveTab("connection");
        setSeededPartial(null);
        setImportOpen(true);
      } else if (intent === "control") {
        focusServerAddressRef.current = true;
        setActiveTab("control");
      } else if (intent === "look") {
        setActiveTab("connection");
      }
    },
    [endWelcomeTour],
  );

  // ─── External integrations ───
  const { updateInfo, checkForUpdates } = useUpdateChecker();
  // 38-16: the last in-app update did not install (a program file was in use); said once.
  useUpdateInstallFailureNotice();

  // ─── Phase 19 (UI-SPEC §Block 1) — sidecar-update lifted from ControlPanelPage.
  //
  // `useSidecarUpdateCascade` there knows the server's version and lifts one flag here (already
  // off when the user has seen the update), so the bottom TabNavigation can render the dot on
  // «Панель управления».
  const [hasSidecarUpdate, setHasSidecarUpdate] = useState(false);

  // App-level update flag derives from the Stage 1 `useUpdateChecker()` call
  // above. `appAvailable` is the Phase 18 dual-detection field — falls back to
  // legacy `available` alias so AboutPanel test surface stays untouched.
  const hasAppUpdate = updateInfo.appAvailable ?? updateInfo.available;
  const { pending: hostKeyPending, respond: hostKeyRespond } = useHostKeyVerification();

  // C-22 / D-14 — deep-link config import. A clicked tt:// / trusttunnel:// link
  // (single-instance arg, runtime event, or the backend startup file-poll — all
  // funnel into one `deep-link-url` event) surfaces here as `pendingUrl`. The URL
  // is UNTRUSTED external input: we only ROUTE the user to the Connection import
  // surface and PRE-FILL the modal — the URL is never auto-imported. Validation
  // happens in the backend `decode_deeplink` boundary when the user clicks
  // «Импортировать», so a malformed link cannot silently write a config.
  const { pendingUrl: deepLinkPendingUrl, consume: consumeDeepLink, checked: linkChecked } = useDeepLinkImport();
  useEffect(() => {
    if (!deepLinkPendingUrl) return;
    // This effect is the legitimate "react to an external system" case: a deep-link
    // URL arrived via the useDeepLinkImport subscription, and the shell must adopt
    // it (stash + route + open the modal) on that same arrival. The cascade is
    // bounded — it runs once per distinct arrival, then consume() clears the source.
    //
    // NOTE: when a config already exists, the Connection tab renders ConnectionPanel
    // and the import modal is NOT mounted (App.tsx no-config branch). The deep-link
    // primarily serves the not-yet-configured user receiving a config link;
    // re-import-over-existing is out of round-2 scope.
    // Deliberate sync setState in an effect: synchronizing shell state with an external
    // deep-link arrival; bounded to one run per distinct URL (consume() clears the source).
    // (The react-hooks/set-state-in-effect disable that used to sit here became UNUSED after
    // the rule's compiler-based analysis no longer reports this effect once the
    // guarded connect handlers below entered the component — eslint then flags the stale
    // directive itself under --max-warnings 0, so it had to go.)
    setDeepLinkUrl(deepLinkPendingUrl);
    setActiveTab("connection");
    // A deep-link open is a normal link import — never inherit a stale drag-drop partial seed (19-04).
    setSeededPartial(null);
    setImportOpen(true);
    // Clear the hook's pending value so the same URL is not re-applied on the next
    // render; our local deepLinkUrl copy keeps it for the modal.
    consumeDeepLink();
  }, [deepLinkPendingUrl, consumeDeepLink]);
  // Phase 11 — handle on the production multi-config ConnectionPanel so an import can
  // refresh the manifest list without remounting the panel.
  const connectionPanelRef = useRef<ConnectionPanelHandle>(null);

  // Phase 11 (P11-02) — startup migration of the legacy single tt_config_path into the
  // configs.json manifest as config #1 + last-used. Runs ONCE before the Connection tab's
  // list loads. Idempotent on the Rust side (a re-run is a no-op), and once-guarded here
  // against StrictMode's double-invoke. The legacy active path is read from localStorage
  // and passed to Rust — the manifest becomes the authoritative source of truth, but the
  // user's existing working config file is never lost.
  const didMigrateRef = useRef(false);
  useEffect(() => {
    if (didMigrateRef.current) return;
    didMigrateRef.current = true;
    const legacyPath = localStorage.getItem("tt_config_path") || null;
    void invoke("migrate_configs", { legacyActivePath: legacyPath })
      .then(() => {
        // Refresh the list once migration has built the manifest (the panel may have
        // already mounted and loaded an empty list before migration finished).
        connectionPanelRef.current?.reload();
      })
      .catch(() => {
        // Migration failure must not break the app — the tab still renders (degrading to
        // the empty state). The legacy config file remains on disk regardless.
      });
  }, []);

  // IN-25/IN-49: refresh the Connection list when the WINDOW regains focus (e.g. the user deleted
  // config files in the file manager while away). The Rust fs-watcher (`configs-changed`, IN-31) is
  // the PRIMARY real-time trigger for on-disk changes; this focus listener is only a backstop.
  // NOTE: there is deliberately NO refresh on tab-SHOW — re-fetching the list a frame after the tab
  // becomes visible was a needless re-render that fought the scroll position; the fs-watcher already
  // keeps the list current while the tab is hidden, so switching back shows the correct list with the
  // scroll preserved natively (IN-49).
  useEffect(() => {
    if (activeTab !== "connection") return;
    const onFocus = () => connectionPanelRef.current?.refresh();
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [activeTab]);

  const reconnectResolve = useRef<(() => void) | null>(null);
  // AUDIT-2026-06-11 #8: true only while useVpnActions.handleReconnect (manual
  // «Сохранить и переподключить») is in flight. Shared with useVpnEvents so its
  // no-dwell guard suppresses the teardown's transient "disconnected" ONLY then —
  // a tray disconnect during a backend auto-reconnect must land as a real
  // terminal «Отключено», not be swallowed (UI used to stick on «Переподключение»).
  const manualReconnectActiveRef = useRef(false);
  // review #1/#2: SYNCHRONOUS in-flight guard over the MANUAL connect initiators
  // (handleConnectActive / handleConnectConfig / handleReconnectGuarded). Between the click and the
  // render that shows `connecting` the «Подключить» button and the Ctrl-connect shortcut gate (both
  // keyed on status === "disconnected") stay live. A second activation in that window ran a FULL
  // second connect: it either hit the Rust R8 guard («VPN is already running» → FE flipped to "error"
  // over a live tunnel) or, in the tighter race, two vpn_connect calls both passed the
  // guard.is_none() pre-flight window and spawned TWO sidecars (leaking the first killswitch-owning
  // process). A plain ref — NOT React state — because the guard must flip synchronously within the
  // same event-handler tick (state commits a render later, which is exactly the window being closed).
  // Set true before the first await of every manual initiator,
  // released in a `finally` so a failed/rejected connect never wedges the button.
  const connectInFlightRef = useRef(false);
  // UI-04 / E-03: a «Сохранить и переподключить» request made while a connect, reconnect or
  // recovery was already in flight. handleReconnectGuarded used to return silently in that window,
  // so a save made right after a reconnect started was never applied to the running tunnel. It now
  // records the request here (a flag, not a counter: any number of clicks is ONE request) and the
  // effect after handleReconnectGuarded runs it once the flow has ended and the status is
  // `connected`, or drops it when the flow ended `disconnected` / `error` (the next connect reads
  // the saved files anyway).
  const reconnectPendingRef = useRef(false);
  // Phase 14 (D-07/D-12): FE-only «a seamless A→B switch is in flight» flag. It is REACT STATE
  // (not a ref like connectInFlightRef) precisely because it DRIVES RENDER — it is OR'd into
  // ConfigList's leadIsLive gate so the frosted hero stays mounted + hoisted through the transient
  // `disconnected` the teardown emits (a ref would flip without re-rendering, and the hero would
  // still demote for that frame). Owning it here (not in the Rust VpnStatus enum) keeps the blast
  // radius entirely off the regression-sensitive status surface (D-07): the Rust core, serde
  // round-trip, notify decider, and tray buckets stay UNTOUCHED. Set synchronously in the switch
  // handlers BEFORE runViewTransition (Pitfall 1) and cleared in their `finally`.
  const [isSwitching, setIsSwitching] = useState(false);
  // F28 (14-UAT round 3): the path of the config whose connect flow is running. The target card reads it
  // to show a spinner + disabled primary from the click on, and the whole list locks (ConfigList OR's it
  // into listLocked); it is set synchronously at the connect initiators (BELOW the in-flight guards,
  // ABOVE runViewTransition — Pitfall 1) and cleared in their `finally`, so the spinner can never hang
  // past a settled/failed connect. Does NOT fight the honest-delay-green: the status spinner takes over
  // once `connecting` lands.
  const [pendingConnectPath, setPendingConnectPath] = useState<string | null>(null);
  // Phase 14 (14-04, D-05): the calm NON-ALARMING revert notice shown when a switch to B fails and
  // the app silently returns to the previous server A. It renders as `SwitchFailedNotice` in the info
  // tone (NEVER the red error banner — reverting to a working A is not a failure state), shows only
  // the DISPLAY NAMES of both servers and why B failed (D-29 — never the .toml path/password), and is
  // dismissible + transient (Open Q3 — `switch-failed-reverted` is a transient outcome, not a
  // persistent new state). Cleared on dismiss, whenever a fresh switch/connect starts and when A's
  // session ends (so a stale «остались на A» never lingers over a later successful switch).
  const [revertNotice, setRevertNotice] = useState<RevertNotice | null>(null);
  // F30 (14-UAT round 3): the calm «…восстановлено» revert notice must appear at the MOMENT A is
  // ACTUALLY reconnected («Подключено») — NOT when `switchTo(A)` merely spawns A. `switchTo` resolves on
  // the vpn_connect SPAWN-ACCEPT (FAB-02), while A is still «Подключение», so the old code set the notice
  // during the amber connecting phase → the owner saw «Соединение восстановлено» pop OVER an amber
  // «Подключение» badge, i.e. "restored before it was restored". Fix: `revertToPrevious` STAGES the
  // message in this ref and the effect below commits it only on A's real `connected` edge; an
  // `error`/`disconnected` edge (A also failed, or the user left) DROPS the staged notice so a calm
  // reassurance never shows over a red error. Tightens WR-02 (the notice now tracks the true connected
  // edge, not the spawn-accept). New connect/switch initiators clear the ref so a stale A-notice never
  // lands on a DIFFERENT server's connect.
  const pendingRevertNoticeRef = useRef<RevertNotice | null>(null);
  useEffect(() => {
    if (status === "connected") {
      // A actually reconnected → commit the staged calm notice (once).
      if (pendingRevertNoticeRef.current) {
        setRevertNotice(pendingRevertNoticeRef.current);
        pendingRevertNoticeRef.current = null;
      }
    } else if (status === "error") {
      // A ALSO failed to reconnect → drop the staged notice so a calm blue reassurance never shows over a
      // red «Ошибка». NOTE: we deliberately do NOT clear on `disconnected` — the switch teardown passes
      // through a (suppressed) `disconnected` BEFORE the revert stages the notice, so clearing there would
      // race the stage away. A genuine user-disconnect between the stage and A's connect leaves the ref
      // set but harmless: it can only commit on a `connected` edge, and every fresh connect/switch
      // initiator (performSwitch / handleConnectActive) clears the ref first, so it never lands on a
      // different server.
      pendingRevertNoticeRef.current = null;
    }
    // A notice already on screen belongs to A's session. Once that one is over, the next connect,
    // to A or to any other server, must not bring it back.
    if (status === "error" || status === "disconnected") setRevertNotice(null);
  }, [status]);
  // Phase 14 (WR-03): a LIVE ref mirroring the current active config path, updated EVERY render (the
  // same pattern as useVpnEvents' statusRef). performSwitch reads `previousPath` from THIS ref, not
  // from a memoized closure over config.configPath. A memoized switch handler captures config.configPath
  // at the render it was created; if an auto-switch fires in the very tick a manual promote committed,
  // that closure lags the just-committed active path by one render, so a failed revert could restore a
  // one-step-stale server A. Reading the ref guarantees the revert always targets the truly-current
  // active path regardless of handler staleness. Written unconditionally below on each render.
  const activeConfigPathRef = useRef(config.configPath);
  activeConfigPathRef.current = config.configPath;
  // Phase 14 (FAB-01): a LIVE ref mirroring the current VPN status, updated every render (same
  // pattern as activeConfigPathRef / useVpnEvents' statusRef). performSwitch reads status from THIS
  // ref (not its memoized closure) so it can REFUSE a switch while the backend reconnect supervisor
  // is running (`reconnecting`/`recovering`) — a manual «Переключиться» clicked during a backend
  // auto-reconnect would race the Rust `respawn_sidecar` (worst case: UI says B while traffic still
  // flows through A). The ref guarantees the refusal sees the truly-current status even if the
  // handler's closure lagged a render.
  const statusRef = useRef(status);
  statusRef.current = status;
  // R2-02: a stable reader of the live status for useVpnActions (a new function each render would
  // rebuild every handler that depends on it).
  // R3-02: `statusRef` is written during render, and a continuation after an awaited call runs before
  // React commits the render of a status event that arrived just ahead of that call's reply. So the
  // backend is asked too: it sets its status before it emits the event, so it is never older than
  // the listener. When it says the session is not up, that wins; when it agrees, or cannot be read,
  // the mirror answers (it can only be stricter, which at worst asks the user to press again).
  const readLiveStatus = useCallback(async (): Promise<VpnStatus> => {
    try {
      const snapshot = await invoke<{ status?: VpnStatus } | null>("check_vpn_status_full");
      const fromBackend = snapshot?.status;
      if (typeof fromBackend === "string" && fromBackend !== "connected" && fromBackend !== "connecting") {
        return fromBackend;
      }
    } catch {
      // Not readable: the mirror below is the answer.
    }
    return statusRef.current;
  }, []);
  // F17 (14-UAT round 2): a LIVE ref mirroring isSwitching (same render-time pattern as statusRef) so
  // the useVpnEvents listener closure can read the whole-switch-window flag SYNCHRONOUSLY, and a Rust
  // mirror so notify::maybe_fire suppresses the phantom «Отключено» plate across the whole
  // switch+revert. During a seamless switch the card holds amber «Переключение» and the only failure
  // signal is the embedded «…восстановлено» info banner — the disconnect snackbar (this ref) and the
  // «Отключено» plate (the Rust flag) must both stay silent for a failed B / the revert-to-A leg.
  // Tracking isSwitching directly (not a manual set in performSwitch) also covers the defensive clear.
  const seamlessSwitchActiveRef = useRef(isSwitching);
  seamlessSwitchActiveRef.current = isSwitching;
  useEffect(() => {
    void invoke("set_seamless_switch_active", { active: isSwitching }).catch(() => {});
  }, [isSwitching]);
  const pushSuccess = useSnackBar();
  const openExternalLink = useOpenExternalLink();

  // Phase 14 (FAB-02): the switch's TERMINAL-EDGE settle resolver. `switchTo` resolves when B's
  // process SPAWNS (vpn_connect accepted), NOT when B actually reaches `connected` — a spawned B
  // can still die never-connected (broken auth / connect-timeout), the DOMINANT real "B не
  // подключается" case. performSwitch parks on THIS promise after switchTo's spawn-accept and lets
  // the vpn-status listener resolve it on the real terminal edge: `connected` → success,
  // `error` → revert. Held in a ref (not state) so the listener resolves it without a re-render and
  // performSwitch reads the live resolver. Cleared once resolved so a stale settle never fires.
  const switchSettleRef = useRef<
    ((terminalStatus: "connected" | "error" | "external", reason?: string) => void) | null
  >(null);

  // Phase 14 (F-7): set when a switch is SUPERSEDED by a genuine user disconnect (a tray
  // «Отключить» mid-switch, or vpn_connect bailing spawned:false). Rust then writes a
  // connecting → disconnected edge that useVpnEvents would otherwise map to the RED «Connection
  // failed» snackbar — but this was a user-intended disconnect. The connecting→disconnected snack arm
  // consults + CONSUMES this ref to show the neutral «VPN отключён» instead. Cleared on consume and
  // at the start of every fresh switch (so a stale supersede never mutes a later real failure).
  const switchSupersededRef = useRef(false);

  // WR-01 / WR-02 (03.1 review): the config whose connect has been started or announced but has not
  // yet reached a terminal status, waiting for the `connected` edge before it becomes the manifest's
  // «last used». ONE rule for every path that starts a connect of config X without a live tunnel to
  // switch from: arm this ref with X and let the status effect below settle it (stamp on
  // `connected`, drop on `error` / `disconnected`). The arming paths are:
  //   - a fresh connect from a card (performSwitch, below);
  //   - the status-panel «Подключить» and Ctrl+Shift+C (handleConnectActive) and save-and-reconnect
  //     (handleReconnectGuarded), both through `handleConnect` in useVpnActions, which arms at the
  //     moment it starts connecting (for save-and-reconnect: after the teardown) and drops the stamp
  //     again if `vpn_connect` is refused (`dropLastUsedStamp`, below);
  //   - the launch auto-connect (useAutoConnect, through `armLastUsedStamp`; it drops the stamp
  //     again, through `dropLastUsedStamp`, if `vpn_connect` is refused);
  //   - a connect announced by the tray (the `vpn-flow` listener further down).
  // Neither the accept of `vpn_connect` nor the tray's announcement says anything about the server:
  // both come before routing resolve, spawn result and handshake, so stamping there would let an
  // unreachable server become the manifest marker.
  //
  // What the marker governs, and so what this rule protects: which server the live lift in
  // «Подключение» treats as the last used one (the list itself is the manifest order and never
  // moves) and the tray's choice after a relaunch (its stored pointer starts empty, so the marker
  // decides). It does NOT govern the launch auto-connect whenever the app-level
  // pointer (`tt_config_path`) is set and still listed: useAutoConnect follows that pointer (WR-05),
  // and a failed fresh connect leaves the pointer on the config it tried. So the edge-only stamp
  // keeps a failed connect from moving the marker; it does not keep that config from being the
  // next launch's auto-connect target.
  //
  // A ref (not state): the writers set it and the status effect reads it, with no render needed in
  // between.
  //
  // Paths that stamp on their own, and why: a real switch stamps in performSwitch itself on its own
  // terminal edge; the revert leg of a failed switch stamps on accept through `switchTo`'s default
  // (its A is the server to remember); a failover announcement stamps at once (its candidate has
  // already connected when Rust announces it).
  const pendingLastUsedStampRef = useRef<string | null>(null);
  const armLastUsedStamp = useCallback((path: string | null | undefined) => {
    pendingLastUsedStampRef.current = path || null;
  }, []);
  // IN-01 (03.1): the explicit drop for a window connect whose `vpn_connect` was refused
  // (`handleConnect`'s catch, the launch auto-connect's catch). The status effect below settles a
  // stamp only on a status edge; a retry started from `error` batches `connecting` -> `error` into
  // one render (no edge), and the launch auto-connect's cancelled path writes no status at all.
  // Only while the stamp still names the path that connect armed: a newer connect (a tray connect, a
  // card's fresh connect) that has since armed another config keeps its own stamp.
  const dropLastUsedStamp = useCallback((path: string) => {
    if (samePath(pendingLastUsedStampRef.current, path)) pendingLastUsedStampRef.current = null;
  }, []);

  // BUG-A2 (17-uat, F1): set by handleUserCancel when the user presses «Отмена» on an IN-FLIGHT
  // connect/recovery. The status reducer reads it (via useVpnEvents guards) to route «Подключение
  // отменено» on the terminal `disconnected` edge and CONSUMES it there (and on connected/error, so a
  // cancel that races past the disconnect can never mislabel a LATER disconnect). It MUST be an explicit
  // flag, NOT prev-based: handleDisconnect optimistically sets `disconnecting` BEFORE vpn_disconnect, so
  // by the terminal `disconnected` edge `prev` is already `disconnecting` — a prev-based cancel test is
  // unreachable from every real button (F1). A ref (not state) — read synchronously in the event
  // listener, no render needed.
  const connectCancelledRef = useRef(false);

  // Phase 14 (FAB-02/FAB-03): the terminal-edge callback the vpn-status listener fires on
  // `connected`/`error`. Two jobs, in this order:
  //   1. Resolve the switch's settle-promise so performSwitch can act on the REAL terminal edge
  //      (this is what makes the silent revert fire for a POST-SPAWN B failure — FAB-02).
  //   2. FAB-03: the DEFENSIVE isSwitching clear is now GUARDED — it only clears when the switch
  //      guard is NOT held (connectInFlightRef.current === false). While a switch/revert is in
  //      flight, performSwitch OWNS the isSwitching lifecycle (it clears it in its finally after the
  //      whole switch+revert settles). The old unconditional clear here fired on B's error edge
  //      BEFORE the revert leg ran → the frosted hero unmounted (red/gray flash) and the cards
  //      re-enabled as dead buttons mid-revert. Clearing only when the guard is free preserves the
  //      TRUE abandoned-promise case this backstop was built for (a dropped chain that never hit its
  //      finally leaves connectInFlightRef false → this still releases the lock).
  const onSwitchSettle = useCallback((terminalStatus: "connected" | "error", reason?: string) => {
    const resolve = switchSettleRef.current;
    if (resolve) {
      switchSettleRef.current = null;
      resolve(terminalStatus, reason);
    }
    // FAB-03: only the abandoned-promise case (guard already released) clears here.
    if (!connectInFlightRef.current) setIsSwitching(false);
  }, []);

  // 3.6 F-TRAY (F10/F11): a genuine tray «Отключить» that lands DURING a switch must ABORT the FE's
  // settle-park WITHOUT a revert — the user's disconnect intent wins (Rust already honored it and
  // bailed vpn_connect). The vpn-flow listener (below) calls this to resolve the park with "external";
  // performSwitch then releases the lock and does NOT revert (a revert would re-fight the user's
  // disconnect and flash the phantom «остались на A» notice). Also clears any pending revert notice.
  const onExternalDisconnect = useCallback(() => {
    const resolve = switchSettleRef.current;
    // F-7 / R2-3 (re-review): only a switch actually IN FLIGHT (park armed) can be
    // superseded — mark the flag ONLY then. A plain tray disconnect with no park must NOT set it,
    // else the flag leaks and later mutes a genuine NON-switch (hero-button) connect failure's red
    // «Connection failed» snack (there is no consumer on the plain connected→disconnecting→disconnected
    // wire, and the only clear is at performSwitch entry).
    if (resolve) {
      switchSupersededRef.current = true;
      switchSettleRef.current = null;
      resolve("external");
    }
    setRevertNotice(null);
  }, []);

  useVpnEvents({
    i18n,
    setStatus,
    setError,
    setConnectedSince,
    setVpnLogs,
    reconnectResolve,
    pushSuccess,
    setReconnectProgress,
    manualReconnectActiveRef,
    onSettled: onSwitchSettle,
    switchSupersededRef,
    seamlessSwitchActiveRef,
    // BUG-A2 F1: the connect-cancel one-shot flag — reducer routes «Подключение отменено» + consumes it.
    connectCancelledRef,
  });

  // ─── App-level config-list + inactive-ping source (Phase 12, 12-07) ───
  // The SINGLE App-level config-list + inactive-ping source (T-12-14: exactly one ping loop). It is
  // passed down to ConnectionPanel as `source` (so the cards reuse it instead of running their own
  // loop).
  // F23 (14-UAT round 2): `status` gates the active-config probe exclusion — the selected config is
  // probed directly while DISCONNECTED (so its pre-connect RTT fills the cache + shows on the card),
  // and excluded/substituted only while the tunnel is up.
  const configPingSource = useConfigPingSource(config.configPath, status);

  // D-17 (plan 36-16): a connect the user starts in this window, to a server whose profile has Kill
  // Switch on and no DNS, first shows a warning (the router's DNS filter would be bypassed). The
  // tray, the launch connect and a failover landing never come through here: they connect without a
  // window and say it on the plate (plan 36-14). A LIVE ref mirrors the list so the two handlers
  // below can resolve a path to a manifest id without taking the list as a dependency (the same
  // reason as `configsRef`, declared further down).
  const dnsGateConfigsRef = useRef(configPingSource.configs);
  dnsGateConfigsRef.current = configPingSource.configs;
  // «Добавить DNS» opens that server's edit view, where the DNS field is.
  const handleAddDns = useCallback((id: string) => {
    const match = dnsGateConfigsRef.current.find((c) => c.id === id);
    if (match) connectionPanelRef.current?.openEdit(match.path);
  }, []);
  // D-06: «Ввести пароль» under the error banner. Same editor the DNS gate opens, on the password
  // field. The panel stays mounted behind the other tabs, so the handle is live when the tab changes.
  const handleEnterPassword = useCallback((path: string) => {
    setActiveTab("connection");
    connectionPanelRef.current?.openEdit(path, { focus: "password" });
  }, []);
  // D-06: a save of the active profile may have stored its missing password. The strips ask again
  // (the Routing one stays mounted behind its tab), so «Ввести пароль» leaves without a new connect.
  const [passwordCheckKey, setPasswordCheckKey] = useState(0);
  const handleConfigSaved = useCallback(
    (path: string) => {
      if (samePath(path, config.configPath)) setPasswordCheckKey((n) => n + 1);
    },
    [config.configPath],
  );
  const { gateConnect, dialogProps: dnsWarningDialogProps } = useDnsWarningGate({ onAddDns: handleAddDns });
  // Phase 37 (D-15): Routing reloads its rules when the active config path changes, so edits still
  // pending at that moment would be lost. A card switch the user chose asks first; a failover or tray
  // move that already happened saves them (saveBeforeAutomaticSwitch, see the vpn-flow listener).
  const {
    requestSwitch: requestServerSwitch,
    saveBeforeAutomaticSwitch,
    dialog: serverSwitchDialog,
  } = useServerSwitchGuard({ status, activeConfigPath: config.configPath, samePath });
  // Read through a ref by the vpn-flow listener, whose effect must not re-register when the guard's
  // callbacks change (a listener that is momentarily absent loses a failover announcement).
  const saveBeforeAutomaticSwitchRef = useRef(saveBeforeAutomaticSwitch);
  saveBeforeAutomaticSwitchRef.current = saveBeforeAutomaticSwitch;
  // Phase 37 (D-16): the tray «Выход» asks here when an open editor, or Routing with the VPN on, holds edits.
  const { dialog: quitDialog } = useQuitGuard({ status });

  // ─── VPN Actions ───
  // IN-32: moved ABOVE useConfigLifecycle so the lifecycle hook can receive handleDisconnect —
  // when the ACTIVE config file is deleted externally (file manager) while connected, the tunnel
  // must be torn down. (useVpnActions only depends on state + the refs above, so the move is safe.)
  const { handleConnect, handleDisconnect, handleReconnect, switchTo, markLastUsed } = useVpnActions({
    config,
    status,
    setStatus,
    setError,
    i18n,
    reconnectResolve,
    manualReconnectActiveRef,
    // WR-01: the shared connect (status-panel «Подключить», Ctrl+Shift+C, and the last leg of
    // save-and-reconnect) arms the pending «last used» stamp at the moment it starts connecting.
    armLastUsedStamp,
    dropLastUsedStamp,
    // R2-02: read again after an awaited `before` step, which can outlast a status change.
    liveStatus: readLiveStatus,
  });

  // Phase 14 (CR-02, FAB-05): the SWITCH-GATED disconnect wrapper. A switch (or revert) legitimately
  // passes through `connected`/`connecting` transiently while it tears A down / reconnects A — an
  // unguarded disconnect landing in that window resolves the SHARED reconnectResolve early, so
  // switchTo proceeds to vpn_connect before the sidecar it expected to tear down is actually gone
  // (double spawn / R8 «VPN is already running»). Gating on isSwitching || connectInFlightRef makes
  // the disconnect inert for the whole switch window; it re-enables atomically on settle. A normal
  // disconnect (no switch in flight) passes straight through. DEFINED ABOVE useConfigLifecycle
  // (FAB-05) so the fs-watcher external-delete path receives THIS guarded disconnect, not the raw one
  // (the raw handleDisconnect was the last FE-reachable disconnect entry the CR-02 sweep missed —
  // an external delete of the active config mid-switch fired an ungated teardown that raced the swap).
  const handleDisconnectGuarded = useCallback(async (): Promise<void> => {
    if (isSwitching || connectInFlightRef.current) return;
    await handleDisconnect();
  }, [isSwitching, handleDisconnect]);

  // BUG-A2 (17-uat): the RACE-SAFE user «Отмена» / «Отключить». This is the disconnect wired to every
  // FE-reachable disconnect BUTTON (the Connection lead card, StatusPanel, RoutingPanel, VpnContext) —
  // it REPLACES handleDisconnectGuarded at those sites (handleDisconnectGuarded now serves ONLY the
  // useConfigLifecycle fs-watcher external-delete path).
  //
  // The gate is `isSwitching || reconnectResolve.current !== null`, NOT `connectInFlightRef.current`.
  // WHY the difference matters — this is the whole point of BUG-A2:
  //   • A prior naive fix ungated the disconnect (only isSwitching) and let a cancel land DURING a
  //     switch / save-and-reconnect TEARDOWN, resolving the SHARED `reconnectResolve` latch early →
  //     switchTo/handleReconnect proceeded to vpn_connect before the sidecar they were tearing down
  //     was gone → double-spawn churn (connecting→sidecar-exit→respawn storm) + lock-up (BUG-A).
  //   • But gating on connectInFlightRef (as handleDisconnectGuarded does) is TOO BROAD for a plain
  //     connect: handleConnectActive holds connectInFlightRef for the WHOLE connect, so a cancel would
  //     be inert for the entire «Подключение» — a DEAD button, exactly the F6 dead-window bug.
  // `reconnectResolve.current` is the PRECISE signal: it is armed ONLY transiently during the teardown
  // window of a switch / save-and-reconnect (handleReconnect ~:175 / switchTo ~:328), and nulled by
  // useReconnectCompletionListener the instant the teardown's `disconnected` edge lands — BEFORE the
  // flow proceeds to vpn_connect (status → "connecting"). So during a PLAIN connect ("connecting",
  // connectInFlightRef held, reconnectResolve null) the cancel PROCEEDS and tears the connect down
  // (Rust R-SERIAL + post-spawn cancel re-checks make a cancel-during-connect clean), while during a
  // switch/save-and-reconnect teardown (reconnectResolve armed — and, for a seamless switch, isSwitching
  // also true) it is INERT, so the shared latch can never be resolved early. The show-condition
  // (ConfigCard/StatusPanel) is aligned to only offer a LIVE cancel in the reconnectResolve-null states
  // (connecting/recovering) so this handler is never a dead-but-shown button.
  //
  // F6 (cheap insurance): handleReconnect arms reconnectResolve AFTER its vpn_disconnect, so
  // there is a brief window in the save-and-reconnect teardown where reconnectResolve is still null but
  // a cancel would race the shared latch. manualReconnectActiveRef is raised SYNCHRONOUSLY at the very
  // start of handleReconnect (before its first await), so adding it to the gate closes that window too.
  //
  // F1: a CANCEL must be distinguished from a genuine live-tunnel «Отключить» by an EXPLICIT
  // one-shot flag — NOT by the reducer's `prev` (handleDisconnect sets `disconnecting` first, so prev is
  // never connecting/recovering at the terminal edge). Set connectCancelledRef ONLY when aborting an
  // IN-FLIGHT connect/recovery (statusRef connecting/recovering); a connected «Отключить» leaves it
  // false → the reducer routes the neutral «VPN отключён» as before. Read statusRef (live) so the
  // decision is never one render stale.
  const handleUserCancel = useCallback(async (): Promise<void> => {
    if (isSwitching || reconnectResolve.current !== null || manualReconnectActiveRef.current) return;
    if (statusRef.current === "connecting" || statusRef.current === "recovering") {
      connectCancelledRef.current = true;
      // Part B (cancel notification): mirror the SAME cancel-intent into Rust so the desktop plate
      // (fired window-closed by notify::maybe_fire) shows «Подключение отменено», not «Отключено» — a
      // cancel and a disconnect are DIFFERENT events. Set at the SAME point as connectCancelledRef
      // (only when aborting an IN-FLIGHT connect/recovery), exactly as set_pending_connect_origin is
      // invoked alongside its FE state. A genuine connected «Отключить» leaves statusRef=connected → this
      // branch is skipped → the flag is NOT set → the plate stays «Отключено». Fire-and-forget (the
      // notification is best-effort; a failed mirror must never block the disconnect).
      void invoke("set_pending_cancel", { pending: true }).catch(() => {});
    }
    await handleDisconnect();
  }, [isSwitching, handleDisconnect]);

  // ─── Shell hooks (Phase 12.5 decomposition) ───
  // The error is cleared in the backend, so it leaves every window and the tray. «Подключение» has no
  // StatusPanel, whose own × does the same.
  const handleDismissError = useCallback(() => {
    setError(null);
    void invoke("clear_vpn_error").catch(() => {
      // Backend unavailable: the block is gone from this window already.
    });
  }, [setError]);

  const { checked: configChecked } = useConfigLifecycle({
    config,
    setConfig,
    setVpnMode,
    setWizardKey,
    setConnectionKey,
    activeTab,
    setActiveTab,
    pushSuccess,
    i18n,
    // IN-32: disconnect the tunnel if the ACTIVE config file disappears on disk while live.
    status,
    // FAB-05: pass the GUARDED disconnect — an external delete of the active config while a switch is
    // in flight must NOT fire an ungated teardown that races the swap (the guard makes it inert).
    onDisconnect: handleDisconnectGuarded,
    onActiveGone: handleDismissError,
    // FAB-05: while a switch is in flight, the fs-watcher must NOT wipe config.configPath — the
    // active pointer is mid-transition to B, and blanking it would strand the swap (and unmount the
    // hero). The lifecycle hook skips the wipe (and defers the delete side-effects) while switching.
    isSwitching,
  });

  // The import window goes first: a clicked tt:// link opens it at the very first start too, and the
  // tour comes back only when nothing was imported there. Whether there is a link or a config is
  // known a moment after the window is drawn; until then its place stays empty, or the tour would
  // flash up and go.
  const firstRun = !importOpen && !welcomeCompleted && !loggedInBefore && !config.configPath;
  const startKnown = linkChecked && configChecked && !deepLinkPendingUrl;
  const showWelcomeTour = (manualWelcomeTour && !importOpen) || (firstRun && startKnown);
  const welcomeTourPending = firstRun && !showWelcomeTour;
  useEffect(() => {
    if (showWelcomeTour) return;
    if (focusServerAddressRef.current) {
      // The login form of the panel puts the cursor into the address by itself, but it did so under
      // the tour, where nothing can take the focus.
      focusServerAddressRef.current = false;
      placeFocus(document.querySelector<HTMLInputElement>("#tabpanel-control [data-server-address]"));
    } else {
      placeFocus(tourOpenerRef.current);
    }
    tourOpenerRef.current = null;
  }, [showWelcomeTour, activeTab]);
  // G-32-8: `notify` is the SnackBar push. Auto-connect uses it for exactly one outcome — it was
  // switched on and the manifest names no server to aim at — which is the only stand-down the user
  // cannot deduce from what they see. Every other outcome goes to activity.log only.
  useAutoConnect({
    config,
    status,
    setStatus,
    setError,
    notify: pushSuccess,
    // WR-01: the launch connect arms the same pending stamp every other window connect uses.
    armLastUsedStamp,
    dropLastUsedStamp,
    i18n,
  });

  // ─── Failover lives in Rust (27 D-06, plan 28-09) ───
  // Phase 12's `useAutoSwitch` engine used to be mounted here: a timer that re-read the active
  // config's frozen pre-connect latency band every N seconds and, after N consecutive breaches,
  // switched to the first candidate below a threshold. It is DELETED. Failover now triggers on a
  // real loss of the tunnel in `connectivity::should_failover` and walks the priority-ordered
  // participating servers in `run_failover_walk` (28-02) — a binary fact the app can actually
  // observe, instead of a latency number this process cannot honestly measure (F26; there is no
  // through-tunnel RTT available to the webview). The switch reaches this window on the existing
  // `vpn-flow` channel with `origin: "failover"` (28-03), and the SAME adoption branch that handles
  // a tray connect re-points `config.configPath` + `tt_config_path` and refreshes the list — so the
  // promotion the old engine did by hand still happens, one seam further down.
  //
  // Do NOT re-mount a frontend poller here. The «Авто-режим» master toggle is no longer read in
  // App.tsx at all: `useAppSettings` mirrors it into `app_settings.json` (28-01) because the Rust
  // monitor runs with no window open and cannot read localStorage.

  // The ACTIVE-config connect (status-panel «Подключить», keyboard shortcut, About/Connection panels)
  // goes through `handleConnect`, which connects `config.configPath`.
  // review #1/#2: guarded by connectInFlightRef — a second activation while the connect itself is in
  // flight is a NO-OP instead of a second vpn_connect. The guard flips synchronously BEFORE the first
  // await and is released in `finally`, so a rejected/failed connect can never wedge the button.
  const connectActiveNow = useCallback(async (): Promise<void> => {
    if (connectInFlightRef.current) return;
    connectInFlightRef.current = true;
    // F28: instant click feedback (same as performSwitch). Cleared in finally.
    setPendingConnectPath(config.configPath || null);
    // F30: a fresh manual connect is not a revert — drop any staged revert notice.
    pendingRevertNoticeRef.current = null;
    // F2: clear any STALE switch-superseded flag before a fresh connect. A cancelled fresh connect
    // that Rust bailed as superseded (performSwitch set switchSupersededRef=true) leaves the flag armed —
    // its consumer (the connecting→disconnected supersede arm) never fires because handleUserCancel sets
    // `disconnecting` first, so the flag would survive and mute the NEXT genuine connect failure's red
    // snackbar. performSwitch already clears on entry; do the same here so no non-switch initiator leaks it.
    switchSupersededRef.current = false;
    try {
      // WR-01: `handleConnect` arms the pending «last used» stamp itself (see `armLastUsedStamp`
      // in the useVpnActions call above), so this connect follows the same rule as a card's fresh
      // connect without a second writer here.
      await handleConnect();
    } finally {
      connectInFlightRef.current = false;
      setPendingConnectPath(null);
    }
  }, [config.configPath, handleConnect]);

  // The status-panel «Подключить», Ctrl+Shift+C and the other window entries of the active config go
  // through the DNS warning first (D-17). No match in the list (no manifest id) connects as before.
  const handleConnectActive = useCallback(async (): Promise<void> => {
    if (connectInFlightRef.current) return;
    const match = config.configPath
      ? dnsGateConfigsRef.current.find((c) => samePath(c.path, config.configPath))
      : undefined;
    if (!match) return connectActiveNow();
    await gateConnect(match.id, match.name, () => {
      void connectActiveNow();
    });
  }, [config.configPath, connectActiveNow, gateConnect]);

  // review #1/#2/#3: the guarded save-and-reconnect («Сохранить и переподключить») — the
  // third MANUAL connect initiator under the same connectInFlightRef. handleReconnect awaits the
  // teardown, so it too has an in-flight window a second activation must not re-enter. Every consumer
  // (VpnContext / ConnectionPanel / RoutingPanel) gets THIS wrapper, never the raw handleReconnect.
  //
  // F6 (17-review): raise `pendingConnectPath` for the SAME span the in-flight guard holds
  // (connectInFlightRef). Without it, the reconnect's `reconnecting`→`connecting` status made the
  // lead ConfigCard (and StatusPanel) render a LIVE «Отмена» whose onDisconnect is
  // handleDisconnectGuarded — which early-returns for the WHOLE span while connectInFlightRef is
  // held, so every click was a silent no-op. Setting pendingConnectPath flips both surfaces to the
  // INERT spinner (they already consume `connectPending`/`pendingConnectPath`) so we never offer a
  // cancel that cannot work. It is released in the SAME finally as connectInFlightRef, so the moment
  // the guard drops (the final connect leg, where a cancel WOULD tear the connect down) the genuine
  // live «Отмена» returns — the working cancel is deliberately NOT weakened, only the dead window is.
  //
  // D-17 (T-36-32 / T-36-35): the reconnect is a window connect too, so it asks about DNS first.
  // The question comes BEFORE any teardown: «Добавить DNS» and Esc leave the saved files and the live
  // session exactly as they are, and only «Подключить всё равно» (or no warning) starts the
  // disconnect→connect. The warning reads the profile as saved, which is why the edit view calls this
  // after the write. `reconnectNow` is the ungated body; nothing but the gate below calls it.
  //
  // D-18: `between` is the optional server-side step the server panel runs while the session is
  // down (the endpoint restart of the verbose-journal switch). A request that carries a step is
  // never held: a held request would run the restart later, at a moment the user no longer sees,
  // so a busy flow drops it unrun and the caller learns that from its own step not having run.
  //
  // FE-03 / FE-08: `before` is the step that must change something only when the reconnect really
  // starts (the planned-restart announcement). It runs once the flow is certain to start, ahead of the
  // teardown. A request that carries it is never held either: a held one would run later without it.
  const reconnectNow = useCallback(async (between?: () => Promise<void>, before?: ReconnectBefore): Promise<void> => {
    // UI-04 / E-03: hold the request instead of dropping it. A backend recovery counts as a flow in
    // flight too: it is not under connectInFlightRef, and the raw handleReconnect ignores a status
    // other than connected / connecting.
    if (
      connectInFlightRef.current ||
      statusRef.current === "recovering" ||
      statusRef.current === "reconnecting"
    ) {
      if (!between && !before) {
        reconnectPendingRef.current = true;
        return;
      }
      // R3-01: a request with a step is dropped unrun, and the caller is told, so it can say that
      // its setting applies on the next connect instead of closing in silence.
      throw new Error(RECONNECT_BUSY);
    }
    connectInFlightRef.current = true;
    setPendingConnectPath(config.configPath || null);
    // F2: clear any stale switch-superseded flag before the save-and-reconnect (same reason as
    // handleConnectActive — a leaked flag would mute this reconnect's own failure snackbar).
    switchSupersededRef.current = false;
    try {
      // WR-01: save-and-reconnect ends in `handleConnect`, which arms the pending «last used» stamp
      // AFTER the teardown, at the point the connect actually starts. Arming here instead would let
      // the teardown's own `disconnected` edge drop the stamp before the reconnect begins: that
      // edge is normally held back by the manual-reconnect guard, but the guard is read when the
      // status updater runs, which can be after the reconnect flow has already released it.
      await handleReconnect(between, before);
    } catch (e) {
      // R2-02: the session moved on while `before` ran (a backend recovery started), so nothing was
      // torn down. Said here, because the DNS-gated path hands no error back to the caller.
      if (e instanceof Error && e.message === RECONNECT_SUPERSEDED) {
        pushSuccess(i18n.t("messages.reconnect_superseded"), "error");
      }
      throw e;
    } finally {
      connectInFlightRef.current = false;
      setPendingConnectPath(null);
    }
  }, [handleReconnect, config.configPath, pushSuccess, i18n]);

  const handleReconnectGuarded = useCallback(async (between?: () => Promise<void>, before?: ReconnectBefore): Promise<void> => {
    // A flow already in flight holds the request (UI-04 / E-03) without asking: the question is asked
    // when the held request runs, so it is never asked twice for one save.
    if (
      connectInFlightRef.current ||
      statusRef.current === "recovering" ||
      statusRef.current === "reconnecting"
    ) {
      return reconnectNow(between, before);
    }
    // D-18: a reconnect that only carries a server-side step changes nothing in the saved profile,
    // so the DNS question about the profile does not apply. It also has to be awaited as one flow:
    // the gate starts the reconnect without waiting for it, which would hide the step's error.
    if (between) return reconnectNow(between, before);
    const match = config.configPath
      ? dnsGateConfigsRef.current.find((c) => samePath(c.path, config.configPath))
      : undefined;
    if (!match) return reconnectNow(undefined, before);
    await gateConnect(match.id, match.name, () => {
      // The gate does not wait for the reconnect, so a `before` that refuses has no caller to tell:
      // its owner reports its own failure. «Отмена» in the gate leaves `before` unrun.
      void reconnectNow(undefined, before).catch(() => {});
    });
  }, [config.configPath, reconnectNow, gateConnect]);

  // UI-04 / E-03: run or drop the held reconnect request once no connect flow is in flight. The
  // flows clear connectInFlightRef / pendingConnectPath / isSwitching in a `finally`, which
  // re-renders and re-runs this effect, so the end of a flow is seen even when the status was
  // already `connected`. While the status is still `connecting` / `recovering` nothing happens
  // yet. `disconnected` / `error` clear the request: the flow failed or the user left, and the
  // next connect reads the files that were just saved. Exactly one reconnect runs for any number
  // of held requests: the flag is cleared before the call.
  useEffect(() => {
    if (!reconnectPendingRef.current) return;
    if (connectInFlightRef.current || isSwitching) return;
    if (status === "connected") {
      reconnectPendingRef.current = false;
      void handleReconnectGuarded();
    } else if (status === "disconnected" || status === "error") {
      reconnectPendingRef.current = false;
    }
  }, [status, pendingConnectPath, isSwitching, handleReconnectGuarded]);

  // Phase 14 (14-04, D-05/D-05-impl): the SHARED revert-to-previous — the silent return to the
  // previous server A when a switch to B fails. Both the manual switch (handleConnectConfig) and the
  // auto switch (handleAutoSwitch) call it with the pre-switch `previousPath` they captured BEFORE
  // promoting the active pointer to B (the promote overwrote config.configPath to B, so A had to be
  // captured first). It:
  //   1. re-points config.configPath back to A INSIDE a view transition (the frosted hero glides
  //      back to A instead of snapping) + restores the tt_config_path marker;
  //   2. reconnects A through the EXISTING switchTo/vpn_connect path (NO new Rust command — D-07),
  //      which also re-marks A as last-used on success (Pitfall 6 — so next-boot auto-connect targets
  //      A, not the failed B);
  //   3. shows a calm notice «Не удалось переключиться на «B»» with the reason of B's failure and the
  //      fact that A is back. It shows ONLY DISPLAY NAMES (D-29 — never the .toml path/password).
  // If the A-reconnect ALSO fails, switchTo lands the status honestly on `error` (a red STATUS badge
  // is legitimate — A genuinely can't connect); we do NOT recurse/loop (Pitfall 3), and the info
  // notice still tells the user we tried to return them to A. The revert is naturally bounded by the
  // switchTo result (well under the 60s connect-timeout watchdog — D-14).
  const revertToPrevious = useCallback(
    async (
      previousPath: string,
      bStillLive: boolean,
      failed: { path: string; reason: string | null },
    ): Promise<void> => {
      if (!previousPath) return;
      // Resolve the friendly display names for the notice (D-29 — names only, never the path). Fall
      // back to a generic «предыдущий сервер» if A's manifest entry can't be found.
      const nameOf = (path: string) => configPingSource.configs.find((c) => samePath(c.path, path))?.name;
      const prevName = nameOf(previousPath) || i18n.t("connection.revert.fallback_name");
      const failedName = nameOf(failed.path) || null;

      // 1. Re-point the active pointer back to A (view-transitioned glide, like the forward promote).
      runViewTransition(() => {
        setConfig((prev) => ({ ...prev, configPath: previousPath }));
      });
      localStorage.setItem("tt_config_path", previousPath);

      // 2. Reconnect A via the existing switchTo/vpn_connect path. If A also fails, switchTo sets
      // status=error itself — we intentionally do NOT revert-again (no loop, Pitfall 3).
      // Phase 14 (FAB-07): pass skipTeardown — the switch to B already settled the connection on
      // error/disconnected, so there is NO live tunnel to tear down. Running switchTo's normal
      // status-gated teardown here would be a spurious second `vpn_disconnect`; worse, if that
      // disconnect REJECTED (transient lock error) the revert would abort without ever reconnecting
      // A. skipTeardown goes straight to vpn_connect(A) — the revert always starts from a settled
      // error/disconnected state, so this is safe.
      // F-1 — DEFENSIVE: the normal revert entry (an `error` terminal edge) has B already
      // settled, so skipTeardown is right. But the last-resort re-park ceiling can fire while B is
      // STILL «Подключение» (a wedged-but-alive B), and a skipTeardown vpn_connect(A) into that
      // R8-active session returns "VPN is already running" (red flash) instead of reverting. So skip
      // the teardown ONLY when B has genuinely settled; if B is still live, tear it down first.
      // R2-2 (re-review): `bStillLive` is derived by the CALLER from the park OUTCOME — NOT a
      // `statusRef` re-read here. On the common `error` edge this continuation runs as a microtask
      // BEFORE React commits the error render, so a re-read would still see the pre-error "connecting"
      // and force a spurious 5s F-4-silenced teardown on every failed switch. The outcome is
      // authoritative: `error` ⇒ settled ⇒ skipTeardown; only a ceiling `timeout` that saw B still
      // live (read fresh in the tick's own macrotask) tears B down first.
      const revertResult = await switchTo(previousPath, { skipTeardown: !bStillLive });

      // 3. WR-02 + F30: STAGE the calm info notice; the status effect commits it
      // only on A's real `connected` edge (never during the amber «Подключение», and never at all if A
      // ALSO fails — the effect drops the staged notice on `error`/`disconnected`, so a calm
      // blue reassurance can never show on top of a red «Ошибка», nor before A is truly back). `ok` here
      // means A's vpn_connect was ACCEPTED (spawn) — necessary but not sufficient; the effect waits for
      // the terminal `connected`. The info tone is NEVER the red banner (D-05).
      if (revertResult.ok) {
        pendingRevertNoticeRef.current = {
          failedName,
          failedPath: failed.path,
          name: prevName,
          reason: failed.reason,
        };
      }
    },
    [
      switchTo,
      configPingSource.configs,
      i18n,
    ],
  );

  // Phase 14 (CR-01 / IN-03): the SINGLE shared switch-orchestration helper that BOTH the manual
  // switch (handleConnectConfig) and the auto switch (handleAutoSwitch) call, so the in-flight guard
  // and the whole switch lifecycle are identical BY CONSTRUCTION — the two handlers can no longer
  // drift apart (the exact CR-01 divergence: handleAutoSwitch used to set only isSwitching and never
  // raised connectInFlightRef, so a manual card tap / keyboard connect / status-panel button could run
  // a SECOND switchTo concurrently with an in-flight auto-switch — two teardown chains over the single
  // shared reconnectResolve, risking a double sidecar spawn / R8 error).
  //
  // The helper:
  //   (a) raises the SAME synchronous connectInFlightRef guard the manual initiators use — so
  //       auto-switch and every manual initiator are now MUTUALLY EXCLUSIVE (an in-flight auto-switch
  //       blocks a manual connect and vice-versa). The ref MUST flip synchronously (not React state)
  //       so the guard is closed within the same event-handler tick, before the first await.
  //   (b) captures previousPath from the LIVE activeConfigPathRef (WR-03), never a memoized closure —
  //       so a failed revert always restores the truly-current active server A even if this handler's
  //       closure lagged the just-committed active path by one render.
  //   (c) clears any stale revert notice + flips isSwitching TRUE synchronously BEFORE runViewTransition
  //       (Pitfall 1: runViewTransition uses flushSync, so a flag set AFTER it misses the captured
  //       frame and the frosted hero flickers one frame down to a resting row).
  //   (d) promotes the active pointer to B inside a View Transition + writes tt_config_path.
  //   (e) FAB-01: REFUSES the switch (early no-op) while status ∈ {reconnecting, recovering} — a
  //       switch there would race the Rust reconnect supervisor's respawn_sidecar (silent
  //       wrong-server / double-spawn). Read from the LIVE statusRef.
  //   (f) FAB-02: awaits switchTo(path) for the SPAWN-ACCEPT, then parks on the REAL terminal
  //       `vpn-status` edge (connected → success + stamp last-used; error/timeout → silent revert).
  //       That is a REAL switch. A fresh connect has no park: it stamps on the same `connected`
  //       edge through `pendingLastUsedStampRef` instead. No connect started here stamps on accept.
  //       switchTo resolving ok:true only means B's PROCESS spawned — a spawned B can still die
  //       never-connected, so the revert must fire on the terminal edge, not on switchTo's return.
  //   (g) clears connectInFlightRef + isSwitching in `finally` — atomically AFTER the whole
  //       switch+revert settles, so the amber lock + hero stay held through the entire revert leg
  //       (FAB-03: the onSettled defensive clear no longer releases the lock while the guard is held).
  //   Returns { accepted } so the auto-switch caller can keep its breach counter on a refused/no-op
  //   tick (FAB-06) — a swallowed verdict must not reset the breach + arm the cooldown.
  const performSwitch = useCallback(
    async (path: string): Promise<{ accepted: boolean }> => {
      // (a) the synchronous in-flight guard — a second switch/connect (manual OR auto) while this one
      // is in flight is a NO-OP. Flipped BEFORE the first await; released in `finally`.
      if (connectInFlightRef.current) return { accepted: false };
      // (e) FAB-01: refuse a switch while the backend reconnect supervisor is running. A manual
      // «Переключиться» (or an auto-switch tick) landing during `reconnecting`/`recovering` races the
      // Rust respawn_sidecar — worst case the UI reads B while traffic still flows through A. Read the
      // LIVE status ref so the refusal is never one render stale. The cards are ALSO visibly locked in
      // these states (ConfigList `locked` extended to reconnecting/recovering), so this is the logic
      // half of the FE closure for FAB-01 (the full Rust generation re-check FAB-R1 is BACKLOGGED).
      if (statusRef.current === "reconnecting" || statusRef.current === "recovering") {
        return { accepted: false };
      }
      connectInFlightRef.current = true;
      // F28: INSTANT click feedback. Flag the target card so it shows a spinner + disabled primary and the
      // whole list locks, RIGHT NOW. Set below the refusal guards (a refused call must not touch it) and
      // above runViewTransition (Pitfall 1 — a set after flushSync skips a frame). Cleared in
      // `finally` for every exit (success / error / supersede / throw), so the spinner can never hang.
      setPendingConnectPath(path || null);
      // (b) capture A from the LIVE ref, not a memoized closure (WR-03).
      const previousPath = activeConfigPathRef.current;
      // (c) clear any stale revert notice + flip the amber flag synchronously (Pitfall 1).
      setRevertNotice(null);
      // F30: also drop any STAGED (pending) revert notice — a fresh switch/connect abandons a prior
      // revert-to-A, so its «…восстановлено» must never land on THIS (possibly different) server's
      // connected edge.
      pendingRevertNoticeRef.current = null;
      // WR-02: likewise abandon a stamp still waiting from an earlier connect (a tray announcement, or
      // a window connect that never settled) — this switch/connect owns the marker from here.
      pendingLastUsedStampRef.current = null;
      // F-7: a fresh switch starts clean — never carry a stale supersede flag into it (which would
      // wrongly mute a real connect-failure snackbar on THIS switch).
      switchSupersededRef.current = false;
      // 3.7 F-SWITCHDEF (F3): a SWITCH (amber «Переключение» + park-and-revert) requires a LIVE tunnel
      // to switch FROM — a previous active path AND a live/in-flight status. A plain connect from a
      // settled disconnected/error state is NOT a switch: it must read the normal «Подключение»
      // (connecting, driven by status), NEVER the amber face, and it has no revert target. Read the
      // LIVE statusRef (the same predicate switchTo uses to decide whether a teardown leg is needed).
      const isRealSwitch =
        Boolean(previousPath) && (statusRef.current === "connected" || statusRef.current === "connecting");
      if (isRealSwitch) setIsSwitching(true);
      try {
        if (path) {
          // (d) promote the active pointer to B inside a View Transition (glide, not snap). Must stay
          // ABOVE the first await so runViewTransition's flushSync captures the before frame.
          runViewTransition(() => {
            setConfig((prev) => ({ ...prev, configPath: path }));
          });
          localStorage.setItem("tt_config_path", path);
        }
        // (f) FAB-02: run the switch for the SPAWN-ACCEPT. stampLastUsed:false for EVERY connect this
        // helper starts — a vpn_connect accept only means B's PROCESS spawned; we must NOT stamp a
        // not-yet-connected (possibly-failing) B as last-used, or a failed connect would move the
        // manifest marker (list order, the tray's choice after a relaunch). We stamp only after the
        // terminal `connected` edge:
        //   - a REAL switch, in the park below (markLastUsed on `connected`);
        //   - a FRESH connect (no live tunnel to switch from, so no park and no revert), through
        //     `pendingLastUsedStampRef`, which the status effect settles on `connected`. It is armed
        //     BEFORE switchTo so a `connected` that lands before the invoke promise resolves still
        //     finds it; a refused or superseded spawn clears it below.
        // (Before WR-02 a fresh connect stamped on accept like the pre-Phase-14 plain connect; that
        // left the window less strict than the tray connect and than a switch.)
        if (!isRealSwitch && path) pendingLastUsedStampRef.current = path;
        const result = await switchTo(path, { stampLastUsed: false });
        // F28 (NIT): clear the instant-feedback flag the moment switchTo returns — by now the live
        // status has flipped to `connecting`, so the card's status face (or the amber `switching` face on
        // a real switch) drives it. This stops a FAILED target from spinning `connectPending` through the
        // whole revert/reconnect leg (it becomes a resting card again on revert). The `finally` still
        // clears too (belt — covers a throw before this point).
        setPendingConnectPath(null);
        if (result.superseded || !result.ok) {
          // No spawn, so there is no attempt for a pending stamp to wait on (WR-02).
          pendingLastUsedStampRef.current = null;
        }
        if (result.superseded) {
          // F-7: a no-spawn supersede (Rust bailed vpn_connect → connecting→disconnected). Mark it
          // so the snack shows the neutral «VPN отключён», not red «Connection failed».
          switchSupersededRef.current = true;
          // 3.5 F-VERDICT (F11): a genuine tray/manual «Отключить» superseded this switch mid-flight —
          // Rust bailed vpn_connect to a clean Disconnected WITHOUT spawning B. Do NOT park on a
          // terminal edge that will never come (the 15s stuck amber «Переключение»), and do NOT revert
          // (reverting would re-fight the user's disconnect and flash a phantom «остались на A» notice
          // on a disconnected app). Just release the lock (finally) and leave the app disconnected.
          return { accepted: true };
        }
        if (!result.ok) {
          // switchTo already failed at spawn-accept (teardown reject / connect throw). A real switch
          // reverts to A; a fresh connect has NO A to revert to — switchTo already set status=error.
          // R2-2: B settled to error at spawn-accept ⇒ skipTeardown (bStillLive=false).
          if (isRealSwitch) await revertToPrevious(previousPath, false, { path, reason: result.reason ?? null });
          return { accepted: true };
        }
        if (!isRealSwitch) {
          // 3.7 F-SWITCHDEF (F3): a fresh connect is NOT a switch — no terminal-edge park, no revert.
          // The status is driven by vpn-status events (Подключение → Подключено/Ошибка), exactly like
          // the pre-Phase-14 plain connect. Last-used is NOT stamped here: `pendingLastUsedStampRef`
          // (armed above) stamps it on the `connected` edge and drops it on `error`/`disconnected`.
          return { accepted: true };
        }
        // B's process spawned. Now park on the REAL terminal edge: the vpn-status listener resolves
        // switchSettleRef with `connected` (B is up) or `error` (B died never-connected). A stuck B
        // that emits NEITHER is bounded by the status-aware SWITCH_SETTLE backstop below.
        let settleTimer: ReturnType<typeof setTimeout> | undefined;
        let settleTicks = 0;
        // R2-2: B's liveness at the deciding TIMEOUT tick, captured with a fresh macrotask statusRef
        // read (not a stale microtask read in the settle continuation). Only consulted for a `timeout`.
        let timeoutBStillLive = false;
        // `reason` is why B failed, as the backend sent it; the revert notice shows it.
        const { terminal, reason } = await new Promise<{
          terminal: "connected" | "error" | "timeout" | "external";
          reason: string | null;
        }>((resolve) => {
          // Wrap the resolver so the D-14 timer is CLEARED the moment the terminal edge (or the
          // timeout itself) settles — a dangling setTimeout would otherwise fire long after the
          // switch is done (and, under fake timers in tests, pollute a later test's timeline).
          // 3.6 F-TRAY: "external" is resolved by the vpn-flow tray-disconnect listener (not by the
          // vpn-status terminal edge) → abort the switch without a revert.
          const settle = (outcome: "connected" | "error" | "timeout" | "external", why?: string) => {
            if (settleTimer !== undefined) clearTimeout(settleTimer);
            settleTimer = undefined;
            switchSettleRef.current = null;
            resolve({ terminal: outcome, reason: why ?? null });
          };
          switchSettleRef.current = settle;
          // F-1: the backstop RE-ARMS while B is still «Подключение» (3.8 delay-green — a healthy
          // http3 B can take ~30-55s to become traffic-ready). Each 15s tick: if the LIVE status is
          // still "connecting", B is alive + warming (a terminal edge would have flipped the status
          // AND resolved this park via the listener), so re-arm — up to SWITCH_SETTLE_MAX_TICKS. Only
          // a tick where the status has LEFT "connecting" (a genuinely wedged B — the watchdog /
          // Terminated will emit `error`), or the ceiling, resolves "timeout" → revert. This never
          // phantom-reverts a warming B onto the wrong card.
          const armTick = () => {
            settleTimer = setTimeout(() => {
              settleTicks += 1;
              if (statusRef.current === "connecting" && settleTicks < SWITCH_SETTLE_MAX_TICKS) {
                armTick();
              } else {
                // R2-2: capture B's liveness HERE (fresh macrotask read) so the revert's skipTeardown
                // is decided by this tick, not a stale statusRef re-read in the settle microtask. A
                // ceiling timeout with B still "connecting" ⇒ B is live ⇒ tear it down first.
                timeoutBStillLive =
                  statusRef.current === "connecting" || statusRef.current === "connected";
                settle("timeout", "connect-timeout");
              }
            }, SWITCH_SETTLE_TIMEOUT_MS);
          };
          armTick();
        });
        if (terminal === "connected") {
          // B actually connected — NOW stamp it last-used (FAB-02: never on a failed B).
          await markLastUsed(path);
        } else if (terminal === "external") {
          // 3.6 F-TRAY (F10/F11): a genuine tray «Отключить» superseded the switch mid-park — the
          // user's disconnect wins (Rust already bailed vpn_connect + wrote Disconnected). Do NOT
          // revert (reverting would re-fight the disconnect and flash a phantom «остались на A»
          // notice). Just release the lock (finally); the app stays disconnected.
        } else {
          // error OR timeout: B failed to reach connected while the switch guard was held — silently
          // revert to A (D-05). The revert re-points config.configPath back to A and reconnects A.
          // R2-2: `error` ⇒ B already settled ⇒ skipTeardown (instant A-reconnect, no false 5s
          // «Отключение»); only a ceiling `timeout` that saw B still live tears B down first.
          const bStillLive = terminal === "timeout" ? timeoutBStillLive : false;
          await revertToPrevious(previousPath, bStillLive, { path, reason });
        }
        return { accepted: true };
      } finally {
        // (g) release the guard + amber flag atomically when the switch (and any revert) has fully
        // settled — held through the ENTIRE revert leg so the hero stays frosted-amber the whole time.
        switchSettleRef.current = null;
        connectInFlightRef.current = false;
        setIsSwitching(false);
        // F28: clear the instant-feedback flag once the connect/switch (and any revert) has fully settled.
        // By now the live status has taken over (connecting/connected/error), so the card's own status
        // face drives it — the pending flag has done its job of covering the pre-`connecting` gap.
        setPendingConnectPath(null);
      }
    },
    [switchTo, revertToPrevious, markLastUsed],
  );

  // Plan 28-09: `handleAutoSwitch` stood here — a thin `performSwitch` wrapper whose ONLY caller was
  // the deleted `useAutoSwitch` engine. It went with it. `performSwitch` and every manual initiator
  // (card tap, keyboard shortcut, status-panel button) are untouched; the Rust failover walk does not
  // route through `performSwitch` at all — it respawns the sidecar itself and tells this window
  // afterwards on the `vpn-flow` channel (28-03).

  useTabPersistence({ activeTab, config, status, connectedSince });
  useActivityLogStartup();
  const { log: activityLog } = useActivityLog();
  // D-05: one calm warning per start when saved passwords could not be moved into the protected store.
  useSecretMigrationNotice(pushSuccess);
  useImportSitesNotice(pushSuccess);

  // C-26: no-config tray «Подключиться» emits a `tray-navigate` event; route the
  // user to the install entry («Панель управления» — ServerPanel's connect/install
  // surface) instead of leaving them on a silent blank/last tab.
  useTrayNavigate(
    useCallback(
      (target: "install") => {
        if (target === "install") goToTab("control");
      },
      [goToTab],
    ),
  );

  // Phase 13 (13-09, Fix 2): clicking the connection notification plate's BODY restores the main
  // window (Rust `restore_main_window`) AND steers here via a `navigate-to-tab` event — the plate
  // is a connection notification, so a body-click should open the Connection tab (not whatever tab
  // the user was last on). We switch the active tab to the emitted target. This works whether the
  // window was closed to tray or just on another tab: the Rust side shows+focuses the window first,
  // then emits this. The × close path does NOT emit (it only hides the plate), so a dismiss never
  // navigates. Only the known "connection" id is honoured — anything else is ignored.
  useNavigateToTab(
    useCallback(
      (tab: string) => {
        if (tab === "connection") goToTab("connection");
      },
      [goToTab],
    ),
  );

  // 3.6 F-TRAY (F10/F11): the tray executes connect/disconnect in Rust (so it works even if the
  // webview is wedged); the window MIRRORS what the tray did via a `vpn-flow` event emitted at the
  // START of tray_vpn_connect / tray_vpn_disconnect. This closes the tray↔app desync the owner hit:
  //   - disconnect@tray DURING a switch → abort the FE's settle-park WITHOUT a revert (the user's
  //     disconnect wins; onExternalDisconnect resolves the park "external" + clears any notice).
  //   - connect@tray → ADOPT the pointer (setConfig + tt_config_path + refresh the list) so the hero
  //     follows the config the tray actually connected, instead of a stale/reverted FE pointer (the
  //     "tray icon green while the tab shows all «Подключить» / no active card" split).
  //
  // Phase 28 (28-03, OQ-1): the SAME branch now also serves `origin: "failover"` — the Rust
  // queue walk recovering on a candidate that is not the origin server. It is the identical
  // problem one layer down: Rust is connected to B while the frontend-owned pointer still says
  // A, so Routing/Settings/the status panel all describe a server the user is no longer on (the
  // desync spelled out at App.tsx:790-803). Rust deliberately does NOT write frontend storage —
  // the switch travels the same direction every other status fact already travels, and the
  // frontend keeps ownership of the pointer.
  //
  // ONE branch, TWO accepted origins — on purpose. Giving failover its own copy of the adoption
  // body is how the two paths drift: a later fix to the tray adoption would silently miss the
  // failover one. Any other origin still early-returns (T-28-11): the payload steers app state,
  // so an unrecognised sender adopts nothing, and `VpnFlowOrigin` makes the accepted set a
  // compile-time closed union rather than a pair of string literals.
  // FB-02 (Phase-28 review): a LIVE ref mirroring the config list, read synchronously by
  // the listener closure below. Same render-time mirror pattern as `statusRef` /
  // `seamlessSwitchActiveRef` above, and for the same reason: putting `configPingSource.configs`
  // in the effect's dependency array would tear down and re-register the `vpn-flow` listener on
  // every ping tick that reshapes the list — and a listener that is momentarily absent is a
  // failover announcement that is silently lost.
  const configsRef = useRef(configPingSource.configs);
  configsRef.current = configPingSource.configs;

  // WR-02 (03.1 review): the pending «last used» stamp (`pendingLastUsedStampRef`, declared next to
  // performSwitch) is written here for a TRAY connect. The tray emits `vpn-flow` before routing
  // resolve, spawn and handshake, so the announcement proves nothing about the server; stamping it
  // there would let an unreachable server, a routing refusal or a spawn error move the manifest
  // marker, which drives the list order and the tray's choice after a relaunch. (Within the session
  // the tray connects the pointer Rust committed at accept, so the marker is not its target there;
  // the launch auto-connect follows the app-level pointer when one is set and usable — WR-05.)

  // G-03.1-5: heal a `tt_config_path` written in the Windows extended-length spelling.
  //
  // 3.0.0's tray door persisted the canonical `\\?\C:\…` form as the active pointer. Comparisons
  // already treat it as the same file as its card (normalizePath strips the prefix); this effect
  // only stops the stale spelling from travelling further — into vpn_connect's stored pointer and
  // back out through the tray — by rewriting it to the manifest entry's own spelling once the
  // list has loaded.
  //
  // Deliberately narrow: only the verbatim prefix, checked on the RAW string, and only when a
  // listed config matches. A pointer that differs merely in separators or case is left alone
  // (useAutoConnect hands the app's own spelling to vpn_connect and that behaviour is pinned),
  // and a pointer matching nothing is left as stored.
  useEffect(() => {
    const current = config.configPath;
    if (!current || !(current.startsWith("\\\\?\\") || current.startsWith("//?/"))) return;
    const match = configPingSource.configs.find((c) => samePath(c.path, current));
    if (!match || match.path === current) return;
    setConfig((prev) => (prev.configPath === current ? { ...prev, configPath: match.path } : prev));
    localStorage.setItem("tt_config_path", match.path);
  }, [configPingSource.configs, config.configPath]);

  // `vpn-flow` events are handled one at a time, in arrival order (WR-02). The connect handler
  // awaits a save, so without the queue a later `disconnect` would run first and the connect would
  // then arm a pending last-used stamp for a connection that is already gone. The queue lives in a
  // ref so it survives the listener being registered again.
  const vpnFlowQueueRef = useRef<Promise<void>>(Promise.resolve());
  useEffect(() => {
    const inOrder =
      (handler: (event: { payload: VpnFlowEvent }) => Promise<void>) =>
      (event: { payload: VpnFlowEvent }) => {
        vpnFlowQueueRef.current = vpnFlowQueueRef.current.then(() => handler(event)).catch(() => {});
      };
    const unlistenPromise = listen<VpnFlowEvent>(
      VPN_FLOW_EVENT,
      inOrder(async (event) => {
        const { action, origin, configPath } = event.payload || {};
        if (origin !== "tray" && origin !== "failover") return;
        if (action === "disconnect") {
          // A tray disconnect ends the attempt the pending stamp belonged to (WR-02).
          pendingLastUsedStampRef.current = null;
          onExternalDisconnect();
        } else if (action === "connect" && configPath) {
          // The notice is about the server before this one, as in `performSwitch`.
          setRevertNotice(null);
          pendingRevertNoticeRef.current = null;
          // Phase 37 (D-15, E-04): Routing reloads its rules when the active path moves, so edits still
          // pending are written first. saveAll only: the walk (or the tray) is already connecting, and
          // a reconnect from here would tear that connection down again. The move happens either way
          // (the tunnel already switched); a failed save is shown and Routing then reloads from disk.
          // Open editor windows (connection editor, user edit window, Fail2ban) are left alone on
          // purpose: nothing here saves, closes or remounts them, so their drafts survive the move.
          if (!samePath(configPath, activeConfigPathRef.current)) {
            await settleWithin(
              saveBeforeAutomaticSwitchRef.current(origin).catch(() => false),
              AUTOMATIC_SWITCH_SAVE_LIMIT_MS,
            );
          }
          setConfig((prev) => ({ ...prev, configPath }));
          localStorage.setItem("tt_config_path", configPath);
          // WR-06 (28-REVIEW) — the FRONTEND sibling of blocker CR-01. CR-01 fixed the BACKEND's
          // own record of the live config (`AppState.config_path`, committed in `respawn_sidecar`);
          // this is the OTHER pointer the same failover left stale — the manifest's "last used"
          // marker, which is a file on disk, not session state.
          //
          // What breaks without it: the walk moves A→C and this window adopts C for the session,
          // but the manifest still records A. Two consequences, both real:
          //   1. The manifest still marks A as the last used server, so any consumer of the marker
          //      (the tray, the launch target) keeps pointing at the dead A while the app runs on C.
          //      The «Подключение» list is manifest order, and its live lift is display-only.
          //   2. `useAutoConnect` resolves its launch target from the manifest marker, preferring
          //      the app-level pointer only when that pointer is usable (the WR-05 reconciliation:
          //      `tt_config_path` set AND still listed in the manifest). Whenever it is not —
          //      cleared storage, or an active path that has left the manifest — the restart
          //      resumes A, the server the app just failed away from, and burns a whole fresh
          //      failover walk to get back to C.
          // Adopting a connect IS a use of that server, so the persisted marker moves with it.
          //
          // Deliberately inside the SHARED branch, so it covers `tray` as well as `failover`: a
          // tray connect is just as much a use of that server, `performSwitch` already moves the
          // marker for a manual switch or a window connect (on the terminal edge), and stamping only
          // one origin is exactly how the paths drift apart (the reason this branch is shared in the
          // first place).
          //
          // WHEN it stamps differs by origin (WR-02). A failover candidate has ALREADY connected
          // when Rust announces it, so it stamps at once. A tray connect is announced at the
          // START of the attempt, so it only records the path here; the status effect below stamps
          // it on the terminal `connected` edge (the same pending-stamp mechanism a fresh connect
          // from the window uses, and the same edge a real switch stamps on) and drops it on
          // `error`/`disconnected` so a failed attempt leaves the previous marker untouched.
          //
          // Fire-and-forget like every other caller: `markLastUsed` never rejects (best-effort —
          // the marker is bookkeeping) and no config content crosses, only a manifest id (D-29).
          // The refresh below may therefore re-read the pre-stamp order; that is cosmetic and
          // self-heals on the next list read, whereas awaiting here would hold the pointer
          // adoption behind two IPC round-trips.
          if (origin === "tray") {
            pendingLastUsedStampRef.current = configPath;
          } else {
            void markLastUsed(configPath);
          }
          connectionPanelRef.current?.refresh();
          // FB-02 (D-04 conformance): announce an AUTOMATIC switch in the window too.
          //
          // D-04 says «announce EVERY automatic switch, whether or not the window is open», and
          // the desktop notification carries it — but `notify::maybe_fire` suppresses that
          // notification whenever the main window is visible and not minimized, on the recorded
          // premise that «the FE snackbar already reports this transition». For THIS transition
          // that premise was false: this branch only re-pointed state, and no in-window surface
          // rendered the autoSwitched copy anywhere. Net effect with the window open: the hero
          // card silently morphed into a different server — a different exit country — with no
          // explanation at all. The two surfaces are now genuinely complementary again: the
          // desktop notification when the window is away, this snackbar when it is in front.
          //
          // Only for `failover`. A TRAY connect is something the user just did by hand; telling
          // them they did it would be noise, and the tray path is not what D-04 is about.
          if (origin === "failover") {
            const match = configsRef.current.find((c) => samePath(c.path, configPath));
            pushSuccess(
              match?.name
                ? i18n.t("messages.auto_switched", { name: match.name })
                // The list can be mid-refresh, or the config may have left the manifest. Say the
                // true thing without a name rather than inventing one or saying nothing —
                // «somewhere else» is still the fact the user needs.
                : i18n.t("messages.auto_switched_unnamed"),
            );
          }
        }
      }),
    );
    return () => {
      unlistenPromise.then((unlisten) => unlisten());
    };
  }, [onExternalDisconnect, pushSuccess, i18n, markLastUsed]);

  // WR-02: settle the pending «last used» stamp (a tray connect's, or a fresh window connect's) on
  // the status it reaches.
  //   - `connected`: the server really answered → stamp it, but only while it is still the active
  //     config, so a stale announcement can never mark a config the window has since left.
  //   - `error` / `disconnected`: the attempt failed or was cancelled → forget it; the previous
  //     marker stays.
  // The effect runs only when the status VALUE changes (`markLastUsed` is a stable callback), so it
  // settles the stamp on the next edge that differs from the previous status; it does not depend on
  // when the announcement or the connect start lands relative to a `connecting` status. If one
  // render batches an attempt's whole `connecting` → `error` run and the previous status was already
  // `error`, the effect never sees an edge. The window's own connects therefore drop their stamp
  // explicitly when `vpn_connect` is refused (`dropLastUsedStamp`, called from `handleConnect` and
  // the launch auto-connect, and `performSwitch` clears its own), so a refused window connect does
  // not depend on an edge. What can still linger is a tray connect that ends in that same
  // no-edge batch. That cannot mark a wrong server: a lingering stamp is used only at a later
  // `connected` while its path is still the active config (that server did connect), and otherwise
  // it is dropped by the active-path check, by the next `error`/`disconnected` edge, or by the next
  // performSwitch, which clears it on entry.
  // The opposite trade-off: an unrelated `disconnected` between the arm and `connected` drops the
  // stamp; the marker then simply stays where it was.
  useEffect(() => {
    const pending = pendingLastUsedStampRef.current;
    if (!pending) return;
    if (status === "connected") {
      pendingLastUsedStampRef.current = null;
      if (samePath(pending, activeConfigPathRef.current)) void markLastUsed(pending);
    } else if (status === "error" || status === "disconnected") {
      pendingLastUsedStampRef.current = null;
    }
  }, [status, markLastUsed]);

  // ─── Log viewing ───
  // Logs are surfaced exclusively through the in-window LogPanel overlay
  // (toggled by the title-bar Terminal button, see showLogs above). An earlier
  // dev-only separate-webview approach (a `open_log_window` Rust command bound to
  // Ctrl+Shift+L) was removed: a second OS window blocked the main window's event
  // loop (froze connect/disconnect/drag/exit) and its shortcut collided with the
  // language toggle. The in-window overlay cannot block the event loop.

  // Phase 11 (11-06): the multi-config Connection tab connects/switches an ARBITRARY config
  // path (the lead card or any inactive card), not just the app-level `config.configPath`.
  // `switchTo` (useVpnActions) does the disconnect-then-connect + marks the manifest
  // last-used; here we also promote the chosen path to the app-level active config +
  // localStorage so the rest of the single-config surface (Routing/Settings/status panel,
  // tt_config_path) stays consistent with what the user just connected. The optimistic
  // promote happens up front; if the connect ultimately errors, the status reflects it but
  // the active-config pointer still points at the user's intended config (matching the old
  // connect path, which also set the path before awaiting).
  // Phase 14 (CR-01 / IN-03): the MANUAL switch/connect (a card's «Переключиться» / «Подключить» on
  // the «Подключение» tab) is a thin wrapper over performSwitch. All of the guard + lifecycle
  // (synchronous connectInFlightRef, isSwitching set-before-runViewTransition + finally-clear, the
  // View Transition promote, and the D-05 revert-on-failure) now lives in performSwitch, so the manual
  // and auto paths cannot drift. A manual «Подключить» with no live tunnel also passes here; the amber
  // face only shows on the LIVE lead card, so a cold connect (no prior hero) reads as a normal connect.
  //
  // D-17: every connect of a chosen profile goes through the DNS warning first (plan 36-16). A path
  // with no manifest id connects as before.
  const connectPastDnsWarning = useCallback(
    (path: string, proceed: () => void): void => {
      const match = connectInFlightRef.current
        ? undefined
        : dnsGateConfigsRef.current.find((c) => samePath(c.path, path));
      if (!match) {
        proceed();
        return;
      }
      void gateConnect(match.id, match.name, proceed);
    },
    [gateConnect],
  );
  // This ONE handler is behind a card's «Подключить» and «Переключиться».
  const handleConnectConfig = useCallback(
    (path: string): void =>
      connectPastDnsWarning(path, () => {
        void performSwitch(path);
      }),
    [connectPastDnsWarning, performSwitch],
  );

  // «Включить HTTP/3 и подключиться»: the way out next to a failure of HTTP/2 alone. The protocol is
  // the user's choice (PROJECT.md, 2026-10-28), so the app never makes this step by itself. The
  // profile is written last, when both questions before a connect are answered: a cancelled one
  // leaves it as it was. HTTP/2 is not lost, the core falls back to it from an HTTP/3 profile.
  const enableHttp3AndConnect = useCallback(
    async (path: string): Promise<void> => {
      if (connectInFlightRef.current) return;
      // A question can stay open while the connection drops. `performSwitch` refuses then, and a
      // profile that is already changed would say nothing about it.
      if (statusRef.current === "reconnecting" || statusRef.current === "recovering") {
        pushSuccess(i18n.t("errors.wait_for_reconnect"), "error");
        return;
      }
      try {
        await invoke("save_client_config", {
          configPath: path,
          config: { endpoint: { upstream_protocol: "http3" } },
        });
      } catch {
        pushSuccess(i18n.t("errors.action.save_settings"), "error");
        return;
      }
      activityLog("USER", "connection.http3_enabled source=failure_notice", "App");
      await performSwitch(path);
    },
    [performSwitch, pushSuccess, i18n, activityLog],
  );
  const handleTryHttp3 = useCallback(
    (path: string): void =>
      requestServerSwitch(path, () => connectPastDnsWarning(path, () => void enableHttp3AndConnect(path))),
    [requestServerSwitch, connectPastDnsWarning, enableHttp3AndConnect],
  );
  // ─── Shell action callbacks ───
  // Phase 11: handleClearConfig (the old single-config "remove config" action wired into
  // the legacy ConnectionPanel) is no longer surfaced — config removal moves to the
  // per-card delete flow (delete_config) in a later wave.
  // IN-18: the CONFIG drop path is now handled by handleImportedConfigDrop below (App-level,
  // behind the shouldActivateConfig guard) — NOT useAppShellActions.handleDropConfig, which
  // unconditionally promoted the dropped file to the active config even mid-connection (gap F:
  // the live card vanished). Only the routing drop still uses the shell-actions hook.
  const { handleDropRouting } = useAppShellActions({
    status,
    setStatus,
    setConfig,
    setWizardKey,
    setConnectionKey,
    setRoutingKey,
    setActiveTab,
  });

  // IN-18 (gap F): an import ADDS a config to the manifest — it must NEVER steal which config
  // is active while a tunnel is live (P11-02). Promote the imported config to the app-level
  // active config ONLY when there is no active config AND the VPN is idle (the SAME gate the
  // install wizard uses, shouldActivateConfig). Otherwise leave the live connection's active
  // pointer untouched and just refresh the card list so the new card appears below. Shared by
  // BOTH import routes (drag-drop + the import modal); without this guard, dropping/importing a
  // config while connected repointed activeConfigPath and the connected lead card disappeared.
  const promoteImportedConfig = useCallback(
    (configPath: string) => {
      if (configPath) {
        const hasActiveConfig = Boolean(config.configPath);
        const vpnConnected = status !== "disconnected" && status !== "error";
        if (shouldActivateConfig({ hasActiveConfig, vpnConnected })) {
          setConfig((prev) => ({ ...prev, configPath }));
          localStorage.setItem("tt_config_path", configPath);
          localStorage.removeItem("tt_config_cleared");
        }
      }
      // Always refresh the manifest list so the newly-added card (or copy) appears, regardless
      // of whether it was promoted to active.
      connectionPanelRef.current?.reload();
      setConnectionKey((k) => k + 1);
      // The welcome tour ends with the question where a config comes from. One that was dropped on
      // the tour or came with a clicked link has answered it.
      endWelcomeTour();
    },
    [config.configPath, endWelcomeTour, status],
  );

  // Drag-drop config import: promote (guarded) + show the «Подключение» tab so the user sees
  // the new card. (Routing drops still go through handleDropRouting.)
  const handleImportedConfigDrop = useCallback(
    (configPath: string) => {
      promoteImportedConfig(configPath);
      setActiveTab("connection");
    },
    [promoteImportedConfig],
  );

  // 19-04 (Q3 / D-09): a drag-drop CONFIG batch that partly fails routes here — open the ImportModal
  // seeded with the partial (failed list + «Повторить»), the SAME rich in-modal UX as the file-picker
  // path, instead of a burst of per-file flyaway error toasts. The successful configs are already
  // promoted via handleImportedConfigDrop above. deeplink-never-auto holds: opening the modal seeded
  // with a REPORT never auto-imports; «Повторить» re-runs the SAME dropped files only (T-19-31). The
  // setters are stable, so this callback is identity-stable (empty deps).
  const handleConfigDropPartial = useCallback((partial: SeededPartial) => {
    setSeededPartial(partial);
    setActiveTab("connection");
    setImportOpen(true);
  }, []);

  // Keyboard shortcuts (Ctrl+Shift+C = connect, Ctrl+1..5 = navigate, etc.)
  useKeyboardShortcuts({
    onToggleConnect: useCallback(() => {
      // Phase 14 (CR-02): do NOT let a keyboard toggle issue a disconnect (or a connect) while a
      // switch is in flight. During a switch the status legitimately passes through `connected`
      // transiently (A is still up during B's teardown; on a revert A reconnects back to
      // `connected`), so a Ctrl+Shift+C in that window would fire handleDisconnect() mid-switch —
      // the extra `disconnected` event would resolve the SHARED reconnectResolve early, so switchTo
      // proceeds to vpn_connect before the sidecar it expected to tear down is actually gone (double
      // spawn / R8 «VPN is already running»). Gating on isSwitching || connectInFlightRef makes the
      // toggle inert for the whole switch — the lock re-enables atomically when the switch settles.
      // (The StatusPanel/Connection disconnect buttons are already locked via ConfigList's
      // `locked={isSwitching}`; the tray/backend disconnect is Rust-owned and out of FE scope.)
      if (isSwitching || connectInFlightRef.current) return;
      if (status === "connected") handleDisconnect();
      else if (status === "disconnected" && config.configPath) handleConnectActive();
    }, [status, config.configPath, handleConnectActive, handleDisconnect, isSwitching]),
    onNavigate: pickTab,
    onToggleTheme: toggleTheme,
    onToggleLanguage: toggleLanguage,
  });

  // ─── File drag-and-drop ───
  const { isDragging } = useFileDrop({
    status,
    onConfigImported: handleImportedConfigDrop,
    onRoutingImported: handleDropRouting,
    pushSuccess,
    // 19-04 (Q3 / D-09): a config-partial drop opens the ImportModal seeded with the failed list +
    // «Повторить» — the SAME rich in-modal UX as the picker path — instead of per-file flyaway toasts.
    onConfigPartial: handleConfigDropPartial,
    // WR-05 (19-fix): block document drops while an ImportModal batch is in flight so a drop can't
    // interleave with the running pipeline. Drops while the modal is open but idle stay allowed.
    isBusy: importLoading,
    // IN-16: gate the accepted drop format per tab («Подключение» → .toml only, «Маршрутизация»
    // → .json only) so the overlay label is truthful and a wrong-tab file is rejected clearly.
    // The welcome tour takes what «Подключение» takes, whatever tab lies under it.
    activeTab: showWelcomeTour ? "connection" : activeTab,
  });

  const hasConfig = !!config.configPath;
  const showStatusPanel = hasConfig && activeTab !== "control";
  // Phase 19 (19-01 Bug 1 / D-01/D-02): a LIVE connection error must be visible in-app on EVERY
  // tab — including the Control Panel tab, where showStatusPanel is false. With the window open the
  // desktop error plate is also suppressed (notify.rs visibility gate), so on the control tab a
  // connection error was invisible in-app (only the tray went red). Bypass the control-tab gate for
  // the ERROR case ONLY (Q1 = FE route): a non-error status still shows no panel on control. The
  // error-state StatusPanel never runs the uptime ticker (it ticks only while `connected`), so this
  // second mount cannot spin up a rival ticker — the IN-11 single-live-ticker discipline holds. Its
  // × acknowledges through the same StatusPanel.handleDismiss → clear_vpn_error → gray tray path.
  const showControlTabError = hasConfig && activeTab === "control" && status === "error";

  const vpnContextValue = useMemo(
    () => ({
      status,
      connectedSince,
      configPath: config.configPath,
      vpnMode,
      onConnect: handleConnectActive,
      // BUG-A2 (17-uat): the race-safe user «Отмена»/«Отключить» — gated on the reconnectResolve latch
      // (armed only during a switch/save-and-reconnect teardown), NOT on connectInFlightRef, so a plain
      // connect can be cancelled while a mid-teardown cancel stays inert (no early latch resolve).
      onDisconnect: handleUserCancel,
      onReconnect: handleReconnectGuarded,
    }),
    [status, connectedSince, config.configPath, vpnMode, handleConnectActive, handleUserCancel, handleReconnectGuarded],
  );

  // IN-11 (06-review): the tabpanels stay MOUNTED (hidden via opacity/visibility, not
  // unmounted), and statusPanelNode is consumed by three of them (Settings / About, and the
  // Control Panel for a live error — 19-01). «Подключение» takes none: its cards carry the status,
  // and it shows its own D-06 missing-password block. StatusPanel runs a per-instance 1s uptime ticker (UptimeCounter) while
  // connected, so sharing one node across three mounted panels spun up THREE concurrent
  // tickers. Each consumer below takes the node ONLY when its own tab is active
  // (statusPanelFor), so exactly one StatusPanel — and one ticker — is ever live. Uptime is
  // derived from connectedSince, so the remount on tab-switch shows no glitch.
  // 19-01 (D-01/D-02): mount the node when the normal tab gate allows it OR when a live connection
  // error must surface on the control tab. statusPanelFor(tab) still gates each consumer to its own
  // active tab, so exactly one StatusPanel (and at most one ticker) is ever live.
  const statusPanelNode = showStatusPanel || showControlTabError ? (
    <StatusPanel
      status={status}
      error={error}
      connectedSince={connectedSince}
      onConnect={handleConnectActive}
      // BUG-A2 (17-uat): the StatusPanel «Отключить»/«Отмена» uses the race-safe user cancel. It fires
      // for a connected «Отключить» (isSwitching false, reconnectResolve null → proceeds) and a live
      // «Отмена» during connecting/recovering; it is INERT only during a switch/save-and-reconnect
      // teardown (reconnectResolve armed) so it can never resolve the shared latch early.
      onDisconnect={handleUserCancel}
      reconnectProgress={reconnectProgress}
      // F28 (fix-all-paths): the StatusPanel «Подключить» (Settings/About tabs) shows the instant
      // spinner too.
      connectPending={pendingConnectPath != null}
      // BUG-A2 (17-uat): thread the FE-only switching flag so the live «Отмена» is hidden during a
      // seamless switch's `connecting` leg (where handleUserCancel is inert) — no dead button.
      switching={isSwitching}
      // 36-15 (D-15): the saved servers, so the exhausted-walk notice names the ones it tried.
      configs={configPingSource.configs}
      // D-06: the active profile's path (read at click time) and the «Ввести пароль» handler.
      activeConfigPath={config.configPath}
      onEnterPassword={handleEnterPassword}
      passwordCheckKey={passwordCheckKey}
      offersHttp3={errorState.offersHttp3}
      onTryHttp3={handleTryHttp3}
    />
  ) : null;
  const statusPanelFor = (tab: AppTab) => (activeTab === tab ? statusPanelNode : null);

  return (
    <VpnProvider value={vpnContextValue}>
    <ConfirmDialogProvider>
    <div
      className="h-screen flex flex-col"
      style={{ backgroundColor: "var(--color-bg-primary)", color: "var(--color-text-primary)" }}
    >
      {/* Title bar — brand + logs toggle + window controls.
          The logs button lands in the title bar's right-side controls slot
          (which excludes the drag region), BEFORE WindowControls. It toggles
          the in-window LogPanel overlay. It is the ONLY trigger — no keyboard
          shortcut is added (Ctrl+Shift+L already toggles language, see
          useKeyboardShortcuts.ts). */}
      <TitleBar>
        <button
          type="button"
          onClick={() => setShowLogs((v) => !v)}
          aria-label={i18n.t("logs.toggle_aria")}
          aria-pressed={showLogs}
          title={i18n.t("logs.toggle_aria")}
          className="flex items-center justify-center w-8 h-8 transition-colors outline-none focus-visible:shadow-[var(--focus-ring)] hover:bg-[var(--color-bg-hover)]"
          style={{
            color: showLogs
              ? "var(--color-accent-interactive)"
              : "var(--color-text-muted)",
            backgroundColor: showLogs ? "var(--color-accent-tint-10)" : undefined,
          }}
        >
          <Terminal className="w-4 h-4" />
        </button>
        <WindowControls />
      </TitleBar>

      {/* Phase 14 (F6, 14-UAT): the calm switch-failed-reverted notice USED to render here as a
          floating window-level banner. It now renders EMBEDDED inside the lead ConfigCard (threaded
          `revertNotice` → ConnectionPanel → ConfigList → ConfigCard), matching the Storybook
          «switch-failed-reverted» design. The `revertNotice` state + `setRevertNotice(null)` dismiss
          still live here in App; only the render LOCATION moved into the active card. */}

      {/* Content area */}
      <div
        inert={showWelcomeTour || welcomeTourPending}
        className="flex-1 min-h-0 overflow-hidden relative"
        style={{
          maxWidth: 1000,
          width: "100%",
          margin: "0 auto",
          transition: "padding var(--transition-fast) var(--ease-out)",
        }}
      >
        {/* Control Panel */}
        <div
          role="tabpanel"
          id="tabpanel-control"
          aria-labelledby="tab-control"
          tabIndex={0}
          className="h-full flex flex-col overflow-hidden"
          style={{
            position: activeTab === "control" ? "relative" : "absolute",
            inset: activeTab === "control" ? undefined : 0,
            opacity: activeTab === "control" ? 1 : 0,
            visibility: activeTab === "control" ? ("visible" as const) : ("hidden" as const),
            transition: "opacity var(--transition-fast)",
          }}
          aria-hidden={activeTab !== "control"}
        >
          {/* 19-01 (D-01/D-02): the in-app connection-error surface on the Control Panel tab.
              statusPanelFor("control") yields the StatusPanel node ONLY when a live error is on
              (showControlTabError) — a non-error status renders nothing here (the tab keeps its
              normal panel-free layout). Its × acknowledges via StatusPanel.handleDismiss →
              clear_vpn_error → gray tray, identical to the other tabs. */}
          {statusPanelFor("control")}
          <PanelErrorBoundary onNavigateHome={() => setActiveTab("control")} panelName="Control Panel">
            <ControlPanelShownProvider value={activeTab === "control"}>
              <ControlPanelPage
                key={controlKey}
                onConfigExported={(path) => {
                  void (async () => {
                    // Same reason as the vpn-flow adoption: Routing reloads on a path change (D-15).
                    if (!samePath(path, activeConfigPathRef.current)) {
                      await saveBeforeAutomaticSwitch("export").catch(() => false);
                    }
                    setConfig((prev) => ({ ...prev, configPath: path }));
                    localStorage.setItem("tt_config_path", path);
                    setConnectionKey((k) => k + 1);
                  })();
                }}
                onSwitchToSetup={() => {
                  // Remount wizard so it picks up freshly-written localStorage step/mode.
                  setWizardKey((k) => k + 1);
                  // UAT (06-uat fix 9): record the launching tab so the overlay is only
                  // visible here — a background install no longer covers other tabs.
                  setWizardLaunchTab("control");
                  // Activate the wizard overlay (UAT 2026-05-20: «Установить»
                  // must actually launch the install flow, not just nav-noop).
                  setWizardActive(true);
                }}
                onNavigateToSettings={() => {
                  setActiveTab("settings");
                }}
                onSidecarUpdateChange={setHasSidecarUpdate}
              />
            </ControlPanelShownProvider>
          </PanelErrorBoundary>
        </div>

        {/* Connection */}
        <div
          role="tabpanel"
          id="tabpanel-connection"
          aria-labelledby="tab-connection"
          tabIndex={0}
          className="h-full flex flex-col overflow-hidden"
          style={{
            position: activeTab === "connection" ? "relative" : "absolute",
            inset: activeTab === "connection" ? undefined : 0,
            opacity: activeTab === "connection" ? 1 : 0,
            visibility: activeTab === "connection" ? ("visible" as const) : ("hidden" as const),
            transition: "opacity var(--transition-fast)",
          }}
          aria-hidden={activeTab !== "connection"}
        >
          <PanelErrorBoundary onNavigateHome={() => setActiveTab("control")} panelName="Connection">
            {/* Phase 11 (11-06): the Connection tab is now FULLY wired. ConnectionPanel owns
                the multi-config list + the per-config edit modal + delete/duplicate/rename
                (via the Wave-1 manifest commands) and routes connect/switch/disconnect through
                the VPN actions passed here. The lead card carries the live status; an inactive
                card's «Переключиться» calls switchTo. The empty-no-configs state lives inside
                ConfigList. */}
            <MultiConfigConnectionPanel
              ref={connectionPanelRef}
              onImport={() => {
                // A normal (picker/link) open must never inherit a stale drag-drop seed (19-04).
                setSeededPartial(null);
                setImportOpen(true);
              }}
              status={status}
              // Session uptime for the connected lead card's live ticking counter (the wire that
              // was missing since Phase 11 — the card slot + Storybook existed, the data did not).
              connectedSince={connectedSince}
              activeConfigPath={config.configPath}
              onConnect={(path) => requestServerSwitch(path, () => handleConnectConfig(path))}
              // BUG-A2 (17-uat): the lead card's «Отключить»/«Отмена» uses the race-safe user cancel.
              // ConfigList already locks the card via `locked={isSwitching}`; this handler is the logic
              // half — gated on the reconnectResolve latch so a plain connect's «Отмена» works while a
              // switch/save-and-reconnect teardown cancel stays inert (never resolves the shared latch).
              onDisconnect={handleUserCancel}
              onSwitchTo={(path) => requestServerSwitch(path, () => handleConnectConfig(path))}
              onReconnect={handleReconnectGuarded}
              // Phase 14 (D-12): thread the FE-only switching flag so ConfigList can OR it into the
              // leadIsLive gate — the frosted hero survives the transient teardown `disconnected`.
              isSwitching={isSwitching}
              // F28: the just-clicked connect target — instant spinner/lock feedback before status lands.
              pendingConnectPath={pendingConnectPath}
              // F6 (14-UAT): the switch-failed-reverted notice renders EMBEDDED inside the lead card
              // (via ConfigList→ConfigCard), not as a floating window-level banner.
              revertNotice={revertNotice}
              onRevertDismiss={() => setRevertNotice(null)}
              onTryHttp3={handleTryHttp3}
              // 12-07: reuse the App-level single config-list + ping source (one inactive-ping loop
              // shared with the auto-switch engine — no rival loop, T-12-14).
              source={configPingSource}
              // F20 (14-UAT round 2): thread the reconnect attempt progress so the lead card shows
              // «Переподключение · Попытка N из M» (the backend already emits attempt/max; StatusPanel
              // rendered it but the redesigned Connection tab surface is the ConfigList lead card).
              reconnectProgress={reconnectProgress}
              // The reason of a failed connect stays above the list until it is closed or a new
              // connect starts. D-06: the missing-password block stands in for it for that error.
              error={error}
              offersHttp3={errorState.offersHttp3}
              onDismissError={handleDismissError}
              isPasswordMissingError={errorState.isPasswordMissing}
              onConfigSaved={handleConfigSaved}
            />
            {/* Production ImportModal (Phase 11, Plan 04) — the SINGLE point through which a
                config is added (two tiles / link / drag, errors-in-modal, host+user
                duplicate resolution). The deep-link pre-fill seeds the link field but the
                import fires only on an explicit click (deeplink-never-auto). On success the
                imported path is appended to the manifest by the backend import path; here we
                promote it to the app-level active config + reload the card list. */}
            <ImportModal
              isOpen={importOpen}
              // C-22 / D-14: pre-fill with the deep-link URL when present (prefill only —
              // the import never fires automatically). undefined for a manual open.
              initialUrl={deepLinkUrl ?? undefined}
              isDragging={isDragging}
              // Phase 14 (D-13): lock the import while a switch is in flight — a mid-switch import
              // could add + auto-promote a competing flow that races the swap.
              isSwitching={isSwitching}
              // 19-04 (Q3 / D-09): open DIRECTLY into the rich partial view when a config-partial drop
              // seeded it (failed list + «Повторить») — the SAME UX as the picker path.
              seededPartial={seededPartial}
              // WR-05 (19-fix): mirror the modal's in-flight batch state so useFileDrop can gate
              // drops that would interleave with a running import pipeline.
              onLoadingChange={setImportLoading}
              onClose={() => {
                setImportOpen(false);
                // Clear the stale deep-link URL so a later manual open is not pre-filled.
                setDeepLinkUrl(null);
                // Clear the drag-drop seed so a later open is not stale-seeded into the partial view.
                setSeededPartial(null);
              }}
              onImported={(path) => {
                // IN-18 (gap F): promote the imported config to active ONLY when safe (no active
                // config + VPN idle) — never steal a live connection's active pointer. Always
                // reloads the list so the new card (or copy) appears. The backend import already
                // appended the manifest entry (no add_config here — that would double-add).
                //
                // CR-01 (19-fix): PROMOTE ONLY — the modal decides when to close. It already calls
                // onClose() on every FULL-success path (single import + full-success batch both do
                // `resetState(); onClose();`), and App's onClose clears deepLinkUrl/seededPartial.
                // A PARTIAL batch must STAY in-modal (D-09) so the user sees the failed list +
                // «Повторить»; closing here (the old `setImportOpen(false)`) tore the modal down
                // mid-report through the picker door and leaked stale partial state into the next
                // open. Removing the close/clear here is what makes the picker partial view reachable.
                promoteImportedConfig(path);
              }}
            />
          </PanelErrorBoundary>
        </div>

        {/* Routing */}
        <div
          role="tabpanel"
          id="tabpanel-routing"
          aria-labelledby="tab-routing"
          tabIndex={0}
          className="h-full flex flex-col overflow-hidden"
          style={{
            position: activeTab === "routing" ? "relative" : "absolute",
            inset: activeTab === "routing" ? undefined : 0,
            opacity: activeTab === "routing" ? 1 : 0,
            visibility: activeTab === "routing" ? ("visible" as const) : ("hidden" as const),
            transition: "opacity var(--transition-fast)",
          }}
          aria-hidden={activeTab !== "routing"}
        >
          <PanelErrorBoundary onNavigateHome={() => setActiveTab("control")} panelName="Routing">
            <RoutingPanel
              key={routingKey}
              configPath={config.configPath}
              status={status}
              vpnMode={vpnMode}
              connectedSince={connectedSince}
              vpnError={error}
              onConnect={handleConnectActive}
              // BUG-A2 (17-uat): the Routing tab's «Отключить»/«Отмена» uses the race-safe user cancel —
              // gated on the reconnectResolve latch so it never resolves the shared switch/reconnect
              // teardown latch early, while a plain connect/connected disconnect passes straight through.
              onDisconnect={handleUserCancel}
              onReconnect={handleReconnectGuarded}
              onVpnModeChange={setVpnMode}
              // F4: thread the switch/pending flags so the Routing tab's own StatusPanel hides a
              // dead live «Отмена» during a switch's connecting leg and keeps its branches mutually
              // exclusive during the switch's transient disconnected window (matches the shell StatusPanel).
              isSwitching={isSwitching}
              connectPending={pendingConnectPath != null}
              // D-06: the Routing strip's «Ввести пароль» goes to the same editor field.
              onEnterPassword={handleEnterPassword}
              passwordCheckKey={passwordCheckKey}
              offersHttp3={errorState.offersHttp3}
              onTryHttp3={handleTryHttp3}
            />
          </PanelErrorBoundary>
        </div>

        {/* Settings */}
        <div
          role="tabpanel"
          id="tabpanel-settings"
          aria-labelledby="tab-settings"
          tabIndex={0}
          className="h-full flex flex-col overflow-hidden"
          style={{
            position: activeTab === "settings" ? "relative" : "absolute",
            inset: activeTab === "settings" ? undefined : 0,
            opacity: activeTab === "settings" ? 1 : 0,
            visibility: activeTab === "settings" ? ("visible" as const) : ("hidden" as const),
            transition: "opacity var(--transition-fast)",
          }}
          aria-hidden={activeTab !== "settings"}
        >
          <AppSettingsPanel
            theme={themeMode}
            onThemeChange={handleThemeChange}
            language={i18n.language}
            onLanguageChange={handleLanguageChange}
            statusPanel={statusPanelFor("settings")}
            // Phase 14 (D-13): lock «Авто-режим» master toggle + priority reorder while a switch is
            // in flight — a mid-switch master-on / reorder could arm a competing switch (Pitfall 5).
            isSwitching={isSwitching}
            // «Порядок переключения» collapses same-server twins exactly as the Connection tab does,
            // and the active file is the tiebreak that decides which twin represents the pair. Same
            // value the Connection tab uses, so the two lists cannot disagree about a server.
            activeConfigPath={config.configPath}
            // G-32-13: the autostart row mirrors a logon scheduled task, i.e. an object that changes
            // OUTSIDE this app. Every tab stays mounted here, so the row cannot tell on its own
            // whether anybody is looking at it; this flag is how it learns, and it re-reads the task
            // while the tab is the visible one instead of waiting for the window to be clicked.
            active={activeTab === "settings"}
          />
        </div>

        {/* About */}
        <div
          role="tabpanel"
          id="tabpanel-about"
          aria-labelledby="tab-about"
          tabIndex={0}
          className="h-full flex flex-col overflow-hidden"
          style={{
            position: activeTab === "about" ? "relative" : "absolute",
            inset: activeTab === "about" ? undefined : 0,
            opacity: activeTab === "about" ? 1 : 0,
            visibility: activeTab === "about" ? ("visible" as const) : ("hidden" as const),
            transition: "opacity var(--transition-fast)",
          }}
          aria-hidden={activeTab !== "about"}
        >
          {statusPanelFor("about")}
          <AboutPanel
            updateInfo={updateInfo}
            onCheckUpdates={() => checkForUpdates(false)}
            onOpenDownload={() => {
              if (updateInfo.downloadUrl) void openExternalLink(updateInfo.downloadUrl);
            }}
          />
        </div>

        {/* The one unsaved-changes bar (Phase 37). After the tab panels so it floats over the content
            column; the tab strip below stays outside it. */}
        <UnsavedChangesHost activeTab={activeTab} status={status} onReconnect={handleReconnectGuarded} />
      </div>

      {/* Bottom tab navigation — wrapped in same maxWidth as content area so it aligns with the rest of the UI.
          F1 (14-UAT): `view-transition-name: bottom-nav` gives the nav its own snapshot group during a
          config-switch View Transition; index.css forces that group's z-index above the card groups so a
          promoted card gliding up never paints OVER the bottom nav mid-switch.
          F25 (14-UAT round 3, review-confirmed): z-index alone was NOT enough — a `view-transition-name`
          element is snapshotted WITHOUT its ancestors' paint, and neither this wrapper nor TabNavigation
          nor its buttons paint an opaque background (the dark bar behind the nav comes from the ROOT div's
          --color-bg-primary, which goes into the ROOT snapshot BELOW the cards). So the `bottom-nav`
          snapshot was TRANSPARENT: cards gliding UNDER it (correct z-order) were visible THROUGH its
          alpha-0 pixels → read as "cards on top of / through the menu, flicker". Fix: paint an opaque
          --color-bg-primary ON this vt-named element (a visual no-op live — the nav already sits on that
          colour — but it makes the snapshot opaque so "on top" actually occludes). Needs BOTH halves:
          the z-index rule (the sticky hero has z-10 → could legally paint above) AND this opaque bg. */}
      <div
        inert={showWelcomeTour || welcomeTourPending}
        style={{ maxWidth: 1000, width: "100%", margin: "0 auto", flexShrink: 0, backgroundColor: "var(--color-bg-primary)", viewTransitionName: "bottom-nav" } as CSSProperties}
      >
        <TabNavigation
          activeTab={activeTab}
          onTabChange={pickTab}
          hasAppUpdate={hasAppUpdate}
          hasSidecarUpdate={hasSidecarUpdate}
          // INSTALL-LOCK (16-12): lock tab switching while the wizard is deploying
          // /uninstalling so unrelated nav can't disrupt a running install.
          locked={wizardActive && wizardBusy}
          unsavedTabs={unsavedTabs}
        />
      </div>
    </div>

    {/* The welcome tour covers everything below the title bar, the tab bar too, and while it is up the
        content under it is inert. The log overlay may lie over it, so another step closes that. */}
    {welcomeTourPending && (
      <div
        data-testid="welcome-tour-pending"
        className="fixed inset-x-0 bottom-0 top-[32px] z-[var(--z-modal)] bg-[var(--color-bg-primary)]"
      />
    )}
    {showWelcomeTour && (
      <WelcomeTour
        replay={manualWelcomeTour}
        covered={showLogs}
        onComplete={handleWelcomeComplete}
        onNavigate={() => setShowLogs(false)}
      />
    )}

    {/* IN-15: gate the window-level drop overlay OFF while the import modal is open — the
        modal renders its OWN drop overlay (App.tsx ImportModal isDragging), so without this
        gate BOTH overlays mounted at once (one bleeding through the other) when a file was
        dragged over the open «Добавить конфиг» modal. It stands behind the tour in the tree,
        because both have the same z-index and a file may be dropped on the tour. */}
    <DropOverlay
      isDragging={isDragging && !importOpen}
      // IN-16: tab-aware hint so the overlay matches what the tab accepts — «Подключение» a
      // config (.toml), «Маршрутизация» routing rules (.json). Replaces the legacy
      // dual-format hint («.toml — конфиг VPN, .json — правила маршрутизации»).
      hint={
        activeTab === "routing" && !showWelcomeTour
          ? i18n.t("drop.overlay_hint_routing")
          : i18n.t("drop.overlay_hint_config")
      }
    />

    {/* Setup wizard — overlay activated by «Установить» on the not-installed
        screen. Reads `trusttunnel_wizard` localStorage for initial step/mode
        (set by ServerPanel install handler).

        UAT 2026-05-20 v2 — overlay layout adjustments:
          • `top-[32px]` keeps TitleBar visible (drag region + window controls)
          • `bottom-[64px]` keeps bottom TabNavigation visible AND clickable.
            User can switch tabs while install runs in the background (the
            other tab content stays under the overlay until cancel/close —
            but the tab bar itself is no longer hidden).
          • `flex flex-col` + child steps with `flex-1 items-center` → content
            vertically centers in the middle band instead of sticking to top.
          • `max-w-[600px] mx-auto` shrinks the canvas to a centered column —
            stops form steps from spanning the full 1000px window width,
            which is what made content look "stuck top-left". */}
    {wizardActive && (
      <div
        // D-01 / 06-UI-SPEC §"Accessibility Contract": the wizard overlay is a
        // labelled modal dialog. aria-labelledby points at the stable hidden title
        // below so the dialog always has a non-empty accessible name regardless of
        // which inner screen the wizard opens on.
        role="dialog"
        aria-modal="true"
        aria-labelledby="wizard-dialog-title"
        // UAT (06-uat fix 9): the SetupWizard stays MOUNTED while wizardActive (so a
        // running install / its deploy-step listener is never torn down), but the fixed
        // overlay is only VISIBLE on the tab that launched it. On any other tab we hide
        // it with `hidden` (display:none) + aria-hidden so it no longer covers that tab's
        // content while the install keeps running in the background.
        className={`fixed top-[32px] bottom-[64px] left-0 right-0 z-[var(--z-modal)] overflow-y-auto flex flex-col${activeTab !== wizardLaunchTab ? " hidden" : ""}`}
        aria-hidden={activeTab !== wizardLaunchTab}
        style={{ background: "var(--color-bg-primary)" }}
      >
        {/* Stable accessible name for the dialog. Visually hidden (sr-only) — the
            inner screens render their own visible heroes; this only feeds the a11y
            tree so the dialog name never goes empty. */}
        <h2 id="wizard-dialog-title" className="sr-only">
          {i18n.t("wizard.dialog_title")}
        </h2>
        {/* The overlay-level close (×) was REMOVED (06-uat, user request): the install
            flow is now self-contained and works correctly, so the × had no real purpose and
            only invited closing mid-install. Exits remain: ServerStep «Назад» and the
            Done/Found buttons close via onClose, and switching bottom tabs hides the overlay
            (it sits BETWEEN the title bar and the tab bar — top-[32px] bottom-[64px] — so the
            tab bar stays clickable). So there is no trap to escape without the ×. */}
        <div className="flex-1 flex flex-col w-full max-w-[600px] mx-auto">
          <SetupWizard
            key={wizardKey}
            // INSTALL-LOCK (16-12): report the must-not-interrupt steps so App can
            // lock the bottom tab nav while an install/reset runs.
            onBusyChange={setWizardBusy}
            // D-01 / Pitfall 3: first-screen "Назад" and Done/Found post-install nav
            // close the overlay (no welcome menu to navigate back to).
            onClose={() => {
              // Belt-and-braces: closing the overlay always clears the nav lock.
              setWizardBusy(false);
              setWizardActive(false);
            }}
            onSetupComplete={(configPath, register = false) => {
              // BACKLOG auto-add-config fix (owner: «после установки протокола конфиг сам
              // появляется карточкой во Подключении, если ничего не нажимаю»). Touching the
              // Connection tab is now GATED on an EXPLICIT `register` flag: only the «Добавить
              // конфиг» Done-step button and the manual import pass register=true. «Перейти к
              // панели управления» / the × close pass false → the install finishes, the
              // <username>.toml stays on disk, but NO card is auto-added and NO active config is
              // touched. Previously add_config fired UNCONDITIONALLY here, so even leaving to the
              // control panel dropped a card into «Подключение».
              if (register && configPath) {
                // UAT 2026-06-19 (R2/R3) — promote the freshly-created config to the active
                // «Подключение» config ONLY when there is no active config AND the VPN is not
                // connected (R4: any non-idle status counts as connected); otherwise leave the
                // existing active config/connection completely untouched. A future Connection-tab
                // redesign adds a multi-config switcher (R5).
                const hasActiveConfig = Boolean(config.configPath);
                const vpnConnected = status !== "disconnected" && status !== "error";
                if (shouldActivateConfig({ hasActiveConfig, vpnConnected })) {
                  setConfig((prev) => ({ ...prev, configPath }));
                  localStorage.setItem("tt_config_path", configPath);
                }
                // 11-UAT IN-10: register the config in the manifest so it shows as a card in
                // «Подключение». add_config dedups by canonical path (safe no-op if already
                // tracked); then refresh the list so the new card appears immediately. The config
                // is not "lost" when register=false — the .toml is on disk and «Добавить конфиг»
                // is the primary Done-step CTA for exactly this.
                void invoke("add_config", { path: configPath })
                  .then(() => connectionPanelRef.current?.reload())
                  .catch(() => {});
              }
              setWizardActive(false);
              // UAT 2026-05-21 — honour DoneStep navigation intent. DoneStep
              // writes `tt_navigate_after_setup` = "connection" (or "settings",
              // "routing") when the user clicks a tab-specific CTA. Without
              // this read, both DoneStep buttons («Перейти в панель
              // управления» + «Перейти к подключению») landed on the same
              // control tab — bug reported by user.
              const VALID_TABS: AppTab[] = ["control", "connection", "routing", "settings", "about"];
              const intent = localStorage.getItem("tt_navigate_after_setup");
              localStorage.removeItem("tt_navigate_after_setup");
              const targetTab: AppTab = VALID_TABS.includes(intent as AppTab)
                ? (intent as AppTab)
                : "control";
              setActiveTab(targetTab);
              // UAT 2026-05-20 — force ControlPanelPage remount so
              // useServerState.loadServerInfo() re-fetches
              // check_server_installation and detects the newly-installed
              // endpoint. Without this bump the cached pre-install
              // `installed=false` keeps the «Установить / Выйти» screen
              // visible after a successful deploy.
              // UAT 2026-06-19 — after finishing the wizard always open the
              // control panel on «Обзор» (Overview), not the last-active sub-tab.
              // Delete+reinstall happens on «Сервис», so tt_active_tab held
              // "service" and the remounted ServerTabs reopened it. Force overview
              // (in ServerTabs VALID_TAB_IDS) before the remount. Normal sub-tab
              // memory during regular use is unaffected (ServerTabs rewrites the
              // key on each click).
              localStorage.setItem("tt_active_tab", "overview");
              setControlKey((k) => k + 1);
            }}
          />
        </div>
      </div>
    )}

    {/* In-window log overlay — mirrors the SetupWizard overlay layout so it
        sits BELOW the 32px title bar and ABOVE the 64px bottom tabs (both stay
        visible + usable while logs are open). This is a plain React overlay
        inside the main window — NOT a second OS window — so connect/disconnect/
        drag/exit keep working with it open, unlike the removed separate-webview
        log window which froze the app. Width is capped to the same 1000px
        centered column as the content area. */}
    {showLogs && (
      <div
        className="fixed top-[32px] bottom-[64px] left-0 right-0 z-[var(--z-modal)] overflow-hidden flex flex-col"
        style={{ background: "var(--color-bg-primary)" }}
      >
        <div className="flex-1 flex flex-col w-full max-w-[1000px] mx-auto min-h-0 px-4 pb-4">
          {/* Compact overlay header — title + close */}
          <div className="flex items-center justify-between py-3 shrink-0">
            <span
              className="text-sm font-semibold"
              style={{ color: "var(--color-text-primary)" }}
            >
              {i18n.t("logs.title")}
            </span>
            <button
              type="button"
              onClick={() => setShowLogs(false)}
              aria-label={i18n.t("logs.close_aria")}
              title={i18n.t("logs.close_aria")}
              className="flex items-center justify-center w-7 h-7 rounded-[var(--radius-sm)] transition-colors outline-none focus-visible:shadow-[var(--focus-ring)] hover:bg-[var(--color-bg-hover)]"
              style={{ color: "var(--color-text-muted)" }}
            >
              <X className="w-4 h-4" />
            </button>
          </div>
          <LogPanel
            logs={vpnLogs}
            onClear={() => setVpnLogs([])}
            isConnected={status === "connected"}
          />
        </div>
      </div>
    )}

    <DnsWarningDialog {...dnsWarningDialogProps} />
    {serverSwitchDialog}
    {quitDialog}

    <ConfirmDialog
      isOpen={hostKeyPending !== null}
      title={i18n.t("hostKey.title")}
      message={
        hostKeyPending
          ? i18n.t("hostKey.message", {
              host: hostKeyPending.host,
              fingerprint: hostKeyPending.fingerprint,
            })
          : ""
      }
      confirmLabel={i18n.t("hostKey.accept")}
      cancelLabel={i18n.t("hostKey.reject")}
      variant="warning"
      onConfirm={() => hostKeyRespond(true)}
      onCancel={() => hostKeyRespond(false)}
    />

    </ConfirmDialogProvider>
    </VpnProvider>
  );
}

export default App;
