import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { ServerUnavailablePlate } from "./ServerUnavailablePlate";
import { renderWithProviders as render } from "../../test/test-utils";

describe("ServerUnavailablePlate", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
  });

  it("renders the «Сервер недоступен» heading", () => {
    render(<ServerUnavailablePlate onRetry={vi.fn()} />);
    expect(
      screen.getByRole("heading", { name: "Сервер недоступен" }),
    ).toBeInTheDocument();
  });

  it("renders the explanatory body copy", () => {
    render(<ServerUnavailablePlate onRetry={vi.fn()} />);
    expect(
      screen.getByText(
        "Не удаётся связаться с сервером. Проверьте, что он включён и доступен по сети.",
      ),
    ).toBeInTheDocument();
  });

  it("invokes onRetry when the «Повторить» button is clicked", () => {
    const onRetry = vi.fn();
    render(<ServerUnavailablePlate onRetry={onRetry} />);
    fireEvent.click(screen.getByRole("button", { name: "Повторить" }));
    expect(onRetry).toHaveBeenCalledTimes(1);
  });

  it("a refused login says so and why, and does not call the server unavailable", () => {
    const why = i18n.t("sshErrors.passwordRejected");
    render(<ServerUnavailablePlate onRetry={vi.fn()} onDisconnect={vi.fn()} loginRefusal={why} />);
    expect(screen.getByRole("heading", { name: "Не удалось войти на сервер" })).toBeVisible();
    expect(screen.getByText(why)).toBeVisible();
    expect(screen.getByRole("button", { name: "Повторить" })).toBeVisible();
    expect(screen.queryByText(/он включён/)).toBeNull();
  });

  it("D-12: the host-key variant shows its heading, the explanation and the forget button", () => {
    render(
      <ServerUnavailablePlate
        onRetry={vi.fn()}
        onDisconnect={vi.fn()}
        hostKeyProblem="hostKeyChanged"
        host="vpn.example.com"
        port={22}
      />,
    );
    expect(screen.getByRole("heading", { name: "Ключ сервера изменился" })).toBeVisible();
    expect(screen.getByText(/перехват соединения/)).toBeVisible();
    expect(screen.getByRole("button", { name: "Забыть ключ сервера" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Повторить" })).toBeVisible();
    expect(screen.queryByRole("heading", { name: "Сервер недоступен" })).toBeNull();
  });

  it("a key nobody confirmed is named, with the window to confirm it in and nothing to forget", () => {
    render(
      <ServerUnavailablePlate onRetry={vi.fn()} hostKeyProblem="hostKeyNotAccepted" host="vpn.example.com" port={22} />,
    );
    expect(screen.getByRole("heading", { name: "Ключ сервера не подтверждён" })).toBeVisible();
    expect(screen.getByText(new RegExp(i18n.t("hostKey.title")))).toBeVisible();
    expect(screen.getByRole("button", { name: "Повторить" })).toBeVisible();
    expect(screen.queryByRole("button", { name: "Забыть ключ сервера" })).toBeNull();
    expect(screen.queryByRole("heading", { name: "Сервер недоступен" })).toBeNull();
  });

  it("a file of server keys that cannot be read is named, with the forget button as the way out", () => {
    render(
      <ServerUnavailablePlate onRetry={vi.fn()} hostKeyProblem="hostKeysUnreadable" host="vpn.example.com" port={22} />,
    );
    expect(screen.getByRole("heading", { name: "Не удалось прочитать ключи серверов" })).toBeVisible();
    expect(screen.getByRole("button", { name: "Забыть ключ сервера" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Повторить" })).toBeVisible();
    expect(screen.queryByRole("heading", { name: "Сервер недоступен" })).toBeNull();
  });

  it("D-12: the forget button stays disabled without a usable port, and is absent in the plain plate", () => {
    const { unmount } = render(
      <ServerUnavailablePlate onRetry={vi.fn()} hostKeyProblem="hostKeyChanged" host="vpn.example.com" port={null} />,
    );
    expect(screen.getByRole("button", { name: "Забыть ключ сервера" })).toBeDisabled();
    unmount();
    render(<ServerUnavailablePlate onRetry={vi.fn()} />);
    expect(screen.queryByRole("button", { name: "Забыть ключ сервера" })).toBeNull();
  });
});
