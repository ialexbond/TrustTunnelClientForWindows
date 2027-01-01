import { describe, it, expect } from "vitest";
import { render, screen } from "@testing-library/react";
import { Send } from "lucide-react";
import { ServiceCard } from "./ServiceCard";
import { ICON } from "../../shared/ui/iconScale";

function Nothing() {
  return null;
}

function renderCard(props: Partial<React.ComponentProps<typeof ServiceCard>> = {}) {
  return render(
    <ServiceCard
      icon={<Send />}
      title="Прокси для Telegram"
      subtitle="Работает на порту 443"
      indicator={{ variant: "success" }}
      action={<button type="button">Настроить</button>}
      data-testid="card"
      {...props}
    />,
  );
}

describe("ServiceCard header", () => {
  it("renders the title as h3, the subtitle, the action and a dot named after the subtitle", () => {
    renderCard();
    expect(screen.getByRole("heading", { level: 3, name: "Прокси для Telegram" })).toBeVisible();
    expect(screen.getByText("Работает на порту 443")).toBeVisible();
    expect(screen.getByRole("button", { name: "Настроить" })).toBeVisible();
    expect(screen.getByRole("img", { name: "Работает на порту 443" })).toBeInTheDocument();
  });

  it("uses indicator.label as the dot's accessible name when given", () => {
    renderCard({ indicator: { variant: "warning", label: "Остановлен" } });
    expect(screen.getByRole("img", { name: "Остановлен" })).toBeInTheDocument();
  });

  it("hides the glyph from assistive technology", () => {
    renderCard();
    const glyph = screen.getByTestId("card").querySelector("svg");
    expect(glyph?.closest("[aria-hidden='true']")).not.toBeNull();
  });

  it("renders no action slot when there is no action", () => {
    renderCard({ action: undefined });
    expect(screen.queryByRole("button")).toBeNull();
  });
});

describe("ServiceCard body", () => {
  it("indents the body by the glyph width plus --space-3 so it starts at the text column", () => {
    renderCard({ children: <p>Подпись под заголовком</p> });
    const body = screen.getByText("Подпись под заголовком").parentElement as HTMLElement;
    expect(body).toHaveAttribute("data-slot", "service-card-body");
    expect(body.style.paddingLeft).toBe(`calc(${ICON.lg}px + var(--space-3))`);
  });

  it("does not render a body element when there are no children", () => {
    renderCard({ children: undefined });
    expect(screen.getByTestId("card").querySelector("[data-slot='service-card-body']")).toBeNull();
  });

  it("collapses a body whose children render nothing", () => {
    renderCard({ children: <Nothing /> });
    const body = screen.getByTestId("card").querySelector("[data-slot='service-card-body']");
    expect(body).not.toBeNull();
    expect(body).toBeEmptyDOMElement();
    expect(body?.className).toContain("empty:hidden");
  });
});

describe("ServiceCard root and dot", () => {
  it("pulses the dot when indicator.pulse is set", () => {
    renderCard({ indicator: { variant: "info", pulse: true } });
    expect(screen.getByRole("img", { name: "Работает на порту 443" }).className).toContain("animate-pulse");
  });

  it("does not pulse the dot by default", () => {
    renderCard();
    expect(screen.getByRole("img", { name: "Работает на порту 443" }).className).not.toContain("animate-pulse");
  });

  it("passes data-testid and aria-busy to the card root", () => {
    renderCard({ "aria-busy": true });
    const root = screen.getByTestId("card");
    expect(root).toHaveAttribute("aria-busy", "true");
  });
});

describe("ServiceCard action indicator", () => {
  const LABEL = "Доступно обновление прокси для Telegram";

  it("renders a dot inside the action slot and describes the button by its label", () => {
    renderCard({ actionIndicator: { label: LABEL } });
    const dot = screen.getByTestId("service-card-action-dot");
    const button = screen.getByRole("button", { name: "Настроить" });
    expect(dot).toBeInTheDocument();
    expect(dot).toHaveAttribute("aria-hidden", "true");
    expect(dot.parentElement).toContainElement(button);
    expect(button).toHaveAccessibleDescription(LABEL);
  });

  it("colours the dot with the accent token, like the Service tab update dot", () => {
    renderCard({ actionIndicator: { label: LABEL } });
    expect(screen.getByTestId("service-card-action-dot").style.backgroundColor).toBe("var(--color-accent-interactive)");
  });

  it("positions the dot absolutely so the action does not move", () => {
    renderCard({ actionIndicator: { label: LABEL } });
    const dot = screen.getByTestId("service-card-action-dot");
    expect(dot.className).toContain("absolute");
    expect(dot.className).toContain("w-2");
    expect(dot.className).toContain("h-2");
  });

  it("keeps an existing aria-describedby of the action", () => {
    renderCard({
      action: (
        <button type="button" aria-describedby="own-hint">
          Настроить
        </button>
      ),
      actionIndicator: { label: LABEL },
    });
    expect(screen.getByRole("button", { name: "Настроить" }).getAttribute("aria-describedby")).toContain("own-hint");
  });

  it("renders no dot without actionIndicator", () => {
    renderCard();
    expect(screen.queryByTestId("service-card-action-dot")).toBeNull();
    expect(screen.getByRole("button", { name: "Настроить" })).toHaveAccessibleDescription("");
  });

  it("renders nothing for the dot when there is no action", () => {
    renderCard({ action: undefined, actionIndicator: { label: LABEL } });
    expect(screen.queryByTestId("service-card-action-dot")).toBeNull();
    expect(screen.queryByText(LABEL)).toBeNull();
  });
});
