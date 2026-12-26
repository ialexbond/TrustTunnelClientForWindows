import { fireEvent, screen, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../../shared/i18n";
import { renderWithProviders as render } from "../../test/test-utils";
import { RelayModal } from "./RelayModal";
import { RelaySection } from "./RelaySection";
import type { RelayState, RelayStatus } from "./useRelayState";

const logSpy = vi.fn();
vi.mock("../../shared/hooks/useActivityLog", () => ({ useActivityLog: () => ({ log: logSpy }) }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn().mockResolvedValue("D:\\keys\\relay_key") }));

function mkState(kind: RelayStatus["state"] | null, rest: Partial<RelayState> = {}): RelayState {
  const known = kind !== null && kind !== "off" && kind !== "unavailable";
  return {
    status: kind && {
      state: kind,
      domain: known ? "relay.example.org" : null,
      address: known ? "203.0.113.20" : null,
      port: known ? 443 : null,
    },
    saved: known ? { host: "203.0.113.20", port: 22, user: "root", keyPath: null } : null,
    users: ["anna"],
    loading: false,
    operation: null,
    busy: false,
    steps: [],
    cancellable: false,
    cancelling: false,
    cancel: vi.fn(),
    adding: false,
    failure: null,
    clearFailure: vi.fn(),
    refresh: vi.fn(),
    setup: vi.fn(),
    repair: vi.fn(),
    remove: vi.fn(),
    addConnection: vi.fn(),
    ...rest,
  };
}

const show = (state: RelayState) => render(<RelayModal isOpen onClose={vi.fn()} state={state} />);
const type = (label: string, value: string) => fireEvent.change(screen.getByLabelText(label), { target: { value } });
const footer = (name: string) => screen.queryByRole("button", { name });

function fillAccess() {
  type("Адрес релея", "203.0.113.20");
  type("Пароль", "relay-secret");
}

beforeEach(() => {
  vi.clearAllMocks();
  void i18n.changeLanguage("ru");
});

describe("RelayModal", () => {
  it("sets a relay up only when everything it needs is typed", () => {
    const state = mkState("off");
    show(state);
    const setup = screen.getByTestId("relay-setup-button");
    expect(setup).toBeDisabled();
    fillAccess();
    expect(setup).toBeDisabled();
    type("Домен релея", " relay.example.org ");
    expect(setup).toBeEnabled();
    fireEvent.click(setup);
    expect(state.setup).toHaveBeenCalledWith(
      { host: "203.0.113.20", port: 22, user: "root", password: "relay-secret", keyPath: null, keyData: null },
      "relay.example.org",
      443,
    );
    expect(logSpy).not.toHaveBeenCalled();
  });

  it("takes a key file instead of a password", async () => {
    const state = mkState("off");
    show(state);
    fillAccess();
    type("Домен релея", "relay.example.org");
    fireEvent.click(screen.getByRole("button", { name: "SSH-ключ" }));
    expect(screen.getByTestId("relay-setup-button")).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "Обзор" }));
    expect(await screen.findByDisplayValue("relay_key")).toBeVisible();
    fireEvent.click(screen.getByTestId("relay-setup-button"));
    expect(state.setup).toHaveBeenCalledWith(
      expect.objectContaining({ password: "", keyPath: "D:\\keys\\relay_key" }),
      "relay.example.org",
      443,
    );

    fireEvent.paste(screen.getByLabelText("Приватный ключ"), { clipboardData: { getData: () => "pasted key" } });
    fireEvent.click(screen.getByTestId("relay-setup-button"));
    expect(state.setup).toHaveBeenLastCalledWith(
      expect.objectContaining({ password: "", keyPath: null, keyData: "pasted key" }),
      "relay.example.org",
      443,
    );
  });

  it("keeps what was typed after a failure and shows its reason", () => {
    const { rerender } = show(mkState("off"));
    fillAccess();
    rerender(
      <RelayModal
        isOpen
        onClose={vi.fn()}
        state={mkState("off", { failure: { operation: "setup", message: "Домен занят", needsAccess: false } })}
      />,
    );
    expect(screen.getByTestId("relay-message")).toHaveTextContent("Домен занят");
    expect(screen.getByLabelText("Адрес релея")).toHaveValue("203.0.113.20");
  });

  it("while a setup runs shows the steps and stays open; the cancel follows the state", () => {
    const onClose = vi.fn();
    const running = mkState("off", {
      busy: true,
      operation: "setup",
      cancellable: true,
      steps: [{ key: "check", label: "Проверяем оба сервера", status: "running" }],
    });
    const { rerender } = render(<RelayModal isOpen onClose={onClose} state={running} />);
    expect(screen.getByText("Проверяем оба сервера")).toBeVisible();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("relay-cancel-button"));
    expect(running.cancel).toHaveBeenCalled();
    rerender(<RelayModal isOpen onClose={onClose} state={{ ...running, cancellable: false }} />);
    expect(screen.getByTestId("relay-cancel-button")).toBeDisabled();
  });

  it("a working relay offers the connection on this computer, a check and the removal", () => {
    const state = mkState("on");
    show(state);
    expect(screen.getByText("relay.example.org")).toBeVisible();
    expect(screen.getByText("Адрес 203.0.113.20, порт 443")).toBeVisible();
    fireEvent.click(screen.getByTestId("relay-add-connection"));
    expect(state.addConnection).toHaveBeenCalledWith("anna");
    fireEvent.click(screen.getByTestId("relay-check-button"));
    expect(state.refresh).toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("relay-remove-button"));
    expect(state.remove).toHaveBeenCalledWith(null);
    expect(footer("Исправить")).toBeNull();
  });

  it("asks whose connection to add when there are several users", () => {
    const state = mkState("on", { users: ["anna", "boris"] });
    show(state);
    fireEvent.click(screen.getByRole("combobox", { name: "Пользователь" }));
    fireEvent.click(screen.getByRole("option", { name: "boris" }));
    fireEvent.click(screen.getByTestId("relay-add-connection"));
    expect(state.addConnection).toHaveBeenCalledWith("boris");
  });

  it.each([
    ["relay_silent", "Релей не отвечает"],
    ["main_silent", "главный сервер через него не отвечает"],
    ["bad_certificate", "Сертификат релея"],
    ["foreign_certificate", "чужим сертификатом"],
    ["no_tunnel", "VPN через него не подключается"],
  ] as const)("%s says which side is silent and offers the repair", (kind, text) => {
    const state = mkState(kind);
    show(state);
    expect(screen.getByTestId("relay-message")).toHaveTextContent(text);
    fireEvent.click(screen.getByTestId("relay-repair-button"));
    expect(state.repair).toHaveBeenCalledWith(null);
  });

  it("without a saved access asks for it before it changes anything", () => {
    const state = mkState("relay_silent", { saved: null });
    show(state);
    fireEvent.click(screen.getByTestId("relay-repair-button"));
    expect(state.repair).not.toHaveBeenCalled();
    expect(screen.getByTestId("relay-repair-button")).toBeDisabled();
    expect(screen.queryByTestId("relay-message")).toBeNull();
    fillAccess();
    fireEvent.click(screen.getByTestId("relay-repair-button"));
    expect(state.repair).toHaveBeenCalledWith(expect.objectContaining({ host: "203.0.113.20" }));
  });

  it("a repair that went well leaves the fields of the access behind", () => {
    const { rerender } = show(mkState("relay_silent", { saved: null }));
    fireEvent.click(screen.getByTestId("relay-repair-button"));
    expect(screen.getByLabelText("Адрес релея")).toBeVisible();
    rerender(<RelayModal isOpen onClose={vi.fn()} state={mkState("relay_silent", { busy: true, operation: "repair" })} />);
    rerender(<RelayModal isOpen onClose={vi.fn()} state={mkState("on")} />);
    expect(screen.queryByLabelText("Адрес релея")).toBeNull();
    expect(screen.getByText("relay.example.org")).toBeVisible();
  });

  it("a relay whose server is gone can be removed from the main server alone", () => {
    const state = mkState("relay_silent", {
      failure: { operation: "remove", message: "Релей: нет ответа", needsAccess: true },
    });
    show(state);
    expect(screen.getByLabelText("Адрес релея")).toBeVisible();
    fireEvent.click(screen.getByTestId("relay-remove-main-button"));
    expect(state.remove).toHaveBeenCalledWith(null, true);
    fireEvent.click(screen.getByRole("button", { name: "Назад" }));
    expect(state.clearFailure).toHaveBeenCalled();
  });

  it("an interrupted setup is finished or removed", () => {
    show(mkState("unfinished"));
    expect(footer("Закончить настройку")).toBeVisible();
    expect(footer("Убрать релей")).toBeVisible();
    expect(screen.queryByTestId("relay-add-connection")).toBeNull();
  });

  it("starts nothing on a state it could not read", () => {
    const state = mkState(null);
    show(state);
    expect(footer("Убрать релей")).toBeNull();
    expect(screen.queryByTestId("relay-setup-button")).toBeNull();
    fireEvent.click(screen.getByTestId("relay-check-button"));
    expect(state.refresh).toHaveBeenCalled();
  });
});

describe("RelaySection", () => {
  it("shows the state in one line and opens the window", () => {
    render(<RelaySection state={mkState("on")} />);
    const card = screen.getByTestId("relay-section-card");
    expect(within(card).getByText("Работает: relay.example.org")).toBeVisible();
    fireEvent.click(within(card).getByRole("button", { name: "Настроить" }));
    expect(screen.getByRole("heading", { level: 2, name: "Релей" })).toBeVisible();
  });

  it("names a running change", () => {
    render(<RelaySection state={mkState("on", { busy: true, operation: "remove" })} />);
    expect(screen.getByText("Убираем релей")).toBeVisible();
  });
});
