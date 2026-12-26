import { cva, type VariantProps } from "class-variance-authority";
import { cn } from "../lib/cn";

const trackVariants = cva(
  ["w-full rounded-full overflow-hidden"],
  {
    variants: {
      size: {
        sm: "h-1.5",
        md: "h-2.5",
        lg: "h-3.5",
      },
      // What the bar sits on: the elevated track vanishes on a tinted notice (G-39-25).
      surface: {
        default: "bg-[var(--color-bg-elevated)]",
        tinted: "bg-[var(--color-progress-track-tinted)]",
      },
    },
    defaultVariants: {
      size: "md",
      surface: "default",
    },
  }
);

const fillVariants = cva(["h-full rounded-full transition-all duration-[var(--transition-fast)]"], {
  variants: {
    color: {
      accent: "bg-[var(--color-accent-interactive)]",
      success: "bg-[var(--color-success-500)]",
      warning: "bg-[var(--color-warning-500)]",
      danger: "bg-[var(--color-danger-500)]",
    },
  },
  defaultVariants: {
    color: "accent",
  },
});

/*
 * Indeterminate stripe: slides l->r with the shared `progress-indeterminate` keyframes
 * (index.css) over the pulse token. Under reduced motion the animation is removed and the
 * stripe is pinned to the left third of the track, so the bar never reads as an empty track.
 */
const INDETERMINATE_STRIPE =
  "absolute top-0 bottom-0 animate-[progress-indeterminate_var(--pulse-duration)_ease-in-out_infinite] " +
  "motion-reduce:animate-none motion-reduce:left-0 motion-reduce:right-[65%]";

export interface ProgressBarProps extends VariantProps<typeof trackVariants>, VariantProps<typeof fillVariants> {
  value: number;
  /** Unknown duration: shows a moving stripe, exposes no value, announces aria-busy. */
  indeterminate?: boolean;
  max?: number;
  label?: string;
  className?: string;
  /** Use `tinted` for a bar inside a tinted notice (warning box); leave unset everywhere else. */
  surface?: "default" | "tinted";
}

export function ProgressBar({
  value,
  max = 100,
  size,
  surface,
  color,
  label,
  className,
  indeterminate = false,
}: ProgressBarProps) {
  const safeMax = max > 0 ? max : 100;
  const clampedValue = Math.min(safeMax, Math.max(0, value));
  const percentage = (clampedValue / safeMax) * 100;

  if (indeterminate) {
    return (
      <div
        className={cn(trackVariants({ size, surface }), "relative", className)}
        role="progressbar"
        aria-busy="true"
        aria-label={label}
      >
        <div className={cn(fillVariants({ color }), "transition-none", INDETERMINATE_STRIPE)} />
      </div>
    );
  }

  return (
    <div
      className={cn(trackVariants({ size, surface }), className)}
      role="progressbar"
      aria-valuenow={clampedValue}
      aria-valuemin={0}
      aria-valuemax={safeMax}
      aria-label={label}
    >
      <div
        className={cn(fillVariants({ color }))}
        style={{ width: `${percentage}%` }}
      />
    </div>
  );
}
