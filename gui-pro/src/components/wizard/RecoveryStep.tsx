import { useContext } from "react";
import { useTranslation } from "react-i18next";
import { AlertTriangle, ChevronRight, Trash2, KeyRound } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { presentError } from "../../shared/utils/presentError";
import { ConfirmDialogContext } from "../../shared/ui/ConfirmDialogProvider";
import { StepBar } from "./StepBar";
import type { WizardState } from "./useWizardState";

// ─── RecoveryStep — the recovery fork (WIZARD-03, D-01/D-04/D-09) ──────────────
//
// A half-installed server is NEVER a dead end and is NEVER silently auto-resumed
// (D-01). When resolveResume lands on `recovery`, this screen presents an EXPLICIT
// fork:
//   • Continue (safe default, primary) — re-runs the probe + resolveResume in the
//     hook (handleContinue) so the destination is whatever the server reality
//     resolves to (round-2 finding E), NOT a hard-coded step.
//   • Start over (destructive, secondary) — runs the EXTENDED full-clean
//     uninstall_server (D-04, ownership-scoped firewall removal — round-3 HIGH A)
//     and resets the wizard to welcome.
//   • Apply my settings (shown ONLY when the probe reports configDiverges) —
//     re-configures via deploy_server(overwrite_config=true), the REAL command
//     (round-3 LOW C); credentials.toml is always preserved (D-02, finding C).
//
// When the recovery cause is SSH_HOST_KEY_CHANGED (a reinstalled server whose host
// key changed — round-2 finding B), the screen instead shows the
// "trust the new key" affordance. Trust is EXPLICIT-only — the old silent
// auto-forget is removed (D-09); only this action forgets the old key and re-TOFUs.
//
// Re-skinned onto the v3.0 onboarding hero language (D-05; UI-SPEC "Recovery" row +
// PATTERNS §D): 64px hero square + .text-display-sm heading + .text-body desc. The
// Phase-5 fork behavior is UNCHANGED — each button still calls the same handler. The
// ONLY behavioral addition is the destructive confirm gate in front of "Начать заново"
// (Start over = the EXTENDED full uninstall): it now goes through useConfirm/
// ConfirmDialog (variant="danger") with the UI-SPEC irreversible-consequence copy, never
// a bare click (T-06-08 mitigation). Token color classes only; no inline style/hex.
export function RecoveryStep(w: WizardState) {
  const { t } = useTranslation();
  // Read the confirm context directly (not the useConfirm hook, which THROWS when no
  // provider is mounted). In production App.tsx always wraps the wizard in
  // ConfirmDialogProvider, so `confirm` is present and the danger dialog shows. The
  // bare-mount invariance suite (wizard.mount-resume.test.tsx — MUST stay untouched)
  // renders <SetupWizard/> without the provider purely to assert resume-resolution;
  // there `confirm` is null and we fall back to the handler directly so that test
  // still mounts the recovery screen without crashing.
  const confirm = useContext(ConfirmDialogContext);
  const busy = w.recoveryBusy;

  // Start over is destructive + irreversible (full uninstall). Gate it behind the
  // confirm dialog; on confirm, call the same handleStartOver handler unchanged.
  const handleStartOverPrompt = async () => {
    if (!confirm) {
      // No provider mounted (bare invariance harness only) — preserve the action.
      w.handleStartOver();
      return;
    }
    const ok = await confirm({
      title: t("wizard.recovery.startOverConfirm_title"),
      message: t("wizard.recovery.startOverConfirm_message"),
      variant: "danger",
      confirmText: t("buttons.delete"),
    });
    if (!ok) return;
    w.handleStartOver();
  };

  // Host-key-changed branch (D-09): a reinstalled server. Explicit trust only.
  if (w.recoveryCause === "SSH_HOST_KEY_CHANGED") {
    return (
      <>
        <StepBar step={w.step} />
        <div className="flex-1 flex items-center justify-center p-6 overflow-y-auto">
          <div className="max-w-sm w-full text-center space-y-5 my-auto">
            <div className="mx-auto w-16 h-16 rounded-[var(--radius-xl)] flex items-center justify-center bg-[var(--color-status-connecting-bg)]">
              <KeyRound className="w-8 h-8 text-[var(--color-warning-fg)]" />
            </div>
            <div className="space-y-1.5">
              <h2 id="wizard-heading" className="text-display-sm text-[var(--color-warning-fg)]">
                {t("wizard.recovery.hostKeyChanged.title")}
              </h2>
              <p className="text-body text-[var(--color-text-secondary)]">
                {t("wizard.recovery.hostKeyChanged.explain")}
              </p>
            </div>
            {/* Owner UAT: compact, centered buttons (no full-width bars), no hint caption. */}
            <div className="flex flex-col items-center gap-2 pt-1">
              <Button
                variant="primary"
                size="sm"
                loading={busy}
                disabled={busy}
                icon={<KeyRound className="w-4 h-4" />}
                onClick={() => w.handleTrustNewKey()}
              >
                {busy ? t("wizard.recovery.working") : t("wizard.recovery.hostKeyChanged.trust")}
              </Button>
              <Button variant="ghost" size="sm" disabled={busy} onClick={() => w.onClose?.()}>
                {t("buttons.back")}
              </Button>
            </div>
          </div>
        </div>
      </>
    );
  }

  const presented = w.errorMessage
    ? presentError(w.errorMessage, t, w.errorAction, { secrets: w.wizardSecrets })
    : null;

  // Standard recovery fork: Continue (safe default) / Start over (destructive),
  // side by side. The «Apply my settings» config-diverge action was removed at the
  // request (UAT) — recovery is now the two-way Continue / Start over fork.
  return (
    <>
      <StepBar step={w.step} />
      <div className="flex-1 flex items-center justify-center p-6 overflow-y-auto">
        <div className="max-w-sm w-full text-center space-y-5 my-auto">
          <div className="mx-auto w-16 h-16 rounded-[var(--radius-xl)] flex items-center justify-center bg-[var(--color-status-connecting-bg)]">
            <AlertTriangle className="w-8 h-8 text-[var(--color-warning-fg)]" />
          </div>
          <div className="space-y-1.5">
            <h2 id="wizard-heading" className="text-display-sm text-[var(--color-warning-fg)]">
              {t("wizard.recovery.title")}
            </h2>
            <p className="text-body text-[var(--color-text-secondary)]">
              {t("wizard.recovery.explain")}
            </p>
          </div>

          {/* Owner UAT: the two compact actions sit in ONE ROW — Continue (primary,
              safe default) and Start over (danger). No full-width bars, no hint
              captions. The config-diverge «Apply my settings» action was removed. */}
          <div className="flex flex-row items-center justify-center gap-2 pt-1">
            {/* Continue — primary, safe default (re-runs probe + resolveResume). */}
            <Button
              variant="primary"
              size="sm"
              loading={busy}
              disabled={busy}
              icon={<ChevronRight className="w-4 h-4" />}
              onClick={() => w.handleContinue()}
            >
              {busy ? t("wizard.recovery.working") : t("wizard.recovery.continue")}
            </Button>

            {/* Start over — destructive, irreversible. Gated behind a danger confirm
                dialog (T-06-08); on confirm it runs the same handleStartOver. */}
            <Button
              variant="danger"
              size="sm"
              disabled={busy}
              icon={<Trash2 className="w-4 h-4" />}
              onClick={() => { void handleStartOverPrompt(); }}
            >
              {t("wizard.recovery.startOver")}
            </Button>
          </div>

          {/* The raw errorMessage stays in wizard state; the screen shows a sentence and
              offers the redacted raw text only through the copy button (FIX-03, D-09). */}
          {presented && <ErrorBanner message={presented.text} detail={presented.detail} />}
        </div>
      </div>
    </>
  );
}
