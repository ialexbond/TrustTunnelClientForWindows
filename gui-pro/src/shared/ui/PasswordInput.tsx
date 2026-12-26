import { useId, useState, forwardRef, type InputHTMLAttributes } from "react";
import { Eye, EyeOff, Lock } from "lucide-react";
import { cn } from "../lib/cn";
import { FieldError } from "./FieldError";
import { Tooltip } from "./Tooltip";

interface PasswordInputProps extends Omit<InputHTMLAttributes<HTMLInputElement>, "type"> {
  label?: string;
  error?: string;
  helperText?: string;
  showIcon?: boolean;
  /**
   * Controlled visibility: when defined the input type follows this prop only. The parent reads
   * the secret before it shows it (D-15), so a pending or failed read never turns the field into
   * text. Leave undefined for the self-managed eye.
   */
  visible?: boolean;
  /** Called with the requested next state when the eye is clicked. */
  onVisibleChange?: (next: boolean) => void;
  /** Accessible name of the eye (constant, the state is carried by aria-pressed) and its tooltip
   *  while the password is hidden. Required: shared/ui does not import useTranslation, so the
   *  caller translates and no English default can reach a Russian user. */
  showPasswordAriaLabel: string;
  /** Tooltip of the eye while the password is shown (required, see above). Not the accessible
   *  name: a name that flips next to aria-pressed would be announced as a double toggle. */
  hidePasswordAriaLabel: string;
}

export const PasswordInput = forwardRef<HTMLInputElement, PasswordInputProps>(
  ({ label, error, helperText, showIcon = true, visible, onVisibleChange, showPasswordAriaLabel, hidePasswordAriaLabel, className, ...rest }, ref) => {
    const [internalVisible, setInternalVisible] = useState(false);
    const controlled = visible !== undefined;
    // The label belongs to the field, as in Input (A11Y-03).
    const generatedId = useId();
    const inputId = rest.id ?? generatedId;
    const shown = controlled ? visible : internalVisible;

    const eyeTooltip = shown ? hidePasswordAriaLabel : showPasswordAriaLabel;

    const handleEyeClick = () => {
      onVisibleChange?.(!shown);
      if (!controlled) setInternalVisible(!shown);
    };

    const helper =
      !error && helperText ? (
        <p className="text-xs mt-1 text-[var(--color-text-muted)]">
          {helperText}
        </p>
      ) : null;

    return (
      <div className="w-full">
        {label && (
          <label
            htmlFor={inputId}
            className="block text-sm font-medium mb-1.5 text-[var(--color-text-secondary)]"
          >
            {label}
          </label>
        )}
        <div className="relative">
          {showIcon && (
            <Lock className="absolute left-[var(--space-3)] top-1/2 -translate-y-1/2 w-3.5 h-3.5 pointer-events-none text-[var(--color-text-muted)]" />
          )}
          <input
            ref={ref}
            type={shown ? "text" : "password"}
            className={cn(
              "h-8 w-full rounded-[var(--radius-md)]",
              "border border-[var(--color-input-border)]",
              "bg-[var(--color-input-bg)]",
              "pr-10",
              "text-sm text-[var(--color-text-primary)]",
              "placeholder:text-[var(--color-text-muted)]",
              "outline-none",
              "transition-all duration-[var(--transition-fast)]",
              "focus-visible:border-[var(--color-input-focus)] focus-visible:shadow-[var(--focus-ring)]",
              "disabled:opacity-[var(--opacity-disabled)] disabled:cursor-not-allowed",
              // FIX-II: error state = red border only, no tinted background.
              error && "border-[var(--color-danger-fg)]",
              showIcon ? "pl-9" : "px-[var(--space-3)]",
              className
            )}
            {...rest}
            id={inputId}
          />
          <Tooltip
            text={eyeTooltip}
            className="absolute right-2.5 top-1/2 -translate-y-1/2 inline-flex"
          >
            <button
              type="button"
              onClick={handleEyeClick}
              aria-label={showPasswordAriaLabel}
              aria-pressed={shown}
              className={cn(
                "p-1 rounded",
                "text-[var(--color-text-muted)] hover:text-[var(--color-text-secondary)]",
                "transition-colors duration-[var(--transition-fast)]"
              )}
            >
              {shown ? <EyeOff className="w-3.5 h-3.5" /> : <Eye className="w-3.5 h-3.5" />}
            </button>
          </Tooltip>
        </div>
        <FieldError>{error}</FieldError>
        {/* In controlled mode the parent changes the helper after a click (nothing
            saved, read failed). A live region that already exists in the DOM is what makes a
            screen reader announce that change, so it is rendered even while empty. Uncontrolled
            helpers are static and stay plain text, so nothing is announced on every render. */}
        {controlled ? <div role="status">{helper}</div> : helper}
      </div>
    );
  }
);

PasswordInput.displayName = "PasswordInput";
