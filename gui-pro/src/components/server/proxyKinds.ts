import type { ChangeStepStatus } from "./ChangeSteps";
import type { MtProtoStatus } from "./useMtProtoState";

/**
 * The two ways Telegram gets through the user's server (phase 47): MTProto on a port of its own, and
 * WEB, which looks like the server's website from outside. At least one of them stays on.
 */
export interface ProxyKinds {
  mtproto: boolean;
  web: boolean;
}

export type ProxyKind = keyof ProxyKinds;

export type WebNeed = "program" | "site";

/** WEB as the server answered: on, or what stands in its way. */
export interface ProxyWeb {
  on: boolean;
  /** Null as long as the proxy does not run. */
  link: string | null;
  /** Why it cannot be switched on. */
  block:
    | "no_domain"
    | "vpn_stopped"
    | "port"
    | "processor"
    | "own_site"
    | "site_busy"
    | "site_changed"
    | "unread"
    | null;
  /** What switching it on adds to the server. */
  needs: WebNeed[];
  /** It is switched on, but this part of it is gone, so it does not work. */
  lost: "port" | "domain" | "program" | "site" | "files" | null;
}

/** What is known about WEB before the server has answered: nothing. */
export const WEB_UNREAD: ProxyWeb = { on: false, link: null, block: "unread", needs: [], lost: null };

/** What the server is set to, whether it works or not: this is what the switches show. */
export function kindsOf(status: Pick<MtProtoStatus, "mtprotoOn" | "web">): ProxyKinds {
  return { mtproto: status.mtprotoOn, web: status.web.on || status.web.lost !== null };
}

/** The kinds after one switch was moved; null when nothing would be left. */
export function withKind(kinds: ProxyKinds, kind: ProxyKind, on: boolean): ProxyKinds | null {
  const next = { ...kinds, [kind]: on };
  return next.mtproto || next.web ? next : null;
}

/** Which sentence names what WEB adds to this server; null when it adds nothing. */
export function needsKey(needs: readonly WebNeed[]): "both" | WebNeed | null {
  return needs.length > 1 ? "both" : (needs[0] ?? null);
}

// ── The steps of a change, in the order the server takes them ──

export const PROXY_STEPS = ["check", "program", "site", "proxy", "settings"] as const;
export type ProxyStep = (typeof PROXY_STEPS)[number];
export type StepReports = Partial<Record<ProxyStep, ChangeStepStatus>>;

export interface ProxyStepRow {
  step: ProxyStep;
  status: ChangeStepStatus;
}

export function isProxyStep(step: string): step is ProxyStep {
  return (PROXY_STEPS as readonly string[]).includes(step);
}

/** The steps a change goes through, as far as the last answer of the server tells. */
export function planSteps(
  status: Pick<MtProtoStatus, "installed" | "needsUpgrade" | "web">,
  kinds: ProxyKinds,
): ProxyStep[] {
  return PROXY_STEPS.filter((step) => {
    if (step === "program" || step === "site") return kinds.web && status.web.needs.includes(step);
    if (step === "proxy") return !status.installed || (kinds.web && status.needsUpgrade);
    return true;
  });
}

/**
 * The rows of the window: every step the server reported, and the planned ones still ahead. A
 * planned step the server has passed without a word was not needed, so it goes instead of being
 * called done.
 */
export function stepRows(planned: readonly ProxyStep[], reports: StepReports): ProxyStepRow[] {
  const reached = PROXY_STEPS.reduce((last, step, index) => (reports[step] ? index : last), -1);
  return PROXY_STEPS.flatMap((step, index): ProxyStepRow[] => {
    const status = reports[step];
    if (status) return [{ step, status }];
    return index > reached && planned.includes(step) ? [{ step, status: "pending" }] : [];
  });
}

/** A change of the settings alone takes seconds; anything more gets the list of its steps. */
export function isLongChange(rows: readonly ProxyStepRow[]): boolean {
  return rows.some(({ step }) => step !== "check" && step !== "settings");
}
