import { useId, useRef, useState, type Ref } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { Button } from "../../shared/ui/Button";
import { CopyDetailsButton } from "../../shared/ui/CopyDetailsButton";
import { FieldError } from "../../shared/ui/FieldError";
import { usePresentError } from "../../shared/utils/presentError";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { formatError } from "../../shared/utils/formatError";

interface Props {
  host: string;
  /** Parsed port; null when the field holds something that is not a valid port. */
  port: number | null;
  disabled?: boolean;
  /**
   * False for a moment after the button was moved under the pointer (a new changed-key warning
   * above it): the button keeps its place, its focus and its size, looks and reports disabled
   * (aria-disabled) and ignores clicks, so a click meant for another control cannot forget a key.
   * Unlike `disabled` it never drops the focus. Defaults to true.
   */
  armed?: boolean;
  /** The button element itself, for a parent that measures where the button is. */
  ref?: Ref<HTMLButtonElement>;
  /**
   * Called once the key is forgotten, with the server whose key it was, so the parent drops a
   * changed-key warning only when it is about that server.
   */
  onForgotten?: (forgotten: { host: string; port: number }) => void;
  /** Called after a failed forget has put its explanation under the button. */
  onFailed?: () => void;
}

/**
 * D-12 (owner, 2026-11-05): the only deliberate way to drop a pinned server key outside the
 * wizard recovery screen. It never runs on its own: not on mount, not after a failed
 * connect. A changed key can be an interception, so forgetting it must be a conscious click.
 */
export function ForgetHostKeyButton({ host, port, disabled, armed = true, ref, onForgotten, onFailed }: Props) {
  const { t } = useTranslation();
  const pushSnack = useSnackBar();
  const presentErr = usePresentError();
  const [busy, setBusy] = useState(false);
  // Why the last forget failed, shown on a line under the button and not as an error snackbar:
  // that snackbar stays until it is closed, and in a short window the SSH form's reveal leaves the
  // button just above the tab bar, exactly where the snackbar stack starts, so it covered the
  // button. It belongs to the server it failed for (shown only while host and port name it), stays
  // while the next try runs (no flicker) and goes when a forget succeeds. `attempt` remounts it on
  // a repeated failure so a screen reader announces it again.
  const [failure, setFailure] = useState<{
    attempt: number;
    host: string;
    port: number;
    text: string;
    detail?: string;
  } | null>(null);
  const failureCountRef = useRef(0);
  const failureId = useId();
  // The server whose key this button already forgot. A second press would only repeat a done
  // action and show the same snackbar again, so the button says the key is forgotten and ignores
  // clicks while host and port still name that server (aria-disabled keeps the focus).
  const [forgotten, setForgotten] = useState<{ host: string; port: number } | null>(null);

  const trimmedHost = host.trim();
  const portValid = port !== null && Number.isInteger(port) && port >= 1 && port <= 65535;
  const canForget = trimmedHost !== "" && portValid && !disabled;
  const shownFailure = failure && failure.host === trimmedHost && failure.port === port ? failure : null;
  const isForgotten = forgotten !== null && forgotten.host === trimmedHost && forgotten.port === port;

  const handleClick = async () => {
    if (!canForget || !armed || busy || isForgotten || port === null) return;
    setBusy(true);
    try {
      await invoke("forget_ssh_host_key", { host: trimmedHost, port });
      setFailure(null);
      setForgotten({ host: trimmedHost, port });
      pushSnack(t("server.forgetHostKey.done"), "success");
      onForgotten?.({ host: trimmedHost, port });
    } catch (e) {
      // The typed host is scrubbed from the log line and the copied detail (D-29).
      const presented = presentErr(new Error(formatError(e)), "errors.action.forget_host_key", {
        secrets: [trimmedHost],
      });
      failureCountRef.current += 1;
      setFailure({
        attempt: failureCountRef.current,
        host: trimmedHost,
        port,
        text: presented.text,
        detail: presented.detail,
      });
      onFailed?.();
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex flex-col">
      <Button
        ref={ref}
        variant="ghost"
        size="sm"
        fullWidth
        disabled={!canForget || busy}
        aria-disabled={armed && !isForgotten ? undefined : true}
        aria-describedby={shownFailure ? failureId : undefined}
        // The disabled look without `disabled`, which would drop the focus; the press and hover
        // feedback stay off so the button does not seem to take the click. The fade back to the
        // normal look uses the button's own transition, instant under reduced motion.
        className="aria-disabled:opacity-[var(--opacity-disabled)] aria-disabled:cursor-not-allowed aria-disabled:hover:bg-transparent aria-disabled:active:bg-transparent aria-disabled:active:scale-100"
        onClick={handleClick}
      >
        {isForgotten ? t("server.forgetHostKey.forgotten") : t("server.forgetHostKey.button")}
      </Button>
      {shownFailure && (
        <div key={shownFailure.attempt} className="flex flex-col items-center text-center">
          <FieldError id={failureId}>{shownFailure.text}</FieldError>
          {shownFailure.detail && (
            <div className="flex flex-wrap items-center justify-center gap-2 mt-1">
              <CopyDetailsButton detail={shownFailure.detail} />
            </div>
          )}
        </div>
      )}
    </div>
  );
}
