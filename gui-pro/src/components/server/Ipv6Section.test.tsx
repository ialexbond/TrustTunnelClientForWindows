import { describe, it, expect, beforeEach, vi } from "vitest";
import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import i18n from "../../shared/i18n";
import { renderWithProviders as render } from "../../test/test-utils";
import { Ipv6Section } from "./Ipv6Section";
import type { Ipv6CardState, Ipv6State } from "./useIpv6State";

function stateOf(state: Ipv6CardState, requestEnable = vi.fn(async () => {})): Ipv6State {
  return { state, requestEnable };
}

describe("Ipv6Section (S7)", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("ru");
  });

  it("hidden renders nothing at all", () => {
    const { container } = render(<Ipv6Section state={stateOf("hidden")} />);
    expect(container).toBeEmptyDOMElement();
    expect(screen.queryByTestId("ipv6-card")).toBeNull();
  });

  it("offer shows the title, the IPv4-only line and a visible Turn-on button", () => {
    render(<Ipv6Section state={stateOf("offer")} />);
    expect(screen.getByText("Доступ по IPv6")).toBeVisible();
    expect(screen.getByText("Сейчас только IPv4")).toBeVisible();
    expect(screen.getByRole("button", { name: "Включить" })).toBeVisible();
    expect(screen.getByTestId("ipv6-card")).not.toHaveAttribute("aria-busy");
  });

  it("on shows both protocols and no action", () => {
    render(<Ipv6Section state={stateOf("on")} />);
    expect(screen.getByText("IPv4 и IPv6")).toBeVisible();
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("applying: the button is loading, the card is busy, the line says what happens", () => {
    render(<Ipv6Section state={stateOf("applying")} />);
    expect(screen.getByText("Включаем IPv6…")).toBeVisible();
    expect(screen.getByTestId("ipv6-card")).toHaveAttribute("aria-busy", "true");
    const button = screen.getByRole("button", { name: /Включить/ });
    expect(button).toHaveAttribute("aria-busy", "true");
    expect(button).toBeDisabled();
  });

  it("the button keeps one fixed width in offer and applying, so enabling does not move the header (V1)", () => {
    // jsdom has no layout: pin the class that reserves room for the label plus the 16 px
    // spinner (92 px idle, 114 px loading before the fix; 7.5rem = 120 px fits both).
    const { rerender } = render(<Ipv6Section state={stateOf("offer")} />);
    const idle = screen.getByRole("button", { name: "Включить" });
    expect(idle).toHaveClass("min-w-[7.5rem]", "justify-center");
    rerender(<Ipv6Section state={stateOf("applying")} />);
    const busy = screen.getByRole("button", { name: /Включить/ });
    expect(busy).toHaveClass("min-w-[7.5rem]", "justify-center");
  });

  it("pressing Turn on in offer asks the hook once", async () => {
    const requestEnable = vi.fn(async () => {});
    render(<Ipv6Section state={stateOf("offer", requestEnable)} />);
    await userEvent.click(screen.getByRole("button", { name: "Включить" }));
    expect(requestEnable).toHaveBeenCalledTimes(1);
  });

  it("English strings exist for every state", async () => {
    await i18n.changeLanguage("en");
    const { rerender } = render(<Ipv6Section state={stateOf("offer")} />);
    expect(screen.getByText("IPv6 access")).toBeVisible();
    expect(screen.getByText("IPv4 only for now")).toBeVisible();
    expect(screen.getByRole("button", { name: "Turn on" })).toBeVisible();
    rerender(<Ipv6Section state={stateOf("applying")} />);
    expect(screen.getByText("Turning on IPv6…")).toBeVisible();
    rerender(<Ipv6Section state={stateOf("on")} />);
    expect(screen.getByText("IPv4 and IPv6")).toBeVisible();
  });
});
