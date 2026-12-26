import { useState, useEffect } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { Clock, Power } from "lucide-react";
import type { VpnStatus, ReconnectProgress } from "../shared/types";
import { Button } from "../shared/ui/Button";
import { StatusBadge } from "../shared/ui/StatusBadge";
import { ErrorBanner } from "../shared/ui/ErrorBanner";
import { UptimeCounter } from "../shared/ui/UptimeCounter";
import { statusBadgeVariant } from "../shared/lib/statusBadgeVariant";
import { reconnectLabel } from "../shared/utils/reconnectLabel";
import type { ConfigSummary } from "../shared/hooks/useConfigList";
import { useEndpointPasswordProblem } from "../shared/hooks/useEndpointPasswordProblem";
import type { WalkReport } from "../shared/utils/walkReport";
import { FailoverExhaustedNotice } from "./connection/FailoverExhaustedNotice";
import { DropNotice } from "./connection/DropNotice";
import { AdguardDnsHint } from "./connection/AdguardDnsHint";
import { DnsNotice } from "./connection/DnsNotice";
import { HeldNotice } from "./connection/HeldNotice";
import { heldView, useVpnHeld } from "../shared/hooks/useVpnHeld";
import { useAdguardWait } from "../shared/hooks/useAdguardWait";

interface StatusPanelProps {
  status: VpnStatus;
  error: string | null;
  connectedSince: Date | null;
  onConnect: () => void;
  onDisconnect: () => void;
  // 02-20: per-attempt «Попытка N/N» progress, present only during a server-lost
  // `reconnecting` retry (the backend attaches attempt/max to that vpn-status event).
  // null whenever no counter is live.
  reconnectProgress?: ReconnectProgress | null;
  /**
   * F28 (14-UAT round 3): a connect was just clicked and is in its pre-`connecting` window. The
   * «Подключить» button shows an instant spinner so the click on THIS surface
   * (Settings/About tabs render StatusPanel) is not a silent no-op either. Cleared by App.
   */
  connectPending?: boolean;
  /**
   * BUG-A2 (17-uat): a seamless A→B switch is in flight (App's `isSwitching`). A switch holds
   * isSwitching across its final `connecting` leg, during which the App's race-safe onDisconnect
   * (handleUserCancel) is INERT (isSwitching gate) — so the live «Отмена» must be HIDDEN there, or it
   * would be a dead button. Mirrors the ConfigCard `switching` gate. When absent (test call sites that
   * don't wire it), it defaults false — a plain connecting/recovering still shows the live cancel.
   */
  switching?: boolean;
  /**
   * The saved servers, to name the ones an exhausted failover walk tried (D-15). When absent the
   * notice still renders; every tried server then reads «Удалённый сервер».
   */
  configs?: ConfigSummary[];
  /**
   * D-06: the active profile's config path. With `onEnterPassword` it lets the settled error state
   * ask the backend whether that profile's password is missing on this computer. Both are optional:
   * the dashboard passes neither (it never shows an error). The shell strip and the Routing tab pass
   * both; the «Подключение» tab has no StatusPanel and offers the same button above its list.
   */
  activeConfigPath?: string | null;
  /** D-06: «Ввести пароль» — open the connection editor for this profile on its password field. */
  onEnterPassword?: (path: string) => void;
  /** D-06: changes after the active profile was saved, so the presence question is asked again. */
  passwordCheckKey?: number;
  /** The error is a failure of HTTP/2 alone, so the banner offers HTTP/3 for the active profile. */
  offersHttp3?: boolean;
  /** «Включить HTTP/3 и подключиться» for the profile at `path`. */
  onTryHttp3?: (path: string) => void;
}

// UptimeCounter moved to shared/ui/UptimeCounter.tsx (imported above) so the connected lead
// card on «Подключение» reuses the SAME 1s ticker.

// statusBadgeVariant moved to shared/lib/statusBadgeVariant.ts (imported above) so the
// Phase-11 ConfigCard lead card reuses the EXACT SAME mapping without StatusPanel having to
// export a non-component (which would break react-refresh). The colour logic is unchanged.

const NO_CONFIGS: ConfigSummary[] = [];

function StatusPanel({
  status,
  error,
  connectedSince,
  onConnect,
  onDisconnect,
  reconnectProgress = null,
  connectPending = false,
  switching = false,
  configs = NO_CONFIGS,
  activeConfigPath = null,
  onEnterPassword,
  passwordCheckKey = 0,
  offersHttp3 = false,
  onTryHttp3,
}: StatusPanelProps) {
  const { t } = useTranslation();
  const [errorDismissed, setErrorDismissed] = useState(false);
  const [walkReport, setWalkReport] = useState<WalkReport | null>(null);

  // 40-14 (S1, D-12): while the Kill Switch holds the internet closed and the app is already trying
  // to get the link back, the panel says so and offers one way out. `heldView` ignores a stale flag
  // on any other status.
  const { held } = useVpnHeld();
  const waitsForAdguard = useAdguardWait(status);
  const showHeld = heldView(held, status);
  // «Отключить» was pressed during this hold; reset while rendering when the layout turns off (React's
  // «state from a changed prop» pattern) so a later hold starts with a fresh enabled button.
  const [heldPressPending, setHeldPressPending] = useState(false);
  if (!showHeld && heldPressPending) setHeldPressPending(false);

  // E-10: the exhausted-walk notice (and its «Повторить») belongs to the settled error state only.
  // A session that is connecting, live, reconnecting, recovering, disconnecting or being switched
  // is not exhausted, whatever report the backend still holds.
  const inSettledError = status === "error" && !switching;

  // Read the walk report once per entry into the settled error state. The state is set in the
  // promise callback; a read that fails leaves the plain error banner in place. Leaving the state
  // drops the report so a later error never shows a stale one.
  useEffect(() => {
    if (!inSettledError) return;
    let cancelled = false;
    invoke<WalkReport | null>("get_failover_walk_report")
      .then((report) => {
        if (!cancelled) setWalkReport(report ?? null);
      })
      .catch(() => {
        // The report is an extra; without it the plain banner still tells the user what failed.
      });
    return () => {
      cancelled = true;
      setWalkReport(null);
    };
  }, [inSettledError]);

  // D-06: the same read-once-per-entry shape. The hook asks the backend command
  // `endpoint_password_problem` for the active profile. The answer is only a code, no path or
  // secret comes back. A rejection leaves the button hidden: the error text alone is still true.
  const canOfferPassword = inSettledError && !!activeConfigPath && !!onEnterPassword;
  // true only after the backend said for certain that the active profile has no password to use.
  const passwordMissing =
    useEndpointPasswordProblem(canOfferPassword, activeConfigPath, passwordCheckKey) !== null;

  const showExhaustedNotice = inSettledError && walkReport?.exhausted === true && !errorDismissed;

  // Where a LIVE «Отмена» may be OFFERED — kept aligned with where the App's race-safe
  // `handleUserCancel` actually WORKS, so this is never a dead button and never a hidden live one.
  //
  // `connecting` / `recovering`: the App's `reconnectResolve` latch is guaranteed null there, so
  // the handler proceeds. Shown EVEN WHILE `connectPending` — a plain connect holds
  // pendingConnectPath for the WHOLE connecting span, so gating on `!connectPending` would hide the
  // cancel for the entire normal connect (the «нет кнопки отмены при обычном подключении» bug).
  //
  // `reconnecting` USED TO BE excluded outright as ambiguous: the status is set BOTH by the Rust
  // auto-retry supervisor (where the cancel works) and by a FE save-and-reconnect whose teardown
  // arms the shared latch (where it would be inert). Hiding it in both cases is what the owner hit
  // in UAT (2026-08-26): ten attempts deep into an automatic reconnect, the ONLY way to stop was
  // the tray menu — which does work, because it calls `tray_vpn_disconnect` directly. The two cases
  // ARE distinguishable: a FE save-and-reconnect raises `pendingConnectPath` → `connectPending` for
  // exactly its own span (`handleReconnectGuarded`, cleared in the same `finally`), while a backend
  // auto-retry raises nothing on the frontend at all. So `reconnecting && !connectPending` is
  // precisely «this reconnect is the backend's, and the cancel will land».
  //
  // `switching` hides it everywhere: a seamless A→B switch holds isSwitching across its `connecting`
  // leg, during which the handler is inert by its own gate.
  const showLiveCancel =
    !switching &&
    (status === "connecting" ||
      status === "recovering" ||
      (status === "reconnecting" && !connectPending));
  // …and the inert spinner is the exact complement, so the two can never render together.
  const showInertSpinner =
    !showLiveCancel &&
    (status === "disconnecting" || status === "reconnecting" || switching);

  useEffect(() => {
    // F2: reset the dismissal when the error MESSAGE changes, NOT on every status tick.
    // Keying on [status] re-showed a banner the user had just dismissed on the very next
    // status event (e.g. a reconnecting tick) — clear_vpn_error no-ops while the live
    // status isn't Error, so the message stayed non-null and the banner popped back (the
    // "крестик не закрывает ошибку" bug). Keying on [error] keeps a dismiss sticky until
    // a genuinely NEW message arrives.
    // eslint-disable-next-line react-hooks/set-state-in-effect -- a new error message must reset the dismissal so the new banner renders on the same frame
    setErrorDismissed(false);
  }, [error]);

  // 02-09 (UAT Gap #3): dismissing the error banner must clear it in ALL windows, not
  // just this one. We invoke the backend `clear_vpn_error` command — it routes the
  // clear through the single status writer, which fans a `vpn-status` (disconnected /
  // null) event out to every window AND wipes the snapshot, so the error can no longer
  // linger on another window or re-surface on the next mount. The local
  // `setErrorDismissed(true)` is kept ONLY as an optimistic hide for THIS frame; the
  // IPC call is the source of truth (a local-only dismiss path is intentionally gone).
  const handleDismiss = () => {
    setErrorDismissed(true); // optimistic local hide
    void invoke("clear_vpn_error").catch(() => {
      // Backend unavailable (should not happen in-app) — the optimistic hide above
      // already removed the banner locally; the next vpn-status event reconciles state.
    });
  };

  // F2: a LOCAL-only dismiss for the recovering/reconnecting banner. The backend
  // `clear_vpn_error` deliberately no-ops while the live status isn't Error (the system
  // message self-clears on the next transition), so calling it there would be a dead
  // affordance. A local hide lets the user close the banner; a genuinely NEW error
  // message re-shows it (errorDismissed resets on [error]). This replaces the old
  // behavior where these states showed NO X at all — the user reported wanting to close it.
  const handleDismissLocal = () => {
    setErrorDismissed(true);
  };

  const isConnected = status === "connected";

  const statusLabel = isConnected
    ? t("status.connected")
    : status === "connecting"
      ? t("status.connecting_short")
      : status === "reconnecting"
        ? t("status.reconnecting_short")
        : status === "disconnecting"
          ? t("status.disconnecting_short")
          : status === "recovering"
            ? t("status.recovering_short")
            : status === "error"
              ? t("status.error")
              : t("status.disconnected");

  // 02-20: a descriptive sub-text under the badge clarifies what the app is doing.
  // - recovering (local net gone): «Соединение с интернетом потеряно. Восстановление…»
  //
  // WR-01: the «Связь с сервером потеряна» line is NO LONGER shown here. It now lives
  // SOLELY in the error BANNER (useVpnEvents sets errors.server_connection_lost on a
  // `tunnel-lost` drop). Rendering it both here and in the banner produced two copies
  // of the same sentence on screen during a server-lost retry. The StatusPanel
  // sub-text for a `reconnecting` retry is now JUST the «Попытка N/N» counter (rendered
  // separately below); the headline + banner carry the "what happened" message.
  const statusDetail =
    status === "recovering"
      ? t("status.recovering_detail")
      : status === "connecting"
        ? t(waitsForAdguard ? "status.adguard_wait" : "status.connecting_detail")
        : null;

  return (
    <div
      className="border-b border-[var(--color-border)]"
      style={{ boxShadow: "var(--shadow-sm)" }}
    >
      <div className="px-[var(--space-4)] flex items-center justify-between min-h-[52px] py-[var(--space-1)]">
        <div className="flex items-center gap-[var(--space-3)] min-w-0">
          <StatusBadge
            variant={showHeld ? "connecting" : statusBadgeVariant(status)}
            label={showHeld ? t("status.held_short") : statusLabel}
          />

          {isConnected && connectedSince && (
            <div className="flex items-center gap-[var(--space-1)] text-xs font-mono tabular-nums text-[var(--color-text-muted)]">
              <Clock className="w-3.5 h-3.5" aria-hidden="true" />
              <UptimeCounter since={connectedSince} />
            </div>
          )}

          {/* 02-20: descriptive sub-text + «Попытка N/N» counter (recovering /
              server-lost reconnecting). Truncates so a long line never pushes the
              toggle button off the row. */}
          {(showHeld || statusDetail || reconnectProgress) && (
            <div className="flex flex-col min-w-0 text-xs leading-tight text-[var(--color-text-muted)]">
              {/* 40-14: while held, the line says why nothing works; neither the recovering text nor the
                  attempt counter shows (the internet is closed on purpose). */}
              {showHeld && <span className="truncate">{t("status.held_detail")}</span>}
              {!showHeld && statusDetail && <span className="truncate">{statusDetail}</span>}
              {!showHeld && status === "reconnecting" && reconnectProgress && (
                <span className="tabular-nums">
                  {/* The sentence is chosen by `reconnectLabel`, shared with ConfigCard — see that
                      file for why the same two integers need interpreting, and why the choice must
                      not be inlined here (the two surfaces drifted apart once already). */}
                  {(() => {
                    const label = reconnectLabel(reconnectProgress);
                    return t(label.key, label.vars);
                  })()}
                </span>
              )}
            </div>
          )}
        </div>

        <div className="shrink-0">
          {/* F3: gate on `!switching`. During a seamless switch the status transiently passes
              through `connected` (A still live during B's teardown / A reconnected on revert) — without
              this gate the `connected` «Отключить» AND the `switching` inert spinner below would BOTH
              render (two buttons). The switch owns the control face (the inert spinner); the disconnect
              button hides. Mirrors the other branches' `!switching` gates (all mutually exclusive). */}
          {/* 40-14 (D-14): the way out of a hold. It comes first, needs no confirmation and is blocked
              only by its own press until the held layout ends. */}
          {showHeld && (
            <Button
              variant="danger"
              size="sm"
              onClick={() => {
                setHeldPressPending(true);
                onDisconnect();
              }}
              loading={heldPressPending}
              disabled={heldPressPending}
              aria-label={t("buttons.disconnect")}
              // The icon goes through the `icon` prop so `loading` swaps it for the spinner; a child
              // icon stayed next to the spinner and widened the button by one icon on press. The
              // fixed width keeps the 14 -> 16 px swap from moving the wrapper.
              icon={<Power className="w-3.5 h-3.5" />}
              className="min-w-[9rem] justify-center"
            >
              {t("buttons.disconnect")}
            </Button>
          )}
          {!showHeld && status === "connected" && !switching && (
            <Button variant="danger" size="sm" onClick={onDisconnect} aria-label={t("buttons.disconnect")}>
              <Power className="w-3.5 h-3.5" />
              {t("buttons.disconnect")}
            </Button>
          )}
          {/* 02-20 SPEC §4 / BUG-A2 (17-uat): a LIVE «Отмена» (ENABLED) so the user can abort the
              wait. The action is the App's race-safe user cancel (onDisconnect → handleUserCancel →
              vpn_disconnect). `showLiveCancel` is computed above so the show-condition and the
              inert spinner below are mutually exclusive BY CONSTRUCTION rather than by two
              conditions a later edit could let overlap. */}
          {!showHeld && showLiveCancel && (
            <Button variant="ghost" size="sm" onClick={onDisconnect}>
              <Power className="w-3.5 h-3.5" />
              {t("buttons.cancel")}
            </Button>
          )}
          {/* INERT spinner (no live cancel): the non-cancelable teardown («Отключение»), a
              save-and-reconnect whose latch makes the handler inert, and a seamless `switching`
              leg. The F28 pre-`connecting` instant feedback is NOT here — it lives on the connect
              button's `loading={connectPending}` for the error/disconnected status (below). */}
          {!showHeld && showInertSpinner && (
            <Button variant="ghost" size="sm" disabled loading>
              {statusLabel}
            </Button>
          )}
          {!showHeld && (status === "error" || status === "disconnected") && !switching && (
            // F28: instant spinner from the click on, before status→connecting.
            // F3: gate on `!switching`. A seamless switch transiently passes through `disconnected`
            // (between the teardown and the new connect) — without this gate the connect button AND the
            // `switching` inert spinner above would BOTH render (two buttons). The switch owns the face.
            <Button variant="ghost" size="sm" onClick={onConnect} loading={connectPending}>
              {t("buttons.connect")}
            </Button>
          )}
        </div>
      </div>

      {!showHeld && showExhaustedNotice && walkReport && (
        <FailoverExhaustedNotice
          report={walkReport}
          configs={configs}
          onDismiss={handleDismiss}
          className="mx-[var(--space-4)] mb-[var(--space-2)]"
        />
      )}

      {/* One persistent banner at a time: the drop notice yields to the exhausted-walk notice. */}
      {!showHeld && !showExhaustedNotice && <DropNotice className="mx-[var(--space-4)] mb-[var(--space-2)]" />}

      {/* 40-14 (D-13): while held, the Wi-Fi hint is the only banner; the others return after the hold. */}
      {showHeld && <HeldNotice className="mx-[var(--space-4)] mb-[var(--space-2)]" />}

      {/* G-38-12: Connected stays, the words say that names do not resolve. */}
      <DnsNotice status={status} className="mx-[var(--space-4)] mb-[var(--space-2)]" />
      <AdguardDnsHint status={status} className="mx-[var(--space-4)] mb-[var(--space-2)]" />

      {!showHeld && error && !errorDismissed && !showExhaustedNotice && (
        <ErrorBanner
          variant="error"
          message={error}
          action={
            inSettledError && offersHttp3 && activeConfigPath && onTryHttp3 ? (
              <Button
                variant="primary"
                size="sm"
                onClick={() => onTryHttp3(activeConfigPath)}
                disabled={connectPending}
              >
                {t("connection.enable_http3")}
              </Button>
            ) : undefined
          }
          // F2: offer the dismiss (X) in EVERY banner state. `status === "error"` is the
          // authoritative dismiss (routes through `clear_vpn_error` so it clears across
          // windows + the snapshot). `recovering`/`reconnecting` carry a system message
          // that `clear_vpn_error` would no-op on, so they get a LOCAL-only hide — the
          // user can still close the banner (previously these showed NO X, which the user
          // reported as "крестик не закрывает"), and a genuinely new message re-shows it.
          onDismiss={
            status === "error"
              ? handleDismiss
              : status === "recovering" || status === "reconnecting"
                ? handleDismissLocal
                : undefined
          }
          className="mx-[var(--space-4)] mb-[var(--space-2)]"
        />
      )}

      {/* D-06: directly under the banner, so the sentence and its way out read as one block. Shown
          only while the banner is, for a definite «пароль не найден» in the settled error state. */}
      {!showHeld &&
        error &&
        !errorDismissed &&
        !showExhaustedNotice &&
        canOfferPassword &&
        passwordMissing &&
        activeConfigPath && (
          <div className="mx-[var(--space-4)] mb-[var(--space-2)]">
            <Button variant="secondary" size="sm" onClick={() => onEnterPassword?.(activeConfigPath)}>
              {t("status.enter_password")}
            </Button>
          </div>
        )}
    </div>
  );
}

export default StatusPanel;
