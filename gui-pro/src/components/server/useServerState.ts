import { useState, useEffect, useCallback, useMemo, useRef } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { useLeftRef } from "../../shared/hooks/useLeftRef";
import { errorLogCode, presentError, usePresentError } from "../../shared/utils/presentError";
import { formatError } from "../../shared/utils/formatError";
import {
  classifySshFailure,
  hostKeyProblem,
  retryOnSshTransport,
  sshErrorCode,
  type HostKeyProblem,
} from "../../shared/utils/sshRetry";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { useActivityLog } from "../../shared/hooks/useActivityLog";
import { useUsersState, type UsersState } from "./useUsersState";
import { useLogsState, type LogsState } from "./useLogsState";
import { useDangerZoneState, type DangerZoneState } from "./useDangerZoneState";

// ═══════════════════════════════════════════════════════
// Types
// ═══════════════════════════════════════════════════════

export interface ServerPanelProps {
  host: string;
  port: string;
  sshUser: string;
  sshPassword: string;
  sshKeyPath?: string;
  onSwitchToSetup: () => void;
  onClearConfig: () => void;
  onDisconnect: () => void;
  onConfigExported: (configPath: string) => void;
}

/** What a relay says about itself: does it run, and which addresses of the main server answer it. */
export interface RelaySelf {
  active: boolean;
  port: number;
  targets: { address: string; answers: boolean }[];
}

export interface ServerInfo {
  installed: boolean;
  version: string;
  serviceActive: boolean;
  users: string[];
  protocol?: string;
  /** The port the VPN listens on; absent when it could not be read. */
  listenPort?: number | null;
  /** True when the app-installed MTProto proxy needs the connection fix (MTP-03). Absent on older probes. */
  mtprotoFixAvailable?: boolean;
  /**
   * Server versions the app can install here without asking GitHub: the pinned official release
   * and, where it runs, our own build.
   */
  shippedVersions?: string[];
  /** Set when this server is the relay of another one. The panel then shows the relay only. */
  relay?: RelaySelf | null;
}

export type ActionResult = { type: "ok" | "error"; message: string } | null;

// ═══════════════════════════════════════════════════════
// Hook
// ═══════════════════════════════════════════════════════

/**
 * useServerState (Phase 12.5 refactor):
 * Core SSH state only — serverInfo, loading/error, sshParams, panel data,
 * loadServerInfo, runAction, optimistic update helpers.
 *
 * Domain slices moved to dedicated hooks and re-exposed on the returned
 * ServerState so existing sections continue to read via `state.X`:
 *   - useUsersState      (selectedUser, newUsername, newPassword, etc.)
 *   - useLogsState       (serverLogs, showLogs, logsLoading)
 *   - useDangerZoneState (rebooting, uninstallLoading)
 *
 * This keeps ServerPanelProps stable (D-06) while collapsing useServerState
 * from 293 lines to ~160.
 */
export function useServerState(props: ServerPanelProps) {
  const { t } = useTranslation();
  const { host, port, sshUser, sshPassword, sshKeyPath, onSwitchToSetup, onClearConfig, onConfigExported } = props;

  // ─── Core Server Info ───
  const [serverInfo, setServerInfo] = useState<ServerInfo | null>(null);
  // R2-F08 (Plan 09-37, REVISED after adversarial review): "users known" sentinel.
  // The Overview Users card renders `serverInfo.users?.length ?? 0`, which cannot
  // tell "users not yet probed" from "genuinely zero" — both render 0. On a fresh
  // auto-connect the panel load can settle with `users:[]` even on the NON-SILENT
  // mount load: the backend creds grep fail-softs to an empty Vec WITHOUT throwing
  // (server_install.rs:138 `... || echo ''`), so the throw-only cold-start retry
  // never fires and the empty result is accepted. The FIRST sentinel attempt keyed
  // off `|| !silent`, but that flipped usersKnown=true on exactly that racy mount
  // load → the card flashed a false «0» (the symptom this was meant to suppress).
  //
  // Corrected producer (frontend-only — owner locked R2-F08 to a minimal frontend
  // fix; no backend present/probed flag):
  //   • POPULATED list (length > 0) → set true immediately (unambiguous proof).
  //   • NOT installed → set true immediately (the Users card isn't shown on a
  //     non-installed server; don't strand the sentinel on the skeleton).
  //   • installed + EMPTY + still unknown → fire EXACTLY ONE confirming SILENT
  //     re-probe after a short delay (confirmRef gates it to once per connect):
  //       – re-probe now populated → set true;
  //       – re-probe STILL empty → accept as a CONFIRMED zero, set true (so a
  //         genuinely-zero server resolves to «0» after one extra round-trip
  //         instead of being stranded on the skeleton forever).
  // See 09-UAT-2-DIAGNOSIS.md (R2-F08) and the review-fix note in 09-37-SUMMARY.md.
  const [usersKnown, setUsersKnown] = useState(false);
  // usersKnownRef mirrors usersKnown so the loadServerInfo callback (whose deps are
  // only the connection params — see the eslint-disable on its dep array) reads the
  // CURRENT value, not a stale closure capture. confirmInFlightRef: one-shot gate so
  // the empty-installed re-probe fires at most once per connect (reset on host change
  // / disconnect). confirmTimeoutRef: id of the pending re-probe timer so a host
  // switch can cancel it before a stale timer re-probes the old host (loadServerInfo
  // already early-returns on empty host, but cancel anyway to be safe).
  const usersKnownRef = useRef(false);
  const setUsersKnownSynced = useCallback((v: boolean) => {
    usersKnownRef.current = v;
    setUsersKnown(v);
  }, []);
  const usersConfirmInFlightRef = useRef(false);
  const usersConfirmTimeoutRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  // D-12: set when the load stopped at the server key. The panel then names the key (and offers the
  // deliberate «Забыть ключ сервера» button where it helps) instead of an unreachable server.
  const [keyProblem, setKeyProblem] = useState<HostKeyProblem | null>(null);
  // Set when the server answered and refused the login: the sentence that says why.
  const [loginRefusal, setLoginRefusal] = useState("");
  const [actionLoading, setActionLoading] = useState<string | null>(null);
  const [actionResult, setActionResult] = useState<ActionResult>(null);
  const pushSuccess = useSnackBar();
  const { log: activityLog } = useActivityLog();
  const presentErr = usePresentError();

  // ─── Panel data (config + cert) ───
  const [configRaw, setConfigRaw] = useState<string | null>(null);
  const [certRaw, setCertRaw] = useState<unknown>(null);
  const [panelDataLoaded, setPanelDataLoaded] = useState(false);

  // ─── Configuration-tab refresh signal (UAT-F01) ───
  // configEpoch is bumped on user add/delete so the Configuration tab re-reads
  // credentials.toml + rules.toml live (silently) — without it, ConfigurationTab
  // kept showing a stale bundle until the operator manually reconnected.
  const [configEpoch, setConfigEpoch] = useState(0);
  const bumpConfigEpoch = useCallback(() => setConfigEpoch((n) => n + 1), []);

  // ─── Domain slices ───
  const users = useUsersState();
  const logs = useLogsState();
  const dangerZone = useDangerZoneState();

  // ─── SSH params shorthand ───
  // WR-03 fix: memoize so referential equality holds across renders.
  // Downstream hooks (useSecurityState, useMtProtoState) destructure primitives
  // and are stable on their own, but consumers that pass sshParams object into
  // invoke() or other hooks benefit from referential stability.
  const sshParams = useMemo(
    () => ({
      host,
      port: parseInt(port, 10),
      user: sshUser,
      password: sshPassword,
      keyPath: sshKeyPath || undefined,
    }),
    [host, port, sshUser, sshPassword, sshKeyPath],
  );

  // ─── Load server info + panel data ───
  const leftRef = useLeftRef();
  const loadServerInfo = useCallback(async (silent = false) => {
    if (!host || (!sshPassword && !sshKeyPath)) return;
    // A retry can come after the panel was left.
    const ask = <T,>(command: string): Promise<T> =>
      leftRef.current
        ? Promise.reject(new Error("SSH_CONNECTION_CLOSED"))
        : invoke<T>(command, sshParams);
    // What ends after the panel was left is no failure of the server.
    const note = (tag: "STATE" | "ERROR", line: string) => {
      if (!leftRef.current) activityLog(tag, line, "useServerState.loadServerInfo");
    };
    if (!silent) {
      setLoading(true);
      setError("");
      setKeyProblem(null);
      setLoginRefusal("");
      // Phase 13.UAT G-07: log panel load start для трассировки "skeleton hangs"
      // и "неверный пароль" edge cases. Хост вводит пользователь, в журнал он не пишется (D-29).
      note("STATE", "panel.load.start");
    }
    const loadStartMs = Date.now();
    try {
      // Cold-start transient guard (UAT 2026-06-19; BROADENED 06-review): when the panel
      // auto-connects on launch it races with the concurrent sidecar-version probe — two
      // fresh SSH handshakes to the same sshd at once. The first one frequently fails
      // transiently, and open_session_with_retry can't recover it (it re-opens a channel
      // on an already-dead handle). A FRESH reconnect — exactly what «Повторить» does —
      // succeeds. We used to retry ONLY when the raw error contained "SSH_CHANNEL_FAILED",
      // but that race surfaces under MANY russh wordings (Disconnected, ChannelOpenFailure,
      // broken pipe, timeouts), and translateSshError reclassifies several of them as
      // «Неверный SSH логин или пароль» (G-07) — so the narrow test let a SPURIOUS auth-error
      // screen through on cold start. Retry ONCE on ANY first-probe failure EXCEPT a changed
      // host key (deterministic + security-sensitive — it goes to the outer catch, which only
      // reports it (D-12), and must never be silently retried). A genuine auth
      // failure simply fails the retry too and surfaces normally (~400ms later), so
      // broadening costs nothing real.
      // R-6: retry the probe up to RETRY_ATTEMPTS times with RETRY_DELAY_MS between
      // attempts BEFORE surfacing the «Сервер недоступен» stub. On launch the panel
      // auto-connects and races the sidecar-version probe (two fresh SSH handshakes at
      // once); the first attempts frequently fail transiently while the server's sshd is
      // still warming, and a single 400ms retry wasn't enough — the stub flashed
      // prematurely (owner report). `loading` stays true across the attempts, so the panel
      // shows the connecting skeleton, not the stub, until ALL attempts fail. A changed
      // host key is deterministic + security-sensitive → thrown immediately to the outer
      // catch, which only reports it and never forgets the key (D-12); NEVER retried.
      //
      // G-32-12 (UAT 2026-09-08, build h2vn6t): the retry budget above is now spent
      // ONLY on failures whose transport broke. Two things forced the change.
      //
      // (1) A NEW race. Fixing auto-connect (G-32-9) means the tunnel now comes up
      //     ~2 s INTO this very SSH session — measured: panel.load.start 10:57:58.326,
      //     autoconnect.connect_invoked 10:58:00.384, panel.load.completed at
      //     10:58:04.929 after 6830 ms of silent retrying. Before G-32-9 the tunnel
      //     only ever came up on a manual click, long after this load had finished, so
      //     the overlap had never happened. Owner's ruling: «SSH-сессия должна пережить
      //     подключение VPN, то есть она не должна там умирать, иначе это странно».
      //     The retry is what makes it survive, so it stays.
      //
      // (2) The old loop retried EVERYTHING except a changed host key — including a
      //     REJECTED PASSWORD, three times, on every panel load, on a server whose
      //     fail2ban this application installs and manages itself. The comment above
      //     argued «a genuine auth failure simply fails the retry too, so broadening
      //     costs nothing real»; that is true of the clock and false of the server's
      //     ban counter. `classifySshFailure` now separates the two: SSH_AUTH_FAILED /
      //     SSH_PASSWORD_REJECTED / SSH_KEY_REJECTED mean the server COMPLETED the
      //     exchange and said no → one attempt, surfaced at once. SSH_AUTH_ERROR /
      //     SSH_KEY_AUTH_ERROR mean the `authenticate_*` call itself errored, i.e. the
      //     pipe broke mid-handshake → retried, because that is the route flip.
      //
      // `retryUnknown: true` preserves the deliberately broad cold-start recovery the
      // comment above describes: an uncoded/unfamiliar russh wording still gets the
      // full budget. Only the named refusals lost it.
      //
      // Both outcomes now write ONE line to activity.log. The error the owner saw on
      // 2026-09-08 left no trace at all — the file held panel.load.start and
      // panel.load.completed and nothing in between — which is why it took a screen
      // recording to know it had happened.
      const RETRY_ATTEMPTS = 3;
      const RETRY_DELAY_MS = 1500;
      const info = await retryOnSshTransport<ServerInfo>(
        () => ask<ServerInfo>("check_server_installation"),
        {
          attempts: RETRY_ATTEMPTS,
          delayMs: RETRY_DELAY_MS,
          retryUnknown: true,
          onTransientFailure: ({ attempt, attempts, code }) => {
            note("STATE", `panel.load.retry attempt=${attempt}/${attempts} code=${code}`);
          },
          onRefusal: ({ code, failureClass }) => {
            note("ERROR", `panel.load.refused class=${failureClass} code=${code}`);
          },
        },
      );
      setServerInfo(info);
      // R2-F08 (Plan 09-37, REVISED): authoritative-read producer for usersKnown.
      // The defect was `|| !silent`, which flipped true on the racy NON-SILENT mount
      // load (where the creds grep fail-softs to []). Corrected rules:
      if (!info.installed || info.relay) {
        // Users card is not shown on a non-installed server — never strand the
        // sentinel; resolve immediately so the install screen isn't blocked.
        setUsersKnownSynced(true);
      } else if (info.users.length > 0) {
        // Populated list is unambiguous proof the count is known.
        setUsersKnownSynced(true);
      } else {
        // installed + empty: could be the cold-start race OR a genuine zero. Don't
        // flip yet. Arm EXACTLY ONE confirming SILENT re-probe (gated by the ref).
        // The re-probe's own settle runs this branch again: populated → set true
        // above; STILL empty → the confirm-in-flight ref is set, so we accept it as
        // a CONFIRMED zero here instead of looping.
        if (usersConfirmInFlightRef.current) {
          // This IS the confirming re-probe and it's still empty → confirmed zero.
          setUsersKnownSynced(true);
        } else if (!usersKnownRef.current) {
          // First empty installed settle → schedule the single confirming re-probe.
          usersConfirmInFlightRef.current = true;
          if (usersConfirmTimeoutRef.current) clearTimeout(usersConfirmTimeoutRef.current);
          usersConfirmTimeoutRef.current = setTimeout(() => {
            usersConfirmTimeoutRef.current = null;
            // Silent so it doesn't toggle loading/skeleton or re-log; loadServerInfo
            // early-returns if host is empty (e.g. after a disconnect).
            void loadServerInfo(true);
          }, 1200);
        }
      }
      if (!silent) {
        setError("");
        setKeyProblem(null);
        setLoginRefusal("");
      }

      // If installed, load config + cert in parallel
      if (info.installed && !info.relay && !silent) {
        // G-32-12: these two ride the POOLED connection and run immediately after the
        // probe — inside the very window auto-connect rewrites the routing table in.
        // Their rejections used to be dropped on the floor by the allSettled, so a flip
        // landing here left the Configuration tab and the certificate card empty with
        // nothing on screen and nothing in the log to explain it.
        //
        // Policy is deliberately STRICTER than the probe's: transport codes only, no
        // `retryUnknown`. The probe can afford to retry an unfamiliar wording because a
        // failed probe blanks the whole panel; these two cannot, because
        // SSH_READ_CONFIG_FAILED is a deterministic server-side condition
        // (server_config.rs returns it when the file is unreadable) and spending the
        // budget on it would add seconds to every load of a server in that state.
        // Two attempts, not three: the pooled handle is re-acquired on the retry, so
        // one fresh connection is the whole of what a route flip needs.
        const PART_ATTEMPTS = 2;
        const PART_DELAY_MS = 800;
        const partOptions = (part: "config" | "cert") => ({
          attempts: PART_ATTEMPTS,
          delayMs: PART_DELAY_MS,
          retryUnknown: false,
          onTransientFailure: ({ attempt, attempts, code }: { attempt: number; attempts: number; code: string }) => {
            note("STATE", `panel.data.retry part=${part} attempt=${attempt}/${attempts} code=${code}`);
          },
        });
        const [cfgResult, certResult] = await Promise.allSettled([
          retryOnSshTransport(
            () => ask<string>("server_get_config"),
            partOptions("config"),
          ),
          retryOnSshTransport(
            () => ask<unknown>("server_get_cert_info"),
            partOptions("cert"),
          ),
        ]);
        if (cfgResult.status === "fulfilled") {
          const val = cfgResult.value;
          setConfigRaw(typeof val === "string" ? val : JSON.stringify(val));
        } else {
          // Still non-fatal — a missing config must not blank a panel whose probe
          // succeeded — but no longer silent. Code only: D-29 (see sshErrorCode).
          note("ERROR", `panel.data.failed part=config code=${sshErrorCode(cfgResult.reason)}`);
        }
        if (certResult.status === "fulfilled") {
          setCertRaw(certResult.value);
        } else {
          note("ERROR", `panel.data.failed part=cert code=${sshErrorCode(certResult.reason)}`);
        }
      }
      // Phase 13.UAT G-02: panelDataLoaded=true даже если server NOT installed.
      // Иначе ControlPanelPage skeleton overlay не снимается (isFirstConnect стоит
      // ждёт onPanelReady), пользователь видит вечный skeleton вместо install screen.
      if (!silent) {
        setPanelDataLoaded(true);
        const dur = Date.now() - loadStartMs;
        note("STATE", `panel.load.completed installed=${info.installed} version=${info.version || "-"} dur=${dur}ms`);
      }
    } catch (e) {
      // D-29, no exception: an activity-log line never carries backend text. G-07 wanted
      // the real cause in the log when the screen says «неверный пароль» (translateSshError
      // words several transport failures that way). The backend code plus the failure class
      // taken from the RAW text give exactly that: `class=transport` next to a wrong-password
      // sentence is the signal. The raw text itself is not recorded; the panel has no copy
      // button, so there is no channel for it.
      const dur = Date.now() - loadStartMs;
      note(
        "ERROR",
        `panel.load.failed ${silent ? "silent=true " : ""}dur=${dur}ms code=${errorLogCode(e)} class=${classifySshFailure(e)}`,
      );
      if (!silent) {
        const errStr = formatError(e);
        // D-12 (owner, 2026-11-05): the panel never drops a pin. A changed key can be an
        // interception, so the user decides with the button; this only says what happened.
        setKeyProblem(hostKeyProblem(e));
        // The panel only needs a flag plus a Russian sentence here, so the pure presenter is
        // used (no second log line). Only `.text` is kept, which never quotes the raw error,
        // so no scrub is needed here (IN-21).
        const { text } = presentError(new Error(errStr), t, "errors.action.ssh_connect");
        setError(text);
        setLoginRefusal(classifySshFailure(e) === "refusal" && !hostKeyProblem(e) ? text : "");
        setServerInfo(null);
        // Также при ошибке — снимаем skeleton, ServerPanel покажет error UI с retry.
        setPanelDataLoaded(true);
      }
    } finally {
      if (!silent) setLoading(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [host, port, sshUser, sshPassword, sshKeyPath]);

  // R2-F08 (Plan 09-37, REVISED): reset the users sentinel whenever the connection
  // target changes (server switch) or disconnects. Without this a freshly-selected
  // server would inherit the previous server's usersKnown=true and skip the skeleton
  // (showing a stale/0 count for a moment). We key on the same connection identity
  // the load effect uses. The cleanup also cancels any pending confirm re-probe so a
  // stale timer can't silently re-probe the OLD host after the user switched servers.
  useEffect(() => {
    setUsersKnownSynced(false);
    usersConfirmInFlightRef.current = false;
    if (usersConfirmTimeoutRef.current) {
      clearTimeout(usersConfirmTimeoutRef.current);
      usersConfirmTimeoutRef.current = null;
    }
    return () => {
      // On host change / unmount: clear the pending confirm timer (loadServerInfo
      // early-returns on empty host, but cancel anyway so no stale re-probe fires).
      if (usersConfirmTimeoutRef.current) {
        clearTimeout(usersConfirmTimeoutRef.current);
        usersConfirmTimeoutRef.current = null;
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [host, port, sshUser, sshPassword, sshKeyPath]);

  useEffect(() => {
    loadServerInfo();
  }, [loadServerInfo]);

  // ─── Action helper ───
  const runAction = useCallback(
    async (name: string, fn: () => Promise<unknown>, successMessage?: string) => {
      setActionLoading(name);
      setActionResult(null);
      try {
        await fn();
        // Refresh state first, then show snackbar
        await loadServerInfo(true);
        pushSuccess(successMessage || t("server.actions.success_generic"));
      } catch (e) {
        // R-11: actionResult is NOT rendered anywhere, so a failed Start/Stop was
        // invisible («нажимаю сервис — ничего не происходит»). Surface the translated
        // error in the shared snackbar (same channel as the success message) so a failed
        // action is never silent. actionResult is kept for stories/back-compat.
        const presented = presentErr(e, "errors.action.server_action", {
          secrets: [sshPassword, host, sshUser],
        });
        setActionResult({ type: "error", message: presented.text });
        if (presented.detail) pushSuccess(presented.text, "error", { detail: presented.detail });
        else pushSuccess(presented.text, "error");
      } finally {
        setActionLoading(null);
      }
    },
    [loadServerInfo, t, pushSuccess, presentErr, sshPassword, host, sshUser]
  );

  // ─── Auto-dismiss action result after 5 seconds (errors only) ───
  useEffect(() => {
    if (!actionResult || actionResult.type === "ok") return;
    const timer = setTimeout(() => setActionResult(null), 5000);
    return () => clearTimeout(timer);
  }, [actionResult]);

  // ─── Optimistic user state updates ───
  const addUserToState = useCallback((username: string) => {
    setServerInfo((prev) => (prev ? { ...prev, users: [...prev.users, username] } : prev));
    // R2-F08 (Plan 09-37): an optimistic add means the user list is now populated,
    // so users are unambiguously known — flip the sentinel even if a populating
    // load hasn't landed yet (keeps the Users card off the skeleton). Use the synced
    // setter so usersKnownRef stays accurate for the loadServerInfo producer.
    setUsersKnownSynced(true);
  }, [setUsersKnownSynced]);

  const removeUserFromState = useCallback((username: string) => {
    setServerInfo((prev) => (prev ? { ...prev, users: prev.users.filter((u) => u !== username) } : prev));
  }, []);

  // ─── Username validation (depends on users domain + serverInfo) ───
  const usernameError = (() => {
    const trimmed = users.newUsername.trim();
    if (!trimmed) return "";
    if (/\s/.test(trimmed)) return "server.users.username_spaces";
    if (serverInfo?.users.includes(trimmed)) return "server.users.username_exists";
    return "";
  })();

  return {
    // Core
    serverInfo,
    // R2-F08 (Plan 09-37): consumed by OverviewSection's Users card to show the
    // loading skeleton until the user count is authoritatively known.
    usersKnown,
    loading,
    error,
    hostKeyProblem: keyProblem,
    loginRefusal,
    actionLoading,
    actionResult,
    setActionResult,
    pushSuccess,

    // Panel data (preloaded)
    configRaw,
    setConfigRaw,
    certRaw,
    setCertRaw,
    panelDataLoaded,

    // Domain slices — flattened onto ServerState for backward compat (D-06).
    ...users,
    ...logs,
    ...dangerZone,

    // Helpers
    sshParams,
    loadServerInfo,
    runAction,
    usernameError,

    // Optimistic updates
    addUserToState,
    removeUserFromState,
    setServerInfo,
    setActionLoading,

    // Configuration-tab refresh signal (UAT-F01)
    configEpoch,
    bumpConfigEpoch,

    // Props pass-through
    host,
    port,
    onDisconnect: props.onDisconnect,
    onSwitchToSetup,
    onClearConfig,
    onConfigExported,
  };
}

export type ServerState = ReturnType<typeof useServerState>;

// Re-export domain state types for consumers that want to depend on slices.
export type { UsersState, LogsState, DangerZoneState };
