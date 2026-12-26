import type { CSSProperties, ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { AlertTriangle, ArrowUpCircle } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { CopyDetailsButton } from "../../shared/ui/CopyDetailsButton";
import { ProgressBar } from "../../shared/ui/ProgressBar";
import { upgradeNoticeVisible, type MtProtoState, type MtProtoUpgradeFailure } from "./useMtProtoState";

/**
 * MtProtoUpgradeNotice — Phase 39 (D-07, D-08, D-24).
 *
 * Offers the one-click upgrade of a proxy that an earlier app version installed. The `card`
 * variant (the box) lives in the MTProto window alone, at the top of its configured view (owner
 * rule 3, 2026-11-12: the card shows only a dot on «Настроить», so one update is explained once);
 * the `strip` variant (Overview screen) still only points the user to the Service tab. The click
 * is the consent (no confirm): the body already says the proxy restarts. The forced clean
 * reinstall is a separate one-way action and always asks first (the hook opens the danger confirm).
 */

/** The five steps `mtproto_upgrade` reports, in order; `reinstall` is the forced clean path. */
const UPGRADE_STEPS = ["check_file", "backup", "update", "apply_fix", "verify"] as const;

export interface MtProtoUpgradeNoticeProps {
  variant: "card" | "strip";
  busy?: boolean;
  /** Another server change runs (UI-WR-03): the buttons are off, without the loading look. */
  disabled?: boolean;
  /** 0..1 */
  progress?: number;
  stepLabel?: string;
  failure?: MtProtoUpgradeFailure | null;
  /** Why the offer exists: the fix is missing (default) or only the checked version differs. */
  reason?: "fix" | "version";
  onAction: () => void;
  actionLabel?: string;
  onForce?: () => void;
  "data-testid"?: string;
}

// The part of the upgrade that failed decides the sentence. `config` and `download` happen
// before anything is staged, so they share one sentence.
const PART_SENTENCE_KEY: Record<string, string> = {
  config: "config",
  download: "download",
  backup: "backup",
  restart: "restart",
  verify: "verify",
  fix: "fix",
};

const WARNING_SURFACE: CSSProperties = {
  background: "var(--color-warning-tint-08)",
  borderColor: "var(--color-status-connecting-border)",
};

const ERROR_SURFACE: CSSProperties = {
  background: "var(--color-status-error-bg)",
  borderColor: "var(--color-status-error-border)",
};

interface NoticeBoxProps {
  tone: "warning" | "error";
  glyph: "upgrade" | "alert";
  title: string;
  busy?: boolean;
  "data-testid"?: string;
  /** The description under the title. It stays while the upgrade runs (C3). */
  children?: ReactNode;
  /** The one button of a one-button state: right of the description, centred on it (C3, G-39-44). */
  aside?: ReactNode;
  /** Two or more buttons: a right-aligned row under the text (owner rule 4); it wraps in a narrow window. */
  actions?: ReactNode;
  /** The progress bar and its step label: the last row, shown only while the upgrade runs (C3). */
  progress?: ReactNode;
}

/**
 * The one box every card state uses (39-43, G-39-16; layout C3, G-39-44): glyph and title on a
 * full-width first row, then one row with the description (left, grows) and a one-button action
 * (right, centred on the description), then the buttons of a multi-button state, then the progress
 * at the bottom while the upgrade runs. No banner above and no second offer box below. Growth is
 * downward only: the rows above the bar keep their place when the bar appears.
 */
function NoticeBox({
  tone,
  glyph,
  title,
  busy,
  "data-testid": testId,
  children,
  aside,
  actions,
  progress,
}: NoticeBoxProps) {
  const Glyph = glyph === "upgrade" ? ArrowUpCircle : AlertTriangle;
  return (
    <div
      data-testid={testId ?? "mtproto-upgrade-notice"}
      aria-busy={busy || undefined}
      className="flex flex-col gap-[var(--space-2)] rounded-[var(--radius-md)] border p-[var(--space-3)]"
      style={tone === "error" ? ERROR_SURFACE : WARNING_SURFACE}
    >
      <div className="flex items-center gap-2">
        <Glyph
          className="w-4 h-4 shrink-0"
          style={{ color: tone === "error" ? "var(--color-status-error)" : "var(--color-warning-fg)" }}
          aria-hidden="true"
        />
        <p className="text-body-sm font-medium min-w-0 break-words">{title}</p>
      </div>
      <div className="flex items-center gap-[var(--space-2)]">
        <div className="min-w-0 flex-1">{children}</div>
        {aside && <div className="flex shrink-0 items-center">{aside}</div>}
      </div>
      {actions && <div className="flex flex-wrap items-center justify-end gap-[var(--space-2)]">{actions}</div>}
      {progress}
    </div>
  );
}

export function MtProtoUpgradeNotice({
  variant,
  busy = false,
  disabled = false,
  progress = 0,
  stepLabel,
  failure = null,
  reason = "fix",
  onAction,
  actionLabel,
  onForce,
  "data-testid": testId,
}: MtProtoUpgradeNoticeProps) {
  const { t } = useTranslation();

  if (variant === "strip") {
    return (
      <div
        role="status"
        data-testid={testId ?? "mtproto-upgrade-strip"}
        className="flex items-center gap-3 rounded-[var(--radius-md)] border px-[var(--space-3)] py-[var(--space-2)]"
        style={WARNING_SURFACE}
      >
        <ArrowUpCircle
          className="w-5 h-5 shrink-0"
          style={{ color: "var(--color-warning-fg)" }}
          aria-hidden="true"
        />
        <p className="flex-1 min-w-0 text-sm break-words">{t("server.overview.mtproto_fix_strip")}</p>
        <Button variant="secondary" size="sm" className="shrink-0" onClick={onAction}>
          {t("server.overview.mtproto_fix_open_service")}
        </Button>
      </div>
    );
  }

  const partKey = failure?.partKey ? PART_SENTENCE_KEY[failure.partKey] : undefined;
  const partSentence = partKey ? t(`server.service.mtproto.upgrade.parts.${partKey}`) : "";

  // What the box says. While the upgrade runs, the offer title and body stay and the progress is
  // added below (C3); otherwise the failure (if any) decides, and the offer reason picks the title.
  let tone: "warning" | "error" = "warning";
  let glyph: "upgrade" | "alert" = "upgrade";
  // Owner rule 10 (2026-11-12): the reason picks only the title; one short body serves both.
  let title = t(
    reason === "version" ? "server.service.mtproto.upgrade.title_new_version" : "server.service.mtproto.upgrade.title",
  );
  let body: string | null = t("server.service.mtproto.upgrade.body_keeps");
  let offerForce = false;
  const showFailure = failure !== null && !busy;

  if (showFailure) {
    glyph = "alert";
    switch (failure.kind) {
      case "connection_lost":
        title = t("server.service.mtproto.upgrade.failure.connection_title");
        body = t("server.service.mtproto.upgrade.failure.connection_body");
        break;
      case "restore_failed":
        tone = "error";
        title = t("server.service.mtproto.upgrade.failure.restore_failed_title");
        body = t(
          failure.partKey === "connection"
            ? "server.service.mtproto.upgrade.failure.connection_unrestored"
            : "server.service.mtproto.upgrade.restore_failed",
        );
        break;
      case "fix_only":
        title = t("server.service.mtproto.upgrade.failure.fix_only_title");
        body = t("server.service.mtproto.upgrade.failure.fix_only_body");
        // D-24: the forced clean reinstall (every link dies) belongs to this failure only.
        offerForce = Boolean(onForce);
        break;
      case "unchanged":
        title = t("server.service.mtproto.upgrade.failure.unchanged_title");
        body = partSentence;
        break;
      default:
        title = t("server.service.mtproto.upgrade.failure.restored_title");
        body = partSentence;
    }
  }

  const forceButton = offerForce ? (
    <Button variant="secondary" size="sm" className="shrink-0" onClick={onForce} disabled={busy || disabled}>
      {t("server.service.mtproto.upgrade.force.button")}
    </Button>
  ) : null;
  const copyButton = showFailure && failure.detail ? <CopyDetailsButton detail={failure.detail} /> : null;
  // C3 (G-39-44): one button sits beside the description; two or more do not fit beside it at 388 px
  // and form a right-aligned row under it.
  const single = !forceButton && !copyButton;
  // `disabled` (another change runs) differs from `loading` (this upgrade runs): the first only
  // dims the button, the second shows the spinner.
  const primary = (
    <Button
      variant="primary"
      size="sm"
      // A running upgrade adds the spinner and widens the button by 22 px; beside the text that
      // would shrink the text column and re-wrap the description when the run starts. The minimum
      // width is the loading width of «Обновить прокси», so the text row never reflows (C3).
      className={`shrink-0 ${single ? "min-w-[10.5rem]" : ""}`}
      loading={busy}
      disabled={disabled}
      onClick={onAction}
    >
      {actionLabel ?? t("server.service.mtproto.upgrade.action")}
    </Button>
  );

  return (
    <NoticeBox
      tone={tone}
      glyph={glyph}
      title={title}
      busy={busy}
      data-testid={testId}
      aside={single ? primary : undefined}
      actions={
        single ? undefined : (
          <>
            {primary}
            {forceButton}
            {copyButton}
          </>
        )
      }
      progress={
        busy ? (
          <div className="flex flex-col gap-1">
            <ProgressBar
              value={Math.round(progress * 100)}
              size="sm"
              color="accent"
              surface="tinted"
              label={stepLabel}
            />
            <p className="text-caption" style={{ color: "var(--color-text-muted)" }}>
              {stepLabel}
            </p>
          </div>
        ) : undefined
      }
    >
      <p className="text-caption break-words" style={{ color: "var(--color-text-secondary)" }}>
        {body}
      </p>
    </NoticeBox>
  );
}

/**
 * The notice wired to the shared MTProto state; the MTProto window renders it. Rendered only for
 * a proxy the app installed that needs the upgrade (or while an upgrade runs): up-to-date,
 * foreign and fix-off proxies get nothing (E1 empty).
 */
export function MtProtoUpgradeNoticeConnected({ state }: { state: MtProtoState }) {
  const { t } = useTranslation();
  const status = state.status;
  if (!upgradeNoticeVisible(state)) return null;

  const stepName = state.upgradeStep?.step;
  const stepIndex = stepName ? UPGRADE_STEPS.indexOf(stepName as (typeof UPGRADE_STEPS)[number]) : -1;
  const done = state.upgradeStep?.status === "done";
  let progress = 0;
  if (stepName === "reinstall") progress = 0.5;
  else if (stepIndex >= 0) progress = (stepIndex + (done ? 1 : 0)) / UPGRADE_STEPS.length;
  const labelStep = stepName ?? UPGRADE_STEPS[0];

  return (
    <MtProtoUpgradeNotice
      variant="card"
      busy={state.upgradeBusy}
      disabled={state.anyBusy && !state.upgradeBusy}
      progress={progress}
      stepLabel={t(`server.service.mtproto.upgrade.steps.${labelStep}`)}
      failure={state.upgradeFailure}
      reason={status?.fixState === "on" ? "version" : "fix"}
      onAction={() => void state.upgrade()}
      onForce={() => void state.forceReinstall()}
    />
  );
}
