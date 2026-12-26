import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import { presentError, usePresentError } from "../../shared/utils/presentError";

// ═══════════════════════════════════════════════════════
// Types mirroring Rust server_monitoring::server_get_stats JSON shape.
// Source: gui-pro/src-tauri/src/ssh/server/server_monitoring.rs:131-143
// ═══════════════════════════════════════════════════════

export interface ServerStats {
  cpu_percent: number;
  load_1m: number;
  load_5m: number;
  load_15m: number;
  mem_total: number; // bytes
  mem_used: number; // bytes
  disk_total: number; // bytes
  disk_used: number; // bytes
  unique_ips: number;
  total_connections: number;
  /** IN-06: false when the server could not list its sockets; absent from an older reply. */
  connections_known?: boolean;
  /** false when the endpoint process was not found: counts are then not real zeros (E-10) */
  endpoint_running: boolean;
  uptime_seconds: number;
}

export interface SshParams {
  host: string;
  port: number;
  user: string;
  password: string;
  keyPath?: string;
  [key: string]: unknown;
}

interface Options {
  /** Poll только когда true (D-02, D-03). */
  enabled: boolean;
  /** Default 10_000 (D-01). */
  intervalMs?: number;
}

// Backoff sequence (D-13): normal → slower → paused → reset on first success.
// Index by failureRef.current: 0-1 fails → intervalMs (10s default), 2 fails → 30s, 3+ fails → 60s.
const BACKOFF_SEQUENCE = [10_000, 30_000, 60_000] as const;

/**
 * useServerStats — polling hook для карточек Обзора (Phase 13, D-15).
 *
 * Поведение:
 * - enabled=true → вызывает `server_get_stats` каждые intervalMs (default 10s).
 * - enabled=false → не опрашивает и очищает существующий setInterval.
 * - После 3 подряд ошибок увеличивает паузу до 60s; при первом успехе сбрасывает
 *   failureCount на 0 и возвращается к intervalMs (D-13).
 *
 * Возвращает: { stats, loading, error, failureCount } (D-15).
 *
 * Implementation: использует рекурсивный setTimeout (вместо setInterval),
 * чтобы каждый следующий тик планировался с актуальным backoff-интервалом
 * без необходимости перезапуска useEffect при изменении failureCount
 * (избегает лавины вызовов из-за immediate-fire на каждом перезапуске эффекта).
 */
export function useServerStats(sshParams: SshParams, options: Options) {
  const { enabled, intervalMs = 10_000 } = options;

  const [stats, setStats] = useState<ServerStats | null>(null);
  // BUG-02 fix: init loading=true if polling enabled at mount, so OverviewSection
  // shows Skeleton during the initial 10s setTimeout gap (before first fetch fires).
  const [loading, setLoading] = useState(enabled);
  const [error, setError] = useState<string | null>(null);
  const [failureCount, setFailureCount] = useState(0);
  const failureRef = useRef(0);

  // Destructure primitives for стабильных deps (pattern: useSecurityState.ts:147-162).
  const { host, port, user, password, keyPath } = sshParams;

  // WR-02 fix: the presenter changes reference on language switch.
  // If we include it in fetchStats deps, the polling effect tears down mid-flight
  // and fires a new immediate fetch → doubles SSH channel pressure on the pool
  // (single-handle per server, MaxSessions ~10). Use a ref so translation stays
  // current for error messages WITHOUT retriggering the effect.
  const presentErr = usePresentError();
  const presentErrRef = useRef(presentErr);
  presentErrRef.current = presentErr;
  // Same reason for the translator: later failures of a run use the pure presenter, which
  // needs `t` but must not retrigger the polling effect when the language changes.
  const { t } = useTranslation();
  const tRef = useRef(t);
  tRef.current = t;

  const fetchStats = useCallback(async (signal?: { cancelled: boolean }) => {
    setLoading(true);
    try {
      const s = await invoke<ServerStats>("server_get_stats", {
        host,
        port,
        user,
        password,
        keyPath,
      });
      if (signal?.cancelled) return;
      setStats(s);
      setError(null);
      failureRef.current = 0;
      setFailureCount(0);
    } catch (e) {
      if (signal?.cancelled) return;
      failureRef.current += 1;
      setFailureCount(failureRef.current);
      // Presented text only (FIX-03): a known SSH code reads as its sentence, anything else as
      // the action sentence. No snackbar here: the overview keeps the inline state (E-09).
      // The logging presenter runs for the first failure of a run only (one `ui.error` line,
      // code only, D-29); a poll every 10-60 s must not flood the activity log. The visible
      // text is set on every failure.
      const presented =
        failureRef.current === 1
          ? presentErrRef.current(e, "errors.action.load_server_stats")
          : presentError(e, tRef.current, "errors.action.load_server_stats");
      setError(presented.text);
    } finally {
      // Guard unmounted setState (WR-02b): consumer may have navigated away
      // during the ~2s server_get_stats (sleep 1 for CPU sampling). Without this
      // guard, setLoading(false) fires on an unmounted hook → React warning.
      if (!signal?.cancelled) setLoading(false);
    }
  }, [host, port, user, password, keyPath]);

  // IN-22: the failure run and the numbers belong to one server. A new server starts its own
  // run (its first failure is counted as 1 and logged) and shows none of the old numbers.
  const serverKey = `${host}|${port}|${user}`;
  // Declared before the polling effect, so the reset runs before the new server's first fetch;
  // the mount itself has nothing to reset.
  const lastServerKeyRef = useRef(serverKey);
  useEffect(() => {
    if (lastServerKeyRef.current === serverKey) return;
    lastServerKeyRef.current = serverKey;
    failureRef.current = 0;
    setFailureCount(0);
    setError(null);
    setStats(null);
  }, [serverKey]);

  useEffect(() => {
    if (!enabled) return;

    // WR-02 fix: share cancelled flag with in-flight fetchStats via the signal object.
    // Mutating signal.cancelled in cleanup ensures setState calls inside fetchStats
    // are skipped after unmount — prevents "setState on unmounted component" warnings.
    const signal = { cancelled: false };
    let timeoutId: ReturnType<typeof setTimeout> | null = null;

    const scheduleNext = () => {
      if (signal.cancelled) return;
      // Compute backoff based on current failure count (D-13):
      // 0-1 fails → intervalMs, 2 fails → 30s, 3+ fails → 60s.
      const nextDelay =
        failureRef.current >= 3
          ? BACKOFF_SEQUENCE[2]
          : failureRef.current >= 2
            ? BACKOFF_SEQUENCE[1]
            : intervalMs;

      timeoutId = setTimeout(async () => {
        if (signal.cancelled) return;
        await fetchStats(signal);
        if (signal.cancelled) return;
        scheduleNext();
      }, nextDelay);
    };

    // First fire: IMMEDIATE on mount (Phase 13.UAT G-01 optimization), затем polling
    // каждые intervalMs. До UAT был 10s delay на первый fire — пользователь видел
    // "—" / Skeleton 10+ секунд после auto-reconnect. Immediate fire сокращает
    // latency до ~2s (время выполнения SSH-команды).
    void (async () => {
      if (signal.cancelled) return;
      await fetchStats(signal);
      if (signal.cancelled) return;
      scheduleNext();
    })();

    return () => {
      signal.cancelled = true;
      if (timeoutId !== null) clearTimeout(timeoutId);
    };
  }, [enabled, fetchStats, intervalMs]);

  return { stats, loading, error, failureCount };
}
