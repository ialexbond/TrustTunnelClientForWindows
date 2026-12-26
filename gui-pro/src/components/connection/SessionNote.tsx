import type { HTMLAttributes, ReactNode } from "react";
import { cn } from "../../shared/lib/cn";

export interface SessionNoteProps extends HTMLAttributes<HTMLParagraphElement> {
  children: ReactNode;
}

/**
 * What runs for this connection only (G-36-8): Kill Switch kept on, the local-network value of the
 * session, HTTP/2 after the HTTP/3 fallback. The profile keeps its own value (D-10), so the note is
 * the only place that says what is in force right now. It uses the info status tokens (tinted
 * surface, border, text) so it reads as an active state at a glance, apart from the grey helper
 * text of the switches; the marker dot repeats the pattern of the Badge `dot` variant.
 */
export function SessionNote({ children, className, ...props }: SessionNoteProps) {
  return (
    <p
      role="note"
      data-session-note="true"
      className={cn(
        "-mt-1 flex items-start gap-[var(--space-2)] rounded-[var(--radius-md)] border",
        "px-[var(--space-3)] py-[var(--space-2)] text-xs font-medium",
        "border-[var(--color-status-info-border)] bg-[var(--color-status-info-bg)] text-[var(--color-status-info)]",
        className,
      )}
      {...props}
    >
      <span
        aria-hidden="true"
        className="mt-[5px] h-1.5 w-1.5 shrink-0 rounded-full bg-[var(--color-status-info)]"
      />
      <span className="min-w-0">{children}</span>
    </p>
  );
}
