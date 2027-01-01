import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi, type Mock } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import i18n from "../../shared/i18n";
import { useRelayState, type RelayAccess, type RelayStatus } from "./useRelayState";

const logSpy = vi.fn();
vi.mock("../../shared/hooks/useActivityLog", () => ({ useActivityLog: () => ({ log: logSpy }) }));
const confirm = vi.fn();
vi.mock("../../shared/ui/useConfirm", () => ({ useConfirm: () => confirm }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

const mockInvoke = vi.mocked(invoke) as unknown as Mock;
const mockListen = vi.mocked(listen) as unknown as Mock;

const MAIN = { host: "198.51.100.10", port: 22, user: "admin", password: "main-secret" };
const RELAY: RelayAccess = {
  host: "203.0.113.20",
  port: 2222,
  user: "relayadmin",
  password: "relay-secret",
  keyPath: null,
  keyData: null,
};
const SAVED = { host: RELAY.host, port: RELAY.port, user: RELAY.user, keyPath: null };
const DOMAIN = "relay.example.org";
const OFF: RelayStatus = { state: "off", domain: null, address: null, port: null };
const ON: RelayStatus = { state: "on", domain: DOMAIN, address: "203.0.113.20", port: 443 };
const EXCLUDED = "tt_auto_switch_excluded_ids";

const pushSnack = vi.fn();
const readServer = vi.fn(async () => {});
let emit: (step: string, status: string) => void = () => {};
/** What each command answers; a function may throw. */
let answers: Record<string, unknown>;

beforeEach(() => {
  vi.clearAllMocks();
  localStorage.clear();
  void i18n.changeLanguage("ru");
  confirm.mockResolvedValue(true);
  answers = { relay_get_status: OFF, relay_saved_access: null, list_configs: [] };
  mockInvoke.mockImplementation(async (command: string, args: unknown) => {
    const answer = answers[command];
    return typeof answer === "function" ? answer(args) : answer;
  });
  mockListen.mockImplementation(async (_event: string, callback: (e: { payload: unknown }) => void) => {
    emit = (step, status) => callback({ payload: { step, status } });
    return () => {};
  });
});

const argsOf = (command: string) => mockInvoke.mock.calls.filter(([name]) => name === command).map(([, args]) => args);
const refuse = (code: string) => () => {
  throw code;
};

async function mountView(users = ["anna"]) {
  const view = renderHook(() => useRelayState(MAIN, users, pushSnack, true, readServer));
  await waitFor(() => expect(view.result.current.loading).toBe(false));
  return view;
}

async function mount(users = ["anna"]) {
  return (await mountView(users)).result;
}

describe("useRelayState", () => {
  it("reads the state with a look through the relay, and the saved access without its password", async () => {
    answers.relay_get_status = ON;
    answers.relay_saved_access = SAVED;
    const result = await mount();
    expect(argsOf("relay_get_status")[0]).toMatchObject({ host: MAIN.host, look: true });
    expect(result.current.status).toEqual(ON);
    expect(result.current.saved).toEqual(SAVED);
  });

  it("a check by hand always says its answer, the first read says nothing", async () => {
    answers.relay_get_status = ON;
    const result = await mount();
    expect(pushSnack).not.toHaveBeenCalled();
    await act(() => result.current.refresh());
    expect(pushSnack).toHaveBeenLastCalledWith("Релей работает.");

    answers.relay_get_status = { ...ON, state: "relay_silent" };
    await act(() => result.current.refresh());
    expect(pushSnack).toHaveBeenLastCalledWith("Релей не отвечает", "error");

    answers.relay_get_status = refuse("SSH_TIMEOUT");
    await act(() => result.current.refresh());
    expect(pushSnack).toHaveBeenLastCalledWith("Не удалось проверить состояние", "error");
    expect(pushSnack).toHaveBeenCalledTimes(3);
  });

  it("a relay that is not there any more is an answer and no error", async () => {
    answers.relay_get_status = ON;
    const result = await mount();
    answers.relay_get_status = OFF;
    await act(() => result.current.refresh());
    expect(pushSnack).toHaveBeenLastCalledWith("Выключен. Подключения идут прямо на сервер.");
    answers.relay_get_status = { ...OFF, state: "unavailable" };
    await act(() => result.current.refresh());
    expect(pushSnack).toHaveBeenLastCalledWith("На сервере нет настроек VPN");
  });

  it("a check that ends after the user has left the server says nothing", async () => {
    answers.relay_get_status = ON;
    const view = await mountView();
    let answer: (status: RelayStatus) => void = () => {};
    answers.relay_get_status = () => new Promise<RelayStatus>((resolve) => (answer = resolve));
    const check = view.result.current.refresh();
    view.unmount();
    answer({ ...ON, state: "relay_silent" });
    await check;
    expect(pushSnack).not.toHaveBeenCalled();
  });

  it("sets the relay up, shows each step and can be stopped until the certificate is asked for", async () => {
    let finish: (status: RelayStatus) => void = () => {};
    answers.relay_enable = () => new Promise<RelayStatus>((resolve) => (finish = resolve));
    const result = await mount();
    let run: Promise<void> = Promise.resolve();
    act(() => {
      run = result.current.setup(RELAY, DOMAIN, 443);
    });
    await waitFor(() => expect(argsOf("relay_enable")).toHaveLength(1));
    expect(argsOf("relay_enable")[0]).toMatchObject({ relay: RELAY, domain: DOMAIN, relayPort: 443 });
    // Before the first report the first step is the running one.
    expect(result.current.steps.map((step) => step.status)).toEqual([
      "running",
      "pending",
      "pending",
      "pending",
      "pending",
    ]);
    act(() => {
      emit("check", "done");
      emit("install", "running");
    });
    expect(result.current.steps.map((step) => step.status).slice(0, 2)).toEqual(["done", "running"]);
    expect(result.current.cancellable).toBe(true);
    act(() => emit("certificate", "running"));
    expect(result.current.cancellable).toBe(false);

    answers.relay_saved_access = SAVED;
    await act(async () => {
      finish(ON);
      await run;
    });
    expect(result.current.busy).toBe(false);
    expect(result.current.status).toEqual(ON);
    expect(result.current.saved).toEqual(SAVED);
    expect(pushSnack).toHaveBeenCalledWith("Релей работает.");
  });

  it("a cancelled setup is no failure", async () => {
    answers.relay_enable = refuse("RELAY_CANCELLED|restored");
    const result = await mount();
    await act(() => result.current.setup(RELAY, DOMAIN, 443));
    expect(result.current.failure).toBeNull();
    expect(pushSnack).toHaveBeenCalledWith("Настройка отменена. Оба сервера как были.");
  });

  it("names the reason, says that both servers are as before and never shows a code", async () => {
    const result = await mount();
    const cases: Array<[string, string]> = [
      ["RELAY_PORT_BUSY|443|nginx", "Порт 443 на релее занят (nginx). Освободите его и повторите."],
      ["RELAY_PORT_BUSY|80|", "Порт 80 на релее занят (другая программа). Освободите его и повторите."],
      ["RELAY_CERT_FAILED|dns|restored", "Let's Encrypt не видит адрес домена. Проверьте запись A и повторите позже. Оба сервера возвращены как были."],
      ["RELAY_VERIFY_FAILED|something_new", "VPN через релей не прошёл проверку."],
      ["RELAY_VERIFY_FAILED|foreign", "Релей отвечает чужим сертификатом: через него могут читать логины. Возьмите другой сервер."],
      ["RELAY_NOT_IN_THE_LIST", "Не удалось настроить релей"],
    ];
    for (const [code, text] of cases) {
      answers.relay_enable = refuse(code);
      await act(() => result.current.setup(RELAY, DOMAIN, 443));
      expect(result.current.failure?.message).toBe(text);
      expect(result.current.failure?.needsAccess).toBe(false);
    }
  });

  it("a change that failed reads the main server again, because its VPN may be stopped now", async () => {
    const result = await mount();
    answers.relay_enable = ON;
    await act(() => result.current.setup(RELAY, DOMAIN, 443));
    expect(readServer).not.toHaveBeenCalled();
    answers.relay_enable = refuse("RELAY_MAIN_DOWN");
    await act(() => result.current.setup(RELAY, DOMAIN, 443));
    expect(result.current.failure?.message).toMatch(/Запустите протокол/);
    expect(readServer).toHaveBeenCalledExactlyOnceWith(true);
  });

  it("a refused way into the relay's server asks for its access; a changed key names the server", async () => {
    answers.relay_get_status = { ...ON, state: "relay_silent" };
    answers.relay_saved_access = SAVED;
    const result = await mount();
    answers.relay_enable = refuse("RELAY_SSH|SSH_PASSWORD_REJECTED");
    await act(() => result.current.repair(null));
    expect(argsOf("relay_enable")[0]).toMatchObject({ relay: null, domain: DOMAIN, relayPort: 443 });
    expect(result.current.failure).toMatchObject({ operation: "repair", needsAccess: true, hostKey: undefined });
    expect(result.current.failure?.message).toContain("Релей: ");

    answers.relay_enable = refuse("RELAY_SSH|SSH_HOST_KEY_CHANGED|203.0.113.20");
    await act(() => result.current.repair(null));
    expect(result.current.failure?.message).toContain("Ключ релея изменился");
    expect(result.current.failure?.hostKey).toMatchObject({ host: RELAY.host, port: RELAY.port });
  });

  it("removal names the connections through the relay and gives the direct ones back to the switching", async () => {
    answers.relay_get_status = ON;
    answers.relay_saved_access = SAVED;
    answers.server_get_user_advanced = null;
    answers.server_export_config_deeplink = "tt://?direct";
    answers.relay_add_connection = { added: true, directIds: ["direct-1", "direct-2"] };
    // The settings drop ids of connections that no longer exist, so all of them are in the list.
    answers.list_configs = [
      { id: "r", name: "Дом", host: DOMAIN.toUpperCase() },
      ...["direct-1", "direct-2", "other"].map((id) => ({ id, name: "Прямое", host: "vpn.example.org" })),
    ];
    localStorage.setItem(EXCLUDED, JSON.stringify(["other", "direct-2"]));
    const result = await mount();
    // The main server would see the address of the relay, which is none of hers.
    answers.server_get_user_config = { cidr: "198.51.100.7/32", client_random_prefix: "a1b2c3d4" };
    await act(() => result.current.addConnection("anna"));
    expect(argsOf("relay_add_connection")).toHaveLength(0);
    expect(pushSnack).toHaveBeenLastCalledWith(expect.stringContaining("ограничен по IP-адресу"), "error");

    answers.server_get_user_config = { cidr: "0.0.0.0/0", client_random_prefix: "a1b2c3d4" };
    await act(() => result.current.addConnection("anna"));
    expect(argsOf("relay_add_connection")[0]).toEqual({
      link: "tt://?direct",
      domain: DOMAIN,
      address: "203.0.113.20",
      port: 443,
      name: "anna через релей",
    });
    expect(JSON.parse(localStorage.getItem(EXCLUDED) ?? "")).toEqual(["other", "direct-2", "direct-1"]);

    answers.relay_disable = OFF;
    await act(() => result.current.remove(null));
    expect(confirm.mock.calls[0][0].message).toContain("«Дом»");
    expect(confirm.mock.calls[0][0].message).not.toContain("Прямое");
    expect(argsOf("relay_disable")[0]).toMatchObject({ relay: null, mainOnly: false });
    // The one the user had taken out stays out.
    expect(JSON.parse(localStorage.getItem(EXCLUDED) ?? "")).toEqual(["other", "direct-2"]);
  });

  it("is not removed from under a live connection, and not without the user's word", async () => {
    answers.relay_get_status = ON;
    answers.server_session_is_live_on = ({ host }: { host: string }) => host === DOMAIN;
    const result = await mount();
    await act(() => result.current.remove(null));
    expect(result.current.failure?.message).toContain("Переключитесь на прямое подключение");
    expect(confirm).not.toHaveBeenCalled();

    answers.server_session_is_live_on = false;
    confirm.mockResolvedValue(false);
    await act(() => result.current.remove(null));
    expect(argsOf("relay_disable")).toHaveLength(0);
  });

  it("a second click while a change runs starts nothing", async () => {
    answers.relay_enable = () => new Promise(() => {});
    const result = await mount();
    act(() => {
      void result.current.setup(RELAY, DOMAIN, 443);
      void result.current.setup(RELAY, DOMAIN, 443);
    });
    await waitFor(() => expect(argsOf("relay_enable")).toHaveLength(1));
  });

  it("no password, address or link reaches a message, the log or the storage (D-29)", async () => {
    answers.relay_get_status = ON;
    const result = await mount();
    const raw = `RELAY_SSH|SSH_CONNECT_FAILED|${RELAY.host}|${RELAY.user}:${RELAY.password}@${RELAY.host} ${MAIN.password}`;
    answers.relay_enable = refuse(raw);
    await act(() => result.current.setup(RELAY, DOMAIN, 443));
    const failure = JSON.stringify({ ...result.current.failure, hostKey: undefined });
    answers.server_get_user_advanced = null;
    answers.server_export_config_deeplink = "tt://?direct-link";
    answers.relay_add_connection = refuse("RELAY_LINK_FAILED");
    await act(() => result.current.addConnection("anna"));
    const seen = [failure, JSON.stringify(pushSnack.mock.calls), JSON.stringify(logSpy.mock.calls), JSON.stringify({ ...localStorage })].join("\n");
    for (const secret of [RELAY.password, MAIN.password, RELAY.host, RELAY.user, "direct-link"]) {
      expect(seen).not.toContain(secret);
    }
  });
});
