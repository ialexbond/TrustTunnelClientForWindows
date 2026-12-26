import { forwardRef, useId, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Button, type ButtonProps } from "../../shared/ui/Button";
import { Card } from "../../shared/ui/Card";
import { ServerRack } from "./ServerRack";

/** Where the user goes from the last step. */
export type WelcomeChoiceIntent = "import" | "control" | "look";

interface WelcomeChoiceProps {
  onChoose: (intent: WelcomeChoiceIntent) => void;
  /** The way out for somebody who has neither. Not needed when the tour was opened again. */
  withLookAround: boolean;
}

/** The last step of the welcome tour: what the user already has decides where the program opens. */
export const WelcomeChoice = forwardRef<HTMLDivElement, WelcomeChoiceProps>(function WelcomeChoice(
  { onChoose, withLookAround },
  ref,
) {
  const { t } = useTranslation();
  const lookTextId = useId();
  return (
    <div
      ref={ref}
      role="group"
      aria-labelledby="welcome-heading"
      tabIndex={-1}
      data-testid="welcome-choice"
      className="flex flex-col gap-[var(--space-5)] outline-none"
    >
      <div className="grid grid-cols-2 gap-[var(--space-4)]">
        <Option
          picture={<LinkPicture />}
          title={t("app.welcome.choice.link_title")}
          text={t("app.welcome.choice.link_text")}
          button={t("connection.import.title")}
          onClick={() => onChoose("import")}
        />
        <Option
          picture={<OwnServerPicture />}
          title={t("app.welcome.choice.own_title")}
          text={t("app.welcome.choice.own_text")}
          button={t("app.welcome.choice.own_button")}
          variant="secondary"
          onClick={() => onChoose("control")}
        />
      </div>
      {withLookAround && (
        <div className="flex items-center justify-between gap-[var(--space-4)]">
          <div>
            <h2 className="text-body-sm" style={{ color: "var(--color-text-primary)" }}>
              {t("app.welcome.choice.none_title")}
            </h2>
            <p id={lookTextId} className="text-body-sm" style={{ color: "var(--color-text-secondary)" }}>
              {t("app.welcome.choice.none_text")}
            </p>
          </div>
          <Button
            variant="ghost"
            className="shrink-0"
            aria-describedby={lookTextId}
            onClick={() => onChoose("look")}
          >
            {t("app.welcome.choice.none_button")}
          </Button>
        </div>
      )}
    </div>
  );
});

interface OptionProps {
  picture: ReactNode;
  title: string;
  text: string;
  button: string;
  variant?: ButtonProps["variant"];
  onClick: () => void;
}

function Option({ picture, title, text, button, variant = "primary", onClick }: OptionProps) {
  const textId = useId();
  return (
    <Card padding="none" className="flex flex-col overflow-hidden">
      {/* Only where the window is high enough: at the smallest one the words need the room. */}
      <div
        aria-hidden="true"
        className="hidden justify-center border-b border-b-[var(--color-border)] bg-[var(--color-bg-primary)] [@media(min-height:640px)]:flex"
      >
        {picture}
      </div>
      <div className="flex flex-1 flex-col items-start gap-[var(--space-2)] p-[var(--space-5)]">
        <h2 className="text-subtitle" style={{ color: "var(--color-text-primary)" }}>
          {title}
        </h2>
        <p id={textId} className="text-body-sm" style={{ color: "var(--color-text-secondary)" }}>
          {text}
        </p>
        <div className="mt-auto pt-[var(--space-2)]">
          <Button variant={variant} aria-describedby={textId} onClick={onClick}>
            {button}
          </Button>
        </div>
      </div>
    </Card>
  );
}

// Half as large again where the window is as high as the drawing of the first steps needs it.
const PICTURE = {
  viewBox: "14.5 0 240 104",
  className:
    "h-[104px] w-[240px] max-w-full [@media(min-height:780px)]:h-[156px] [@media(min-height:780px)]:w-[360px]",
};

/** A message with a link from somebody the user knows. */
function LinkPicture() {
  return (
    <svg {...PICTURE}>
      <Person x={36} y={66} />
      <path
        d="M72 22h164a10 10 0 0 1 10 10v36a10 10 0 0 1-10 10H60v-46a10 10 0 0 1 12-10z"
        fill="var(--color-bg-elevated)"
        stroke="var(--color-border-active)"
      />
      <rect x={76} y={34} width={92} height={5} rx={2.5} fill="var(--color-bg-active)" />
      <text
        x={76}
        y={61}
        fill="var(--color-accent-fg)"
        style={{ font: "var(--text-mono)" }}
      >
        tt://4f8a2c9b6d1e…
      </text>
    </svg>
  );
}

/** One server and the people who get a link to it. */
function OwnServerPicture() {
  return (
    <svg {...PICTURE}>
      {[20, 52, 84].map((y) => (
        <path
          key={y}
          d={`M118 52C150 52 158 ${y} 196 ${y}`}
          fill="none"
          stroke="var(--color-accent-interactive)"
          strokeWidth={2}
        />
      ))}
      <ServerRack x={46} y={16} />
      {[20, 52, 84].map((y) => (
        <Person key={y} x={210} y={y} />
      ))}
    </svg>
  );
}

function Person({ x, y }: { x: number; y: number }) {
  return (
    <g transform={`translate(${x} ${y})`}>
      <circle r={13} fill="var(--color-bg-elevated)" stroke="var(--color-border-active)" />
      <circle cy={-3.5} r={3.5} fill="var(--color-text-muted)" />
      <path d="M-6.5 7a6.5 5 0 0 1 13 0z" fill="var(--color-text-muted)" />
    </g>
  );
}
