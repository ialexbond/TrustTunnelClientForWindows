import { ChevronRight, RefreshCw } from "lucide-react";
import { IconButton } from "../../shared/ui/IconButton";

/* ── The title row of an overview card ── */
export function OverviewCardTitle({ icon, text, onRefresh, refreshing, clickable, refreshAriaLabel = "", action }: {
  icon: React.ReactNode;
  text: string;
  onRefresh?: () => void;
  refreshing?: boolean;
  clickable?: boolean;
  refreshAriaLabel?: string;
  // D-08 (Plan 07-06): optional right-side action node — used by the IP card to
  // host the Eye/EyeOff reveal button. Lives in the SAME fixed-height action row
  // as refresh/chevron, so adding it never reflows the card title (no layout shift).
  action?: React.ReactNode;
}) {
  return (
    <div className="flex items-center justify-between mb-3" style={{ height: 32 }}>
      {/* Title rule (owner UAT): NEVER truncate the title to «…». whitespace-nowrap
          keeps it on one line and — with NO min-w-0 on this block — the flex item's
          automatic min-width floors the card to (icon + full title + action) width.
          So the card grows to fit the whole title AND the chevron never overflows
          the frame (the card simply can't get narrower than its content). */}
      <div className="flex items-center gap-2 h-full">
        <span className="flex items-center justify-center w-5 h-5 shrink-0" style={{ color: "var(--color-accent-interactive)" }}>{icon}</span>
        <span className="text-title-sm whitespace-nowrap" style={{ color: "var(--color-text-primary)" }}>{text}</span>
      </div>
      <div className="flex items-center h-full shrink-0 ml-1">
        {action}
        {onRefresh && (
          // A-1 (Plan 09-19): adopt the shared IconButton primitive instead of a
          // hand-rolled <button> with a RefreshCw/Loader2 swap. IconButton owns
          // the h-8 w-8 box, focus-ring, hover/active states, and the loading
          // spinner swap (loading → Loader2). aria-busy is forwarded via ...rest
          // so AT users hear the in-flight state; the button also disables while
          // loading (IconButton sets disabled = disabled || loading).
          <IconButton
            icon={<RefreshCw className="w-4 h-4" />}
            aria-label={refreshAriaLabel}
            aria-busy={refreshing}
            loading={refreshing}
            onClick={onRefresh}
          />
        )}
        {clickable && (
          // Chevron affordance rule (owner UAT): the › occupies the SAME 32px box as
          // the refresh IconButton (w-8 h-8, glyph centered), so the right-side
          // affordance sits at the same inset from the card edge AND keeps a clear gap
          // from the (truncating) title — instead of a bare glyph jammed against the
          // edge. The whole card is the button, so the chevron needs no hover box of
          // its own; the box is purely for consistent spacing/rhythm with refresh cards.
          <span className="flex items-center justify-center w-8 h-8 shrink-0" style={{ color: "var(--color-text-muted)" }}>
            <ChevronRight className="w-5 h-5" />
          </span>
        )}
      </div>
    </div>
  );
}
