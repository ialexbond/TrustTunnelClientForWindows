import { useState, useCallback, useEffect, useRef } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import type { UpdateInfo, UpdateCheckFailure } from "../types";
import { useVpnHeld } from "./useVpnHeld";

// Background check interval — 24h per REQ-18-UPDATE-DETECTION-03 + D-2.4
// (was 6h до Phase 18). App startup check unchanged.
const CHECK_INTERVAL_MS = 24 * 60 * 60 * 1000;

/**
 * Backend reason code → `UpdateCheckFailure`, exhaustively and with NO passthrough.
 *
 * Same device as `vpnEventHelpers.REASON_CODE_I18N`: the backend mints stable ASCII
 * tokens, the presentation boundary is the single place that knows what they mean.
 * The keys mirror `updater.rs` `UPDATE_NO_INTERNET_REASON` /
 * `UPDATE_SERVER_UNREACHABLE_REASON`.
 *
 * A token that is not in this table resolves to `server-unreachable` rather than
 * being carried through as-is. That is deliberate: a passthrough would let a string
 * the front end has never heard of — a stack trace, a hostname, a status line —
 * become the value the card renders. There is no code path here that can put an
 * unknown string on screen.
 */
const FAILURE_BY_REASON_CODE: Record<string, UpdateCheckFailure> = {
  "no-internet": "no-internet",
  "server-unreachable": "server-unreachable",
};

function toCheckFailure(rejected: unknown): UpdateCheckFailure {
  return (
    (typeof rejected === "string" ? FAILURE_BY_REASON_CODE[rejected] : undefined) ??
    "server-unreachable"
  );
}

/**
 * Phase 30 backend contract — `check_app_update_info` wire shape.
 *
 * snake_case because Tauri serializes the Rust struct's own field names onto the wire.
 */
interface AppUpdateInfoWire {
  current_version: string;
  latest_version: string;
  latest_tag: string;
  available: boolean;
  download_url: string;
  release_notes: string;
  sha256: string;
}

/**
 * The update check of the app itself: at the start, once a day, and by the button on the «About»
 * card. The server program has its own mark in `useSidecarUpdateCascade`.
 *
 * A failed check sets `updateInfo.checkError`, so the card names the cause instead of calling the
 * installed version current (Phase 30, ABOUT-01).
 *
 * D-29: nothing here reaches the activity log, only `console.warn` for DevTools.
 */
export function useUpdateChecker() {
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo>({
    // EXISTING (backwards-compat)
    available: false,
    latestVersion: "",
    currentVersion: "",
    downloadUrl: "",
    sha256: "",
    releaseNotes: "",
    checking: false,
    // NEW (Phase 18)
    appAvailable: false,
    lastChecked: null,
    checkError: null,
  });

  /**
   * Жив ли ещё тот, кто просил проверку.
   *
   * Тот же приём, что у эффекта с `getVersion()` внизу файла: флажок, который снимает уборка
   * эффекта, и который перечитывается ПОСЛЕ ожидания. Разница только в носителе — там флажок
   * локальная переменная эффекта, потому что и запрос живёт внутри эффекта; здесь проверку
   * запускает кто угодно и когда угодно (кнопка на карточке, запуск приложения, суточный будильник),
   * поэтому флажок вынесен в ссылку уровня хука. Механизм новым не является.
   *
   * Зачем вообще. Проверка обновлений ходит в сеть и может идти секунды. Если за это время вкладка
   * «О программе» закрылась или закрылось окно, ответ приезжает НЕКОМУ: записывать его в состояние
   * уже некуда, а побочные записи (отметка времени последней проверки) относятся к сеансу, который
   * пользователь уже прервал. React 18 на такую запись не ругается — она просто теряется молча,
   * поэтому дефект был невидимым, а не безобидным.
   */
  const mountedRef = useRef(true);
  useEffect(() => {
    // Значение выставляется в теле эффекта, а не только начальным значением ссылки: в строгом
    // режиме разработки эффекты гасятся и запускаются повторно, и без этой строки второй запуск
    // застал бы флажок уже снятым.
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  /**
   * 40-17 (E-06): while Kill Switch holds the block the internet is closed on purpose. An
   * automatic check at that moment would go out, fail and show a false reason on the "About" card.
   * So the silent check is deferred and runs once when the block is lifted. A check the user
   * started is never deferred.
   *
   * The flag is read through a ref: `checkForUpdates` stays stable (the daily-timer effect waits
   * on it), and recreating it on every hold transition would restart that timer.
   */
  const { held } = useVpnHeld();
  const heldRef = useRef(held);
  heldRef.current = held;
  const deferredWhileHeldRef = useRef(false);

  const checkForUpdates = useCallback(async (silent = false) => {
    if (silent && heldRef.current) {
      deferredWhileHeldRef.current = true;
      return;
    }
    setUpdateInfo(prev => ({ ...prev, checking: true }));
    try {
      // Phase 30: the probe runs in Rust (`check_app_update_info`), not as a
      // cross-origin fetch from the webview. Two reasons, both load-bearing:
      // (1) the app's own CSP names no GitHub origin in `connect-src`
      //     (tauri.conf.json: `connect-src 'self' ipc: http://ipc.localhost`), so a
      //     webview request to the GitHub releases API has no route the policy allows;
      // (2) reqwest can tell a DNS/no-route failure from a server that did not
      //     answer, which `fetch` collapses into one opaque TypeError — and that
      //     distinction is the whole point of the failure plates on the card.
      // Asset selection, the checksum lookup and the version comparison all moved
      // into the command with it; the hook now only maps the answer into state.
      const info = await invoke<AppUpdateInfoWire>("check_app_update_info");
      // Ответ приехал — но, возможно, уже некому. Ранний выход СРАЗУ после ожидания, до разбора
      // ответа и до любой записи: ни состояния, ни отметки времени в хранилище. Смотри пояснение
      // у `mountedRef`.
      if (!mountedRef.current) return;
      // A resolved-but-unusable payload is a FAILED check, not a crash. The command
      // is typed, but the IPC boundary is not: anything that reaches here without
      // the shape we asked for (null, a bare string, a truncated object) used to
      // dereference straight into a TypeError and take the whole About tree down.
      // Routing it into the normal failure path is both safer and more honest —
      // «сервер обновлений не ответил» is exactly what a nonsense answer means.
      if (!info || typeof info !== "object" || typeof info.available !== "boolean") {
        throw new Error("malformed_update_payload");
      }

      const nowIso = new Date().toISOString();
      setUpdateInfo(prev => ({
        ...prev,
        available: info.available,        // EXISTING — backwards-compat alias
        appAvailable: info.available,     // NEW (Phase 18)
        latestVersion: info.latest_version,
        currentVersion: info.current_version,
        downloadUrl: info.download_url,
        sha256: info.sha256,
        releaseNotes: info.release_notes,
        checking: false,
        lastChecked: nowIso,
        // A successful check retires whatever the last failure was. Without this
        // the card would keep naming a cause that is no longer true.
        checkError: null,
      }));
      // tt_last_update_check для 24h cadence rate-limit + debug visibility
      // (CLAUDE.md localStorage table). WR-05: guard the write so a
      // privacy-restricted/quota-exceeded WebView throwing here does not abort
      // the rest of the path — the cadence key is best-effort debug metadata.
      try { localStorage.setItem("tt_last_update_check", nowIso); } catch { /* privacy/quota */ }
    } catch (e) {
      // Phase 30 (ABOUT-01) — no longer a SILENT fail. The failure used to end
      // here in a console.warn, which left `available: false` and made the card
      // assert «У вас установлена актуальная версия» after a check that never
      // succeeded. Now the cause reaches the card as a discriminant.
      //
      // NOTE what is deliberately NOT touched: `lastChecked` and every version
      // field keep their previous values. What the app last actually knew is
      // still true, and the design says so explicitly — the card goes on naming
      // the older moment rather than blanking it.
      //
      // The VERDICT is a different matter and IS cleared. `available` answers
      // "is there an update right now", and a check that failed did not answer
      // it. Leaving it standing produced a state where `checkError` and
      // `available` were both truthy at rest — reachable by a background 24h
      // re-check failing after a successful one, and by two overlapping manual
      // checks settling out of order. That state makes `App.tsx` keep the
      // update dot lit off a check that never succeeded, and it is the same
      // class of lie as the up-to-date plate this phase removes. Only the
      // freshness of the claim is dropped; `latestVersion` survives, so the
      // moment a check succeeds again the dot returns without a refetch.
      console.warn("Update check failed:", e);
      // Отказ тоже адресован живому получателю. Запись в журнал разработчика выше оставлена
      // намеренно — она помогает при разборе и ни на что в приложении не влияет, а вот причина
      // отказа дальше не едет: карточки, которой её показывать, больше нет.
      if (!mountedRef.current) return;
      setUpdateInfo(prev => ({
        ...prev,
        checking: false,
        available: false,
        appAvailable: false,
        checkError: toCheckFailure(e),
      }));
    }
  }, []);

  // Resolve current app version EARLY (Tauri-only, без сети) чтобы AboutPanel
  // / About tab никогда не падали на fallback при offline / GitHub timeout.
  // `getVersion()` читает Cargo.toml/package.json через Tauri runtime, no API.
  useEffect(() => {
    let cancelled = false;
    getVersion()
      .then((v) => {
        if (cancelled) return;
        setUpdateInfo((prev) => (prev.currentVersion ? prev : { ...prev, currentVersion: v }));
      })
      .catch((e) => console.warn("getVersion() failed:", e));
    return () => {
      cancelled = true;
    };
  }, []);

  // One deferred silent check after the hold ends (E-06).
  useEffect(() => {
    if (!held && deferredWhileHeldRef.current) {
      deferredWhileHeldRef.current = false;
      void checkForUpdates(true);
    }
  }, [held, checkForUpdates]);

  // Check on startup + periodic background check every 24 hours (REQ-18-UPDATE-DETECTION-03).
  useEffect(() => {
    checkForUpdates(true);
    const interval = setInterval(() => checkForUpdates(true), CHECK_INTERVAL_MS);
    return () => clearInterval(interval);
  }, [checkForUpdates]);

  return { updateInfo, checkForUpdates };
}
