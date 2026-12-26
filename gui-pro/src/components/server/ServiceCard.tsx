import { cloneElement, Fragment, isValidElement, useId } from "react";
import type { ReactElement, ReactNode } from "react";
import { Card } from "../../shared/ui/Card";
import { StatusIndicator } from "../../shared/ui/StatusIndicator";
import { ICON } from "../../shared/ui/iconScale";

/**
 * ServiceCard — the one layout every Service-tab card follows (39-UAT G-39-14, G-39-15).
 *
 * Header row: glyph, a text column (title, status dot, subtitle) and the action on the right.
 * Body: starts at the text column, never at the card edge, so captions, progress and buttons
 * line up under the title instead of under the icon. A body with nothing to show takes no room.
 *
 * Presentational only: every visible and accessible text arrives through props, so the owner
 * of the card (MTProto, camouflage, ...) keeps its own i18n keys.
 */

type IndicatorVariant = "success" | "warning" | "danger" | "info" | "neutral";

export interface ServiceCardProps {
  /** A Lucide glyph; the card sizes and colours it. */
  icon: ReactNode;
  title: string;
  /** Short state line under the title. Keep it phrasing content: it sits inside a paragraph. */
  subtitle: ReactNode;
  /** `variant` maps onto StatusIndicator's `status` (naming.md N-1). */
  indicator: { variant: IndicatorVariant; pulse?: boolean; label?: string };
  /** Right of the header row, never shrinks. */
  action?: ReactNode;
  /**
   * A pending action on the header action, for example an available update: a static 8 px dot in
   * the accent colour of the Service tab update dot, on the action's top-right corner. The dot is
   * absolute, so nothing moves when it appears. `label` is the dot's text for screen readers; it
   * describes the action. The window behind the button shows the details. Ignored without `action`.
   */
  actionIndicator?: { label: string };
  /** The body under the header, aligned with the text column. */
  children?: ReactNode;
  "data-testid"?: string;
  "aria-busy"?: boolean;
}

// The text column starts after the glyph and the header's gap (gap-3 = --space-3).
const BODY_INDENT = `calc(${ICON.lg}px + var(--space-3))`;

// Points the action's accessible description at the dot's hidden text: the id is merged into the
// element's own aria-describedby. Text and fragments cannot carry it and are left as they are.
function withDescription(action: ReactNode, hintId: string): ReactNode {
  if (!isValidElement(action) || action.type === Fragment) return action;
  const element = action as ReactElement<{ "aria-describedby"?: string }>;
  const own = element.props["aria-describedby"];
  return cloneElement(element, { "aria-describedby": own ? `${own} ${hintId}` : hintId });
}

export function ServiceCard({
  icon,
  title,
  subtitle,
  indicator,
  action,
  actionIndicator,
  children,
  "data-testid": testId,
  "aria-busy": ariaBusy,
}: ServiceCardProps) {
  const dotLabel = indicator.label ?? (typeof subtitle === "string" ? subtitle : undefined);
  const dotHintId = useId();
  const hasAction = action !== undefined && action !== null;
  const showActionDot = hasAction && actionIndicator !== undefined;
  const hasBody = children !== undefined && children !== null && children !== false;

  return (
    <Card data-testid={testId} aria-busy={ariaBusy || undefined}>
      <div className="flex items-center justify-between gap-3">
        <div className="flex items-center gap-3 flex-1 min-w-0">
          <span
            className="inline-flex shrink-0 items-center justify-center [&>svg]:w-full [&>svg]:h-full"
            style={{
              width: ICON.lg,
              height: ICON.lg,
              color: "var(--color-accent-interactive)",
            }}
            aria-hidden="true"
          >
            {icon}
          </span>
          <div className="flex-1 min-w-0">
            <div className="flex items-center gap-2">
              <h3 className="text-subtitle">{title}</h3>
              <StatusIndicator
                status={indicator.variant}
                size="sm"
                pulse={indicator.pulse}
                label={dotLabel}
              />
            </div>
            <p className="text-caption break-words" style={{ color: "var(--color-text-muted)" }}>
              {subtitle}
            </p>
          </div>
        </div>
        {hasAction && (
          <div className="relative inline-flex shrink-0">
            {showActionDot ? withDescription(action, dotHintId) : action}
            {showActionDot && (
              <>
                <span
                  data-testid="service-card-action-dot"
                  className="absolute -top-0.5 -right-0.5 w-2 h-2 rounded-full pointer-events-none"
                  style={{
                    backgroundColor: "var(--color-accent-interactive)",
                    // A ring in the card surface colour keeps the dot readable on the button edge.
                    boxShadow: "0 0 0 2px var(--color-bg-surface)",
                  }}
                  aria-hidden="true"
                />
                <span id={dotHintId} className="sr-only">
                  {actionIndicator.label}
                </span>
              </>
            )}
          </div>
        )}
      </div>

      {hasBody && (
        <div
          data-slot="service-card-body"
          className="mt-[var(--space-3)] flex flex-col gap-[var(--space-2)] empty:hidden"
          style={{ paddingLeft: BODY_INDENT }}
        >
          {children}
        </div>
      )}
    </Card>
  );
}
