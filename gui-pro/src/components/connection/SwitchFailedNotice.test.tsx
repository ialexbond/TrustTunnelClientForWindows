import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import i18n from "../../shared/i18n";
import { renderWithProviders } from "../../test/test-utils";
import { SwitchFailedNotice, type RevertNotice } from "./SwitchFailedNotice";

const NOTICE: RevertNotice = {
  failedName: "Нидерланды",
  failedPath: "C:/app/nl.toml",
  name: "Германия",
  reason: "core-server-silent-http2",
};
const notice = () => screen.getByTestId("switch-failed-notice");
const enable = () => screen.queryByRole("button", { name: i18n.t("connection.enable_http3") });

describe("SwitchFailedNotice", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("ru");
  });

  it("says which server did not connect, why, and that the previous one is back", () => {
    renderWithProviders(<SwitchFailedNotice notice={NOTICE} />);
    expect(notice()).toHaveAttribute("role", "status");
    expect(screen.getByText("Не удалось переключиться на «Нидерланды»")).toBeVisible();
    expect(notice()).toHaveTextContent(i18n.t("errors.core_server_silent_http2"));
    expect(notice()).toHaveTextContent("Соединение с «Германия» восстановлено.");
    // No handler, no button: a dead one would be worse than none.
    expect(enable()).toBeNull();
    // The path is for the button only (D-29).
    expect(notice()).not.toHaveTextContent("nl.toml");
  });

  it("does without the name of a server that has left the list", () => {
    renderWithProviders(<SwitchFailedNotice notice={{ ...NOTICE, failedName: null }} />);
    expect(screen.getByText("Переключение не удалось")).toBeVisible();
    expect(notice()).not.toHaveTextContent("null");
  });

  // An unknown text can be English or name a file, so only the facts the app knows are left.
  it.each([["Failed to open D:\\vpn\\nl.toml"], [null]])("leaves out a reason without a sentence: %s", (reason) => {
    renderWithProviders(<SwitchFailedNotice notice={{ ...NOTICE, reason }} onTryHttp3={vi.fn()} />);
    expect(notice()).toHaveTextContent(
      /^Не удалось переключиться на «Нидерланды»Соединение с «Германия» восстановлено\.$/,
    );
    expect(enable()).toBeNull();
  });

  it.each([
    ["core-server-silent-http2", true],
    ["core-server-unreachable-http2", true],
    ["core-server-unreachable", false],
    ["core-auth-failed", false],
    ["connect-timeout", false],
  ])("for %s the button is offered: %s", (reason, offered) => {
    renderWithProviders(<SwitchFailedNotice notice={{ ...NOTICE, reason }} onTryHttp3={vi.fn()} />);
    expect(enable() !== null).toBe(offered);
  });

  it("hands over the profile of the server that did not connect", async () => {
    const onTryHttp3 = vi.fn();
    const { rerender } = renderWithProviders(<SwitchFailedNotice notice={NOTICE} onTryHttp3={onTryHttp3} disabled />);
    expect(enable()).toBeDisabled();
    rerender(<SwitchFailedNotice notice={NOTICE} onTryHttp3={onTryHttp3} />);
    await userEvent.click(enable()!);
    expect(onTryHttp3.mock.calls).toEqual([["C:/app/nl.toml"]]);
  });

  it("closes with its cross and speaks English", async () => {
    await i18n.changeLanguage("en");
    const onDismiss = vi.fn();
    renderWithProviders(<SwitchFailedNotice notice={NOTICE} onDismiss={onDismiss} />);
    expect(notice()).not.toHaveTextContent(/[а-яё]{3,}\s+[а-яё]{3,}/i);
    await userEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });
});
