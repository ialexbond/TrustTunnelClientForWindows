import type { ReactNode } from "react";
import { CheckCircle2, Circle, Loader2, XCircle } from "lucide-react";
import { ICON } from "../../shared/ui/iconScale";

/**
 * ChangeSteps — the visible progress of a server change (39-UAT G-39-9).
 *
 * Shows the stages only, each with its state (done, running, waiting, failed) and one optional
 * note under the running step. No per-step timer (owner rule, 2026-11-12, G-39-19): the spinning
 * glyph and the note carry "still working". Presentational: all visible and accessible text
 * arrives through props.
 *
 * Pattern: the step rows of components/wizard/DeployingStep.tsx, without its percent column.
 */

export type ChangeStepStatus = "done" | "running" | "pending" | "failed";

export interface ChangeStep {
  key: string;
  label: string;
  status: ChangeStepStatus;
}

export interface ChangeStepsProps {
  steps: ChangeStep[];
  /** One line under the running step, for example "this can take up to a minute". */
  note?: ReactNode;
  /** The status word a screen reader hears after each label. */
  statusLabels: Record<ChangeStepStatus, string>;
  "aria-label": string;
}

const LABEL_COLOR: Record<ChangeStepStatus, string> = {
  running: "var(--color-text-primary)",
  done: "var(--color-text-secondary)",
  pending: "var(--color-text-muted)",
  failed: "var(--color-status-error)",
};

// The note lines up with the labels: glyph width plus the row gap (gap-2 = --space-2).
const NOTE_INDENT = `calc(${ICON.sm}px + var(--space-2))`;

function StepGlyph({ status }: { status: ChangeStepStatus }) {
  switch (status) {
    case "done":
      return (
        <CheckCircle2
          size={ICON.sm}
          className="shrink-0"
          style={{ color: "var(--color-status-connected)" }}
          aria-hidden="true"
        />
      );
    case "running":
      return (
        <Loader2
          size={ICON.sm}
          className="shrink-0 animate-spin motion-reduce:animate-none"
          style={{ color: "var(--color-accent-interactive)" }}
          aria-hidden="true"
        />
      );
    case "failed":
      return (
        <XCircle
          size={ICON.sm}
          className="shrink-0"
          style={{ color: "var(--color-status-error)" }}
          aria-hidden="true"
        />
      );
    default:
      return (
        <Circle
          size={ICON.sm}
          className="shrink-0"
          style={{ color: "var(--color-text-muted)" }}
          aria-hidden="true"
        />
      );
  }
}

export function ChangeSteps({
  steps,
  note,
  statusLabels,
  "aria-label": ariaLabel,
}: ChangeStepsProps) {
  return (
    <ol aria-label={ariaLabel} className="flex flex-col gap-[var(--space-2)]">
      {steps.map((step) => {
        const running = step.status === "running";
        return (
          <li key={step.key} aria-current={running ? "step" : undefined}>
            <div className="flex items-center gap-2 text-caption">
              <StepGlyph status={step.status} />
              <span className="flex-1 min-w-0 break-words" style={{ color: LABEL_COLOR[step.status] }}>
                {step.label}{" "}
                <span className="sr-only">{statusLabels[step.status]}</span>
              </span>
            </div>
            {running && note && (
              <p
                className="text-caption break-words"
                style={{ color: "var(--color-text-muted)", paddingLeft: NOTE_INDENT }}
              >
                {note}
              </p>
            )}
          </li>
        );
      })}
    </ol>
  );
}
