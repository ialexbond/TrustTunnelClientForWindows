import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { Button } from "../../shared/ui/Button";
import { CornerClose } from "../../shared/ui/Modal";
import { cn } from "../../shared/lib/cn";
import { WelcomeChoice, type WelcomeChoiceIntent } from "./WelcomeChoice";
import { WelcomeScene } from "./WelcomeScene";
import { COMPACT_ROWS, TALL_ROWS, type SceneStep } from "./sceneLayout";

/**
 * How the tour ended. `import`: the window «Добавить конфиг». `control`: «Панель управления».
 * `look`: just the program. `close`: the user had opened the tour again and stays where they were.
 */
export type WelcomeTourIntent = WelcomeChoiceIntent | "close";

export interface WelcomeTourProps {
  /** Opened again from «О программе»: it can be closed at any step and nothing has to be chosen. */
  replay?: boolean;
  onComplete: (intent: WelcomeTourIntent) => void;
  /** The user went to another step: whatever lies over the tour has to go. */
  onNavigate?: () => void;
  /** The log lies over the tour: the keys are not for the steps nobody sees. */
  covered?: boolean;
}

const STEPS = 4;
const LAST = STEPS - 1;

const TALL_WINDOW = "(min-height: 780px)";
const watchHeight = (changed: () => void) => {
  const query = window.matchMedia?.(TALL_WINDOW);
  query?.addEventListener?.("change", changed);
  return () => query?.removeEventListener?.("change", changed);
};
const isTall = () => Boolean(window.matchMedia?.(TALL_WINDOW)?.matches);

/**
 * The first thing a new user sees: what the VPN changes, shown in one picture over three steps, and
 * then the choice of what they already have, a link or a server.
 *
 * It lies over the whole window below the title bar, and its buttons take the place of the tab bar.
 * The first run has no way around the last step: «Пропустить» and Escape lead there, because without
 * a server the program can do nothing.
 */
export function WelcomeTour({ replay = false, onComplete, onNavigate, covered = false }: WelcomeTourProps) {
  const { t } = useTranslation();
  const [step, setStep] = useState(0);
  const [turned, setTurned] = useState(false);
  const tall = useSyncExternalStore(watchHeight, isTall);
  const rootRef = useRef<HTMLDivElement>(null);
  const backRef = useRef<HTMLButtonElement>(null);
  const nextRef = useRef<HTMLButtonElement>(null);
  const choiceRef = useRef<HTMLDivElement>(null);
  const last = step === LAST;

  const go = useCallback(
    (to: number) => {
      onNavigate?.();
      const next = Math.min(LAST, Math.max(0, to));
      // The left arrow on the first step leads nowhere: its words must not come in once more.
      if (next !== step) setTurned(true);
      setStep(next);
    },
    [onNavigate, step],
  );
  const close = useCallback(() => onComplete("close"), [onComplete]);

  // The keyboard must not stay on something that has just disappeared.
  const shownStep = useRef(-1);
  useEffect(() => {
    const before = shownStep.current;
    shownStep.current = step;
    const focus = (el: HTMLElement | null) => el?.focus({ preventScroll: true });
    if (before === -1 || before === step) focus(rootRef.current);
    else if (step === LAST) focus(choiceRef.current);
    else if (step === 0 && document.activeElement === backRef.current) focus(nextRef.current);
    else if (choiceRef.current?.contains(document.activeElement)) focus(rootRef.current);
  }, [step]);

  useEffect(() => {
    if (covered) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.ctrlKey || event.altKey || event.metaKey || event.shiftKey) return;
      const target = event.target as Node | null;
      if (target !== document.body && !rootRef.current?.contains(target)) return;
      // A window over the tour (a question of the program, for example) has the keyboard.
      const windows = document.querySelectorAll("[data-modal-open]");
      if (windows[windows.length - 1] !== rootRef.current) return;

      if (event.key === "ArrowRight") go(step + 1);
      else if (event.key === "ArrowLeft") go(step - 1);
      else if (event.key === "Enter" && target === rootRef.current) go(step + 1);
      else if (event.key === "Escape") {
        if (replay) close();
        else go(LAST);
      } else return;
      event.preventDefault();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [close, covered, go, replay, step]);

  const headings = [
    t("app.welcome.step1.heading"),
    t("app.welcome.step2.heading"),
    t("app.welcome.step3.heading"),
    t("app.welcome.step4.heading"),
  ];
  const leads = [
    t("app.welcome.step1.lead"),
    t("app.welcome.step2.lead"),
    t("app.welcome.step3.lead"),
    t("app.welcome.step4.lead"),
  ];
  const position = t("app.welcome.position", { current: step + 1, total: STEPS });

  return (
    <div
      ref={rootRef}
      role="dialog"
      aria-modal="true"
      aria-labelledby="welcome-heading"
      aria-describedby="welcome-lead"
      tabIndex={-1}
      // An open window for the rest of the program, but a config file may be dropped on it: whoever
      // was sent one must not have to find the right button first.
      data-modal-open=""
      data-accepts-file-drop=""
      data-testid="welcome-tour"
      className="fixed inset-x-0 bottom-0 top-[32px] z-[var(--z-modal)] flex flex-col bg-[var(--color-bg-primary)] outline-none"
    >
      {replay && <CornerClose onClick={close} />}
      <div className="mx-auto flex min-h-0 w-full max-w-[900px] flex-1 flex-col justify-center gap-[clamp(16px,5vh,40px)] px-[var(--space-8)]">
        {/* Two lines of text always have their room, so the picture below never moves. Each sentence
            takes its own line, and none may be longer than the smallest window. */}
        <header
          key={step}
          className="h-[96px] shrink-0"
          // The words of the next step come as softly as its picture; the first ones are just there.
          style={{ animation: turned ? "fadeIn var(--transition-slow) var(--ease-in-out)" : undefined }}
        >
          <h1 id="welcome-heading" className="text-display-sm" style={{ color: "var(--color-text-primary)" }}>
            {headings[step]}
          </h1>
          <p
            id="welcome-lead"
            className="mt-[var(--space-2)] whitespace-pre-line text-body"
            style={{ color: "var(--color-text-secondary)" }}
          >
            {leads[step]}
          </p>
        </header>
        <div className="grid">
          <Layer visible={!last}>
            <WelcomeScene
              step={Math.min(step, LAST - 1) as SceneStep}
              rows={tall ? TALL_ROWS : COMPACT_ROWS}
              className="block h-auto max-h-[calc(100vh-236px)] w-full"
            />
          </Layer>
          <Layer visible={last}>
            <WelcomeChoice ref={choiceRef} withLookAround={!replay} onChoose={onComplete} />
          </Layer>
        </div>
      </div>

      <p className="sr-only" aria-live="polite">
        {`${position}. ${headings[step]}. ${leads[step]}`}
      </p>

      <footer className="h-[64px] shrink-0 border-t border-t-[var(--color-border)]">
        <div className="mx-auto grid h-full w-full max-w-[900px] grid-cols-[1fr_auto_1fr] items-center px-[var(--space-8)]">
          <Button
            ref={backRef}
            variant="ghost"
            // It keeps its place on the first step, and it goes at once: a fading button still looks
            // as if it could be pressed.
            className={cn("justify-self-start", step === 0 && "invisible transition-none")}
            onClick={() => go(step - 1)}
          >
            {t("app.welcome.back")}
          </Button>
          <div role="img" aria-label={position} className="flex gap-[var(--space-2)]">
            {headings.map((heading, i) => (
              <span
                key={heading}
                className="h-[4px] w-[24px] rounded-full transition-colors"
                style={{
                  backgroundColor: i === step ? "var(--color-text-primary)" : "var(--color-bg-active)",
                }}
              />
            ))}
          </div>
          {!last && (
            <div className="flex gap-[var(--space-2)] justify-self-end">
              {!replay && (
                <Button variant="ghost" onClick={() => go(LAST)}>
                  {t("app.welcome.skip")}
                </Button>
              )}
              <Button ref={nextRef} onClick={() => go(step + 1)}>
                {t("app.welcome.next")}
              </Button>
            </div>
          )}
        </div>
      </footer>
    </div>
  );
}

/** Both layers lie in one place; the one that is not shown keeps its room and takes no part. */
function Layer({ visible, children }: { visible: boolean; children: React.ReactNode }) {
  return (
    <div
      inert={!visible}
      className="col-start-1 row-start-1 min-w-0"
      style={{
        opacity: visible ? 1 : 0,
        visibility: visible ? "visible" : "hidden",
        // What goes is gone at once and what comes fades in, so the two are never seen through each
        // other and the focus can enter the new one right away.
        transition: visible ? "opacity var(--transition-slow) var(--ease-out)" : "none",
      }}
    >
      {children}
    </div>
  );
}
