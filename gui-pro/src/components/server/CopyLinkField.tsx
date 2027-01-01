import { Copy } from "lucide-react";
import { Tooltip } from "../../shared/ui/Tooltip";
import { cn } from "../../shared/lib/cn";

export interface CopyLinkFieldProps {
  /** Null while there is no link: the field keeps its place and `placeholder` says why. */
  value: string | null;
  placeholder?: string;
  "aria-label": string;
  /** Name and tooltip of the copy button. */
  copyLabel: string;
  onCopy: () => void;
  "data-testid"?: string;
}

/**
 * CopyLinkField — one line with a link that is only read and copied.
 *
 * The whole link is selected on focus. Copying is up to the caller, who knows what may be said
 * and logged about it: these links carry keys (D-29).
 */
export function CopyLinkField({
  value,
  placeholder,
  "aria-label": ariaLabel,
  copyLabel,
  onCopy,
  "data-testid": testId,
}: CopyLinkFieldProps) {
  return (
    <div className="relative">
      <input
        type="text"
        readOnly
        disabled={!value}
        value={value ?? ""}
        placeholder={placeholder}
        aria-label={ariaLabel}
        onFocus={(e) => e.currentTarget.select()}
        className={cn(
          "h-8 w-full pl-3 pr-10 text-sm rounded-[var(--radius-md)]",
          "border border-[var(--color-input-border)]",
          "bg-[var(--color-input-bg)]",
          "text-[var(--color-text-primary)] placeholder:text-[var(--color-text-muted)]",
          "outline-none",
          "focus-visible:border-[var(--color-input-focus)] focus-visible:shadow-[var(--focus-ring)]",
          value ? "font-mono" : "opacity-[var(--opacity-disabled)]",
        )}
        data-testid={testId}
      />
      {value && (
        <div className="absolute right-2 top-1/2 -translate-y-1/2 flex items-center leading-none">
          <Tooltip text={copyLabel}>
            <button
              type="button"
              aria-label={copyLabel}
              onClick={onCopy}
              className={cn(
                "p-1 rounded flex items-center",
                "text-[var(--color-text-muted)] hover:text-[var(--color-text-primary)]",
                "focus-visible:shadow-[var(--focus-ring)] outline-none",
                "transition-[color,transform] duration-[var(--transition-fast)]",
                "active:scale-[0.92]",
              )}
            >
              <Copy className="w-3.5 h-3.5" />
            </button>
          </Tooltip>
        </div>
      )}
    </div>
  );
}
