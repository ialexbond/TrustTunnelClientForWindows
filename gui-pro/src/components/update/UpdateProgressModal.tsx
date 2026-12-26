import { useEffect, useRef } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { RefreshCw } from "lucide-react";
import { Modal } from "../../shared/ui/Modal";
import { Button } from "../../shared/ui/Button";
import { useActivityLog } from "../../shared/hooks/useActivityLog";
import { presentError, usePresentError } from "../../shared/utils/presentError";
import {
  useUpdateProgress,
  UI_STEPS,
  type SshParams,
} from "./useUpdateProgress";

/**
 * The window of a server update (Phase 18, 43): four steps while it runs, then either the caller
 * takes over with the new version or one paragraph says what happened.
 *
 *   - While the update runs the window cannot be closed: the server is being changed, and a cancel
 *     would change nothing about that.
 *   - Afterwards it closes itself: `onSuccess`, then `onClose` once the caller has shown the new
 *     version.
 *   - A failure is told by its code (`app.update.modal.errors.*`): most of them changed nothing,
 *     and only the server knows whether the old version is back.
 *
 * D-29: neither the password nor the text of the backend is ever shown or logged, only texts of
 * the locale files and the code. T-03: never `if (!isOpen) return null` before `<Modal>`.
 */

export interface UpdateProgressModalProps {
  isOpen: boolean;
  onClose: () => void;
  sshParams: SshParams;
  fromVersion: string;
  toVersion: string;
  /**
   * Called once when the server is done. It may return a promise: the window stays until that
   * settles (never longer than SUCCESS_WAIT_MS), so it closes over a card that already shows the
   * new version.
   */
  onSuccess: () => void | Promise<void>;
}

/** The longest the window waits for `onSuccess` before it closes anyway. */
const SUCCESS_WAIT_MS = 15_000;

const FAILED_KEY = "app.update.modal.title_error";

/** The codes of `server_update.rs`, and the watchdog's own one, that have a text of their own. */
const UPDATE_ERRORS = new Set([
  "UPDATE_CHECK_FAILED",
  "UPDATE_DOWNLOAD_FAILED",
  "UPDATE_HASH_MISMATCH",
  "UPDATE_NO_BUILD",
  "UPDATE_NO_ROOM",
  "UPDATE_CANNOT_RUN",
  "UPDATE_NO_ROOT",
  "UPDATE_BUSY",
  "UPDATE_INTERRUPTED",
  "UPDATE_ROLLED_BACK",
  "UPDATE_SERVER_DOWN",
  "UPDATE_CONNECTION_LOST",
  "UPDATE_TIMEOUT",
]);

/** The login failed: the sentence every other window shows for it. */
function sshErrorText(code: string, t: TFunction): string | null {
  const text = presentError(code, t, FAILED_KEY).text;
  return text === t(FAILED_KEY) ? null : text;
}

export function UpdateProgressModal({
  isOpen,
  onClose,
  sshParams,
  fromVersion,
  toVersion,
  onSuccess,
}: UpdateProgressModalProps) {
  const { t } = useTranslation();
  const report = usePresentError();
  const { log: activityLog } = useActivityLog();
  const { state, startUpdate, reset } = useUpdateProgress();

  // ─── T-03: cleanup local state delayed by 200ms after close ──
  useEffect(() => {
    if (isOpen) return;
    const timer = setTimeout(() => {
      reset();
    }, 200);
    return () => clearTimeout(timer);
  }, [isOpen, reset]);

  // ─── Start update on open (idempotent — only fires when idle) ──
  useEffect(() => {
    if (isOpen && state.phase === "idle") {
      activityLog("USER", `server.update.start from=${fromVersion || "-"} to=${toVersion}`, "UpdateProgressModal");
      void startUpdate(sshParams, toVersion).catch((e) => {
        // D-29: НЕ логируем sshParams — useUpdateProgress handles error sanitization
        console.warn("[UpdateProgressModal] startUpdate threw:", String(e));
      });
    }
  }, [isOpen, state.phase, startUpdate, sshParams, fromVersion, toVersion, activityLog]);

  // ─── On success: notify parent, then auto-close (300ms delay D-DECISION-UI-4.4) ──
  //
  // Owner, 2026-11-20 (build z3nkip): the window closed as soon as the server was done, and for
  // about two seconds the card behind it still showed the old version and offered the update
  // again. So the window waits for `onSuccess`. The callbacks go through refs: the re-read hands
  // the caller new ones, and an effect that restarted on them would read the server once more.
  const onSuccessRef = useRef(onSuccess);
  const onCloseRef = useRef(onClose);
  useEffect(() => {
    onSuccessRef.current = onSuccess;
    onCloseRef.current = onClose;
  }, [onSuccess, onClose]);
  useEffect(() => {
    if (state.phase !== "success") return;
    let done = false;
    let limit: ReturnType<typeof setTimeout> | undefined;
    const timer = setTimeout(() => {
      const close = () => {
        if (done) return;
        done = true;
        clearTimeout(limit);
        onCloseRef.current();
      };
      limit = setTimeout(close, SUCCESS_WAIT_MS);
      void Promise.resolve(onSuccessRef.current()).then(close, close);
    }, 300);
    return () => {
      done = true;
      clearTimeout(timer);
      clearTimeout(limit);
    };
  }, [state.phase]);

  // ─── The end leaves one line in the activity log, a failure with its code ──
  useEffect(() => {
    if (state.phase === "success") activityLog("STATE", "server.update.done", "UpdateProgressModal");
    if (state.phase === "error" && state.errorCode) report(state.errorCode, FAILED_KEY);
  }, [state.phase, state.errorCode, report, activityLog]);

  // ─── Lookup current UI step key (fallback to first step) ──
  const uiStepKey = UI_STEPS[state.currentStep] ?? "download";

  // ─── Title + icon by phase ──
  const titleText =
    state.phase === "error"
      ? t("app.update.modal.title_error")
      : t("app.update.modal.title_active");

  // Owner UAT: the error phase has NO title icon — the app has no red/iconed error
  // modals, so the error reads from the copy, not a danger glyph. Active phase keeps
  // its spinning RefreshCw.
  const titleIcon =
    state.phase === "error" ? null : (
      <RefreshCw
        className="w-5 h-5 shrink-0 animate-spin"
        style={{ color: "var(--color-accent-interactive)" }}
        aria-hidden="true"
      />
    );

  const code = state.errorCode ?? "";
  const errorText = UPDATE_ERRORS.has(code)
    ? t(`app.update.modal.errors.${code}`, { from: fromVersion })
    : sshErrorText(code, t) ?? t("app.update.modal.errors.other");

  // ─── Active state: no backdrop/escape close (D-DECISION-UI-4.1) ──
  //     Error state: allow close.
  //     Success state: modal closes automatically — closeable as safety net.
  const canCloseFreely = state.phase !== "active";

  // T-03: NEVER `if (!isOpen) return null` — Modal primitive owns 200ms exit animation
  return (
    <Modal
      isOpen={isOpen}
      // Active state intercepts close attempts (UI-SPEC: no X / backdrop /
      // escape closure during operation). Other phases pass-through.
      onClose={canCloseFreely ? onClose : () => {}}
      size="md"
      closeOnBackdrop={canCloseFreely}
      closeOnEscape={canCloseFreely}
      // Owner UAT: when the modal CAN be closed (error / done — NEVER during the
      // active update), also show the corner X as the standard duplicate close
      // affordance alongside the «Закрыть» button (design-system convention).
      showCloseButton={canCloseFreely}
    >
      {/* EXPLICIT aria — per UI-SPEC §Accessibility, Modal primitive не имеет built-in */}
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="update-modal-title"
        className="space-y-3"
        data-testid="update-progress-modal"
      >
        <h2
          id="update-modal-title"
          className="text-title flex items-center gap-2"
          // Owner UAT: the error modal uses the SAME neutral title as every other
          // modal (text-primary) — no red, no icon. Error reads from the copy.
          style={{ color: "var(--color-text-primary)" }}
        >
          {titleIcon}
          {titleText}
        </h2>

        {state.phase !== "error" && (
          <>
            <p
              className="text-body"
              style={{ color: "var(--color-text-secondary)" }}
              data-testid="update-modal-current-step-label"
            >
              {t(`app.update.modal.step_${uiStepKey}`)}
            </p>

            {/* Linear progress bar (UI-SPEC D-DECISION-UI-4.3 — Phase 17.1 post-UAT pattern) */}
            <div
              className="relative w-full overflow-hidden rounded-full"
              role="progressbar"
              aria-valuenow={Math.round(state.percent)}
              aria-valuemin={0}
              aria-valuemax={100}
              aria-label={t(`app.update.modal.step_${uiStepKey}`)}
              style={{
                height: 8,
                background: "var(--color-bg-surface)",
                border: "1px solid var(--color-border)",
              }}
            >
              <span
                className="absolute top-0 bottom-0 left-0 transition-all duration-500"
                style={{
                  width: `${Math.round(state.percent)}%`,
                  background: "var(--color-accent-interactive)",
                  borderRadius: "inherit",
                }}
              />
            </div>

            {/* Step counter + version transition */}
            <div
              className="flex items-center justify-between text-caption"
              style={{ color: "var(--color-text-muted)" }}
            >
              <span>
                {t("app.update.modal.step_counter", {
                  current: state.currentStep + 1,
                  label: t(`app.update.modal.step_${uiStepKey}`),
                })}
              </span>
              <span
                className="text-mono-sm"
                style={{ color: "var(--color-text-primary)" }}
              >
                {fromVersion
                  ? t("app.update.modal.version_transition", { from: fromVersion, to: toVersion })
                  : `v${toVersion}`}
              </span>
            </div>
          </>
        )}

        {state.phase === "error" && (
          // Owner UAT: plain neutral body (no red banner) — ONE flowing paragraph
          // (not a line-per-sentence stack) so the modal stays compact.
          <p
            className="text-body"
            style={{ color: "var(--color-text-secondary)" }}
            data-testid="update-modal-error-block"
          >
            {errorText}
          </p>
        )}

        {/* Footer — error phase only (active phase intentionally has no
            actionable footer per UI-SPEC D-DECISION-UI-4.1) */}
        {state.phase === "error" && (
          <div
            className="flex justify-end pt-2"
            data-testid="update-modal-footer"
          >
            <Button
              variant="secondary"
              size="sm"
              onClick={onClose}
              data-testid="update-modal-close"
            >
              {t("app.update.modal.close")}
            </Button>
          </div>
        )}
      </div>
    </Modal>
  );
}
