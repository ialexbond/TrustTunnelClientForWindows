import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { cn } from "../lib/cn";
import { ActionRow, type ActionRowItem } from "./ActionRow";
import { UnsavedChangesNote } from "./UnsavedChangesNote";

export type UnsavedBarMode = "pending" | "locked" | "invalid";
export type UnsavedBarSaving = "discard" | "save" | "reconnect" | null;

export interface UnsavedChangesBarProps {
  visible: boolean;
  mode: UnsavedBarMode;
  /** Reconnect is offered only while connected and the change affects the tunnel. */
  showReconnect: boolean;
  /** Which button is running; that one shows a spinner, the others are disabled. */
  saving: UnsavedBarSaving;
  onDiscard: () => void;
  onSave: () => void;
  onReconnect: () => void;
  /** Absolute over the tab (the real placement). False only for story galleries. */
  floating?: boolean;
}

interface BarView {
  mode: UnsavedBarMode;
  showReconnect: boolean;
  saving: UnsavedBarSaving;
}

/** Page variable other surfaces read to keep clear of the bar (scroll reserve, snackbar lift). */
const HEIGHT_VAR = "--unsaved-bar-height";
/** Gap kept between the bar and whatever sits above it, added to the published height. */
const HEIGHT_GAP_PX = 8;

/**
 * Motion length from the token. Reduced motion zeroes `--transition-normal`, so the bar then leaves
 * at once instead of lingering invisible for the full slide. A missing or unparsable token counts
 * as no motion for the same reason.
 */
function readMotionMs(): number {
  const raw = getComputedStyle(document.documentElement).getPropertyValue("--transition-normal").trim();
  const value = parseFloat(raw);
  if (Number.isNaN(value)) return 0;
  return raw.endsWith("ms") ? value : value * 1000;
}

/**
 * The floating bar that offers discard, save and save-and-reconnect for unsaved edits.
 *
 * The bar owns its exit: the parent keeps it rendered and flips `visible`, because unmounting on
 * "no longer dirty" would cut the slide-out short (animations.md: content stays mounted for the
 * exit). Never return null before the exit has finished.
 */
export function UnsavedChangesBar({
  visible,
  mode,
  showReconnect,
  saving,
  onDiscard,
  onSave,
  onReconnect,
  floating = true,
}: UnsavedChangesBarProps) {
  const { t } = useTranslation();
  const hintId = useId();
  const barRef = useRef<HTMLDivElement>(null);

  const [mounted, setMounted] = useState(visible);
  const [entered, setEntered] = useState(false);
  // Leaving keeps the last visible content, so labels do not change while sliding out
  // (state adjusted during render, React's documented pattern for derived state).
  const [snapshot, setSnapshot] = useState<BarView>({ mode, showReconnect, saving });
  if (visible && (snapshot.mode !== mode || snapshot.showReconnect !== showReconnect || snapshot.saving !== saving)) {
    setSnapshot({ mode, showReconnect, saving });
  }
  const shown: BarView = visible ? { mode, showReconnect, saving } : snapshot;

  // Same two-step lifecycle as Modal (mounted, then entered), adjusted during render so the effect
  // only schedules the frames and the unmount timer.
  if (visible && !mounted) setMounted(true);
  if (!visible && entered) setEntered(false);

  useEffect(() => {
    if (visible) {
      // Two frames: the first paints the off-screen state, the second starts the transition.
      let second = 0;
      const first = requestAnimationFrame(() => {
        second = requestAnimationFrame(() => setEntered(true));
      });
      return () => {
        cancelAnimationFrame(first);
        cancelAnimationFrame(second);
      };
    }
    const timer = window.setTimeout(() => setMounted(false), readMotionMs());
    return () => window.clearTimeout(timer);
  }, [visible]);

  // Publish the room the bar takes (--unsaved-bar-height) while it is on screen. It stays published through the slide-out
  // (the bar still covers the list) and drops to 0px when the bar is gone.
  useLayoutEffect(() => {
    if (!floating || !mounted) return;
    const el = barRef.current;
    if (!el) return;
    const root = document.documentElement;
    const report = () => {
      const next = `${el.getBoundingClientRect().height + HEIGHT_GAP_PX}px`;
      // Written only on change: a resize loop must not keep invalidating the page's style.
      if (root.style.getPropertyValue(HEIGHT_VAR) !== next) root.style.setProperty(HEIGHT_VAR, next);
    };
    report();
    const observer = new ResizeObserver(report);
    observer.observe(el);
    return () => {
      observer.disconnect();
      root.style.setProperty(HEIGHT_VAR, "0px");
    };
  }, [floating, mounted]);

  if (!mounted) return null;

  const busy = shown.saving !== null;
  const locked = shown.mode === "locked";
  const slideIn = !floating || entered;

  const actions: ActionRowItem[] = [
    {
      key: "discard",
      label: t("buttons.discard_changes"),
      variant: "ghost",
      loading: shown.saving === "discard",
      disabled: locked || (busy && shown.saving !== "discard"),
      onClick: onDiscard,
    },
    {
      key: "save",
      label: t("buttons.save"),
      variant: shown.showReconnect ? "secondary" : "primary",
      loading: shown.saving === "save",
      disabled: locked || (busy && shown.saving !== "save"),
      onClick: onSave,
    },
    // Locked means the tunnel is still connecting, so there is nothing to reconnect.
    ...(shown.showReconnect && !locked
      ? [
          {
            key: "reconnect",
            label: t("buttons.save_and_reconnect"),
            variant: "primary" as const,
            loading: shown.saving === "reconnect",
            disabled: busy && shown.saving !== "reconnect",
            onClick: onReconnect,
          },
        ]
      : []),
  ];

  // No live role here (UI-18): a region that mounts together with its text is often not announced,
  // so the host keeps one persistent hidden live region and the bar stays silent.
  return (
    <div
      ref={barRef}
      role="group"
      aria-label={t("unsaved.bar_aria")}
      aria-busy={busy || undefined}
      aria-describedby={locked ? hintId : undefined}
      aria-hidden={!visible || undefined}
      inert={!visible}
      className={cn(
        "rounded-[var(--radius-lg)] border border-[var(--color-border-hover)] bg-[var(--color-bg-elevated)]",
        "px-[var(--space-4)] py-[var(--space-2)] shadow-[var(--shadow-lg)]",
        floating && "absolute bottom-[var(--space-4)] left-[var(--space-4)] right-[var(--space-4)] z-[var(--z-sticky)]",
      )}
      style={
        floating
          ? {
              transform: slideIn ? "translateY(0)" : "translateY(calc(100% + var(--space-4)))",
              opacity: slideIn ? 1 : 0,
              transition:
                "transform var(--transition-normal) var(--ease-out), opacity var(--transition-normal) var(--ease-out)",
            }
          : undefined
      }
    >
      <ActionRow
        surface="overlay"
        note={<UnsavedChangesNote mode={shown.mode} hintId={hintId} basis="basis-56" />}
        actions={actions}
      />
    </div>
  );
}
