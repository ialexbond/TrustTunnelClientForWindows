import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, act } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { FailoverExhaustedNotice } from "./FailoverExhaustedNotice";
import type { WalkReport } from "../../shared/utils/walkReport";
import type { ConfigSummary } from "../../shared/hooks/useConfigList";
import { activityLogSpy, expectNoSecretLogged, installActivityLogSpy } from "../../test/fixtures";

const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

const copyTextMock = vi.fn().mockResolvedValue(true);
vi.mock("../../shared/utils/copyText", () => ({
  copyText: (text: string) => copyTextMock(text),
}));

vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

function config(id: string, name: string): ConfigSummary {
  return {
    id,
    name,
    host: `${id}.example`,
    display_host: `${id}.example`,
    user: "u",
    path: `C:/data/configs/${id}.toml`,
    order: 0,
    last_used: false,
  };
}

const CONFIGS = [config("a", "Германия"), config("b", "Польша"), config("c", "Финляндия")];

const REPORT: WalkReport = {
  exhausted: true,
  origin_id: "a",
  steps: [
    { config_id: "a", http2: false, reason: "no-answer" },
    { config_id: "b", http2: false, reason: "auth-failed" },
    { config_id: "c", http2: true, reason: "no-answer" },
  ],
};

const NAMES = ["Германия", "Польша", "Финляндия"];

describe("FailoverExhaustedNotice", () => {
  let consoleSpies: ReturnType<typeof vi.spyOn>[];

  beforeEach(() => {
    vi.clearAllMocks();
    invokeMock.mockReset();
    copyTextMock.mockClear();
    installActivityLogSpy();
    i18n.changeLanguage("ru");
    consoleSpies = (["log", "info", "warn", "error", "debug"] as const).map((m) =>
      vi.spyOn(console, m).mockImplementation(() => {}),
    );
  });

  afterEach(() => {
    consoleSpies.forEach((s) => s.mockRestore());
  });

  it("names the number of servers tried and offers «Повторить»", () => {
    render(<FailoverExhaustedNotice report={REPORT} configs={CONFIGS} />);
    expect(screen.getByRole("alert")).toHaveTextContent("Не удалось подключиться ни к одному из 3 серверов");
    expect(screen.getByRole("button", { name: "Повторить" })).toBeVisible();
  });

  it("copies one line per tried server in walk order, marking the HTTP/2 attempt", async () => {
    render(<FailoverExhaustedNotice report={REPORT} configs={CONFIGS} />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Скопировать подробности" }));
    });
    expect(copyTextMock).toHaveBeenCalledWith(
      "Германия — сервер не ответил за 5 секунд\nПольша — неверный логин или пароль\nФинляндия (HTTP/2) — сервер не ответил за 5 секунд",
    );
  });

  it("reads «Удалённый сервер» for a step whose server is no longer in the list", async () => {
    const report: WalkReport = {
      exhausted: true,
      origin_id: "a",
      steps: [
        { config_id: "a", http2: false, reason: "no-answer" },
        { config_id: "gone", http2: false, reason: "server-unreachable" },
        { config_id: null, http2: false, reason: "profile-missing" },
      ],
    };
    render(<FailoverExhaustedNotice report={report} configs={CONFIGS} />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Скопировать подробности" }));
    });
    expect(copyTextMock).toHaveBeenCalledWith(
      "Германия — сервер не ответил за 5 секунд\nУдалённый сервер — сервер недоступен\nУдалённый сервер — файл профиля не найден",
    );
  });

  it("calls retry_failover_walk once, stays busy while pending and ignores a second press", async () => {
    let settle: () => void = () => {};
    invokeMock.mockImplementation(
      () => new Promise<void>((resolve) => { settle = resolve; }),
    );
    const onRetried = vi.fn();
    render(<FailoverExhaustedNotice report={REPORT} configs={CONFIGS} onRetried={onRetried} />);
    const retry = screen.getByRole("button", { name: "Повторить" });

    fireEvent.click(retry);
    fireEvent.click(retry);

    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith("retry_failover_walk");
    expect(retry).toHaveAttribute("aria-busy", "true");
    expect(retry).toBeDisabled();

    await act(async () => {
      settle();
    });
    expect(onRetried).toHaveBeenCalledTimes(1);
    expect(retry).toHaveAttribute("aria-busy", "false");
  });

  it("shows a translated sentence, never the code, when the retry is refused", async () => {
    invokeMock.mockRejectedValueOnce("RETRY_SESSION_LIVE");
    render(<FailoverExhaustedNotice report={REPORT} configs={CONFIGS} />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Повторить" }));
    });
    expect(screen.getByRole("alert")).not.toHaveTextContent("RETRY_SESSION_LIVE");
    expect(screen.getByRole("alert")).toHaveTextContent(i18n.t("failover.retry_refused_live"));

    invokeMock.mockRejectedValueOnce("RETRY_NOT_AVAILABLE");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Повторить" }));
    });
    expect(screen.getByRole("alert")).not.toHaveTextContent("RETRY_NOT_AVAILABLE");
    expect(screen.getByRole("alert")).toHaveTextContent(i18n.t("failover.retry_refused_unavailable"));
  });

  it("speaks English with the English plural", () => {
    i18n.changeLanguage("en");
    render(<FailoverExhaustedNotice report={REPORT} configs={CONFIGS} />);
    expect(screen.getByRole("alert")).toHaveTextContent("Could not connect to any of the 3 servers");
    expect(screen.getByRole("button", { name: "Retry" })).toBeVisible();
  });

  it("reads a plain sentence, not «ни к одному из 1 сервера», when exactly one server was tried", () => {
    const one: WalkReport = {
      exhausted: true,
      origin_id: "a",
      steps: [
        { config_id: "a", http2: false, reason: "no-answer" },
        { config_id: "a", http2: true, reason: "no-traffic" },
      ],
    };
    const { unmount } = render(<FailoverExhaustedNotice report={one} configs={CONFIGS} />);
    expect(screen.getByRole("alert")).toHaveTextContent("Не удалось подключиться к серверу");
    expect(screen.getByRole("alert")).not.toHaveTextContent("ни к одному");
    unmount();

    i18n.changeLanguage("en");
    render(<FailoverExhaustedNotice report={one} configs={CONFIGS} />);
    expect(screen.getByRole("alert")).toHaveTextContent("Could not connect to the server");
    expect(screen.getByRole("alert")).not.toHaveTextContent("any of the");
  });

  it("keeps the plural forms for 21 servers, where «из 21 сервера» is correct", () => {
    const steps = Array.from({ length: 21 }, (_, i) => ({
      config_id: `s${i}`,
      http2: false,
      reason: "no-answer" as const,
    }));
    render(<FailoverExhaustedNotice report={{ exhausted: true, origin_id: "s0", steps }} configs={CONFIGS} />);
    expect(screen.getByRole("alert")).toHaveTextContent("Не удалось подключиться ни к одному из 21 сервера");
  });

  it("uses the empty sentence and no copy button when nothing was tried", () => {
    render(
      <FailoverExhaustedNotice
        report={{ exhausted: true, origin_id: null, steps: [] }}
        configs={CONFIGS}
      />,
    );
    expect(screen.getByRole("alert")).toHaveTextContent("Не удалось подключиться: подходящих серверов нет");
    expect(screen.queryByRole("button", { name: "Скопировать подробности" })).not.toBeInTheDocument();
  });

  it("closes through a labelled close button, offered only when a dismiss handler is given", () => {
    const onDismiss = vi.fn();
    const { rerender } = render(
      <FailoverExhaustedNotice report={REPORT} configs={CONFIGS} onDismiss={onDismiss} />,
    );
    const close = screen.getByRole("button", { name: "Закрыть" });
    expect(close).toBeVisible();
    fireEvent.click(close);
    expect(onDismiss).toHaveBeenCalledTimes(1);

    rerender(<FailoverExhaustedNotice report={REPORT} configs={CONFIGS} />);
    expect(screen.queryByRole("button", { name: "Закрыть" })).not.toBeInTheDocument();
  });

  it("never lets a server name reach the activity log or the console (E-16)", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    render(<FailoverExhaustedNotice report={REPORT} configs={CONFIGS} />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Скопировать подробности" }));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Повторить" }));
    });
    for (const name of NAMES) {
      expectNoSecretLogged(name);
      for (const spy of consoleSpies) {
        for (const call of spy.mock.calls) {
          for (const arg of call) {
            if (typeof arg === "string") expect(arg).not.toContain(name);
          }
        }
      }
    }
  });
});
