import { useState, useEffect, useMemo, useRef } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import {
  RefreshCw,
  Copy,
  Check,
  Download,
  Search,
} from "lucide-react";
import { Modal } from "../../shared/ui/Modal";
import { Button } from "../../shared/ui/Button";
import { Input } from "../../shared/ui/Input";
import { SegmentedControl } from "../../shared/ui/SegmentedControl";
import { Select } from "../../shared/ui/Select";
import { Skeleton } from "../../shared/ui/Skeleton";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { useActivityLog } from "../../shared/hooks/useActivityLog";
import {
  errorLogCode,
  presentError,
  type PresentedError,
} from "../../shared/utils/presentError";
import { copyText } from "../../shared/utils/copyText";
import { saveFileDialog } from "../../shared/utils/saveFileDialog";
// ─── Module helpers ───────────────────────────────────────────────────────────

function safeHostName(host: string): string {
  return host.replace(/[^a-z0-9]/gi, "_");
}

function tsForFile(): string {
  const d = new Date();
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}-${pad(d.getHours())}${pad(d.getMinutes())}`;
}

type LogSeverity = "error" | "warn" | "info";

/**
 * classifyLogSeverity — derive a severity level from a log line (F13).
 *
 * Returns the LEVEL only — the renderer picks the matching left-bar token. This
 * replaces whole-line colouring (owner section 6.3 «calmer default»): instead of
 * tinting all the text, the row gets a left colour-bar by severity and the text
 * stays in the normal tone. Errors: error / err] / fatal / panic; warnings: warn.
 */
function classifyLogSeverity(line: string): LogSeverity {
  const lower = line.toLowerCase();
  if (
    lower.includes("error") ||
    lower.includes("err]") ||
    lower.includes("fatal") ||
    lower.includes("panic")
  )
    return "error";
  if (lower.includes("warn") || lower.includes("warning")) return "warn";
  return "info";
}

/**
 * severityBarColor — map a severity level to the left-bar colour token. Info
 * lines get a transparent bar so only error/warn draw attention (calmer default).
 */
function severityBarColor(severity: LogSeverity): string {
  if (severity === "error") return "var(--color-danger-fg)";
  if (severity === "warn") return "var(--color-warning-fg)";
  return "transparent";
}

/**
 * IN-08: the one needle the filter and the highlight share — the trimmed query as a
 * case-insensitive pattern. Positions come from the original line, never from a lower-cased
 * copy whose length can differ for some letters.
 */
function searchPattern(query: string): RegExp | null {
  const q = query.trim();
  return q ? new RegExp(q.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "gi") : null;
}

/**
 * renderHighlighted — wrap the matches of `pattern` inside `line` in a <mark> span tinted with
 * --color-warning-tint-30, preserving the surrounding text. The caller builds the pattern once
 * per query, not once per line.
 */
function renderHighlighted(line: string, pattern: RegExp): React.ReactNode[] {
  const parts: React.ReactNode[] = [];
  let i = 0;
  let keyN = 0;
  for (const match of line.matchAll(pattern)) {
    const idx = match.index ?? 0;
    if (idx > i) parts.push(line.slice(i, idx));
    parts.push(
      <mark
        key={`hl-${keyN++}`}
        style={{
          background: "var(--color-warning-tint-30)",
          color: "inherit",
          borderRadius: 2,
          padding: "0 1px",
        }}
      >
        {match[0]}
      </mark>,
    );
    i = idx + match[0].length;
  }
  if (i < line.length) parts.push(line.slice(i));
  return parts;
}

// ─── Drop-window mode (D-11) ──────────────────────────────────────────────────

type ViewMode = "recent" | "window";

/** One journal entry as `get_recent_drops` returns it (newest first). Only what the select reads. */
interface DropView {
  id: string;
  at: string;
  serverName: string | null;
  /** "drop", "planned-restart" or "near-drop"; a near-drop is named in the select (D-06). */
  kind?: string;
  /** The drop's period from Rust (`drop_journal::drop_period`, RFC 3339); null when `at` is unreadable. */
  windowStart?: string | null;
  windowEnd?: string | null;
}

/** The ready periods, in the order the select lists them, after the recent drops. */
const READY_PERIODS: ReadonlyArray<{ key: string; spanSecs: number; labelKey: string }> = [
  { key: "last-hour", spanSecs: 3600, labelKey: "incident.period_last_hour" },
  { key: "last6h", spanSecs: 6 * 3600, labelKey: "incident.period_6h" },
  { key: "last24h", spanSecs: 24 * 3600, labelKey: "incident.period_24h" },
];

const DEFAULT_PERIOD = "last-hour";
const DROP_PREFIX = "drop:";

function parseDrops(value: unknown): DropView[] {
  if (!Array.isArray(value)) return [];
  return value.filter(
    (entry): entry is DropView =>
      typeof entry === "object" &&
      entry !== null &&
      typeof (entry as DropView).id === "string" &&
      typeof (entry as DropView).at === "string",
  );
}

/**
 * The window is a ready period from the PC clock or a drop's own period from Rust, but only as two
 * whole-second numbers: the Rust `validate_window` (37.1-10) is the whitelist (until after since, span at most
 * 25 h, start at most 31 days back) and builds the server command from those numbers alone, never
 * from webview text. A period this build cannot place fails with the code Rust uses for a bad window.
 */
function windowForPeriod(
  key: string,
  nowMs: number,
  drops: DropView[],
): { sinceEpoch: number; untilEpoch: number } {
  if (key.startsWith(DROP_PREFIX)) {
    const entry = drops.find((d) => d.id === key.slice(DROP_PREFIX.length));
    // L-19: the period comes from drop_journal::drop_period, the same source as the incident
    // report, so the report and this panel show one window for one drop. No window, no read.
    const startMs = typeof entry?.windowStart === "string" ? Date.parse(entry.windowStart) : Number.NaN;
    const endMs = typeof entry?.windowEnd === "string" ? Date.parse(entry.windowEnd) : Number.NaN;
    if (Number.isNaN(startMs) || Number.isNaN(endMs)) throw new Error("JOURNAL_WINDOW_INVALID");
    return { sinceEpoch: Math.floor(startMs / 1000), untilEpoch: Math.floor(endMs / 1000) };
  }
  const ready = READY_PERIODS.find((p) => p.key === key) ?? READY_PERIODS[0];
  const untilEpoch = Math.floor(nowMs / 1000);
  return { sinceEpoch: untilEpoch - ready.spanSecs, untilEpoch };
}

/**
 * «28.10, 14:20 · Berlin»: the drop's instant on the PC's own clock, then its server. A near-drop
 * starts with its own word so it never reads as a plain drop (D-06).
 */
function dropOptionLabel(
  entry: DropView,
  locale: string,
  unknownServer: string,
  nearDropWord: string,
): string {
  const date = new Date(entry.at);
  const time = Number.isNaN(date.getTime())
    ? "--:--"
    : new Intl.DateTimeFormat(locale, {
        day: "2-digit",
        month: "2-digit",
        hour: "2-digit",
        minute: "2-digit",
        hourCycle: "h23",
      }).format(date);
  const label = `${time} · ${entry.serverName ?? unknownServer}`;
  return entry.kind === "near-drop" ? `${nearDropWord} · ${label}` : label;
}

// ─── Props ────────────────────────────────────────────────────────────────────

interface SshParams {
  host: string;
  port: number;
  user: string;
  password: string;
  keyPath?: string;
  keyData?: string;
}

interface LogsViewerModalProps {
  isOpen: boolean;
  onClose: () => void;
  sshParams: SshParams;
  /** Optional pre-loaded buffer from parent (e.g. useServerState.serverLogs) */
  initialLogs?: string;
  /**
   * Fired ONLY on a real successful fetch (E-9 + E-20 fix). Carries the freshly
   * fetched logs text + the fetch-success time so the card can render a real
   * preview and a real «Последнее обновление» timestamp. Previously the modal
   * fetched into its own state and never reported back, so the card preview was
   * permanently empty (E-9) and the card fabricated a "now" timestamp on every
   * close regardless of fetch outcome (E-20).
   *
   * D-29: the `text` carries the logs body only between the modal and the card
   * UI — the card must never forward it to the activity-log channel.
   */
  onLogsFetched?: (text: string, timestamp: Date) => void;
  /** Storybook escape hatch — force a specific visual state */
  _forceState?: "loading" | "empty" | "loaded" | "downloading" | "error";
}

// ─── Component ────────────────────────────────────────────────────────────────

/**
 * LogsViewerModal — Phase 17 Plan 05 (D-2.4).
 *
 * Полноэкранный просмотрщик логов сервера:
 *   — Sticky search input (client-side substring filter, D-2.1)
 *   — Scrollable <pre> с auto-color (D-2.2)
 *   — Manual Refresh button (D-2.3, NO auto-polling)
 *   — Action row: Refresh / Copy / Download / Закрыть (sticky bottom)
 *   — Download via plugin-dialog save() + write_string_to_path (D-2.6)
 *
 * T-03 invariant:
 *   — НИКОГДА не делать `if (!isOpen) return null` перед <Modal>.
 *   — Cleanup через setTimeout(200) — после 200ms exit animation.
 *
 * D-29 invariant:
 *   — sshParams.password НИКОГДА не попадает в activityLog.
 *   — Полный контент serverLogs НИКОГДА не попадает в activityLog.
 *   — Логируем только metadata (lines=); хост, пути и сырой текст ошибок не пишем.
 */
export function LogsViewerModal({
  isOpen,
  onClose,
  sshParams,
  initialLogs,
  onLogsFetched,
  _forceState,
}: LogsViewerModalProps) {
  const { t, i18n } = useTranslation();
  const pushSnackBar = useSnackBar();
  const { log: activityLog } = useActivityLog();

  // ─── Local state ───────────────────────────────────────────────────────────
  const [logs, setLogs] = useState<string>(initialLogs ?? "");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<PresentedError | null>(null);
  const [searchQuery, setSearchQuery] = useState("");
  const [copied, setCopied] = useState(false);
  const [downloading, setDownloading] = useState(false);
  const [mode, setMode] = useState<ViewMode>("recent");
  const [windowText, setWindowText] = useState("");
  const [windowLoading, setWindowLoading] = useState(false);
  const [windowError, setWindowError] = useState<PresentedError | null>(null);
  const [period, setPeriod] = useState(DEFAULT_PERIOD);
  const [drops, setDrops] = useState<DropView[]>([]);
  // E-09: the server clock minus the PC clock, only when it is off by more than a minute.
  const [skewSecs, setSkewSecs] = useState<number | null>(null);
  // LS-01: the read held more than the cap, so only the newest part of the window is shown.
  const [windowCut, setWindowCut] = useState(false);
  // A late answer of an abandoned read (mode switched back, a newer read started) is dropped.
  const windowRequest = useRef(0);

  // Retargeted to the scroll container div (the <pre> was removed in favour of a
  // per-line render, F13). Auto-scroll-to-bottom now drives this wrapper.
  const scrollRef = useRef<HTMLDivElement>(null);

  // Apply _forceState for Storybook
  const effectiveLoading = _forceState === "loading" ? true : loading;
  const effectiveDownloading = _forceState === "downloading" ? true : downloading;
  const effectiveError: PresentedError | null =
    _forceState === "error"
      ? { text: t("errors.action.load_server_logs"), detail: "SSH connection failed" }
      : error;
  const effectiveLogs =
    _forceState === "empty"
      ? ""
      : _forceState === "loaded" || _forceState === "downloading"
        ? (logs || initialLogs || "")
        : logs;

  // What the viewer shows right now. Search, copy and download all act on this text, so the file
  // a user saves is exactly what is on the screen.
  const inWindow = mode === "window";
  const viewText = inWindow ? windowText : effectiveLogs;
  const viewLoading = inWindow ? windowLoading : effectiveLoading;
  const viewError = inWindow ? windowError : effectiveError;

  // FE-04: an empty list says why. A successful read of a time window with no lines is not «not
  // loaded»: the endpoint at the normal level logs almost nothing about sessions. «Ничего не найдено»
  // belongs to a typed query only.
  const emptyMessage = searchQuery.trim()
    ? t("server.logs.modal.no_matches")
    : inWindow
      ? t("server.logs.window_empty")
      : viewText.trim()
        ? t("server.logs.modal.no_matches")
        : t("server.logs.modal.no_data");

  // ─── Auto-load on first open (if no initial logs) ─────────────────────────
  // WR-02: read the guard honestly at effect time. The previous
  // `const hasInitialLogsRef = { current: !!logs }` was a plain object literal
  // recreated every render (NOT a useRef), so the *Ref naming was misleading —
  // it was just the current render's !!logs snapshot. We now inline the same
  // checks (logs is seeded from initialLogs ?? "", so !logs already covers the
  // initial-logs case; initialLogs is checked explicitly for clarity). Deps
  // stay [isOpen] on purpose: the parent toggles isOpen per open, so the load
  // fires once on the open edge when the buffer is empty.
  useEffect(() => {
    if (isOpen && !logs && !initialLogs && !_forceState) {
      void handleRefresh();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isOpen]);

  // ─── T-03 cleanup (200ms delay, keeps buffer for next open) ───────────────
  useEffect(() => {
    if (isOpen) return;
    const timer = setTimeout(() => {
      setSearchQuery("");
      setCopied(false);
      setError(null);
      setWindowError(null);
      // FE-05: the drop-window view is a read of one moment. Keeping it would reopen the viewer on a
      // journal slice that may be hours old under a «Последний час» select, with another read's clock
      // note. The next opening starts from today's lines; a read still in flight is retired.
      windowRequest.current += 1;
      setMode("recent");
      setPeriod(DEFAULT_PERIOD);
      setWindowText("");
      setWindowLoading(false);
      setSkewSecs(null);
      setWindowCut(false);
      // Do NOT clear logs — keep buffer for next open
    }, 200);
    return () => clearTimeout(timer);
  }, [isOpen]);

  // ─── Auto-scroll to bottom after load ─────────────────────────────────────
  // Retargeted to the scroll container (the <pre> ref was removed when lines
  // became per-row divs, F13).
  useEffect(() => {
    if (viewText && scrollRef.current) {
      scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
    }
  }, [viewText]);

  // ─── Filtered lines (client-side, D-2.1) ──────────────────────────────────
  // Empty lines are dropped so the per-line render (F13) shows one row per real
  // entry — a trailing newline must not produce a blank trailing row.
  const pattern = useMemo(() => searchPattern(searchQuery), [searchQuery]);
  const filteredLines = useMemo(() => {
    const source = viewText;
    if (!source) return [];
    const lines = source.split("\n").filter((line) => line.trim().length > 0);
    if (!pattern) return lines;
    return lines.filter((line) => line.search(pattern) !== -1);
  }, [viewText, pattern]);

  // ─── Handlers ─────────────────────────────────────────────────────────────

  const sshSecrets = [sshParams.password, sshParams.host, sshParams.user];

  const handleRefresh = async () => {
    setLoading(true);
    setError(null);
    // D-29: хост вводит пользователь, поэтому в журнал активности он не попадает
    activityLog("USER", "logs.refresh");
    try {
      const result = await invoke<string>("server_get_logs", sshParams as unknown as Record<string, unknown>);
      setLogs(result);
      // E-9 + E-20: report the REAL fetched text + the REAL fetch-success time up
      // to the card so its preview and «Последнее обновление» reflect actual data.
      // Fired ONLY here (success path) — a rejected fetch never reaches this line,
      // so the card never fabricates a timestamp (E-20). D-29: body stays in UI.
      onLogsFetched?.(result, new Date());
      // D-29: лог только строки count, НЕ контент
      activityLog("STATE", `logs.loaded lines=${result.split("\n").length}`);
    } catch (e) {
      // The server may echo the typed SSH values back, so the copied detail is scrubbed of
      // them by exact value. The log line carries a code only (D-29).
      setError(
        presentError(e, t, "errors.action.load_server_logs", { secrets: sshSecrets }),
      );
      activityLog("ERROR", `logs.failed code=${errorLogCode(e)}`);
    } finally {
      setLoading(false);
    }
  };

  const loadWindow = async (periodKey: string, knownDrops: DropView[]) => {
    const request = ++windowRequest.current;
    setWindowLoading(true);
    setWindowError(null);
    setSkewSecs(null);
    setWindowCut(false);
    // D-29: the period is a number pair, so only the fact of the read is logged.
    activityLog("USER", "logs.window_refresh");
    try {
      const { sinceEpoch, untilEpoch } = windowForPeriod(periodKey, Date.now(), knownDrops);
      const result = await invoke<{
        text: string;
        skewSecs?: number | null;
        skewNote?: boolean;
        truncated?: boolean;
      }>(
        "server_get_journal_window",
        { ...sshParams, sinceEpoch, untilEpoch },
      );
      if (request !== windowRequest.current) return;
      const text = typeof result?.text === "string" ? result.text : "";
      setWindowText(text);
      setSkewSecs(
        result?.skewNote === true && typeof result.skewSecs === "number" ? result.skewSecs : null,
      );
      setWindowCut(result?.truncated === true);
      // D-29: a line count only, never the journal text.
      activityLog("STATE", `logs.window_loaded lines=${text.split("\n").length}`);
    } catch (e) {
      if (request !== windowRequest.current) return;
      setWindowText("");
      setWindowCut(false);
      setWindowError(presentError(e, t, "server.logs.window_failed", { secrets: sshSecrets }));
      activityLog("ERROR", `logs.window_failed code=${errorLogCode(e)}`);
    } finally {
      if (request === windowRequest.current) setWindowLoading(false);
    }
  };

  const handleModeChange = (next: string) => {
    if (next === mode) return;
    if (next === "window") {
      setMode("window");
      void loadWindow(period, drops);
      // The list of drops is read each time the mode opens; without it only the ready periods
      // are listed, which is the same as «no drops yet».
      invoke<unknown>("get_recent_drops")
        .then((value) => setDrops(parseDrops(value)))
        .catch(() => setDrops([]));
      return;
    }
    // Back to today's view: forget the window read that may still be in flight.
    windowRequest.current += 1;
    setWindowLoading(false);
    setMode("recent");
  };

  const handlePeriodChange = (next: string) => {
    if (next === period) return;
    setPeriod(next);
    void loadWindow(next, drops);
  };

  const handleRefreshView = () => {
    if (inWindow) void loadWindow(period, drops);
    else void handleRefresh();
  };

  const handleCopy = async () => {
    // IN-13: a failed copy says so instead of doing nothing.
    if (!(await copyText(viewText))) {
      pushSnackBar(t("errors.copy_failed"), "error");
      return;
    }
    setCopied(true);
    setTimeout(() => setCopied(false), 2000);
    // D-29: лог только факт копирования, НЕ содержимое logs
    activityLog("USER", "logs.copied");
  };

  const handleDownload = async () => {
    setDownloading(true);
    // D-29: лог только факт начала скачивания
    activityLog("USER", "logs.download_initiated");
    try {
      const kind = inWindow ? "journal" : "logs";
      const filename = `trusttunnel-${kind}-${safeHostName(sshParams.host)}-${tsForFile()}.txt`;
      // The wrapper turns a refusing dialog into a coded error, so the user reads the translated
      // sentence and not the plugin's English (FE-10, T-41a). The filter name is shown by the native
      // window, so it is translated too.
      const dest = await saveFileDialog({
        defaultPath: filename,
        filters: [{ name: t("common.text_file"), extensions: ["txt"] }],
      });
      if (!dest) {
        setDownloading(false);
        return; // user cancelled
      }
      await invoke("write_string_to_path", { content: viewText, destination: dest });
      // D-29: ни путь, ни хост, ни содержимое в журнал не пишем
      activityLog("STATE", "logs.downloaded");
      pushSnackBar(t("server.logs.modal.download_success", { path: dest }));
    } catch (e) {
      const presented = presentError(e, t, "errors.action.save_server_logs", {
        secrets: sshSecrets,
      });
      activityLog("ERROR", `logs.download_failed code=${errorLogCode(e)}`);
      pushSnackBar(presented.text, "error", { detail: presented.detail });
    } finally {
      setDownloading(false);
    }
  };

  // ─── Render (T-03: NEVER return null before <Modal>) ──────────────────────
  return (
    <Modal isOpen={isOpen} onClose={onClose} size="lg" showCloseButton>
      <div className="flex flex-col gap-3">
        {/* Title */}
        <h2 className="text-title mb-1">{t("server.logs.modal.title")}</h2>

        {/* Mode: today's last lines, or the server journal for the time of a drop (D-11). */}
        <SegmentedControl
          aria-label={t("server.logs.window_mode_aria")}
          value={mode}
          onChange={handleModeChange}
          options={[
            { value: "recent", label: t("server.logs.window_recent") },
            { value: "window", label: t("server.logs.window_mode") },
          ]}
        />

        {inWindow && (
          <div>
            <Select
              label={t("server.logs.window_period")}
              aria-label={t("server.logs.window_period")}
              value={period}
              onChange={(e) => handlePeriodChange(e.target.value)}
              options={[
                ...drops.map((entry) => ({
                  value: `${DROP_PREFIX}${entry.id}`,
                  label: dropOptionLabel(
                    entry,
                    i18n.language,
                    t("incident.server_unknown"),
                    t("server.logs.near_drop_prefix"),
                  ),
                })),
                ...READY_PERIODS.map((p) => ({ value: p.key, label: t(p.labelKey) })),
              ]}
            />
            {skewSecs !== null && (
              <p
                className="text-caption mt-1"
                style={{ color: "var(--color-warning-fg)" }}
              >
                {t("server.logs.window_skew", { seconds: Math.abs(skewSecs) })}
              </p>
            )}
            {windowCut && (
              <p
                className="text-caption mt-1"
                style={{ color: "var(--color-warning-fg)" }}
              >
                {t("server.logs.window_truncated")}
              </p>
            )}
          </div>
        )}

        {/* Search input (no sticky — Modal content fits without internal sticking) */}
        <div className="pb-1">
          <Input
            type="text"
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            placeholder={t("server.logs.modal.search_placeholder")}
            icon={<Search className="w-3.5 h-3.5" />}
            clearable
            aria-label={t("server.logs.modal.search_placeholder")}
          />
          {searchQuery && (
            <p
              // 30.1-05: addressable so the plural regression test can read the
              // rendered counter instead of calling t() directly — calling t() is
              // how the milestone review "reproduced" a bug the app cannot reach.
              data-testid="logs-match-count"
              className="text-caption mt-1"
              style={{ color: "var(--color-text-muted)" }}
            >
              {t("server.logs.modal.match_count", { count: filteredLines.length })}
            </p>
          )}
          {/* Hint footer */}
          <p
            className="text-caption mt-1"
            style={{ color: "var(--color-text-muted)" }}
          >
            {t("server.logs.modal.hint_filter")}
          </p>
        </div>

        {/* Scrollable log area.
            scroll-visible restores a thin themed scrollbar — the wrapper would
            otherwise inherit the global scrollbar-hidden rule and hide the
            horizontal bar that long no-wrap lines now need (F13). */}
        <div
          ref={scrollRef}
          className="overflow-auto rounded-[var(--radius-md)] scroll-visible"
          style={{
            maxHeight: "60vh",
            border: "1px solid var(--color-border)",
            background: "var(--color-bg-primary)",
          }}
        >
          {viewLoading && (
            <div className="p-3 flex flex-col gap-2">
              <Skeleton className="h-4 w-full" />
              <Skeleton className="h-4 w-4/5" />
              <Skeleton className="h-4 w-full" />
              <Skeleton className="h-4 w-3/5" />
            </div>
          )}
          {!viewLoading && viewError && (
            <div className="p-3">
              <ErrorBanner message={viewError.text} detail={viewError.detail} />
            </div>
          )}
          {!viewLoading && !viewError && filteredLines.length === 0 && (
            <p
              className="p-3 text-caption"
              style={{ color: "var(--color-text-muted)" }}
            >
              {emptyMessage}
            </p>
          )}
          {!viewLoading && !viewError && filteredLines.length > 0 && (
            // One entry equals one line (F13). whitespace-pre (NOT pre-wrap) keeps
            // long lines on a single row; the wrapper's horizontal scrollbar lets
            // the user pan sideways instead of reading an unreadable wrapped block.
            // data-testid kept as logs-pre for the existing content assertions.
            <div
              className="text-mono-sm whitespace-pre p-3"
              data-testid="logs-pre"
            >
              {filteredLines.map((line, i) => {
                const severity = classifyLogSeverity(line);
                return (
                  <div
                    key={i}
                    data-testid="log-line"
                    data-severity={severity}
                    // Severity is a left colour-bar, not a whole-line tint — the
                    // text stays in the normal tone for a calmer default (owner
                    // section 6.3 / F13). Info lines get a transparent bar.
                    style={{
                      borderLeft: `2px solid ${severityBarColor(severity)}`,
                      paddingLeft: "var(--space-2)",
                      color: "var(--color-text-primary)",
                    }}
                  >
                    {pattern
                      ? renderHighlighted(line, pattern)
                      : line || " "}
                  </div>
                );
              })}
            </div>
          )}
        </div>

        {/* Action row — Refresh / Copy / Download are utility actions. Per the
            GROUP standard (R2-F02b, 09-35, owner decision #4) they CLUSTER right
            with an even gap (justify-end), not spread edge-to-edge: unequal label
            widths under justify-between produced uneven gaps. The redundant
            labeled «Закрыть» button was dropped (F18) — the Modal's corner X
            (showCloseButton) is the single close affordance now. */}
        <div className="flex flex-wrap justify-end gap-2 mt-2">
          <Button
            variant="ghost"
            size="sm"
            icon={<RefreshCw className="w-3.5 h-3.5" />}
            loading={viewLoading}
            onClick={handleRefreshView}
          >
            {t("server.logs.modal.refresh")}
          </Button>
          <Button
            variant="ghost"
            size="sm"
            icon={
              copied ? (
                <Check className="w-3.5 h-3.5" />
              ) : (
                <Copy className="w-3.5 h-3.5" />
              )
            }
            disabled={!viewText}
            onClick={() => void handleCopy()}
          >
            {copied ? t("server.logs.modal.copied") : t("server.logs.modal.copy")}
          </Button>
          <Button
            variant="ghost"
            size="sm"
            icon={<Download className="w-3.5 h-3.5" />}
            loading={effectiveDownloading}
            disabled={!viewText}
            onClick={() => void handleDownload()}
          >
            {t("server.logs.modal.download")}
          </Button>
        </div>
        {/* D-14: the raw journal copy and download stay raw local tools; the hint points to the private report. */}
        <p className="text-caption mt-1" style={{ color: "var(--color-text-muted)" }}>
          {t("logs.privacy_hint")}
        </p>
      </div>
    </Modal>
  );
}
