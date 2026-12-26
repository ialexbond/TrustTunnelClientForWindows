import type { TFunction } from "i18next";
import type { ConfigSummary } from "../hooks/useConfigList";

/**
 * One server the failover walk tried, as `get_failover_walk_report` returns it (plan 36-12).
 * `config_id` is null when the server's profile is no longer in the manifest. `reason` is one
 * stable ASCII code, never a sentence.
 */
export interface WalkReportStep {
  config_id: string | null;
  http2: boolean;
  reason: string;
}

export interface WalkReport {
  exhausted: boolean;
  origin_id: string | null;
  steps: WalkReportStep[];
}

/**
 * Stable walk reason code to the i18n key of its sentence. Keep in sync with
 * `session_override::walk_step_reason` in Rust. Written as literals, not built from the code, so the
 * dead-key check and a plain search for a key both find its user.
 */
export const WALK_REASON_I18N: Record<string, string> = {
  "no-answer": "failover.reason.no_answer",
  "server-unreachable": "failover.reason.server_unreachable",
  "no-traffic": "failover.reason.no_traffic",
  "auth-failed": "failover.reason.auth_failed",
  "certificate-failed": "failover.reason.certificate_failed",
  "adapter-failed": "failover.reason.adapter_failed",
  "protection-failed": "failover.reason.protection_failed",
  "profile-missing": "failover.reason.profile_missing",
  "profile-invalid": "failover.reason.profile_invalid",
  // E-06: a skipped candidate (no password for it on this computer), not a server failure.
  "profile-password-missing": "failover.reason.profile_password_missing",
  // SEC-BIND-01: skipped as well, its password was saved for another server.
  "profile-endpoint-changed": "failover.reason.profile_endpoint_changed",
  other: "failover.reason.other",
};

const UNKNOWN_REASON_KEY = "failover.reason.other";

/** The i18n key for a reason code; a code this build does not know reads as «неизвестная ошибка». */
export function walkReasonKey(code: string): string {
  return Object.prototype.hasOwnProperty.call(WALK_REASON_I18N, code)
    ? WALK_REASON_I18N[code]
    : UNKNOWN_REASON_KEY;
}

/**
 * How many different servers the walk tried. A server tried twice (its HTTP/2 attempt plus a
 * later step) counts once. A step without a known server cannot be matched with another, so each
 * such step counts on its own.
 */
export function distinctServerCount(report: WalkReport): number {
  const known = new Set<string>();
  let unknown = 0;
  for (const step of report.steps) {
    if (step.config_id === null) unknown += 1;
    else known.add(step.config_id);
  }
  return known.size + unknown;
}

/**
 * The copyable detail: one line per tried server in walk order, «{name} — {reason}», with
 * «(HTTP/2)» after the name for the HTTP/2 attempt. A server that is no longer in the list reads
 * «Удалённый сервер». Empty when nothing was tried.
 *
 * This text holds user-typed server names, so it goes to the screen and the clipboard on the
 * user's click only, never to the activity log or the console (E-16, D-29).
 */
export function buildWalkReportDetail(
  report: WalkReport,
  configs: ConfigSummary[],
  t: TFunction,
): string {
  return report.steps
    .map((step) => {
      const name =
        configs.find((c) => c.id === step.config_id)?.name ?? t("failover.removed_server");
      const label = step.http2 ? `${name} (HTTP/2)` : name;
      return `${label} — ${t(walkReasonKey(step.reason))}`;
    })
    .join("\n");
}
