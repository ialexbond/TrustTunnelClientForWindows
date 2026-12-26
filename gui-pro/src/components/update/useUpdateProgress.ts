import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

// ─── Frozen contract types (Plan 18-05 backend → Plan 18-06 frontend) ────
export type UpdateUiStep = "download" | "backup" | "apply" | "verify";

/**
 * 4 UI step keys — UI-SPEC D-DECISION-UI-4.2 frozen contract.
 * Linear progress bar shows current step label + percent;
 * step transitions driven by BACKEND_TO_UI_STEP mapping below.
 */
export const UI_STEPS: readonly UpdateUiStep[] = [
  "download",
  "backup",
  "apply",
  "verify",
] as const;

export const UI_STEP_INDEX: Record<UpdateUiStep, number> = {
  download: 0,
  backup: 1,
  apply: 2,
  verify: 3,
};

/**
 * 7 backend step keys (Plan 18-05 server_update.rs frozen contract) →
 * 4 UI step keys (UI-SPEC). `_finalizer` для backend `complete` — terminal
 * step без UI representation (отдельно переключаем phase: success | error).
 *
 * Phase 17.1 Option B pattern mirror — adding a step requires updating
 * BOTH backend и frontend.
 */
export const BACKEND_TO_UI_STEP: Record<string, UpdateUiStep | "_finalizer"> = {
  download_tarball: "download",
  extract: "download",
  backup: "backup",
  swap: "apply",
  restart: "apply",
  verify: "verify",
  complete: "_finalizer",
};

export interface SshParams {
  host: string;
  port: number;
  user: string;
  password: string;
  keyPath?: string;
  keyData?: string;
}

interface UpdateStepPayload {
  step: string;
  status: string;
  percent: number;
  message: string;
}

export interface UpdateProgressState {
  phase: "idle" | "active" | "success" | "error";
  currentStep: number; // UI step index 0..3
  percent: number; // 0..100 — backend-emitted overall percent
  errorCode: string | null;
}

const INITIAL_STATE: UpdateProgressState = {
  phase: "idle",
  currentStep: 0,
  percent: 0,
  errorCode: null,
};

// WR-02 (10.1 review): max gap between progress events before an active update is
// treated as wedged and flipped to a closeable error. Generous (2 min) so a slow
// but still-progressing update never false-times-out.
//
// EXPORTED SINCE 30.1, AND THE TWO UPDATE TRACKS ARE NOW ON ONE BUDGET. The app's own
// self-update in `about/UpdateCard.tsx` had no stall detection at all: a download that
// connected and then went silent pinned the card on «Скачиваем…» for the rest of the
// session, because the Rust download is deliberately untimed (a total budget would abort a
// slow but progressing multi-megabyte transfer) and nothing else was watching. It now arms
// the same watchdog on the same gap. Minting a second constant there would have been two
// numbers meaning «how long may an update go quiet» — and two such numbers drift, so the
// day someone tunes one, the tracks start disagreeing about what «wedged» means.
export const WATCHDOG_MS = 120_000;

export interface UseUpdateProgressResult {
  state: UpdateProgressState;
  startUpdate: (sshParams: SshParams, targetVersion: string) => Promise<void>;
  reset: () => void;
}

/**
 * Phase 18 Plan 06 — state machine + Tauri event listener для update flow.
 *
 * Phase transitions:
 *   idle    → active   (on startUpdate())
 *   active  → success  (on backend complete event status=completed)
 *   active  → error    (on backend complete event status=failed либо invoke reject)
 *   error   → idle     (on reset())
 *   success → idle     (on reset())
 *
 * D-29: the message of an event is a code of `server_update.rs`, never a path or a secret.
 */
export function useUpdateProgress(): UseUpdateProgressResult {
  const [state, setState] = useState<UpdateProgressState>(INITIAL_STATE);
  const unlistenRef = useRef<UnlistenFn | null>(null);
  const isMountedRef = useRef(true);

  // Track mount status — guard setState после unmount, чтобы не leak React warning.
  useEffect(() => {
    isMountedRef.current = true;
    return () => {
      isMountedRef.current = false;
    };
  }, []);

  // ── WR-02 (10.1 review): no-progress watchdog ──────────────────────────────
  // The active update blocks EVERY close path (no X / backdrop / Esc per
  // UI-SPEC), and `invoke('update_sidecar')` can hang silently if the SSH
  // channel wedges (backend neither progresses nor fails). Without a client-side
  // timeout the user is trapped and must kill the app. If NO progress event
  // arrives for WATCHDOG_MS we flip to a closeable `error` (UPDATE_TIMEOUT). The
  // watchdog is re-armed on every real progress event and cleared the moment we
  // leave `active`, so it only fires on a genuine stall — never on a slow but
  // progressing update.
  const watchdogRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const clearWatchdog = useCallback(() => {
    if (watchdogRef.current !== null) {
      clearTimeout(watchdogRef.current);
      watchdogRef.current = null;
    }
  }, []);

  const armWatchdog = useCallback(() => {
    clearWatchdog();
    watchdogRef.current = setTimeout(() => {
      if (!isMountedRef.current) return;
      setState((prev) =>
        prev.phase === "active"
          ? {
              ...prev,
              phase: "error",
              errorCode: "UPDATE_TIMEOUT",
            }
          : prev
      );
    }, WATCHDOG_MS);
  }, [clearWatchdog]);

  // Keep a stable ref to the latest armWatchdog so the mount-time (deps: []) event
  // listener can re-arm on each progress event without re-subscribing.
  const armWatchdogRef = useRef(armWatchdog);
  useEffect(() => {
    armWatchdogRef.current = armWatchdog;
  }, [armWatchdog]);

  // Arm the watchdog while `active`; clear it on every non-active phase (success /
  // error / idle) and on unmount. Arming HERE (not in startUpdate) avoids a race:
  // the idle→active phase change runs this effect's cleanup (clearWatchdog) right
  // after a startUpdate-side arm would set it, cancelling it. Progress events re-arm
  // via the listener (phase stays active, so this effect does not re-run).
  useEffect(() => {
    if (state.phase === "active") armWatchdog();
    else clearWatchdog();
    return clearWatchdog;
  }, [state.phase, armWatchdog, clearWatchdog]);

  // Subscribe to backend event on mount; cleanup unlisten on unmount.
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      try {
        const unlisten = await listen<UpdateStepPayload>(
          "update-protocol-step",
          (event) => {
            if (cancelled || !isMountedRef.current) return;
            const payload = event.payload;
            const uiStep = BACKEND_TO_UI_STEP[payload.step];

            // WR-02: a real step event means the backend is alive — re-arm the
            // no-progress watchdog. Finalizer events (success/failed) leave `active`,
            // so the phase-effect clears the watchdog for them instead.
            if (uiStep !== undefined && uiStep !== "_finalizer") {
              armWatchdogRef.current();
            }

            setState((prev) => {
              // Finalizer (backend `complete`) — переключаем phase.
              if (uiStep === "_finalizer") {
                if (payload.status === "completed") {
                  return {
                    ...prev,
                    phase: "success",
                    percent: 100,
                  };
                }
                if (payload.status === "failed") {
                  // WR-01 (10.1 review): the event carries the code too, the rejected command is
                  // not the only way a failure arrives.
                  return {
                    ...prev,
                    phase: "error",
                    percent: 100,
                    errorCode: payload.message || prev.errorCode || "UPDATE_FAILED",
                  };
                }
                return prev;
              }

              // Unknown step key (shouldn't happen — Plan 18-05 contract frozen).
              if (uiStep === undefined) {
                return prev;
              }

              // Regular step — update UI position + percent. The bar never goes back: a change
              // whose connection broke before it began runs its first steps again.
              return {
                ...prev,
                currentStep: Math.max(prev.currentStep, UI_STEP_INDEX[uiStep]),
                percent: Math.max(prev.percent, payload.percent),
              };
            });
          }
        );
        if (cancelled) {
          unlisten();
        } else {
          unlistenRef.current = unlisten;
        }
      } catch (e) {
        // listen() can reject in non-Tauri environments (Storybook без mock).
        // D-29: НЕ логируем sshParams — listen() never sees them.
        console.warn("[useUpdateProgress] listen failed:", e);
      }
    })();

    return () => {
      cancelled = true;
      if (unlistenRef.current) {
        unlistenRef.current();
        unlistenRef.current = null;
      }
    };
  }, []);

  const startUpdate = useCallback(
    async (sshParams: SshParams, targetVersion: string) => {
      setState({
        ...INITIAL_STATE,
        phase: "active",
      });
      // WR-02: the watchdog is armed by the phase-effect when phase becomes "active"
      // (arming here would be cancelled by that effect's idle→active cleanup).
      try {
        await invoke<void>("update_sidecar", {
          host: sshParams.host,
          port: sshParams.port,
          user: sshParams.user,
          password: sshParams.password,
          keyPath: sshParams.keyPath ?? null,
          keyData: sshParams.keyData ?? null,
          targetVersion,
        });
        // Success event обычно получен через listener выше; idempotent finalize.
        if (isMountedRef.current) {
          setState((prev) =>
            prev.phase === "active"
              ? { ...prev, phase: "success", percent: 100 }
              : prev
          );
        }
      } catch (err) {
        const errorCode = String(err);
        // D-29: НЕ логируем sshParams.password — только error code string.
        console.warn("[useUpdateProgress] update_sidecar rejected:", errorCode);
        if (isMountedRef.current) {
          setState((prev) => ({
            ...prev,
            phase: "error",
            errorCode,
          }));
        }
      }
    },
    []
  );

  const reset = useCallback(() => {
    setState(INITIAL_STATE);
  }, []);

  return { state, startUpdate, reset };
}
