import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { i18n as I18nType } from "i18next";
import type { AppTab, VpnConfig, VpnStatus } from "../types";
import { isSelfDeleting } from "../utils/selfDeleteGuard";
import { samePath } from "../utils/samePath";

interface UseConfigLifecycleParams {
  config: VpnConfig;
  setConfig: React.Dispatch<React.SetStateAction<VpnConfig>>;
  setVpnMode: React.Dispatch<React.SetStateAction<string>>;
  setWizardKey: React.Dispatch<React.SetStateAction<number>>;
  setConnectionKey: React.Dispatch<React.SetStateAction<number>>;
  activeTab: AppTab;
  setActiveTab: React.Dispatch<React.SetStateAction<AppTab>>;
  pushSuccess: (message: string, variant?: "success" | "error") => void;
  i18n: I18nType;
  /** IN-32: live VPN status — to decide whether an external delete of the active config must
   *  tear down a running tunnel. */
  status: VpnStatus;
  /** IN-32: the normal disconnect (vpn_disconnect). Called when the ACTIVE config file is
   *  deleted on disk while the tunnel is live.
   *  FAB-05: App now passes the SWITCH-GUARDED disconnect so an external delete mid-switch cannot
   *  fire an ungated teardown that races the swap. */
  onDisconnect: () => Promise<void> | void;
  /** The active profile is gone: what the app said about it (an error, an offer) goes with it. */
  onActiveGone?: () => void;
  /**
   * Phase 14 (FAB-05): true while a seamless A→B switch is in flight. When a switch is running the
   * active pointer is mid-transition to B; an fs-watcher external-delete event must NOT wipe
   * config.configPath (blanking it strands the swap + unmounts the hero) nor issue an ungated
   * disconnect. The delete-handling is DEFERRED — the switch settles on its own, and a genuinely-gone
   * file surfaces on the next watcher event / focus refresh once the swap is done. Optional so
   * standalone tests keep type-checking (absent = never switching, the pre-fix behaviour).
   */
  isSwitching?: boolean;
}

/**
 * Lifecycle hook for the VPN config file:
 * - On mount: validate saved path, auto-detect if empty, clean up stale localStorage.
 * - Watch file while a path is set; unwatch on change/unmount.
 * - React to `config-file-changed` events (external delete / restore).
 *
 * `checked` turns true when it is known whether there is a config to start with.
 *
 * Extracted from App.tsx verbatim (Phase 12.5, D-03).
 */
export function useConfigLifecycle({
  config,
  setConfig,
  setVpnMode,
  setWizardKey,
  setConnectionKey,
  activeTab,
  setActiveTab,
  pushSuccess,
  i18n,
  status,
  onDisconnect,
  onActiveGone,
  isSwitching = false,
}: UseConfigLifecycleParams) {
  // IN-32: keep the latest status + disconnect handler in refs so the config-file-changed
  // listener (which only re-subscribes on config.configPath) always reads the CURRENT values
  // without re-subscribing on every status tick.
  // FAB-05: isSwitching is mirrored the same way so the external-delete branch can defer while a
  // switch is in flight without re-subscribing the listener on every flag flip.
  const statusRef = useRef(status);
  const onDisconnectRef = useRef(onDisconnect);
  const onActiveGoneRef = useRef(onActiveGone);
  const isSwitchingRef = useRef(isSwitching);
  useEffect(() => {
    statusRef.current = status;
    onDisconnectRef.current = onDisconnect;
    onActiveGoneRef.current = onActiveGone;
    isSwitchingRef.current = isSwitching;
  });
  // ─── Config validation on startup ───
  // WR-05 fix: explicit startup-once guard via useRef. Without this the
  // effect would re-run in React.StrictMode (DEV), double-clearing the
  // wizard localStorage entries and issuing two auto_detect_config calls.
  const didValidateStartupRef = useRef(false);
  const [checked, setChecked] = useState(() =>
    Boolean(localStorage.getItem("tt_config_path") || localStorage.getItem("tt_config_cleared")),
  );
  useEffect(() => {
    if (didValidateStartupRef.current) return;
    didValidateStartupRef.current = true;
    const savedPath = localStorage.getItem("tt_config_path");
    if (savedPath) {
      const clearUnreadableSavedPath = () => {
        localStorage.removeItem("tt_config_path");
        localStorage.removeItem("tt_active_page");
        localStorage.removeItem("tt_active_tab");
        localStorage.removeItem("tt_connected_since");
        localStorage.removeItem("trusttunnel_wizard");
        setConfig({ configPath: "", logLevel: "info" });
        setWizardKey((k) => k + 1);
      };
      invoke<{ vpn_mode?: string }>("read_client_config", { configPath: savedPath })
        .then((cfg) => {
          if (cfg?.vpn_mode) setVpnMode(cfg.vpn_mode);
        })
        .catch(() => {
          // WR-02: the startup move can rename the active profile (a 3.2.0 import kept as
          // client.conf becomes client.toml) before this window loads. Clearing would drop the
          // user's active connection and open the control tab, so ask where the file went first.
          invoke<string | null>("moved_profile_path", { configPath: savedPath })
            .then((moved) => {
              if (!moved) {
                clearUnreadableSavedPath();
                return;
              }
              localStorage.setItem("tt_config_path", moved);
              setConfig((prev) => ({ ...prev, configPath: moved }));
              invoke<{ vpn_mode?: string }>("read_client_config", { configPath: moved })
                .then((cfg) => {
                  if (cfg?.vpn_mode) setVpnMode(cfg.vpn_mode);
                })
                .catch(() => {});
            })
            .catch(clearUnreadableSavedPath);
        });
    } else {
      localStorage.removeItem("trusttunnel_wizard");
      localStorage.removeItem("tt_active_page");
      localStorage.removeItem("tt_active_tab");
      localStorage.removeItem("tt_connected_since");

      // Skip auto-detect if user explicitly cleared config
      const wasCleared = localStorage.getItem("tt_config_cleared");
      if (!wasCleared) {
        invoke<string | null>("auto_detect_config")
          .then((detected) => {
            if (detected) {
              setConfig((prev) => ({ ...prev, configPath: detected }));
              if (activeTab === "control") setActiveTab("connection");
            }
          })
          .catch(() => {})
          .finally(() => setChecked(true));
      }
    }
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ─── Watch config file for external deletion ───
  useEffect(() => {
    if (config.configPath) {
      invoke("watch_config_file", { configPath: config.configPath }).catch(() => {});
    }
    return () => {
      invoke("unwatch_config_file").catch(() => {});
    };
  }, [config.configPath]);

  useEffect(() => {
    const unlisten = listen<{ exists: boolean; path: string }>("config-file-changed", (event) => {
      const { exists, path } = event.payload;
      // Raw-path-comparison class (30.1 class sweep — site 3 of 3, and the one the milestone
      // review never named). The watcher reports the path in whatever form the OS handed it;
      // `config.configPath` holds whatever the connect flow stored. On Windows the same file
      // routinely arrives as `C:\cfg\x.toml` on one side and `C:/cfg/x.toml` on the other, and a
      // byte `===` then failed to recognise a delete of the ACTIVE config — so the active-pointer
      // cleanup documented immediately below never ran, StatusPanel kept rendering a config that
      // is gone, and its «Подключить» invoked vpn_connect on a deleted file. `samePath` normalizes
      // separator style and case, which is exactly the latitude wanted and no more: a delete of a
      // genuinely different config still falls through to the branch below.
      // Sites 1 and 2 of the class: `useVpnActions.markLastUsed`, `useAutoConnect`.
      if (!exists && samePath(path, config.configPath)) {
        // Config file was deleted.
        // B2 (16-UAT round 2): an IN-APP delete (ConnectionPanel «Удалить») removes the `.toml`
        // via delete_config → fs remove, which the ACTIVE-config watcher sees as this same
        // Remove event. Treating it as an EXTERNAL delete would raise a RED «Конфиг удалён»
        // snackbar on top of the GREEN success the panel already showed (the double-snackbar
        // bug — only on the active/last-used file, the only one watched). The initiator marks
        // the path in the self-delete guard around invoke("delete_config").
        //
        // #8 (re-review): the guard must suppress ONLY the parts the panel already owns —
        // the RED snackbar and the disconnect (the panel disconnected itself via D-03). It must
        // NOT skip the ACTIVE-POINTER cleanup: pre-B2 this watcher reaction was the ONLY code
        // clearing the active pointer on an active-config delete (localStorage tt_config_path,
        // config.configPath, wizardKey bump). Blanket-returning here left the pointer dangling at
        // the deleted .toml → StatusPanel kept rendering a gone config and its «Подключить»
        // invoked vpn_connect on a deleted file; and after deleting the LAST config the next
        // imported/installed config was not auto-activated (shouldActivateConfig saw a stale
        // hasActiveConfig). So we branch: run the state reconciliation always, gate only the
        // snackbar + disconnect on the self-delete mark.
        const selfDelete = isSelfDeleting(path);
        // Phase 14 (FAB-05): DEFER the whole delete-handling while a seamless A→B switch is in flight.
        // During a switch config.configPath is mid-transition to B; an fs-watcher event here (e.g. the
        // teardown briefly touches the file, or a real delete lands in the swap window) must NOT wipe
        // the path (blanking it strands the swap + unmounts the frosted hero) nor fire an ungated
        // disconnect that races the swap. The switch is self-terminating; a genuinely-gone file
        // resurfaces on the next watcher event / focus refresh once the swap has settled. This wins
        // over a self-delete too (a mid-switch self-delete is blocked at the panel anyway, FAB-05).
        if (isSwitchingRef.current) return;
        // IN-32: if the deleted file is the ACTIVE config and a tunnel is live, tear it down
        // FIRST — the sidecar is still running on a now-gone file. Reuse the switch-GUARDED disconnect
        // (FAB-05 — App passes handleDisconnectGuarded; never touch the killswitch/sidecar internals).
        // Read the live values from refs. SKIP on a self-delete: the panel already ran D-03's
        // disconnect-then-delete, so a second disconnect here would be a redundant (ungated) teardown.
        if (!selfDelete && statusRef.current !== "disconnected" && statusRef.current !== "error") {
          void onDisconnectRef.current();
        }
        // Active-pointer reconciliation — runs for BOTH a genuine external delete AND a self-delete
        // (#8): nothing else clears the active pointer, so it must happen either way.
        localStorage.removeItem("tt_config_path");
        setConfig({ configPath: "", logLevel: "info" });
        setWizardKey((k) => k + 1);
        onActiveGoneRef.current?.();
        // Only a GENUINE external delete surprises the user with the RED «Конфиг удалён» snackbar;
        // a self-delete already showed the panel's own GREEN success, so it stays silent here.
        if (!selfDelete) {
          pushSuccess(i18n.t("messages.config_file_deleted", "Config file was deleted"), "error");
        }
      } else if (exists && !config.configPath) {
        // Config file appeared — reload it. 06-uat: do NOT auto-navigate to the
        // Connection tab here. An externally-restored config file should not yank the
        // user away from whatever section they are on; the config is loaded silently and
        // the snackbar tells them. (The first-load auto-detect nav above is kept — that
        // is the legitimate startup case.)
        setConfig({ configPath: path, logLevel: "info" });
        localStorage.setItem("tt_config_path", path);
        setConnectionKey((k) => k + 1);
        pushSuccess(i18n.t("messages.config_file_restored", "Config loaded"));
      }
    });
    return () => {
      unlisten.then((f) => f());
    };
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [config.configPath]);

  return { checked };
}
