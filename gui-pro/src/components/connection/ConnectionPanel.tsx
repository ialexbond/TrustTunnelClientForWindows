import { useImperativeHandle, forwardRef, useMemo, useState, useCallback, useRef, useEffect, useLayoutEffect } from "react";
import { useTranslation } from "react-i18next";
import { useConfigList, type ConfigSummary } from "../../shared/hooks/useConfigList";
import { usePerConfigPing, type PingTarget } from "../../shared/hooks/usePerConfigPing";
import type { ConfigPingSource } from "../../shared/hooks/useConfigPingSource";
import { useConfigMutations } from "../../shared/hooks/useConfigMutations";
import { useConfigFileGone } from "../../shared/hooks/useConfigFileGone";
import { useConfirm } from "../../shared/ui/useConfirm";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { samePath } from "../../shared/utils/samePath";
import { dedupeConfigsByIdentity } from "../../shared/utils/dedupeConfigsByIdentity";
import { AdguardDnsHint } from "./AdguardDnsHint";
import { ConfigList } from "./ConfigList";
import { DnsNotice } from "./DnsNotice";
import { ConfigEditView } from "./ConfigEditView";
import { ConfigQr } from "./ConfigQr";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { Button } from "../../shared/ui/Button";
import { useEndpointPasswordProblem } from "../../shared/hooks/useEndpointPasswordProblem";
import { REASON_CODE_I18N } from "../../shared/hooks/vpnEventHelpers";
import type { VpnStatus, VpnConfig, ReconnectProgress } from "../../shared/types";
import type { RevertNotice } from "./SwitchFailedNotice";

export interface ConnectionPanelHandle {
  /** Re-fetch the manifest list WITH the loading skeleton (initial/explicit reload). */
  reload: () => void;
  /** Re-fetch the manifest list SILENTLY (no skeleton, scroll preserved) — for automatic
   *  refreshes (window focus / the fs-watcher). */
  refresh: () => void;
  /** Open the edit view of the server stored at `path`. `focus: "password"` moves keyboard focus to
   *  the password field once it is editable (D-06: the stored password is missing). */
  openEdit: (path: string, options?: { focus?: "password" }) => void;
}

interface ConnectionPanelProps {
  /** Open the production import modal — wired by App.tsx. */
  onImport: () => void;
  /** Live VPN status (drives the lead card lifecycle + active-config delete copy). */
  status: VpnStatus;
  /** When the current session connected — threaded to the lead card's live uptime counter. */
  connectedSince?: Date | null;
  /** Path of the currently active/connected config (the lead card). Empty when none. */
  activeConfigPath: string;
  /** Connect a specific config by path (used when nothing is active yet). */
  onConnect: (path: string) => void;
  /** Disconnect the active tunnel. */
  onDisconnect: () => Promise<void> | void;
  /** Manual switch to another config (D-20) — disconnect-then-connect of the selected path. */
  onSwitchTo: (path: string) => void;
  /** Reconnect the active tunnel (used by ConfigEditView's save-and-reconnect). */
  onReconnect: () => Promise<void>;
  /**
   * Phase 14 (D-12): a seamless A→B switch is in flight (App-level FE-only flag). Threaded
   * straight through to ConfigList, where it is OR'd into the leadIsLive gate so the frosted
   * hero stays mounted + hoisted through the transient teardown `disconnected`. No panel-level
   * logic keys on it — pure pass-through (mirrors the existing prop threading).
   */
  isSwitching?: boolean;
  /**
   * F28 (14-UAT round 3): the path of the config whose connect was JUST clicked, for the window before
   * the live status becomes `connecting`. Pure pass-through to ConfigList → the target card shows an
   * instant spinner + the list locks. Set/cleared by App around the connect initiators.
   */
  pendingConnectPath?: string | null;
  /**
   * Phase 14 (F6, 14-UAT): the switch-failed-reverted notice — pure pass-through to ConfigList's
   * lead card, where it renders EMBEDDED inside the active card. Set/cleared by App.
   */
  revertNotice?: RevertNotice | null;
  onRevertDismiss?: () => void;
  /**
   * «Включить HTTP/3 и подключиться» for the profile at `path`: next to the error above the list,
   * and in the lead card's notice about a switch that failed.
   */
  onTryHttp3?: (path: string) => void;
  /**
   * 12-07: the App-level SINGLE config-list + inactive-ping source. When supplied, this panel reuses
   * its already-dedup'd `configs` + `pings` + reload/refresh/loading instead of running its OWN
   * `useConfigList`/`usePerConfigPing` — so the auto-switch engine and the cards share ONE ping loop
   * (T-12-14). When OMITTED (the panel's own unit tests render it standalone), it falls back to its
   * internal hooks and behaves exactly as before. `source.configs` is ALREADY identity-collapsed by
   * `useConfigPingSource`, so the panel must NOT re-dedup it.
   */
  source?: ConfigPingSource;
  /**
   * F20 (14-UAT round 2): the live reconnect attempt progress {attempt, max}, threaded straight to
   * ConfigList's lead card where it renders «Переподключение · Попытка N из M». `null` when no
   * per-attempt counter is live. Pure pass-through — no panel logic keys on it.
   */
  reconnectProgress?: ReconnectProgress | null;
  /** The live connection error, already localized. It shows above the list in the error state. */
  error?: string | null;
  /** The error is a failure of HTTP/2 alone, so the block offers HTTP/3. */
  offersHttp3?: boolean;
  /** The × of that block. */
  onDismissError?: () => void;
  /**
   * D-06: the live connection error is the missing-password refusal. The block shows only then, so
   * another error is never covered by it. App decides it when the error is set, never by comparing
   * the stored text with `t` here: that text keeps the language it was written in, so a language
   * switch while the error is shown would hide the block.
   */
  isPasswordMissingError?: boolean;
  /**
   * Called with the profile's path after the editor wrote it. App asks the D-06 presence question
   * again for the active profile, so the strips on the other tabs drop «Ввести пароль» once the
   * password is saved.
   */
  onConfigSaved?: (path: string) => void;
}

/**
 * `ConnectionPanel` (production, Phase 11) — the «Подключение» tab body, now fully wired.
 * It owns the multi-config list (`useConfigList`), the per-config ping loop
 * (`usePerConfigPing`), the per-config edit modal (`ConfigEditView`), and routes every
 * card action through the Wave-1 manifest commands + the VPN actions App passes in:
 *
 *   - «Подключить»/«Переключиться»/«Отключить» → onConnect / onSwitchTo / onDisconnect.
 *   - «Изменить» → opens ConfigEditView for that config.
 *   - «Дублировать» → duplicate_config («(копия)», honest measuring ping by construction
 *     since the new card has no prior ping) → reload.
 *   - «Удалить» → a danger ConfirmDialog (useConfirm). The ACTIVE config disconnects first
 *     (disconnect-then-delete, D-03); on the LAST delete the list returns to
 *     empty-no-configs (ConfigList renders that state when the list is empty).
 *   - inline rename → rename_config (Enter saves, Escape cancels, empty/duplicate blocked
 *     in the card; a backend failure surfaces as a FieldError under the field).
 *
 * After any mutation the manifest list is reloaded (the manifest is the source of truth).
 */
export const ConnectionPanel = forwardRef<ConnectionPanelHandle, ConnectionPanelProps>(
  function ConnectionPanel(
    { onImport, status, connectedSince, activeConfigPath, onConnect, onDisconnect, onSwitchTo, onReconnect, isSwitching, pendingConnectPath, revertNotice, onRevertDismiss, onTryHttp3, source, reconnectProgress, error = null, offersHttp3 = false, onDismissError, isPasswordMissingError = false, onConfigSaved },
    ref,
  ) {
    const { t } = useTranslation();
    // 12-07: when an App-level `source` is injected, this panel REUSES it (single ping loop). The
    // internal hooks below still run (hooks cannot be conditional) but are made inert when source is
    // present: the internal list is ignored in favour of source.configs, and the internal ping loop
    // is fed an EMPTY target set so it never probes (the App-level loop is the only one fanning out).
    const usingSource = source !== undefined;
    const internal = useConfigList();
    const reload = source?.reload ?? internal.reload;
    const refresh = source?.refresh ?? internal.refresh;
    const loading = source?.loading ?? internal.loading;
    const confirm = useConfirm();
    const pushSnack = useSnackBar();

    // IN-45: a USER-initiated add should reveal the new card. We flag the next list-settle as a
    // "reveal" the moment such a reload is REQUESTED (import / install / duplicate), then the scroll
    // effect below consumes it once the real list is mounted. Keying on the request (not on
    // observing the loading=true render) is robust to React batching the loading flip.
    const pendingRevealRef = useRef(false);
    const reloadAndReveal = useCallback(() => {
      pendingRevealRef.current = true;
      return reload();
    }, [reload]);

    // Collapse same-server twins (host+user) into one card before anything renders or pings —
    // a machine upgraded from the old single-config build can hold one server as two physical
    // .toml files, which migration (path-dedup only) keeps as two manifest entries (11-UAT gap
    // A). This is a presentation-layer collapse; the on-disk manifest is untouched. The
    // active-path-aware winner keeps the connected file so the live status still lands.
    // 12-07: when a `source` is injected its `configs` are ALREADY dedup'd by useConfigPingSource —
    // re-running the collapse would be redundant, so we take them as-is. Only the standalone (no
    // source) path dedups the internal list here.
    const internalVisibleConfigs = useMemo(
      () => dedupeConfigsByIdentity(internal.configs, activeConfigPath),
      [internal.configs, activeConfigPath],
    );
    const visibleConfigs = source?.configs ?? internalVisibleConfigs;

    // ─── Scroll handling (IN-49 — trust native preservation) ───
    // The list scroll used to jump to the top in MANY situations. The ONLY real root was reload()
    // flashing the loading SKELETON on every mutation: the tall list was swapped for 3 short skeleton
    // rows in this scroller → the browser clamped scrollTop to 0. That is fixed at the source — the
    // skeleton is FIRST-LOAD-ONLY (useConfigList) + ConfigList renders it only on an empty list. With
    // no content collapse, the browser PRESERVES scrollTop NATIVELY across a tab switch
    // (visibility:hidden keeps it), a mutation reconcile (keyed cards reused, same height), and
    // minimize/restore — proven in an isolated DOM repro. Every custom save/restore we tried (IN-39/44/47)
    // RACED the async tab-show re-render and reset scroll instead of preserving it, so it is GONE. The
    // only deliberate scroll move left is the IN-45 reveal-to-bottom when the USER adds a config.
    const scrollerRef = useRef<HTMLDivElement>(null);

    // IN-45: when the user ADDS a config, bring the new card into view (instant jump — no animated
    // sweep). The reveal is requested by the user-add callers (reloadAndReveal: import / install /
    // duplicate) and consumed once the list has settled; a passive fs-watcher / focus refresh() never
    // sets it. `prevConfigCount > 0` skips the initial empty→loaded population.
    const prevConfigCount = useRef(0);
    useLayoutEffect(() => {
      if (loading) return; // wait for the real list
      const n = visibleConfigs.length;
      const el = scrollerRef.current;
      if (pendingRevealRef.current && prevConfigCount.current > 0 && n > prevConfigCount.current && el) {
        el.scrollTop = el.scrollHeight; // instant — reveal the just-added card at the bottom
      }
      pendingRevealRef.current = false; // consume the request once the list has settled
      prevConfigCount.current = n;
    }, [visibleConfigs.length, loading]);

    // Ping every config's endpoint for live reachability bands (D-16). The targets are
    // memoized on the joined id|path so a pure re-render does not restart the ping loop.
    // 12-07: when a `source` is injected the App-level loop already produced `source.pings` — feed
    // the INTERNAL loop an EMPTY target set so it never probes (exactly ONE inactive-ping loop, the
    // App-level one). Standalone (no source) keeps the panel's own loop as before.
    const internalTargets: PingTarget[] = useMemo(
      () => (usingSource ? [] : internalVisibleConfigs.map((c) => ({ id: c.id, path: c.path }))),
      // eslint-disable-next-line react-hooks/exhaustive-deps -- restart only when the set changes
      [usingSource, internalVisibleConfigs.map((c) => `${c.id}:${c.path}`).join("|")],
    );
    // The ping loop is now MANUAL (no auto interval). When an App-level `source` is injected the round
    // is triggered via source.refreshPings; standalone (the panel's own unit tests) uses the internal
    // hook's refreshPings. Either way `pinging` drives the «Обновить пинг» button's spinner + disabled.
    const internalPing = usePerConfigPing(internalTargets);
    const pings = source?.pings ?? internalPing.pings;
    const refreshPings = source?.refreshPings ?? internalPing.refreshPings;
    const pinging = source?.pinging ?? internalPing.pinging;

    // ─── ConfigEditView (per-config settings modal) ───
    // Two pieces of state so the modal plays its EXIT animation: `editOpen` drives the Modal's
    // isOpen (false → 200ms fade-out), and `editConfig` (the content) is cleared only AFTER that
    // fade so the modal does not snap shut (Modal lifecycle contract — never unmount before exit).
    const [editConfig, setEditConfig] = useState<ConfigSummary | null>(null);
    const [editOpen, setEditOpen] = useState(false);
    // Where focus goes in the editor (D-06). Set with the config, so a card's «Изменить» clears it.
    const [editFocus, setEditFocus] = useState<"password" | undefined>(undefined);
    const editCloseTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
    const openEdit = useCallback((config: ConfigSummary, focus?: "password") => {
      if (editCloseTimer.current) clearTimeout(editCloseTimer.current);
      setEditConfig(config);
      setEditFocus(focus);
      setEditOpen(true);
    }, []);
    const closeEdit = useCallback(() => {
      setEditOpen(false);
      editCloseTimer.current = setTimeout(() => setEditConfig(null), 200);
    }, []);

    // The imperative reload() (called by App for import / install) reveals the new card; refresh()
    // (silent fs-watcher / focus backstop) never moves the scroll. openEdit(path) is the DNS
    // warning's «Добавить DNS»: the same edit view the card's «Изменить» opens, found by path
    // (samePath, so another spelling of the same file still matches). A path the list does not hold
    // opens nothing.
    const openEditByPath = useCallback(
      (path: string, options?: { focus?: "password" }) => {
        const match = visibleConfigs.find((c) => samePath(c.path, path));
        if (match) openEdit(match, options?.focus);
      },
      [visibleConfigs, openEdit],
    );
    useImperativeHandle(
      ref,
      () => ({ reload: reloadAndReveal, refresh, openEdit: openEditByPath }),
      [reloadAndReveal, refresh, openEditByPath],
    );

    // ─── ConfigQr (per-config QR/link transfer modal, Phase 15 D-09) ───
    // Mirrors the ConfigEditView open/close pattern above: `qrOpen` drives the Modal's isOpen
    // (false → 200ms exit animation), and `qrConfig` (the content) is cleared only AFTER that
    // fade so the modal does not snap shut mid-transition (Modal lifecycle contract). Opened from
    // any card's «…» → «QR-код» — active OR inactive (no state gating).
    const [qrConfig, setQrConfig] = useState<ConfigSummary | null>(null);
    const [qrOpen, setQrOpen] = useState(false);
    const qrCloseTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
    const openQr = useCallback((config: ConfigSummary) => {
      if (qrCloseTimer.current) clearTimeout(qrCloseTimer.current);
      setQrConfig(config);
      setQrOpen(true);
    }, []);
    const closeQr = useCallback(() => {
      setQrOpen(false);
      qrCloseTimer.current = setTimeout(() => setQrConfig(null), 200);
    }, []);
    // PP-9 (17-07, n-9): clear BOTH modal close timers on unmount so a late setState (the deferred
    // setEditConfig(null) / setQrConfig(null) 200ms after a close) never fires on an unmounted panel.
    // The comment used to claim it cleared "like the edit timer", but the edit timer was in fact NOT
    // cleared — only the QR one was — so unmounting the panel within 200ms of closing the edit modal
    // left editCloseTimer's setState-on-unmounted warning live. Clearing both closes n-9.
    useEffect(() => {
      return () => {
        if (editCloseTimer.current) clearTimeout(editCloseTimer.current);
        if (qrCloseTimer.current) clearTimeout(qrCloseTimer.current);
      };
    }, []);

    // ─── G-30.1-01: the two per-config modals follow the folder, like everything else ───
    // The card list is reconciled folder-first (`list_configs` prunes what is gone), so a config
    // deleted outside the app loses its card immediately — but these two modals are bound to ONE
    // `.toml` each and, until this, learned nothing. T-14: the owner deleted a config from the
    // folder, the card went, and the settings window he had open for it stayed, still offering
    // «Сохранить и переподключить» for a file that had stopped existing.
    //
    // Asked per-modal rather than derived from `visibleConfigs` membership: that list is emptied
    // when `list_configs` itself fails (27 D-15) and its surviving twin's path moves with the active
    // config (dedupeConfigsByIdentity), so either could report a deletion that never happened. See
    // useConfigFileGone for the whole argument. What each modal DOES about it differs, and is argued
    // at each component — an editor loses its save, a transfer surface keeps its link.
    const editFileMissing = useConfigFileGone(editConfig?.path ?? null);
    const qrFileMissing = useConfigFileGone(qrConfig?.path ?? null);

    // A config is "live-active" only when its path matches AND a tunnel is actually up/in-flight
    // (not merely the last-used pointer). After a disconnect the former-active config is NO LONGER
    // live-active, so it behaves like any inactive config: its primary CONNECTS (not disconnects),
    // delete needs no disconnect-first, and «Изменить» shows «Сохранить» (not save+reconnect).
    const tunnelLive = status !== "disconnected" && status !== "error";
    const isLiveActive = useCallback(
      (path: string) => samePath(path, activeConfigPath) && status !== "disconnected" && status !== "error",
      [activeConfigPath, status],
    );

    // ─── Connect / switch (the live card disconnects; an inactive card connects/switches) ───
    const handleCardConnect = useCallback(
      (config: ConfigSummary) => {
        if (isLiveActive(config.path)) {
          // The LIVE active card's primary is «Отключить».
          void onDisconnect();
          return;
        }
        if (tunnelLive) {
          // A tunnel is up on ANOTHER config → «Переключиться» (D-20).
          onSwitchTo(config.path);
        } else {
          // Nothing live → plain connect (incl. the disconnected former-active card on top).
          onConnect(config.path);
        }
      },
      [tunnelLive, isLiveActive, onConnect, onDisconnect, onSwitchTo],
    );

    // ─── PA-5 (17-07): the config-list IPC lives in useConfigMutations ───
    // The mutation `invoke` calls (duplicate/delete/rename) + the two `listen` subscriptions
    // (`configs-changed` silent refresh, `vpn-adapter-conflict` warning banner) were extracted here
    // so this component only RENDERS (mirrors the useConfigLifecycle extraction that moved
    // `config-file-changed` out of App). The delete-path domain logic (D-03 disconnect-then-delete,
    // the B2/#7 self-delete guard + TTL timing, the FAB-05 mid-switch abort) moved VERBATIM. The
    // second-VPN `banner` state is returned for the panel to render as the reused ErrorBanner.
    const { handleDuplicate, handleDelete, handleRename, banner } = useConfigMutations({
      status,
      activeConfigPath,
      isSwitching: isSwitching ?? false,
      isLiveActive,
      onDisconnect,
      reload,
      refresh,
      reloadAndReveal,
      confirm,
      pushSnack,
      t,
    });

    // After a per-config save the card may need a fresh summary (name/host unchanged here,
    // but a re-read keeps the manifest authoritative). A save of the active profile may have stored
    // its missing password (D-06), so the presence question below is asked again.
    const [passwordCheck, setPasswordCheck] = useState(0);
    const handleConfigChanged = useCallback(
      (saved: VpnConfig) => {
        void reload();
        if (samePath(saved.configPath, activeConfigPath)) setPasswordCheck((n) => n + 1);
        onConfigSaved?.(saved.configPath);
      },
      [reload, activeConfigPath, onConfigSaved],
    );

    // This tab has no StatusPanel (the cards carry the status), and a settled error shows no lead
    // card: after the toast is gone the list looked as if nothing had happened. So the reason of a
    // failed connect stays above the list until it is closed or a new connect starts.
    const settledError = status === "error" && !isSwitching;

    // D-06: a connect refused for a missing password gets its sentence and «Ввести пароль»
    // here, above the list. Asked once per entry into the settled error state, for the active profile,
    // and only when that error is the missing-password one: a profile without a password can fail
    // for another reason (unreadable routing rules, say), and its real cause must stay in view. The
    // sentence follows the answer, so it also says when the server was changed outside the app.
    const passwordProblem = useEndpointPasswordProblem(
      settledError && isPasswordMissingError,
      activeConfigPath,
      passwordCheck,
    );

    return (
      <div ref={scrollerRef} className="h-full overflow-y-auto p-[var(--space-4)]">
        {/* T-34: yellow second-VPN warning — reused ErrorBanner variant="warning" (NO SecondVpnBanner
            component, LOCKED). Names the conflicting adapter(s) only (D-29 — never an endpoint/secret).
            PA-5 (17-07): the conflict state + per-adapter dismiss now live in useConfigMutations; the
            panel only renders `banner`. */}
        {banner.show && (
          <ErrorBanner
            variant="warning"
            message={t("connection.secondVpn.warning", { adapter: banner.adapters.join(", ") })}
            aria-label={t("connection.secondVpn.warning", { adapter: banner.adapters.join(", ") })}
            onDismiss={banner.dismiss}
            className="mb-[var(--space-3)]"
          />
        )}
        {/* G-38-12, CONN-DNS-03: this tab has no StatusPanel, so what the backend says about names is
            shown here as well. */}
        <DnsNotice status={status} className="mb-[var(--space-3)]" />
        <AdguardDnsHint status={status} className="mb-[var(--space-3)]" />
        {settledError && error && !isPasswordMissingError && (
          <ErrorBanner
            variant="error"
            message={error}
            action={
              offersHttp3 && onTryHttp3 ? (
                <Button
                  variant="primary"
                  size="sm"
                  onClick={() => onTryHttp3(activeConfigPath)}
                  disabled={pendingConnectPath != null}
                >
                  {t("connection.enable_http3")}
                </Button>
              ) : undefined
            }
            onDismiss={onDismissError}
            className="mb-[var(--space-3)]"
          />
        )}
        {/* D-06: the sentence and its way out as one block. It leaves with the error state (a new
            connect, or the × on another tab's banner), so it carries no dismiss of its own. */}
        {passwordProblem && (
          <div className="mb-[var(--space-3)] flex flex-col items-start gap-[var(--space-2)]">
            <ErrorBanner variant="error" message={t(REASON_CODE_I18N[passwordProblem])} className="w-full" />
            <Button
              variant="secondary"
              size="sm"
              onClick={() => openEditByPath(activeConfigPath, { focus: "password" })}
            >
              {t("status.enter_password")}
            </Button>
          </div>
        )}
        <ConfigList
          configs={visibleConfigs}
          loading={loading}
          onImport={onImport}
          pings={pings}
          // Manual ping refresh (the «Обновить пинг» button next to «Добавить конфиг»): one round over
          // the current targets on click; `pinging` spins + disables it while a round is in flight.
          onRefreshPings={refreshPings}
          pinging={pinging}
          status={status}
          connectedSince={connectedSince}
          activeConfigPath={activeConfigPath}
          onConnect={handleCardConnect}
          // D-05 (17-07): the lead card's connecting-loader «Отмена» button reuses the SAME
          // onDisconnect App threads in (handleDisconnect → vpn_disconnect) — no new backend command.
          onDisconnect={onDisconnect}
          onEdit={openEdit}
          onQr={openQr}
          onDelete={handleDelete}
          onDuplicate={handleDuplicate}
          onRename={handleRename}
          isSwitching={isSwitching}
          pendingConnectPath={pendingConnectPath}
          revertNotice={revertNotice}
          onRevertDismiss={onRevertDismiss}
          onTryHttp3={onTryHttp3}
          reconnectProgress={reconnectProgress}
        />
        {/* Per-config settings modal — kept MOUNTED while a config is selected so the
            Modal exit animation plays on close (parent must not early-return null). */}
        {editConfig && (
          <ConfigEditView
            isOpen={editOpen}
            onClose={closeEdit}
            configPath={editConfig.path}
            configId={editConfig.id}
            configName={editConfig.name}
            isActiveConfig={isLiveActive(editConfig.path)}
            status={status}
            onReconnect={onReconnect}
            onConfigChange={handleConfigChanged}
            // Phase 14 (D-13): lock the active-config save while a switch is in flight (a re-save
            // would fire a competing reconnect). ConfigEditView only acts on isActiveConfig.
            isSwitching={isSwitching}
            fileMissing={editFileMissing}
            initialFocus={editFocus}
          />
        )}
        {/* Per-config QR/link transfer modal (D-09) — kept MOUNTED while a config is selected
            so the Modal exit animation plays on close (parent must not early-return null). The
            deeplink is generated LOCALLY (export_config_deeplink_local) inside ConfigQr — no SSH. */}
        {qrConfig && (
          <ConfigQr isOpen={qrOpen} onClose={closeQr} config={qrConfig} fileMissing={qrFileMissing} />
        )}
      </div>
    );
  },
);
