import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import i18n from "../../shared/i18n";
import { WelcomeTour } from "./WelcomeTour";

const HEADINGS = [
  "Без VPN сайты открываются так",
  "А так с TrustTunnel",
  "Вы решаете, что идёт через VPN",
  "Теперь нужен сервер",
];
const button = (name: string) => screen.getByRole("button", { name });
const heading = () => screen.getByRole("heading", { level: 1 });
const press = (key: string, init = {}) => fireEvent.keyDown(document.activeElement ?? document.body, { key, ...init });

function open(props: Partial<React.ComponentProps<typeof WelcomeTour>> = {}) {
  const onComplete = vi.fn();
  const onNavigate = vi.fn();
  render(<WelcomeTour onComplete={onComplete} onNavigate={onNavigate} {...props} />);
  return { onComplete, onNavigate, user: userEvent.setup() };
}

describe("WelcomeTour", () => {
  beforeEach(async () => {
    localStorage.clear();
    await i18n.changeLanguage("ru");
  });
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("is a window with the heading of the step as its name", async () => {
    const { user } = open();
    const dialog = screen.getByRole("dialog", { name: HEADINGS[0] });
    expect(dialog).toHaveAttribute("aria-modal", "true");
    expect(dialog).toHaveAccessibleDescription(/провайдера/);
    expect(dialog).toHaveFocus();
    await user.click(button("Далее"));
    expect(screen.getByRole("dialog", { name: HEADINGS[1] })).toBe(dialog);
  });

  it("goes forward and back, one picture for the first three steps", async () => {
    const { user, onComplete, onNavigate } = open();
    const picture = screen.getByTestId("welcome-scene");
    for (const step of [0, 1, 2]) {
      expect(heading()).toHaveTextContent(HEADINGS[step]);
      expect(picture).toHaveAttribute("data-step", String(step));
      expect(picture).toBeVisible();
      expect(screen.getByRole("img", { name: `Шаг ${step + 1} из 4` })).toBeVisible();
      await user.click(button("Далее"));
    }
    expect(heading()).toHaveTextContent(HEADINGS[3]);
    expect(picture).not.toBeVisible();
    expect(screen.getByTestId("welcome-choice")).toBeVisible();
    expect(screen.queryByRole("button", { name: "Далее" })).not.toBeInTheDocument();

    await user.click(button("Назад"));
    expect(heading()).toHaveTextContent(HEADINGS[2]);
    expect(picture).toBeVisible();
    expect(onNavigate).toHaveBeenCalledTimes(4);
    expect(onComplete).not.toHaveBeenCalled();
  });

  it("says in words what each picture shows", async () => {
    const { user } = open();
    const says = (text: RegExp) => expect(screen.getByRole("img", { name: text })).toBeVisible();
    says(/Провайдер видит название каждого сайта/);
    await user.click(button("Далее"));
    says(/Провайдер видит обычный сайт/);
    await user.click(button("Далее"));
    says(/Банк и Госуслуги идут напрямую/);
  });

  it("the first run leads everybody to the choice: «Пропустить» and Escape do not end the tour", async () => {
    const { user, onComplete } = open();
    await user.click(button("Пропустить"));
    expect(heading()).toHaveTextContent(HEADINGS[3]);
    expect(screen.getByTestId("welcome-choice")).toHaveFocus();
    expect(screen.queryByRole("button", { name: "Пропустить" })).not.toBeInTheDocument();

    press("Escape");
    press("Escape");
    expect(heading()).toHaveTextContent(HEADINGS[3]);
    expect(onComplete).not.toHaveBeenCalled();
  });

  it.each([
    ["Добавить конфиг", "import"],
    ["Открыть панель управления", "control"],
    ["Осмотреться", "look"],
  ])("«%s» ends the tour with «%s»", async (name, intent) => {
    const { user, onComplete } = open();
    await user.click(button("Пропустить"));
    await user.click(button(name));
    expect(onComplete).toHaveBeenCalledExactlyOnceWith(intent);
  });

  it("opened again it closes at any step and asks for nothing", async () => {
    const { user, onComplete } = open({ replay: true });
    expect(screen.queryByRole("button", { name: "Пропустить" })).not.toBeInTheDocument();
    await user.click(button("Закрыть"));
    press("Escape");
    expect(onComplete.mock.calls).toEqual([["close"], ["close"]]);

    for (let i = 0; i < 3; i++) await user.click(button("Далее"));
    expect(screen.queryByRole("button", { name: "Осмотреться" })).not.toBeInTheDocument();
    // One cross in the corner at every step, no second button for the same thing.
    await user.click(button("Закрыть"));
    expect(onComplete).toHaveBeenCalledTimes(3);
  });

  it("the arrows turn the steps, but not with Ctrl, Alt or Windows and not past the ends", () => {
    open();
    press("ArrowLeft");
    expect(heading()).toHaveTextContent(HEADINGS[0]);
    press("ArrowRight", { ctrlKey: true });
    press("ArrowRight", { altKey: true });
    press("ArrowRight", { metaKey: true });
    expect(heading()).toHaveTextContent(HEADINGS[0]);
    press("Enter");
    expect(heading()).toHaveTextContent(HEADINGS[1]);
    for (let i = 0; i < 5; i++) press("ArrowRight");
    expect(heading()).toHaveTextContent(HEADINGS[3]);
    press("ArrowLeft");
    expect(heading()).toHaveTextContent(HEADINGS[2]);
  });

  it("the words of a step come in softly, but not again when an arrow leads nowhere", () => {
    open();
    const words = () => screen.getByRole("banner");
    press("ArrowLeft");
    expect(words().style.animation).toBe("");
    press("ArrowRight");
    expect(words().style.animation).toContain("fadeIn");
  });

  it("leaves the keyboard to a field outside the tour and to a window over it", () => {
    open();
    const field = document.body.appendChild(document.createElement("input"));
    fireEvent.keyDown(field, { key: "ArrowRight" });
    expect(heading()).toHaveTextContent(HEADINGS[0]);
    field.remove();

    const over = document.body.appendChild(document.createElement("div"));
    over.setAttribute("data-modal-open", "");
    press("ArrowRight");
    press("Escape");
    expect(heading()).toHaveTextContent(HEADINGS[0]);
    over.remove();
    press("ArrowRight");
    expect(heading()).toHaveTextContent(HEADINGS[1]);
  });

  it("takes no keys while the log lies over it", () => {
    const { onComplete } = open({ covered: true, replay: true });
    press("ArrowRight");
    press("Enter");
    press("Escape");
    expect(heading()).toHaveTextContent(HEADINGS[0]);
    expect(onComplete).not.toHaveBeenCalled();
  });

  it("tells a screen reader the whole step, not only its heading", async () => {
    const { user } = open();
    const spoken = document.querySelector("[aria-live=polite]");
    await user.click(button("Пропустить"));
    expect(spoken).toHaveTextContent(/^Шаг 4 из 4\. Теперь нужен сервер\..*Что у вас уже есть\?$/);
  });

  it("the focus never stays on something that has gone", async () => {
    const { user } = open();
    await user.click(button("Далее"));
    expect(button("Далее")).toHaveFocus();
    await user.click(button("Назад"));
    expect(button("Далее")).toHaveFocus();

    await user.click(button("Пропустить"));
    button("Осмотреться").focus();
    press("ArrowLeft");
    expect(screen.getByRole("dialog")).toHaveFocus();
  });

  it("the layer that is not shown takes no part, and a config may be dropped on the tour", async () => {
    const { user } = open();
    const layerOf = (id: string) => screen.getByTestId(id).parentElement;
    expect(layerOf("welcome-choice")).toHaveAttribute("inert");
    expect(layerOf("welcome-scene")).not.toHaveAttribute("inert");
    await user.click(button("Пропустить"));
    expect(layerOf("welcome-choice")).not.toHaveAttribute("inert");
    expect(layerOf("welcome-scene")).toHaveAttribute("inert");

    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveAttribute("data-modal-open");
    expect(dialog).toHaveAttribute("data-accepts-file-drop");
  });

  it("draws the lines further apart in a high window and follows its height", () => {
    let changed = () => {};
    let high = false;
    vi.stubGlobal("matchMedia", (query: string) => ({
      get matches() {
        return query.includes("min-height") && high;
      },
      addEventListener: (_: string, fn: () => void) => {
        changed = fn;
      },
      removeEventListener: () => {},
    }));
    open();
    const picture = screen.getByTestId("welcome-scene");
    const low = picture.getAttribute("viewBox");
    high = true;
    act(() => changed());
    expect(picture.getAttribute("viewBox")).not.toBe(low);
  });

  it("the names of the sites are the names of the sets on «Маршрутизация»", () => {
    open();
    const picture = within(screen.getByTestId("welcome-scene"));
    for (const key of ["tile_youtube", "tile_discord", "tile_social"]) {
      expect(picture.getByText(i18n.t(`routing.presets.${key}`))).toBeInTheDocument();
    }
  });
});
