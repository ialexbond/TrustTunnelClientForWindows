import { beforeEach, describe, it, expect, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { TitleBar } from "./TitleBar";

// TitleBar: displays app name + PRO badge + WindowControls slot
// Uses CSS tokens only (no hardcoded colors)

describe("TitleBar", () => {
  it("renders TrustTunnel brand name", () => {
    render(<TitleBar />);
    // Wordmark рендерится двумя span'ами («Trust» primary + «Tunnel» accent),
    // поэтому ищем по агрегированному textContent, а не single-text-node.
    expect(
      screen.getByText((_, element) => element?.textContent === "TrustTunnel"),
    ).toBeInTheDocument();
  });

  it("renders PRO badge", () => {
    render(<TitleBar />);
    expect(screen.getByText("PRO")).toBeInTheDocument();
  });

  // Бейдж окрашен токеном «текст на тинте». Интерактивным акцентом он мерился
  // 4.14:1 в светлой теме при пороге 4.5:1 (12px bold — не «крупный текст» по
  // WCAG), с --color-accent-on-tint стало 5.76:1. Тот же дефект и та же правка,
  // что на бейдже «О программе» (AboutHero).
  it("PRO badge использует токен текста на тинте, а не интерактивный акцент", () => {
    render(<TitleBar />);
    const badge = screen.getByText("PRO");
    expect(badge.getAttribute("style")).toContain("var(--color-accent-on-tint)");
    expect(badge.getAttribute("style")).not.toContain("var(--color-accent-interactive)");
    // Заливка остаётся тинтом: чинили текст, а не фон.
    expect(badge.getAttribute("style")).toContain("var(--color-accent-tint-10)");
  });

  it("вордмарк сохраняет интерактивный акцент — правка бейджа его не задела", () => {
    render(<TitleBar />);
    // «Tunnel» лежит на обычной подложке, а не на тинте: его контраст не был проблемой.
    expect(screen.getByText("Tunnel").getAttribute("style")).toContain(
      "var(--color-accent-interactive)",
    );
  });

  it("renders children (WindowControls slot)", () => {
    render(
      <TitleBar>
        <button data-testid="wc">controls</button>
      </TitleBar>,
    );
    expect(screen.getByTestId("wc")).toBeInTheDocument();
  });

  describe("moving the window", () => {
    beforeEach(() => {
      vi.mocked(invoke).mockReset();
      vi.mocked(invoke).mockResolvedValue(null);
    });

    it("a press on the bar, on the name or on the badge hands the window over to Windows", () => {
      const { container } = render(<TitleBar />);
      for (const place of [
        container.firstChild as HTMLElement,
        screen.getByText("Tunnel"),
        screen.getByText("PRO"),
      ]) {
        vi.mocked(invoke).mockClear();
        // `fireEvent` answers false when the press was taken: the field in use keeps the focus.
        expect(fireEvent.mouseDown(place, { button: 0 })).toBe(false);
        expect(vi.mocked(invoke).mock.calls).toEqual([["drag_window"]]);
      }
    });

    it("the window buttons and the other mouse buttons move nothing", () => {
      const { container } = render(
        <TitleBar>
          <button>
            <svg data-testid="icon" />
          </button>
        </TitleBar>,
      );
      expect(fireEvent.mouseDown(screen.getByTestId("icon"), { button: 0 })).toBe(true);
      fireEvent.mouseDown(container.firstChild as HTMLElement, { button: 2 });
      expect(invoke).not.toHaveBeenCalled();
    });

    // Tauri would take the same press as well, and its own way sticks after a short tap.
    it("leaves the press to our own command alone", () => {
      const { container } = render(<TitleBar />);
      expect(container.querySelector("[data-tauri-drag-region]")).toBeNull();
      expect((container.firstChild as HTMLElement).hasAttribute("data-tauri-drag-region")).toBe(false);
    });
  });

  it("has transparent background (seamless design — inherits from body)", () => {
    const { container } = render(<TitleBar />);
    const root = container.firstChild as HTMLElement;
    const bg = root.style.backgroundColor;
    // Seamless design: no explicit background — inherits bg-primary from body
    expect(bg).toBe("");
  });

  it("has height matching titlebar spec (32px)", () => {
    const { container } = render(<TitleBar />);
    const root = container.firstChild as HTMLElement;
    expect(root.style.height).toBe("32px");
  });
});
