import { placeFocus } from "../hooks/usePointerPresence";

/** Activity-log code for a copy that neither way could complete (D-29: never the text). */
export const COPY_FAILED_LOG_CODE = "CLIPBOARD_WRITE_FAILED";

/**
 * Puts text on the clipboard from a click handler and says whether it worked.
 *
 * The legacy copy command runs first, synchronously inside the click: the webview can deny
 * the async Clipboard API ("Write permission denied", seen in the app on 2026-10-25) while
 * the copy command still reaches the system clipboard. The async API stays as the second
 * way for a webview without the command.
 */
export function copyText(text: string): Promise<boolean> {
  if (copyWithCommand(text)) return Promise.resolve(true);
  let write: Promise<void>;
  try {
    write = navigator.clipboard.writeText(text);
  } catch {
    return Promise.resolve(false);
  }
  return write.then(
    () => true,
    () => false,
  );
}

function copyWithCommand(text: string): boolean {
  const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  const area = document.createElement("textarea");
  area.value = text;
  area.readOnly = true;
  // Hidden from sight and from screen readers: it may sit inside a live region.
  area.setAttribute("aria-hidden", "true");
  area.style.position = "fixed";
  area.style.top = "0";
  area.style.left = "0";
  area.style.opacity = "0";
  area.style.pointerEvents = "none";
  // Next to the focused control, so a modal's focus handling keeps it inside the modal.
  const host = previous && previous !== document.body ? previous.parentElement : null;
  (host ?? document.body).appendChild(area);
  let copied: boolean;
  // placeFocus: the app moves focus here and back, so the button's tooltip must not treat the
  // return as the user arriving.
  try {
    placeFocus(area);
    area.select();
    copied = document.execCommand("copy");
  } catch {
    copied = false;
  } finally {
    area.remove();
    placeFocus(previous);
  }
  return copied;
}
