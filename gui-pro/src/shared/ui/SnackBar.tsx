import { useEffect, useRef, useState, useCallback } from "react";
import { useTranslation } from "react-i18next";
import { CheckCircle2, AlertTriangle, X, Copy, CircleAlert } from "lucide-react";
import { cn } from "../lib/cn";
import { copyText } from "../utils/copyText";
import { CopyDetailsButton } from "./CopyDetailsButton";

type SnackType = "success" | "error" | "warning";

type SnackMessage = string | { text: string; type?: SnackType; detail?: string };

interface SnackItem {
  id: number;
  text: string;
  type: SnackType;
  /**
   * Redacted raw error text; present only on an error or a warning (D-05) raised through the
   * presentation boundary.
   */
  detail?: string;
  phase: "enter" | "visible" | "exit";
}

let _nextId = 0;

interface SnackBarProps {
  messages: SnackMessage[];
  onShown: () => void;
  duration?: number;
}

function normalize(msg: SnackMessage): {
  text: string;
  type: SnackType;
  detail?: string;
} {
  if (typeof msg === "string") return { text: msg, type: "success" };
  return { text: msg.text, type: msg.type ?? "success", detail: msg.detail };
}

/**
 * An error that carries details stays until the user closes it (E-09). D-05: a warning the
 * user may want to copy stays the same way.
 */
function isPersistent(item: { type: SnackType; detail?: string }): boolean {
  return (item.type === "error" || item.type === "warning") && !!item.detail;
}

/**
 * The sentence of an error or a warning. It is shown whole, because many end with the instruction
 * («Укажите ключ без парольной фразы или войдите по паролю», «…не подключайтесь»): the clamp only
 * stops a text no screen should raise. A sentence it did cut gets its own copy icon, unless the
 * item already copies its details (`hasDetail`): two equal icons side by side say nothing.
 */
function ErrorSnackText({ text, hasDetail }: { text: string; hasDetail: boolean }) {
  const { t } = useTranslation();
  const textRef = useRef<HTMLSpanElement>(null);
  const [cut, setCut] = useState(false);
  // IN-25: the icon says whether the copy worked, like «Скопировать подробности».
  const [copyFailed, setCopyFailed] = useState(false);

  useEffect(() => {
    const el = textRef.current;
    if (!el) return;
    setCut(el.scrollHeight > el.clientHeight);
  }, [text]);
  const ownCopy = cut && !hasDetail;

  const onCopy = () => {
    void copyText(text).then((done) => setCopyFailed(!done));
  };

  return (
    <>
      {/* flex-1 + min-w-0: the text takes the room the icons leave and wraps inside it. */}
      <span ref={textRef} className="flex-1 min-w-0 break-words line-clamp-[12]">
        {text}
      </span>
      {ownCopy && (
        <button
          className="shrink-0 p-0.5 rounded hover:bg-[var(--color-bg-hover)] transition-colors"
          title={copyFailed ? t("errors.copy_failed") : t("errors.copy_text")}
          aria-label={t("errors.copy_text")}
          onClick={onCopy}
        >
          {copyFailed ? (
            <CircleAlert className="w-3.5 h-3.5" style={{ color: "var(--color-status-error)" }} />
          ) : (
            <Copy className="w-3.5 h-3.5" style={{ color: "var(--color-text-secondary)" }} />
          )}
        </button>
      )}
      {/* The icon shows the result on screen; this region announces it. Text here would widen
          the one-row snackbar onto the close button. */}
      {ownCopy && (
        <span role="status" aria-live="polite" className="sr-only">
          {copyFailed && t("errors.copy_failed")}
        </span>
      )}
    </>
  );
}

export function SnackBar({ messages, onShown, duration = 3000 }: SnackBarProps) {
  const { t } = useTranslation();
  const [items, setItems] = useState<SnackItem[]>([]);
  // WR-20: the list the queue logic decides on. React may run a setState updater later, so a
  // decision read back from inside one (the dedup below) could be lost; every change goes
  // through updateItems, which applies it here first and then renders it.
  const itemsRef = useRef<SnackItem[]>([]);
  const timersRef = useRef<Map<number, ReturnType<typeof setTimeout>>>(new Map());
  const seenCount = useRef(0);
  const mountedRef = useRef(true);

  const updateItems = useCallback((change: (prev: SnackItem[]) => SnackItem[]) => {
    itemsRef.current = change(itemsRef.current);
    setItems(itemsRef.current);
  }, []);

  const dismiss = useCallback((id: number) => {
    const timer = timersRef.current.get(id);
    if (timer) {
      clearTimeout(timer);
      timersRef.current.delete(id);
    }
    updateItems(prev => prev.map(s => (s.id === id ? { ...s, phase: "exit" } : s)));
    setTimeout(() => {
      if (!mountedRef.current) return;
      updateItems(prev => prev.filter(s => s.id !== id));
    }, 400);
  }, [updateItems]);

  const scheduleDismiss = useCallback(
    (id: number, customDuration?: number) => {
      const old = timersRef.current.get(id);
      if (old) clearTimeout(old);
      const t = setTimeout(() => {
        timersRef.current.delete(id);
        dismiss(id);
      }, customDuration ?? duration);
      timersRef.current.set(id, t);
    },
    [duration, dismiss],
  );

  useEffect(() => {
    const newCount = messages.length;
    if (newCount <= 0 || seenCount.current >= newCount) return;

    for (let i = seenCount.current; i < newCount; i++) {
      const { text, type, detail } = normalize(messages[i]);

      // Helper: schedule the deferred removal of an item that has just been
      // flagged exit, mirroring the dismiss() teardown (clear its dismiss timer,
      // then drop it from the list after the 400ms exit animation).
      const scheduleRemoval = (idToRemove: number) => {
        const timer = timersRef.current.get(idToRemove);
        if (timer) {
          clearTimeout(timer);
          timersRef.current.delete(idToRemove);
        }
        setTimeout(() => {
          if (!mountedRef.current) return;
          updateItems(p => p.filter(x => x.id !== idToRemove));
        }, 400);
      };

      // Pre-allocate the id for a potential NEW item. We may not use it if the
      // message turns out to be a duplicate, but we need it captured for the
      // enter->visible / dismiss schedules.
      const id = ++_nextId;
      // Dedup (F08 part 4): identical text+type still showing → no new item; that
      // item's dismiss timer is reset instead. UAT-F08 / WR-20: decided on itemsRef,
      // which already holds every earlier message of this batch.
      const dup = itemsRef.current.find(
        s => s.text === text && s.type === type && s.phase !== "exit",
      );
      const duplicateOfId: number | null = dup ? dup.id : null;
      // Is the item the duplicate merged into persistent (it carries a detail)?
      // The newest detail wins: the copy button must hand over what failed last.
      const duplicatePersistent = dup
        ? isPersistent({ type, detail: detail ?? dup.detail })
        : false;

      if (dup) {
        if (detail) updateItems(prev => prev.map(s => (s.id === dup.id ? { ...s, detail } : s)));
      } else {
        updateItems(prev => {
          // Replace-not-stack (F08 part 3): a NEW success replaces the current
          // visible snackbar — mark every still-visible non-exit item as exit so
          // at most one snackbar is on screen. (Errors arriving keep their own
          // path below; here success supersedes both prior successes and errors,
          // preserving the original "success dismisses errors" behavior.)
          // E-09 / D-05: an error or a warning with details is exempt — the user may still be
          // about to copy it.
          let next = prev;
          if (type === "success") {
            next = prev.map(s =>
              s.phase !== "exit" && !isPersistent(s) ? { ...s, phase: "exit" as const } : s,
            );
            next.forEach(s => {
              if (s.phase === "exit") scheduleRemoval(s.id);
            });
          }
          return [...next, { id, text, type, detail, phase: "enter" }];
        });
      }

      if (duplicateOfId !== null) {
        // Duplicate: just reset the dismiss timer (keep prior behavior) and do
        // not append. _nextId was bumped but the unused id is harmless. A merged
        // item that carries a detail is persistent, so its timer is dropped instead.
        if (duplicatePersistent) {
          const pending = timersRef.current.get(duplicateOfId);
          if (pending) {
            clearTimeout(pending);
            timersRef.current.delete(duplicateOfId);
          }
        } else {
          scheduleDismiss(duplicateOfId, type === "success" ? undefined : 5000);
        }
        onShown();
        seenCount.current = i + 1;
        continue;
      }

      // Enter -> visible
      setTimeout(() => {
        if (!mountedRef.current) return;
        updateItems(prev =>
          prev.map(s => (s.id === id ? { ...s, phase: "visible" } : s)),
        );
      }, 30);

      // Auto-dismiss: success=3s, error and warning=5s. One with a detail stays until closed (E-09, D-05).
      if (!isPersistent({ type, detail })) {
        scheduleDismiss(id, type === "success" ? undefined : 5000);
      }

      onShown();
    }

    seenCount.current = newCount;
    // No exhaustive-deps suppression needed: the dedup/replace decision reads
    // itemsRef (WR-20), never the stale `items` closure, and every referenced
    // value is in the dep array.
  }, [messages, duration, onShown, scheduleDismiss, updateItems]);

  // Reset counter when parent clears the queue
  useEffect(() => {
    if (messages.length === 0) {
      seenCount.current = 0;
    }
  }, [messages.length]);

  // Stop auto-dismiss work and ignore phase updates after the component closes.
  useEffect(() => {
    mountedRef.current = true;
    const map = timersRef.current;
    return () => {
      mountedRef.current = false;
      map.forEach((t) => clearTimeout(t));
      map.clear();
    };
  }, []);

  if (items.length === 0) return null;

  return (
    <div
      // UAT-F08 (position): the snackbar must sit ABOVE the bottom TabNavigation
      // (~64px tall) so it never overlaps the tab buttons; 80px clears the strip with a small gap.
      // UI-09: the unsaved-changes bar publishes its runtime height as --unsaved-bar-height (0px
      // when no bar is up), which lifts the stack so a snackbar never covers the bar.
      className="fixed left-1/2 flex flex-col-reverse items-center gap-2 pointer-events-none"
      style={{
        zIndex: "var(--z-snackbar)",
        transform: "translateX(-50%)",
        bottom: "calc(80px + var(--unsaved-bar-height, 0px))",
        transition: "bottom var(--transition-normal) var(--ease-out)",
      }}
    >
      {items.map((item) => (
        <div
          key={item.id}
          // D-03.3: make each toast an announced live region. Errors are
          // assertive (role="alert", interrupts) and successes are polite
          // (role="status", queued) — matching the panel's aria-live
          // conventions so screen readers read the toast out.
          // D-05: a warning is calm, so it is polite like a success and does not interrupt.
          role={item.type === "error" ? "alert" : "status"}
          aria-live={item.type === "error" ? "assertive" : "polite"}
          className={cn(
            "flex items-center gap-[var(--space-2)] px-[var(--space-4)] py-[var(--space-2)]",
            "rounded-[var(--radius-lg)] text-sm font-normal pointer-events-auto",
            "shadow-[var(--shadow-lg)]",
            item.type === "error" && "border-l-2 border-[var(--color-status-error)]",
            item.type === "warning" && "border-l-2 border-[var(--color-status-warning)]",
          )}
          style={{
            backgroundColor: "var(--color-bg-elevated)",
            color: "var(--color-text-primary)",
            border: "1px solid var(--color-border)",
            borderLeftColor:
              item.type === "error"
                ? "var(--color-status-error)"
                : item.type === "warning"
                  ? "var(--color-status-warning)"
                  : undefined,
            opacity: item.phase === "visible" ? 1 : 0,
            transform:
              item.phase === "visible"
                ? "translateY(0)"
                : item.phase === "enter"
                  ? "translateY(15px)"
                  : "translateY(0)",
            pointerEvents: item.phase === "exit" ? "none" : undefined,
            transition: "opacity var(--transition-fast), transform var(--transition-fast)",
            maxWidth: "90vw",
            // An error or a warning (D-05) gets a fixed width so its sentence wraps in a readable
            // column and the copy and close icons keep their place (owner UAT, build sibzw8):
            // sized to its content, the item squeezed the text and pushed the controls over each
            // other.
            // A success keeps its one-line width and wraps only at the 90vw cap: left to the
            // fixed, centred stack, it shrank to half the window and broke into a narrow column.
            width: item.type !== "success" ? "min(28rem, 90vw)" : "max-content",
          }}
        >
          {item.type === "success" ? (
            <CheckCircle2
              className="w-4 h-4 shrink-0"
              style={{ color: "var(--color-status-connected)" }}
            />
          ) : (
            <AlertTriangle
              className="w-4 h-4 shrink-0"
              style={{
                color:
                  item.type === "warning"
                    ? "var(--color-status-warning)"
                    : "var(--color-status-error)",
              }}
            />
          )}

          {item.type === "success" ? (
            // A success wraps instead of being cut: some carry an instruction the user must
            // read in full (the forget-key toast asks to compare the new fingerprint).
            <span className="min-w-0 break-words">
              {item.text}
            </span>
          ) : (
            <ErrorSnackText
              text={item.text}
              hasDetail={!!item.detail}
              key={item.text}
            />
          )}

          {/* One copy action: the sentence and its details together, ready to paste. */}
          {item.type !== "success" && item.detail && (
            <CopyDetailsButton detail={`${item.text}\n${item.detail}`} variant="icon" />
          )}

          {item.type !== "success" && (
            <button
              className="shrink-0 p-0.5 rounded hover:bg-[var(--color-bg-hover)] transition-colors"
              aria-label={t("buttons.close")}
              title={t("buttons.close")}
              onClick={() => dismiss(item.id)}
            >
              <X className="w-3.5 h-3.5" style={{ color: "var(--color-text-secondary)" }} />
            </button>
          )}
        </div>
      ))}
    </div>
  );
}
