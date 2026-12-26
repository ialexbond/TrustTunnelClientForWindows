/**
 * LogsSection — Phase 17 Plan 05 Card preview (D-2.4 rewrite).
 *
 * Replaces old inline expand pattern with Card+Modal compound:
 *   — Card shows: icon + title + «Последнее обновление: HH:MM DD.MM.YYYY»
 *     (after first load) OR empty state text + «Открыть логи» button.
 *   — LogsViewerModal opened via button; Modal owns full fetch/search/download flow.
 *
 * R4-F06: the card no longer renders a log-preview line (last journal row). Owner
 * wanted the card calm — only title, last-update timestamp and the open button.
 * R4-F07: the timestamp now uses the shared formatLastUpdated («HH:MM DD.MM.YYYY»)
 * so it matches «Проверка IP сервера» and other Service-tab cards.
 *
 * Phase 37.1 (D-18): below the header sits the «Подробный журнал сервера» switch. The endpoint
 * logs nothing about sessions at info, so without a hand switch the server half of a drop stays
 * invisible. The switch restarts the endpoint, so it warns first and shows the level the
 * server's vpn.toml really has (E-02), never a local flag.
 *
 * T-03 invariant: LogsViewerModal is always in the tree — never conditional.
 * No early-return null before <LogsViewerModal>.
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { FileSearch, ScrollText } from "lucide-react";
import { Card } from "../../shared/ui/Card";
import { Button } from "../../shared/ui/Button";
import { RowToggle } from "../../shared/ui/RowToggle";
import { useConfirm } from "../../shared/ui/useConfirm";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { useOptionalVpn, RECONNECT_BUSY, RECONNECT_SUPERSEDED } from "../../shared/context/VpnContext";
import { useControlPanelShown } from "../../shared/context/ControlPanelShownContext";
import { useActivityLog } from "../../shared/hooks/useActivityLog";
import { cn } from "../../shared/lib/cn";
import { errorLogCode, presentError } from "../../shared/utils/presentError";
import { formatLastUpdated } from "../../shared/utils/formatLastUpdated";
import { retryOnSshTransport } from "../../shared/utils/sshRetry";
import { LogsViewerModal } from "./LogsViewerModal";
import type { ServerState } from "./useServerState";

// ─── Props ────────────────────────────────────────────────────────────────────

interface Props {
  state: ServerState;
  /**
   * Story-only escape hatch: seed the «Последнее обновление» timestamp so the
   * post-fetch card state (WithLogs) can be shown in isolation. The real
   * `lastUpdate` is set ONLY by the modal's onLogsFetched callback after a real
   * fetch, which a static story can't fire — so without this seed the WithLogs
   * story is visually identical to Empty. Never passed in production.
   */
  _lastUpdate?: Date | null;
  /**
   * Is the Service tab on screen? All tabs stay mounted, so the section is told when it is shown:
   * the journal level is read on every hidden-to-shown edge (E-02), never kept from an earlier look.
   * Defaults to shown (stories, tests).
   */
  active?: boolean;
}

// ─── Journal status (D-18, E-02) ──────────────────────────────────────────────

/** What `server_get_journal_status` reports: the level the server's vpn.toml really has. */
interface JournalStatus {
  loglevel: string;
  verbose: boolean;
  chainEntry: boolean;
  /** The app's own level drop-in is on the server; without it a verbose level was set by hand. */
  appOwned: boolean;
}

/** A malformed answer is a failed read, never a guessed level. */
function parseJournalStatus(raw: unknown): JournalStatus | null {
  if (raw === null || typeof raw !== "object") return null;
  const r = raw as Record<string, unknown>;
  if (
    typeof r.loglevel !== "string" ||
    typeof r.verbose !== "boolean" ||
    typeof r.chainEntry !== "boolean" ||
    typeof r.appOwned !== "boolean"
  ) {
    return null;
  }
  return { loglevel: r.loglevel, verbose: r.verbose, chainEntry: r.chainEntry, appOwned: r.appOwned };
}

// The levels the switch itself writes. Any other level was set by hand and is shown as it is.

/**
 * E-13: the SSH host of the entry the live session runs through when `host` is the exit of that
 * entry's relay chain, otherwise null. Best effort: the entry needs saved SSH access, and any
 * failure or odd answer reads as «unknown».
 */
async function chainEntryHost(host: string): Promise<string | null> {
  try {
    const entry = await invoke<unknown>("server_live_chain_entry_of", { host });
    return typeof entry === "string" && entry.trim() !== "" ? entry : null;
  } catch {
    return null;
  }
}

// FE-01: the delay of the one automatic re-read after a switch.
const STATUS_RETRY_MS = 3000;

// A read started by opening the tab or by «Повторить» gets a second try when the connection broke:
// the shared SSH connection does not outlive a VPN reconnect, and the next try opens a new one. The
// server settings and the certificate of the panel are read under the same rule (useServerState).
const READ_ATTEMPTS = 2;
const READ_AGAIN_MS = 800;

/** Some error sentences end without a full stop; the retry link follows on the same line. */
const withFullStop = (sentence: string) => (/[.!?…]$/.test(sentence) ? sentence : `${sentence}.`);

// ─── Component ────────────────────────────────────────────────────────────────

export function LogsSection({ state, _lastUpdate, active = true }: Props) {
  const { t } = useTranslation();
  const confirm = useConfirm();
  const pushSnackBar = useSnackBar();
  const { log: activityLog } = useActivityLog();
  // Tests and stories render the card without a VPN provider: no provider means no live session.
  const vpn = useOptionalVpn();
  // Shown means this sub-tab is selected AND the control panel itself is the app tab on screen.
  const panelShown = useControlPanelShown();
  const shown = active && panelShown;
  const [open, setOpen] = useState(false);
  const [lastUpdate, setLastUpdate] = useState<Date | null>(_lastUpdate ?? null);
  // E-9 + E-20 fix: the card's preview and timestamp must reflect a REAL fetch.
  // The modal fetches into its own state and reports success back via
  // `onLogsFetched`; we store that text here (NOT state.serverLogs, which is
  // never written in production — that was the E-9 bug) and derive the preview
  // from it. `lastUpdate` is set ONLY from this callback, never on close (E-20).
  const [fetchedLogs, setFetchedLogs] = useState<string | null>(null);

  const { sshParams } = state;

  // E-02: the level shown is always the one read from the server. `status` null without a
  // `failure` means the first read is still in flight. The failure keeps the caught error, so the
  // row can say why the read failed.
  const [status, setStatus] = useState<JournalStatus | null>(null);
  const [failure, setFailure] = useState<{ error: unknown } | null>(null);
  const [retrying, setRetrying] = useState(false);
  const [switching, setSwitching] = useState(false);
  const [restartSlow, setRestartSlow] = useState(false);
  const [vpnBusy, setVpnBusy] = useState(false);
  // A newer read supersedes an older one, so a late answer never overwrites a fresh level.
  const readSeq = useRef(0);
  // The one automatic re-read after a switch whose read failed or whose restart ran long (FE-01).
  const retryTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const clearRetryTimer = () => {
    if (retryTimer.current !== null) clearTimeout(retryTimer.current);
    retryTimer.current = null;
  };
  // R2-07: the switch can outlive the section (hidden or unmounted during the restart wait, after
  // the cleanup below cleared the timer), so the timer is set, and fires, only while it is on screen.
  const shownRef = useRef(shown);
  shownRef.current = shown;
  const mountedRef = useRef(false);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  /** True when the server answered (or a newer read took over); false when this read failed. */
  const readStatus = useCallback(async (attempts = 1): Promise<boolean> => {
    const seq = ++readSeq.current;
    let next: JournalStatus | null = null;
    let error: unknown = null;
    try {
      next = parseJournalStatus(
        await retryOnSshTransport(
          () =>
            // The second try waits. The section can be gone by then, or the user disconnected from
            // this server: a read would log in again with the access they have just taken back.
            seq === readSeq.current
              ? invoke<unknown>("server_get_journal_status", sshParams)
              : Promise.reject(new Error("superseded")),
          { attempts, delayMs: READ_AGAIN_MS },
        ),
      );
    } catch (e) {
      error = e;
    }
    if (seq !== readSeq.current) return true;
    // FE-01: a failed read keeps the last known level on screen instead of drawing «off» over a
    // server that may really run verbose, and the failure sentence says the level is not confirmed.
    setStatus((prev) => next ?? prev);
    setFailure(next === null ? { error } : null);
    // D-29: a code only, so a failure in the owner's log names its reason.
    if (next === null) activityLog("ERROR", `server_verbose.read_failed code=${errorLogCode(error)}`);
    return next !== null;
  }, [sshParams, activityLog]);

  const retryStatus = async () => {
    setRetrying(true);
    await readStatus(READ_ATTEMPTS);
    setRetrying(false);
  };

  useEffect(() => {
    // E-02 (FE-02): read when the section is shown, again on every return to it, and when the SSH
    // params change. Hidden means no read: the panel stays mounted behind the other tabs.
    if (!shown) return;
    void readStatus(READ_ATTEMPTS);
    return () => {
      // Hiding, unmounting, or new SSH params retires any read still in flight and any read waiting.
      readSeq.current += 1;
      clearRetryTimer();
    };
  }, [readStatus, shown]);

  const handleVerboseChange = async (verbose: boolean) => {
    if (switching || !status) return;
    // D-18: restarting the endpoint cuts every connection to it, so each switch warns first and
    // needs a confirmation. No timer is ever set: the level stays until it is switched by hand.
    const message = status.chainEntry
      ? `${t("server.logs.restart_message")}\n\n${t("server.logs.restart_chain")}`
      : t("server.logs.restart_message");
    const ok = await confirm({
      title: t("server.logs.restart_title"),
      message,
      variant: "warning",
      confirmText: t("server.logs.restart_confirm"),
    });
    if (!ok) return;

    setSwitching(true);
    setRestartSlow(false);
    setVpnBusy(false);
    // What the write itself proved: the endpoint was told to run at this level (FE-01).
    let wrote = false;
    let slow = false;
    try {
      const live = await invoke<boolean>("server_session_is_live_on", { host: sshParams.host });
      const switchLevel = async () => {
        const back = await invoke<boolean>("server_set_endpoint_loglevel", {
          ...sshParams,
          verbose,
        });
        wrote = true;
        if (back === false) {
          slow = true;
          setRestartSlow(true);
        }
      };
      // E-01 (FE-03): a restart the app causes must not be counted as a drop, but it is announced
      // only when it will really hit the live session, and only at that moment. The host names the
      // server whose live session is held back. A journal failure never stops the switch.
      const announce = async (host: string) => {
        try {
          await invoke("note_planned_restart", { kind: "server-verbose", host });
        } catch {
          // Journal only: the restart the user asked for goes ahead.
        }
        // R2-02: taken back when the session moved on while the announcement ran and the reconnect
        // stopped before its teardown (the server is then not touched either).
        return async () => {
          await invoke("withdraw_planned_restart", { kind: "server-verbose" });
        };
      };
      if (live === true && vpn) {
        // D-18 (research Pattern B): the app's own session runs through this server, so the
        // restart happens while that session is down. The save-and-reconnect path tears it
        // down, runs the level switch as its between step, then reconnects to the same server;
        // it reconnects even when the step fails and rethrows the step's error afterwards. The
        // announcement is its `before` step: it runs only when the reconnect really starts
        // (never while another connection flow is busy), with the session still live.
        let stepRan = false;
        try {
          await vpn.onReconnect(
            async () => {
              stepRan = true;
              await switchLevel();
            },
            () => announce(sshParams.host),
          );
        } catch (e) {
          // R2-02: the session moved on while the announcement ran (a backend recovery started),
          // so the reconnect stopped and the server was not touched: the busy line below says so.
          // R3-01: a busy flow dropped the request unrun and said so with a code; same line.
          const stopped =
            e instanceof Error && (e.message === RECONNECT_SUPERSEDED || e.message === RECONNECT_BUSY);
          if (!stopped) throw e;
        }
        // The reconnect did not start (another connection flow is busy): the server was not
        // touched, so say so instead of showing a switch that silently did nothing.
        if (!stepRan) setVpnBusy(true);
      } else {
        // E-13: the live session may run through another server whose chain exits here. Then the
        // restart cuts that session too, so it is announced with the entry's host. Unknown is
        // fine: nothing is announced. Without a provider (tests, stories) there is no session.
        const entry = vpn ? await chainEntryHost(sshParams.host) : null;
        if (entry) await announce(entry);
        await switchLevel();
      }
    } catch (e) {
      // D-29: the log line carries a code only; the copyable detail is scrubbed of the SSH values.
      activityLog("ERROR", `server_verbose.failed code=${errorLogCode(e)}`);
      const presented = presentError(e, t, "errors.action.set_server_verbose", {
        secrets: [sshParams.password, sshParams.host, sshParams.user],
      });
      pushSnackBar(
        presented.text,
        "error",
        presented.detail ? { detail: presented.detail } : undefined,
      );
    } finally {
      // The write went through: show the level it set until the read below confirms or corrects it,
      // so a failed read cannot leave the switch drawn off over a server that runs verbose.
      if (wrote) {
        setStatus((prev) =>
          prev ? { ...prev, loglevel: verbose ? "debug" : "info", verbose, appOwned: verbose } : prev,
        );
      }
      // E-02: whatever happened, show what the server really has now.
      const confirmed = await readStatus();
      setSwitching(false);
      // The endpoint is often still coming back right after the restart: look once more shortly,
      // when the read failed or the restart ran long. One extra read, never a loop.
      if ((!confirmed || slow) && mountedRef.current && shownRef.current) {
        clearRetryTimer();
        retryTimer.current = setTimeout(() => {
          retryTimer.current = null;
          if (mountedRef.current && shownRef.current) void readStatus();
        }, STATUS_RETRY_MS);
      }
    }
  };

  // E-02: a level the app did not set (by hand in the unit) is named as such. A verbose one cannot
  // be switched off from here: the switch would cut the session and change nothing (review 2026-10-28).
  const levelByHand = status !== null && !status.appOwned && status.loglevel !== "info";
  const lockedByHand = levelByHand && status.verbose;
  const levelWord =
    status?.loglevel === "unknown" ? t("server.logs.level_unknown") : (status?.loglevel ?? "");

  // R4-F06: the card no longer shows a log preview line. `fetchedLogs` is still
  // kept — it seeds the modal (`initialLogs`) so re-opening shows the last fetch
  // without re-querying — but it is no longer rendered on the card itself.

  // Real fetch-success callback (E-9 + E-20). D-29: `text` is the logs body and
  // stays in local UI state — it is never forwarded to the activity-log channel.
  const handleLogsFetched = (text: string, timestamp: Date) => {
    setFetchedLogs(text);
    setLastUpdate(timestamp);
  };

  const handleClose = () => {
    setOpen(false);
    // E-20: do NOT set lastUpdate here — it would fabricate "updated now" on
    // every close even when the fetch failed. The timestamp comes only from
    // handleLogsFetched (a real successful fetch).
  };

  return (
    <>
      <Card data-testid="logs-section-card">
        <div className="flex items-center justify-between gap-3">
          <div className="flex items-center gap-3 flex-1 min-w-0">
            <ScrollText
              className="w-5 h-5 shrink-0"
              style={{ color: "var(--color-accent-interactive)" }}
              aria-hidden="true"
            />
            <div className="flex-1 min-w-0">
              <h3 className="text-subtitle">{t("server.logs.card.title")}</h3>
              {lastUpdate ? (
                <p
                  className="text-caption"
                  style={{ color: "var(--color-text-muted)" }}
                >
                  {t("server.logs.card.last_update", {
                    time: formatLastUpdated(lastUpdate),
                  })}
                </p>
              ) : (
                <p
                  className="text-caption"
                  style={{ color: "var(--color-text-muted)" }}
                >
                  {t("server.logs.card.empty")}
                </p>
              )}
            </div>
          </div>
          <Button variant="secondary" size="sm" onClick={() => setOpen(true)}>
            {t("server.logs.card.open_button")}
          </Button>
        </div>

        {/* D-18: the verbose journal switch, drawn like the other rows of the panel (icon, title,
            description, control on the right) and without a divider (owner UAT 2026-10-28). */}
        <div className="mt-4 flex items-center justify-between gap-3">
          <div className="flex items-center gap-3 flex-1 min-w-0">
            <FileSearch
              className="w-5 h-5 shrink-0"
              style={{ color: "var(--color-accent-interactive)" }}
              aria-hidden="true"
            />
            <div className="flex-1 min-w-0">
              <h3 className="text-subtitle">{t("server.logs.verbose")}</h3>
              <p className="text-caption" style={{ color: "var(--color-text-muted)" }}>
                {t("server.logs.verbose_desc")}
              </p>
              {/* The switch itself says the journal is verbose (owner UAT 2026-10-28): only an
                  unusual level or a failure gets its own line. */}
              {levelByHand && (
                <p className="text-caption" style={{ color: "var(--color-text-muted)" }}>
                  {t("server.logs.level_by_hand", { level: levelWord })}
                </p>
              )}
              {/* One caption line, the retry inside it (owner, 2026-11-26): a button next to the
                  sentence was taller than the line and read as a stray box. */}
              {failure && (
                <p className="text-caption" style={{ color: "var(--color-warning-fg)" }}>
                  {withFullStop(
                    presentError(failure.error, t, "server.logs.status_failed", {
                      secrets: [sshParams.password, sshParams.host, sshParams.user],
                    }).text,
                  )}{" "}
                  <button
                    type="button"
                    disabled={retrying}
                    onClick={() => void retryStatus()}
                    className={cn(
                      "rounded-[var(--radius-sm)] whitespace-nowrap",
                      "text-[var(--color-accent-fg)] hover:underline",
                      "outline-none focus-visible:shadow-[var(--focus-ring)]",
                      "disabled:opacity-[var(--opacity-disabled)] disabled:no-underline",
                    )}
                  >
                    {t("server.logs.status_retry")}
                  </button>
                </p>
              )}
              {vpnBusy && (
                <p
                  role="status"
                  className="text-caption"
                  style={{ color: "var(--color-warning-fg)" }}
                >
                  {t("server.logs.vpn_busy")}
                </p>
              )}
              {restartSlow && (
                <p
                  role="status"
                  className="text-caption"
                  style={{ color: "var(--color-warning-fg)" }}
                >
                  {t("server.logs.restart_slow")}
                </p>
              )}
            </div>
          </div>
          <RowToggle
            checked={status?.verbose ?? false}
            onChange={(next) => void handleVerboseChange(next)}
            disabled={(status === null && failure !== null) || lockedByHand}
            // The first read and a read by «Повторить» turn in the switch itself.
            busy={switching || retrying || (status === null && failure === null)}
            aria-label={t("server.logs.verbose")}
          />
        </div>
      </Card>

      {/* T-03: LogsViewerModal always in tree — never conditional */}
      <LogsViewerModal
        isOpen={open}
        onClose={handleClose}
        sshParams={sshParams}
        initialLogs={fetchedLogs || undefined}
        onLogsFetched={handleLogsFetched}
      />
    </>
  );
}
