import { useId } from "react";
import { useTranslation } from "react-i18next";
import {
  XCircle, AlertTriangle, ChevronUp, ChevronDown, Copy, ClipboardCheck,
} from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { IconButton } from "../../shared/ui/IconButton";
import { presentError, redactErrorDetail } from "../../shared/utils/presentError";
import { formatElapsed } from "../../shared/utils/formatElapsed";
import type { WizardState } from "./useWizardState";
import { useSiteChangeRecheck } from "./useSiteChangeRecheck";
import { formatLetsEncryptRetryTime, parseLetsEncryptRetryAfter } from "./letsEncryptRateLimit";

export function ErrorStep(w: WizardState) {
  const { t, i18n } = useTranslation();
  // Disclosure a11y contract (D-04 / UI-SPEC A11y): the "Подробнее" toggle owns
  // aria-expanded and aria-controls; the raw-log panel is a labelled role=region
  // with this id as its target.
  const logsRegionId = useId();

  // G-39-18: the install was refused because a site change on the server is not finished (early,
  // before any write, or late, during the install). The wizard re-checks the server read-only
  // every 15 s for up to 5 minutes and offers to continue once the change is over.
  const errorCode = w.errorMessage.split("|")[0].trim();
  const isSiteBusy = errorCode === "CAMOUFLAGE_BUSY" || errorCode === "CAMOUFLAGE_BUSY_DURING_INSTALL";
  const recheck = useSiteChangeRecheck({
    enabled: isSiteBusy,
    host: w.host,
    port: parseInt(w.port, 10),
    user: w.sshUser,
    authArgs: w.buildAuthArgs(),
  });

  // Smart error hints based on error message and deploy logs.
  //
  // UAT 2026-05-20 — re-ordered: port-in-use is checked FIRST and short-circuits
  // the letsencrypt hint. Old logic flagged letsencrypt on ANY certbot mention
  // — even successful logs ("Account registered", "Successfully received
  // certificate") — which then shadowed the real cause when the endpoint
  // crashed binding to port 443 ("Address in use").
  //
  // Also tightened letsencrypt detection: only triggers on explicit failure
  // keywords, not on background mentions of "certbot".
  const rawText = [w.errorMessage, ...w.deployLogs.map(l => l.message)].join("\n");
  const allText = rawText.toLowerCase();
  const hints: string[] = [];
  // G-39-37: Let's Encrypt refuses another certificate for the same domain within a week. That is
  // the whole cause, so it replaces the generic DNS / certbot / port-80 / reachability hints, which
  // would send the user to check things that are fine.
  const isLetsEncryptRateLimited =
    allText.includes("too many certificates") &&
    allText.includes("already issued for this exact set of identifiers");
  // SSH_CONFIG_DIVERGES = the server has a config that differs from the wizard's (e.g. a
  // prior failed install left vpn.toml/hosts.toml with a wrong domain). The lead + hint
  // both tell the user to press «Переустановить» — this flag drives that button below
  // (it was MISSING, so the user was dead-ended with an action they couldn't take).
  const isConfigDiverges = w.errorMessage.startsWith("SSH_CONFIG_DIVERGES");
  if (allText.includes("address in use") || allText.includes("os error 98")) {
    // UAT 2026-05-20 — backend dumps `ss -tlnp` output when 443 is busy,
    // e.g. `users:(("nginx",pid=163333,fd=5))`. Pull the process name out so
    // we can blame the right culprit instead of the generic "old TrustTunnel"
    // line. Match common web/proxy servers; fall back to generic if nothing
    // recognised.
    const portHolderMatch = allText.match(/users:\(\("([a-z0-9_.-]+)"/i);
    const holder = portHolderMatch?.[1] ?? "";
    if (holder && holder !== "trusttunnel_endpoint") {
      hints.push(t('wizard.error.hint_port_held_by', { process: holder }));
    } else {
      hints.push(t('wizard.error.hint_port_in_use'));
    }
  }
  if (isLetsEncryptRateLimited) {
    const retryAt = parseLetsEncryptRetryAfter(rawText);
    hints.push(
      retryAt
        ? t('wizard.error.hint_letsencrypt_rate_limit', { time: formatLetsEncryptRetryTime(retryAt, i18n.language) })
        : t('wizard.error.hint_letsencrypt_rate_limit_no_time'),
    );
  }
  if (!isLetsEncryptRateLimited && (allText.includes("nxdomain") || (allText.includes("dns") && allText.includes("domain")))) {
    hints.push(t('wizard.error.hint_dns'));
  }
  const certbotFailed =
    allText.includes("certbot failed") ||
    allText.includes("challenge failed") ||
    // WR-07: parenthesise the `&&` sub-expressions inside the `||` chain so the
    // grouping is explicit (behavior is unchanged — `&&` already binds tighter).
    (allText.includes("acme") && allText.includes("fail")) ||
    ((allText.includes("letsencrypt") || allText.includes("let's encrypt")) && allText.includes("error"));
  if (certbotFailed && !isLetsEncryptRateLimited) {
    if (!hints.length) hints.push(t('wizard.error.hint_letsencrypt'));
  }
  // UAT 2026-05-20 — certbot's challenge log carries the precise network
  // diagnostic; surface it instead of the generic "port 80 should be open"
  // line so the user knows whether to fix nginx (refused) or the upstream
  // firewall / cloud security group (timeout).
  // The weekly-limit answer settles the cause, so the port-80 and reachability hints stay out.
  if (!isLetsEncryptRateLimited) {
    if (allText.includes("timeout during connect") || (allText.includes("acme-challenge") && allText.includes("timeout"))) {
      hints.push(t('wizard.error.hint_port_80_timeout'));
    } else if (allText.includes("acme-challenge") && allText.includes("connection refused")) {
      hints.push(t('wizard.error.hint_port_80_refused'));
    } else if (allText.includes("port 80")) {
      hints.push(t('wizard.error.hint_port_80'));
    }
  }
  if (!isLetsEncryptRateLimited && (allText.includes("connection refused") || allText.includes("connection timed out") || allText.includes("os error 10054") || allText.includes("os error 10060"))) {
    hints.push(t('wizard.error.hint_unreachable'));
  }
  if (!isLetsEncryptRateLimited && (allText.includes("authentication") || allText.includes("auth failed") || allText.includes("permission denied"))) {
    hints.push(t('wizard.error.hint_auth_failed'));
  }
  // C-05 (06-08): match the RAW marker (precise) rather than a keyword scan of the
  // logs. SSH_CONFIG_DIVERGES means the server already has a different config; the
  // user should reinstall to apply theirs — «Переустановить» does this safely
  // (overwriteConfig=true, credentials preserved). Safety net for any GENUINE
  // divergence; the normalizer suppresses the inert-legacy-key false-positive.
  // G-39-38: no «Возможная причина» hint here any more. The lead above already says what
  // «Переустановить» does, and the old hint repeated it while blaming files «from an earlier
  // version» that a failed attempt a minute before had just written.
  // C-06 (06-14): port-80-busy on Let's Encrypt. deploy_configure now preserves the
  // install script's SSH_CERTBOT_PORT80_BUSY marker as the error code (not the opaque
  // SSH_CONFIG_CREATE_FAILED), so we key on the CODE (precise) — the marker text is
  // already lowercased into allText too. The fastest fix for a non-technical user with
  // no spare :80 is to switch to a self-signed certificate, so this is offered as the
  // PRIMARY action below (not just a hint).
  const isPort80Busy =
    w.errorMessage.startsWith("SSH_CERTBOT_PORT80_BUSY") ||
    allText.includes("ssh_certbot_port80_busy");
  if (isPort80Busy) {
    hints.push(t('wizard.error.hint_port_80_busy'));
  }

  return (
    <div className="flex-1 flex flex-col items-center overflow-y-auto p-6">
      <div className="max-w-sm w-full text-center space-y-5 my-auto">
        {/* D-04 hero: 64px danger square + 32px white XCircle + --shadow-lg
            (mirrors the onboarding hero square exactly; UI-SPEC §Friendly-error). */}
        <div className="mx-auto w-16 h-16 rounded-[var(--radius-xl)] flex items-center justify-center shrink-0 bg-[var(--color-danger-500)] shadow-[var(--shadow-lg)]">
          <XCircle className="w-8 h-8 text-[var(--color-text-inverse)]" />
        </div>

        {/* D-04 lead: ONE friendly sentence from the presentation boundary
            (presentError, pure at render). A known SSH code shows its translation, any
            other text shows the install sentence; the raw errorMessage stays in state for
            the code checks above and is never rendered (FIX-03, D-09). The deploy log
            lives behind the "Подробнее" disclosure below. */}
        <div className="space-y-2">
          {/* Hero heading uses text-display-sm (32px) like every other wizard hero
              (D-05 "one family"; 06-UI-REVIEW typography finding): the error moment is
              the most important for clarity, so its heading must not read smaller than a
              ServerStep heading. Keeps the --color-status-error color. */}
          <h2 id="wizard-heading" className="text-display-sm text-[var(--color-status-error)]">{t('wizard.error.title')}</h2>
          <p className="text-body text-[var(--color-text-secondary)] break-words select-text cursor-text">
            {errorCode === "CAMOUFLAGE_BUSY"
              ? t('wizard.error.site_busy.lead')
              : w.errorMessage ? presentError(w.errorMessage, t, w.errorAction).text : t('wizard.error.unknown')}
          </p>
          {isSiteBusy && (
            // Live region: the line changes by itself when the server reports the change over.
            // min-h keeps the room of the longest text (the 4-line restore hint): the hero column is
            // centred, so a line that grew from 2 to 4 lines would move the pressed button.
            <p role="status" className="min-h-[4lh] text-body-sm text-[var(--color-text-secondary)] break-words">
              {recheck.phase === "waiting" && t('wizard.error.site_busy.waiting', { time: formatElapsed(recheck.elapsedSeconds) })}
              {recheck.phase === "done" && t('wizard.error.site_busy.done')}
              {recheck.phase === "stopped" && t('wizard.error.site_busy.stopped')}
              {recheck.phase === "needs_restore" && t('wizard.error.site_busy.needs_restore')}
            </p>
          )}
        </div>

        {/* Hint banner — informational, NOT the lead. Restyled to a calm
            warning-tint panel. The hint computation above (Pitfall 4) is reused
            byte-for-byte. */}
        {hints.length > 0 && (
          <div className="text-left space-y-1.5 p-3 rounded-[var(--radius-xl)] bg-[var(--color-warning-tint-08)] border border-[var(--color-warning-tint-20)]">
            <p className="text-body-sm font-medium flex items-center gap-1.5 text-[var(--color-warning-fg)]">
              <AlertTriangle className="w-4 h-4 shrink-0" />
              {t('wizard.error.possible_cause')}
            </p>
            {hints.map((hint, i) => (
              <p key={i} className="text-body-sm leading-relaxed text-[var(--color-text-secondary)]">{hint}</p>
            ))}
          </div>
        )}

        {/* "Подробнее" disclosure (collapsed by default). The toggle carries
            aria-expanded + aria-controls; the raw-log panel is a labelled
            role=region rendering ONLY w.deployLogs — the already
            backend-sanitized stream (no new log source — D-29). */}
        {w.deployLogs.length > 0 && (
          <div className="text-left">
            {/* Header row: «Показать/Скрыть» toggle (left) + an ALWAYS-visible copy-all-
                logs button (right). The copy affordance used to be a hover-only icon INSIDE
                the expanded log region (opacity-0 group-hover), so it was undiscoverable —
                the owner reported «нет иконки скопировать логи». It now sits in the header,
                visible even while the log panel is collapsed, and copies the full stream. */}
            <div className="flex items-center justify-between gap-2">
              <button
                type="button"
                onClick={() => w.setShowLogs(!w.showLogs)}
                aria-expanded={w.showLogs}
                aria-controls={logsRegionId}
                className="flex items-center gap-1.5 text-body-sm transition-colors text-[var(--color-text-muted)] hover:text-[var(--color-text-secondary)]"
              >
                {w.showLogs ? <ChevronUp className="w-4 h-4" /> : <ChevronDown className="w-4 h-4" />}
                {w.showLogs ? t('wizard.error.details_hide') : t('wizard.error.details_show')}
              </button>
              <IconButton
                aria-label={t('wizard.error.copy_logs_tooltip')}
                tooltip={t('wizard.error.copy_logs_tooltip')}
                onClick={w.copyLogsToClipboard}
                icon={w.copied
                  ? <ClipboardCheck className="w-4 h-4 text-[var(--color-success-fg)]" />
                  : <Copy className="w-4 h-4" />}
              />
            </div>
            {w.showLogs && (
              <div
                id={logsRegionId}
                role="region"
                aria-label={t('wizard.error.logs_region_label')}
                className="mt-1.5 p-2 rounded-[var(--radius-lg)] max-h-36 overflow-y-auto text-mono-sm space-y-0.5 text-left select-text cursor-text bg-[var(--color-bg-elevated)]"
              >
                {w.deployLogs.map((log, i) => (
                  <div
                    key={i}
                    className={log.level === "error" ? "text-[var(--color-danger-fg)]" : "text-[var(--color-text-muted)]"}
                  >
                    {/* IN-28: the same scrub as «Скопировать логи», so the screen shows no typed value either. */}
                    {redactErrorDetail(log.message, w.wizardSecrets)}
                  </div>
                ))}
              </div>
            )}
          </div>
        )}

        {/* 06-uat: the install wizard is deploy-only — the fetch-mode retry/«Назад»→server
            branch and the fetch-retry «reinstall» prompt were removed with the SSH/fetch
            surface. Only the port-80-busy fast path and the deploy retry remain. */}
        {/* Two actions (port-80-busy) STACK full-width — side-by-side in the max-w-sm
            (384px) hero column cramped the long «Переключиться на самоподписанный» label
            onto two lines. A single action stays content-width, centered. */}
        <div className="flex flex-col items-center gap-2 w-full">
          {/* C-06 (06-14): for a port-80-busy Let's Encrypt failure the fastest fix
              is to redeploy with a self-signed certificate. Offer it as the PRIMARY
              action; «Повторить» drops to secondary (ghost). It reuses the same
              vetted deploy path (no new surface).
              WR-01: setCertType is async, so a same-tick setCertType("selfsigned")
              + handleDeploy() made handleDeploy read the STALE letsencrypt certType
              and re-hit the SAME port-80 failure. We still call setCertType so the
              UI reflects the switch, but pass overrideCertType to handleDeploy so the
              deploy uses self-signed atomically, not the not-yet-committed state. */}
          {isSiteBusy ? (
            <>
              {/* «Продолжить установку» appears only after a read says the change is over; the
                  backend probe (39-41) refuses again before any write if it started anew. */}
              {recheck.phase === "done" ? (
                <Button variant="primary" size="sm" fullWidth onClick={() => w.handleDeploy()}>
                  {t('wizard.error.site_busy.continue')}
                </Button>
              ) : (
                <Button variant="secondary" size="sm" fullWidth onClick={recheck.checkNow}>
                  {t('wizard.error.site_busy.check_now')}
                </Button>
              )}
              <Button variant="ghost" size="sm" fullWidth onClick={w.handleRetryToEndpoint}>
                {t('buttons.retry')}
              </Button>
            </>
          ) : isPort80Busy ? (
            <>
              <Button variant="primary" size="sm" fullWidth onClick={() => { w.setCertType("selfsigned"); w.handleDeploy({ overrideCertType: "selfsigned" }); }}>
                {t('wizard.error.switch_to_selfsigned')}
              </Button>
              <Button variant="ghost" size="sm" fullWidth onClick={() => w.handleDeploy()}>
                {t('buttons.retry')}
              </Button>
            </>
          ) : isConfigDiverges ? (
            <>
              {/* THE missing «Переустановить» button. The lead + hint both instruct the
                  user to press it, but it was never rendered → dead-end (owner report:
                  «у меня нету кнопки переустановить»). handleApplyConfig re-runs the REAL
                  deploy_server with overwrite_config=true: it REWRITES the diverged
                  vpn.toml/hosts.toml with the wizard's current settings (e.g. the
                  corrected domain) while credentials.toml — users + passwords — is
                  preserved server-side (D-02). This is the one-button reinstall-over the
                  owner asked for. «Попробовать снова» drops to secondary: back to the
                  settings to edit fields first. */}
              <Button variant="primary" size="sm" fullWidth onClick={w.handleApplyConfig}>
                {t('wizard.error.reinstall')}
              </Button>
              <Button variant="ghost" size="sm" fullWidth onClick={w.handleRetryToEndpoint}>
                {t('buttons.retry')}
              </Button>
            </>
          ) : (
            // «Попробовать снова» returns to the Endpoint SETTINGS (data preserved)
            // instead of re-running the SAME failing install. handleRetryToEndpoint
            // invalidates the operation generation + clears the deploy state FIRST so a
            // still-streaming deploy / a pending rejection cannot re-show the error.
            <Button
              variant="primary"
              size="sm"
              onClick={w.handleRetryToEndpoint}
            >
              {t('buttons.retry')}
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}
