import { describe, it, expect, beforeEach } from "vitest";
import { screen, within } from "@testing-library/react";
import i18n from "../../shared/i18n";
import ru from "../../shared/i18n/locales/ru.json";
import en from "../../shared/i18n/locales/en.json";
import { renderWithProviders as render } from "../../test/test-utils";
import { HeldNotice } from "./HeldNotice";

describe("HeldNotice", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
  });

  it("shows the Russian Wi-Fi hint inside a polite status region, with no button", () => {
    render(<HeldNotice />);
    const region = screen.getByRole("status");
    expect(within(region).getByText("Сервер не отвечает. Чтобы открыть интернет без VPN, нажмите «Отключить»")).toBeVisible();
    expect(within(region).queryByRole("button")).not.toBeInTheDocument();
  });

  it("says it in English when the language is English", () => {
    i18n.changeLanguage("en");
    render(<HeldNotice />);
    expect(
      screen.getByText('The server is not answering. To open the internet without the VPN, press "Disconnect"')
    ).toBeVisible();
  });

  it("lets the text wrap: no truncation class and no detail toggle", () => {
    render(<HeldNotice />);
    const text = screen.getByText("Сервер не отвечает. Чтобы открыть интернет без VPN, нажмите «Отключить»");
    for (let el: HTMLElement | null = text; el && el !== document.body; el = el.parentElement) {
      expect(el.className.split(" ")).not.toContain("truncate");
    }
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });

  it("carries the approved status strings in both languages", () => {
    expect(ru.status.held_short).toBe("Нет связи");
    expect(ru.status.held_detail).toBe("Интернет закрыт");
    expect(en.status.held_short).toBe("No connection");
    expect(en.status.held_detail).toBe("Internet closed");
  });
});
