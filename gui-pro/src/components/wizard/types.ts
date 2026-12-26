import type { TFunction } from "i18next";

export interface DeployStep {
  step: string;
  status: string;
  message: string;
  // #22 (06-uat): the per-run generation the backend stamps onto every deploy event
  // (ssh/mod.rs CURRENT_DEPLOY_OP_ID). The listener drops any event whose opId does not
  // match the run currently on screen, so a late/stale event from a cancelled run can
  // never bleed into a fresh run's progress map. Optional: legacy/un-stamped events (and
  // test fixtures that omit it) are treated as opId 0 → "accept".
  opId?: number;
}

export interface DeployLog {
  message: string;
  level: string;
  // #22: same per-run generation stamp as DeployStep.opId (see above).
  opId?: number;
}

// WizardStep is kept for the step→screen switch in SetupWizard.tsx. It equals the
// machine `Step` union in machine.ts (the navigation source of truth, D-11). The
// compile-time guard in machine.ts (WizardStep ⊆ Step) still holds: both unions list
// the same members.
//
// 06-uat: `welcome`, `server`, `checking` and `fetching` are RETAINED-BUT-UNREACHABLE.
// The install wizard no longer renders an SSH-login (`server`), a server-probe
// (`checking`) or a fetch-progress (`fetching`) screen, and the welcome menu is gone —
// but these members are intentionally KEPT in the union because the Phase-5 machine
// compile-time guard (machine.ts:_wizardStepIsSubsetOfStep) and machine.test.ts walk
// the full Step set. Removing them would break those invariance suites for no gain.
export type WizardStep =
  | "welcome"
  | "server"
  | "checking"
  | "found"
  | "uninstalling"
  | "endpoint"
  | "deploying"
  | "fetching"
  | "done"
  | "error"
  | "recovery";

export interface ServerInfo {
  installed: boolean;
  version: string;
  serviceActive: boolean;
  users: string[];
}

export interface SetupWizardProps {
  // `register` (default false) — whether to ADD the freshly-installed config as a card in
  // «Подключение». Only the explicit «Добавить конфиг» Done-step button and the manual import
  // pass true; «Перейти к панели управления» / the × close leave register false so the install
  // finishes WITHOUT auto-adding a card (BACKLOG auto-add-config fix — owner complaint).
  onSetupComplete: (configPath: string, register?: boolean) => void;
  // onClose closes the wizard overlay (App's setWizardActive(false)). Install-only
  // wizard (D-01): the first screen's "Назад" and the Done/Found post-install nav
  // exit the overlay instead of navigating to the deleted welcome menu (Pitfall 3).
  onClose?: () => void;
  /**
   * INSTALL-LOCK (16-12): reports whether the wizard is in an IN-PROGRESS,
   * must-not-interrupt step — `deploying` (installing the protocol) or
   * `uninstalling` (delete/reset). App.tsx OR-s this into the tab-nav `locked`
   * flag so the user cannot switch tabs and disrupt a running install
   * («установка не завершена»). Fires `false` on every other step
   * (endpoint/found/done/error/recovery) and on unmount.
   */
  onBusyChange?: (busy: boolean) => void;
}

// STEPS_ORDER is the RENDER-ONLY deploy progress map (consumed by DeployingStep), NOT a
// machine navigation step (D-11). 06-uat: FETCH_STEPS_ORDER / getFetchStepLabels were
// removed with the wizard's fetch flow (FetchingStep is deleted).
export const STEPS_ORDER = [
  // "security" (post-UAT): the firewall/Fail2ban provisioning step (WIZARD-06). It runs
  // between "service" and "export" and apt-installs ufw/fail2ban — tens of seconds over
  // SSH. Without a step here the wizard showed a silent gap at 70%. The backend always
  // resolves it (ok / warn / skipped) so it never hangs.
  // "site" (Phase 39, CAM-02): the optional site for strangers, added after the VPN is up and
  // before the config export. Present in the list only when the user chose it (see
  // visibleDeploySteps); a problem there ends as a warn, never as a failed install.
  "connect", "auth", "check", "update", "install", "configure", "service", "security", "site", "export", "save", "done",
];

/**
 * The deploy steps to show for this install. The backend emits "security" only when a
 * protection toggle is on and "site" only when the site option was chosen, so a step the server
 * will never report is dropped from the list AND from the progress total (no phantom row).
 */
export function visibleDeploySteps(opts: {
  enableFirewall: boolean;
  enableFail2ban: boolean;
  camouflageEnabled: boolean;
}): string[] {
  const showSecurity = opts.enableFirewall || opts.enableFail2ban;
  return STEPS_ORDER.filter((id) => {
    if (id === "security") return showSecurity;
    if (id === "site") return opts.camouflageEnabled;
    return true;
  });
}

export const getStepLabels = (t: TFunction): Record<string, string> => ({
  connect: t('wizard.steps.connect'),
  auth: t('wizard.steps.auth'),
  check: t('wizard.steps.check'),
  update: t('wizard.steps.update'),
  install: t('wizard.steps.install'),
  configure: t('wizard.steps.configure'),
  service: t('wizard.steps.service'),
  security: t('wizard.steps.security'),
  site: t('wizard.steps.site'),
  export: t('wizard.steps.export'),
  save: t('wizard.steps.save'),
  done: t('wizard.steps.done'),
});
