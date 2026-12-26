import { describe, it, expect, beforeEach, vi, type Mock } from "vitest";
import { renderHook, waitFor, act, screen, fireEvent } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { hookWrapper } from "../../test/test-utils";
import { useIpv6State } from "./useIpv6State";

const mockInvoke = vi.mocked(invoke) as unknown as Mock;
const pushSuccess = vi.fn();

const sshParams = { host: "203.0.113.4", port: 22, user: "root", password: "pw", keyPath: "" };

function answerDetect(answer: unknown) {
  mockInvoke.mockImplementation(async (cmd: string) => {
    if (cmd === "server_detect_ipv6") {
      if (answer instanceof Error) throw answer;
      return answer;
    }
    return null;
  });
}

function mount() {
  return renderHook(() => useIpv6State(sshParams, pushSuccess), { wrapper: hookWrapper });
}

describe("useIpv6State detection (D-23a)", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("ru");
    vi.clearAllMocks();
  });

  it("is hidden before the detection answers", () => {
    mockInvoke.mockImplementation(() => new Promise(() => {}));
    const { result } = mount();
    expect(result.current.state).toBe("hidden");
  });

  it("asks the server once on mount with the SSH parameters", async () => {
    answerDetect({ state: "offer" });
    mount();
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledTimes(1));
    expect(mockInvoke).toHaveBeenCalledWith("server_detect_ipv6", {
      host: sshParams.host,
      port: sshParams.port,
      user: sshParams.user,
      password: sshParams.password,
      keyPath: sshParams.keyPath,
    });
  });

  it("offer answer -> offer", async () => {
    answerDetect({ state: "offer" });
    const { result } = mount();
    await waitFor(() => expect(result.current.state).toBe("offer"));
  });

  it("on answer -> on", async () => {
    answerDetect({ state: "on" });
    const { result } = mount();
    await waitFor(() => expect(result.current.state).toBe("on"));
  });

  it("unavailable answer stays hidden and says nothing", async () => {
    answerDetect({ state: "unavailable" });
    const { result } = mount();
    await waitFor(() => expect(mockInvoke).toHaveBeenCalled());
    expect(result.current.state).toBe("hidden");
    expect(pushSuccess).not.toHaveBeenCalled();
  });

  it("a failed detection stays hidden and says nothing", async () => {
    answerDetect(new Error("ssh down"));
    const { result } = mount();
    await waitFor(() => expect(mockInvoke).toHaveBeenCalled());
    expect(result.current.state).toBe("hidden");
    expect(pushSuccess).not.toHaveBeenCalled();
  });
});

// ── The confirmed switch (R-08, UI-SPEC S7) ──────────────────────────────────

const CONFIRM_TITLE = "Включить IPv6?";
const CONFIRM_MESSAGE = "Сервер перезапустится на несколько секунд. VPN переподключится сам.";
const ENABLED = "IPv6 включён. Профили этого сервера обновлены.";
const NO_PROFILES = "IPv6 включён. Сохранённых профилей этого сервера нет.";
const PARTIAL = "IPv6 включён, но профиль не обновился. Подключение идёт по IPv4.";
const FAILED = "Не удалось включить IPv6. Сервер остался как был.";

type EnableAnswer = { profilesUpdated: number; profilesFailed: number };

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

/** detect answers from `detects` in order (the last one repeats); enable is whatever `enable` returns. */
function setupServer(detects: Array<"offer" | "on" | "unavailable">, enable: () => Promise<unknown>) {
  let n = 0;
  mockInvoke.mockImplementation(async (cmd: string) => {
    if (cmd === "server_detect_ipv6") return { state: detects[Math.min(n++, detects.length - 1)] };
    if (cmd === "server_enable_ipv6") return enable();
    return null;
  });
}

const enableCalls = () => mockInvoke.mock.calls.filter((c) => c[0] === "server_enable_ipv6");
const detectCalls = () => mockInvoke.mock.calls.filter((c) => c[0] === "server_detect_ipv6");

async function mountOffer() {
  const hook = mount();
  await waitFor(() => expect(hook.result.current.state).toBe("offer"));
  return hook;
}

function pressEnable(hook: ReturnType<typeof mount>) {
  act(() => {
    void hook.result.current.requestEnable();
  });
}

describe("useIpv6State enable (R-08)", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("ru");
    vi.clearAllMocks();
  });

  it("asks first with the warning question and cancel invokes nothing", async () => {
    setupServer(["offer"], async () => ({ profilesUpdated: 1, profilesFailed: 0 }));
    const hook = await mountOffer();

    pressEnable(hook);
    expect(await screen.findByText(CONFIRM_TITLE)).toBeVisible();
    expect(screen.getByText(CONFIRM_MESSAGE)).toBeVisible();
    expect(screen.getByRole("button", { name: "Включить" })).toBeVisible();

    await userEvent.click(screen.getByRole("button", { name: "Отмена" }));
    await waitFor(() => expect(screen.queryByText(CONFIRM_TITLE)).toBeNull());
    expect(enableCalls()).toHaveLength(0);
    expect(hook.result.current.state).toBe("offer");
  });

  it("confirm runs the switch with the SSH parameters and ends on with the success line", async () => {
    const gate = deferred<EnableAnswer>();
    setupServer(["offer"], () => gate.promise);
    const hook = await mountOffer();

    pressEnable(hook);
    await userEvent.click(await screen.findByRole("button", { name: "Включить" }));
    await waitFor(() => expect(hook.result.current.state).toBe("applying"));
    expect(enableCalls()).toEqual([
      [
        "server_enable_ipv6",
        {
          host: sshParams.host,
          port: sshParams.port,
          user: sshParams.user,
          password: sshParams.password,
          keyPath: sshParams.keyPath,
        },
      ],
    ]);
    expect(pushSuccess).not.toHaveBeenCalled();

    await act(async () => gate.resolve({ profilesUpdated: 2, profilesFailed: 0 }));
    await waitFor(() => expect(hook.result.current.state).toBe("on"));
    expect(pushSuccess).toHaveBeenCalledTimes(1);
    expect(pushSuccess).toHaveBeenCalledWith(ENABLED);
    await waitFor(() => expect(screen.queryByText(CONFIRM_TITLE)).toBeNull());
  });

  it("no profile touched (none saved for this host) says so instead of claiming an update (N2)", async () => {
    setupServer(["offer"], async () => ({ profilesUpdated: 0, profilesFailed: 0 }));
    const hook = await mountOffer();

    pressEnable(hook);
    await userEvent.click(await screen.findByRole("button", { name: "Включить" }));
    await waitFor(() => expect(hook.result.current.state).toBe("on"));
    expect(pushSuccess).toHaveBeenCalledWith(NO_PROFILES);
  });

  it("a profile that did not update still ends on, with the partial line", async () => {
    setupServer(["offer"], async () => ({ profilesUpdated: 1, profilesFailed: 1 }));
    const hook = await mountOffer();

    pressEnable(hook);
    await userEvent.click(await screen.findByRole("button", { name: "Включить" }));
    await waitFor(() => expect(hook.result.current.state).toBe("on"));
    expect(pushSuccess).toHaveBeenCalledWith(PARTIAL);
  });

  it("a failed switch pushes the plain error with no detail, then asks the server again", async () => {
    setupServer(["offer", "offer"], async () => {
      throw new Error("IPV6_ENABLE_FAILED|verify");
    });
    const hook = await mountOffer();

    pressEnable(hook);
    await userEvent.click(await screen.findByRole("button", { name: "Включить" }));
    await waitFor(() => expect(pushSuccess).toHaveBeenCalledWith(FAILED, "error"));
    // Exactly two arguments: nothing the user could copy (UI-SPEC: no detail button).
    expect(pushSuccess.mock.calls[0]).toHaveLength(2);
    await waitFor(() => expect(detectCalls()).toHaveLength(2));
    await waitFor(() => expect(hook.result.current.state).toBe("offer"));
    await waitFor(() => expect(screen.queryByText(CONFIRM_TITLE)).toBeNull());
  });

  it("a second press while the switch runs starts nothing (CONN-11)", async () => {
    const gate = deferred<EnableAnswer>();
    setupServer(["offer"], () => gate.promise);
    const hook = await mountOffer();

    pressEnable(hook);
    await userEvent.click(await screen.findByRole("button", { name: "Включить" }));
    await waitFor(() => expect(hook.result.current.state).toBe("applying"));

    pressEnable(hook);
    pressEnable(hook);
    expect(enableCalls()).toHaveLength(1);
    expect(screen.getAllByText(CONFIRM_TITLE)).toHaveLength(1);

    await act(async () => gate.resolve({ profilesUpdated: 1, profilesFailed: 0 }));
    await waitFor(() => expect(hook.result.current.state).toBe("on"));
    expect(enableCalls()).toHaveLength(1);
  });

  it("escape_and_backdrop_are_inert_while_applying (E8)", async () => {
    const gate = deferred<EnableAnswer>();
    setupServer(["offer"], () => gate.promise);
    const hook = await mountOffer();

    pressEnable(hook);
    await userEvent.click(await screen.findByRole("button", { name: "Включить" }));
    await waitFor(() => expect(hook.result.current.state).toBe("applying"));

    fireEvent.keyDown(document, { key: "Escape" });
    const panel = screen.getByText(CONFIRM_TITLE).closest("div[class*='max-w']")!;
    const overlay = panel.parentElement!;
    fireEvent.mouseDown(overlay);
    fireEvent.mouseUp(overlay);

    expect(screen.getByText(CONFIRM_TITLE)).toBeVisible();
    expect(screen.getByRole("button", { name: "Отмена" })).toBeDisabled();
    expect(screen.getByRole("button", { name: /Включить/ })).toBeDisabled();
    expect(hook.result.current.state).toBe("applying");
    expect(enableCalls()).toHaveLength(1);

    await act(async () => gate.resolve({ profilesUpdated: 1, profilesFailed: 0 }));
    await waitFor(() => expect(screen.queryByText(CONFIRM_TITLE)).toBeNull());
    expect(hook.result.current.state).toBe("on");
  });

  it("D-29: the typed password, host and user reach neither the activity log nor the snackbar", async () => {
    const typed = { host: "vpn-host.example.net", user: "root-admin", password: "pw-secret-123" };
    setupServer(["offer", "offer"], async () => {
      throw new Error(`IPV6_ENABLE_FAILED|verify ${typed.user}@${typed.host} rejected ${typed.password}`);
    });
    const hook = renderHook(() => useIpv6State({ ...sshParams, ...typed }, pushSuccess), {
      wrapper: hookWrapper,
    });
    await waitFor(() => expect(hook.result.current.state).toBe("offer"));

    pressEnable(hook);
    await userEvent.click(await screen.findByRole("button", { name: "Включить" }));
    await waitFor(() => expect(pushSuccess).toHaveBeenCalledWith(FAILED, "error"));

    const logged = mockInvoke.mock.calls
      .filter((c) => c[0] === "write_activity_log")
      .map((c) => JSON.stringify(c[1]))
      .join(" ");
    expect(logged.length).toBeGreaterThan(0);
    for (const value of Object.values(typed)) {
      expect(logged).not.toContain(value);
      expect(JSON.stringify(pushSuccess.mock.calls)).not.toContain(value);
    }
  });
});
