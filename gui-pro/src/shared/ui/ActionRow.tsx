import { useLayoutEffect, useRef, useState, type ReactNode, type Ref } from "react";
import { Button } from "./Button";

/**
 * Where the row lives. The owner's rule (2026-10-26): what floats over content stays compact, so
 * "overlay" (the unsaved-changes bar) falls back to equal-width rows; a dialog or modal footer sits
 * on its own backdrop and may grow, so "dialog" falls back to a full-width column with the primary
 * button on top.
 */
export type ActionSurface = "overlay" | "dialog";

export interface ActionRowItem {
  key: string;
  label: string;
  variant: "primary" | "secondary" | "ghost" | "danger" | "danger-outline";
  onClick?: () => void;
  disabled?: boolean;
  loading?: boolean;
  autoFocus?: boolean;
  testId?: string;
  icon?: ReactNode;
  type?: "button" | "submit";
  /** Lets a dialog point Modal's initial focus at this button. Only the real button gets it, never the measuring copy. */
  buttonRef?: Ref<HTMLButtonElement>;
  /** Id of the line that explains this button (for example the restart note). Real button only. */
  describedBy?: string;
}

interface ActionRowProps {
  /** Left block (usually an UnsavedChangesNote); it wraps above the buttons when space runs out. */
  note?: ReactNode;
  /** Buttons in DOM and Tab order: dismissive first, primary last. */
  actions: ActionRowItem[];
  surface: ActionSurface;
}

/**
 * The single wrap rule for the unsaved-changes bar, pinned modal footers and dialogs.
 *
 * While the buttons fit in one row (beside the note or on a row of their own) they stay natural
 * width and right-aligned. Only when the buttons alone need more than one row does the layout
 * change, per `surface`. The decision compares the buttons' natural width (an invisible copy of the
 * row) with the available width, so it needs no breakpoints and follows zoom and window size.
 */
export function ActionRow({ note, actions, surface }: ActionRowProps) {
  const areaRef = useRef<HTMLDivElement>(null);
  const measureRef = useRef<HTMLDivElement>(null);
  const [box, setBox] = useState({ width: 0, natural: 0 });

  useLayoutEffect(() => {
    const area = areaRef.current;
    const measure = measureRef.current;
    if (!area || !measure) return;
    const update = () => {
      const next = { width: area.clientWidth, natural: measure.offsetWidth };
      // Same numbers again would re-render for nothing; ResizeObserver can fire often while resizing.
      setBox((prev) => (prev.width === next.width && prev.natural === next.natural ? prev : next));
    };
    update();
    const observer = new ResizeObserver(update);
    observer.observe(area);
    observer.observe(measure);
    return () => observer.disconnect();
  }, []);

  // Strictly greater: buttons that exactly fill the width still fit in one row.
  const multiRow = box.width > 0 && box.natural > box.width;
  const layout = !multiRow ? "single" : surface === "overlay" ? "fill" : "stack";

  const groupClass =
    layout === "single"
      ? "ml-auto flex flex-wrap items-center justify-end gap-[var(--space-2)]"
      : layout === "fill"
        ? "flex w-full basis-full flex-wrap gap-[var(--space-2)]"
        : "flex w-full basis-full flex-col-reverse gap-[var(--space-2)]";
  // fill: equal-width buttons per row; min-w-max keeps each label whole, so rows still break by
  // natural width. stack: every button the full column width.
  const buttonClass = layout === "single" ? undefined : layout === "fill" ? "min-w-max flex-1" : "w-full";

  return (
    <div ref={areaRef} className="relative w-full">
      {/* Invisible natural-width copy of the button row, so the layout can be chosen from it. The
          zero-height clipping wrapper keeps the wider copy from adding scrollable overflow to a
          scrolling parent (it showed a horizontal scrollbar in the dialog panel). */}
      <div aria-hidden="true" className="pointer-events-none invisible absolute inset-x-0 top-0 h-0 overflow-hidden">
        <div ref={measureRef} className="flex w-max gap-[var(--space-2)] whitespace-nowrap">
          {actions.map((action) => (
            <Button key={action.key} size="sm" variant={action.variant} icon={action.icon} tabIndex={-1}>
              {/* The label comes from a pseudo-element, so the copy adds no second text node: text
                  queries (tests, find-in-page) see each label once, while the width stays the real one. */}
              <span data-label={action.label} className="after:content-[attr(data-label)]" />
            </Button>
          ))}
        </div>
      </div>
      <div className="flex flex-wrap items-center gap-x-[var(--space-4)] gap-y-[var(--space-2)]">
        {note}
        <div data-testid="action-row-actions" data-layout={layout} className={groupClass}>
          {actions.map((action) => (
            <Button
              key={action.key}
              ref={action.buttonRef}
              size="sm"
              variant={action.variant}
              icon={action.icon}
              loading={action.loading}
              disabled={action.disabled}
              autoFocus={action.autoFocus}
              type={action.type ?? "button"}
              data-testid={action.testId}
              aria-describedby={action.describedBy}
              onClick={action.onClick}
              className={buttonClass}
            >
              {action.label}
            </Button>
          ))}
        </div>
      </div>
    </div>
  );
}
