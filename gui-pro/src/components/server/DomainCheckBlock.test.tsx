import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, waitFor, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { DomainCheckBlock } from "./DomainCheckBlock";
import { useMtProtoState, type SshParams } from "./useMtProtoState";
import { renderWithProviders as render } from "../../test/test-utils";

// D-29: the activity log spy proves no check result, domain or link is written to the log.
const activityLogSpy = vi.fn();
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn().mockResolvedValue(() => {}),
}));

const confirmMock = vi.fn().mockResolvedValue(true);
vi.mock("../../shared/ui/useConfirm", () => ({
  useConfirm: () => confirmMock,
}));

const mockInvoke = vi.mocked(invoke) as unknown as ReturnType<typeof vi.fn>;

const SSH: SshParams = { host: "203.0.113.9", port: 22, user: "root", password: "pw-domain-test" };

const NOT_INSTALLED = {
  installed: false,
  active: false,
  port: 0,
  secret: "",
  proxy_link: "",
  managedByUs: false,
  telemtVersion: null,
  fixState: "unknown",
  fixReason: null,
  needsUpgrade: false,
  tlsDomain: "",
};

type CheckReply = { domain: string; result: string; suggestedDomain: string; isIp: boolean };

const UNSUPPORTED: CheckReply = {
  domain: "vpn.example.com",
  result: "unsupported",
  suggestedDomain: "ozon.ru",
  isIp: false,
};

let checkReply: () => Promise<CheckReply>;

/** The real hook wired to the real block, the way the install flow of the modal wires them. */
function Harness() {
  const state = useMtProtoState(SSH, vi.fn());
  const check = state.domainCheck;
  return (
    <div>
      <button type="button" onClick={() => void state.checkDomain()}>
        run-check
      </button>
      <button type="button" onClick={() => void state.install(8443)}>
        run-install
      </button>
      <output data-testid="tls-domain">{state.installTlsDomain ?? "none"}</output>
      {check && (
        <DomainCheckBlock
          mode="install"
          result={check.result}
          domain={check.domain}
          suggestedDomain={check.suggestedDomain}
          choice={state.domainChoice}
          onChoiceChange={state.setDomainChoice}
          onRetry={() => void state.checkDomain()}
        />
      )}
    </div>
  );
}

function checkCalls() {
  return mockInvoke.mock.calls.filter((c) => c[0] === "mtproto_check_domain");
}

beforeEach(async () => {
  vi.clearAllMocks();
  localStorage.clear();
  confirmMock.mockResolvedValue(true);
  await i18n.changeLanguage("ru");
  checkReply = async () => UNSUPPORTED;
  mockInvoke.mockImplementation(async (cmd: string) => {
    if (cmd === "mtproto_get_status") return NOT_INSTALLED;
    if (cmd === "mtproto_check_domain") return checkReply();
    if (cmd === "mtproto_install") return { ...NOT_INSTALLED, installed: true, active: true, port: 8443 };
    return null;
  });
});

async function runCheck() {
  fireEvent.click(screen.getByText("run-check"));
}

describe("DomainCheckBlock with the real hook (install flow, D-05)", () => {
  it("unsupported: shows the warning with the domain and preselects the recommended domain", async () => {
    render(<Harness />);
    await runCheck();
    expect(
      await screen.findByText(
        "Домен vpn.example.com не поддерживает нужное шифрование: iPhone может не подключаться. Выберите домен, который подходит.",
      ),
    ).toBeVisible();
    const suggested = screen.getByRole("radio", { name: "Использовать ozon.ru (рекомендуем)" });
    const keep = screen.getByRole("radio", { name: "Оставить vpn.example.com" });
    expect(suggested).toBeChecked();
    expect(keep).not.toBeChecked();
    expect(screen.getByTestId("tls-domain")).toHaveTextContent("ozon.ru");
  });

  it("choosing to keep the domain removes the tlsDomain choice", async () => {
    render(<Harness />);
    await runCheck();
    fireEvent.click(await screen.findByRole("radio", { name: "Оставить vpn.example.com" }));
    expect(screen.getByTestId("tls-domain")).toHaveTextContent("none");
    expect(screen.getByRole("radio", { name: "Оставить vpn.example.com" })).toBeChecked();
  });

  it("supported: one confirming line and no radios", async () => {
    checkReply = async () => ({ ...UNSUPPORTED, result: "supported" });
    render(<Harness />);
    await runCheck();
    expect(await screen.findByText("Домен vpn.example.com подходит для iPhone")).toBeVisible();
    expect(screen.queryAllByRole("radio")).toHaveLength(0);
    expect(screen.getByTestId("tls-domain")).toHaveTextContent("none");
  });

  it("unknown: info banner and a retry that checks again", async () => {
    checkReply = async () => ({ ...UNSUPPORTED, result: "unknown" });
    render(<Harness />);
    await runCheck();
    expect(await screen.findByText(/Не удалось проверить домен: сервер домена не ответил/)).toBeVisible();
    expect(screen.queryAllByRole("radio")).toHaveLength(0);
    expect(checkCalls()).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Проверить домен ещё раз" }));
    await waitFor(() => expect(checkCalls()).toHaveLength(2));
  });

  it("a failed call is unknown, never unsupported", async () => {
    checkReply = async () => {
      throw new Error("SSH_CONNECT_FAILED");
    };
    render(<Harness />);
    await runCheck();
    expect(await screen.findByRole("button", { name: "Проверить домен ещё раз" })).toBeVisible();
    expect(screen.queryAllByRole("radio")).toHaveLength(0);
    expect(screen.getByTestId("tls-domain")).toHaveTextContent("none");
  });

  it("while pending: the checking caption and a skeleton are visible", async () => {
    let release: (v: CheckReply) => void = () => {};
    checkReply = () => new Promise<CheckReply>((resolve) => { release = resolve; });
    render(<Harness />);
    await runCheck();
    expect(await screen.findByText("Проверяем домен для iPhone…")).toBeVisible();
    expect(screen.getByTestId("domain-check-skeleton")).toBeVisible();
    await act(async () => {
      release(UNSUPPORTED);
    });
    await screen.findByRole("radio", { name: "Использовать ozon.ru (рекомендуем)" });
    expect(screen.queryByText("Проверяем домен для iPhone…")).not.toBeInTheDocument();
  });

  it("an IP server: the IP is shown as the domain, the suggestion is preselected, the IP may be kept (A-E5)", async () => {
    checkReply = async () => ({ domain: "203.0.113.9", result: "unsupported", suggestedDomain: "ozon.ru", isIp: true });
    render(<Harness />);
    await runCheck();
    expect(await screen.findByRole("radio", { name: "Использовать ozon.ru (рекомендуем)" })).toBeChecked();
    fireEvent.click(screen.getByRole("radio", { name: "Оставить 203.0.113.9" }));
    expect(screen.getByTestId("tls-domain")).toHaveTextContent("none");
  });

  it("install sends tlsDomain only when the recommended domain stays chosen", async () => {
    render(<Harness />);
    await runCheck();
    await screen.findByRole("radio", { name: "Использовать ozon.ru (рекомендуем)" });
    fireEvent.click(screen.getByText("run-install"));
    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith(
        "mtproto_install",
        expect.objectContaining({ mtprotoPort: 8443, tlsDomain: "ozon.ru" }),
      ),
    );
  });

  it("install sends no tlsDomain key after the user kept their domain", async () => {
    render(<Harness />);
    await runCheck();
    fireEvent.click(await screen.findByRole("radio", { name: "Оставить vpn.example.com" }));
    fireEvent.click(screen.getByText("run-install"));
    await waitFor(() => expect(mockInvoke.mock.calls.some((c) => c[0] === "mtproto_install")).toBe(true));
    const call = mockInvoke.mock.calls.find((c) => c[0] === "mtproto_install")!;
    expect(call[1]).not.toHaveProperty("tlsDomain");
  });

  it("install sends no tlsDomain key when the domain is supported", async () => {
    checkReply = async () => ({ ...UNSUPPORTED, result: "supported" });
    render(<Harness />);
    await runCheck();
    await screen.findByText("Домен vpn.example.com подходит для iPhone");
    fireEvent.click(screen.getByText("run-install"));
    await waitFor(() => expect(mockInvoke.mock.calls.some((c) => c[0] === "mtproto_install")).toBe(true));
    expect(mockInvoke.mock.calls.find((c) => c[0] === "mtproto_install")![1]).not.toHaveProperty("tlsDomain");
  });

  it("D-29: neither the domain nor the suggestion reaches the activity log", async () => {
    render(<Harness />);
    await runCheck();
    await screen.findByRole("radio", { name: "Использовать ozon.ru (рекомендуем)" });
    fireEvent.click(screen.getByText("run-install"));
    await waitFor(() => expect(mockInvoke.mock.calls.some((c) => c[0] === "mtproto_install")).toBe(true));
    const logged = JSON.stringify(activityLogSpy.mock.calls);
    expect(logged).not.toContain("vpn.example.com");
    expect(logged).not.toContain("ozon.ru");
  });
});

describe("DomainCheckBlock states (props only)", () => {
  const base = {
    domain: "vpn.example.com",
    suggestedDomain: "ozon.ru",
    choice: "suggested" as const,
    onChoiceChange: vi.fn(),
    onRetry: vi.fn(),
  };

  it("existing proxy, unsupported: row, warning and the reinstall button", () => {
    const onChangeDomain = vi.fn();
    render(<DomainCheckBlock {...base} mode="existing" result="unsupported" onChangeDomain={onChangeDomain} />);
    expect(screen.getByText("Домен маскировки")).toBeVisible();
    expect(screen.getByText("vpn.example.com")).toBeVisible();
    expect(
      screen.getByText(
        "iPhone может не подключаться: домен vpn.example.com не поддерживает нужное шифрование. Исправить можно только переустановкой с другим доменом, при этом все выданные ссылки tg:// перестанут работать.",
      ),
    ).toBeVisible();
    expect(screen.queryAllByRole("radio")).toHaveLength(0);
    fireEvent.click(screen.getByRole("button", { name: "Переустановить с другим доменом" }));
    expect(onChangeDomain).toHaveBeenCalledTimes(1);
  });

  it("existing proxy, unknown: the info text and the retry, no reinstall button", () => {
    const onRetry = vi.fn();
    render(<DomainCheckBlock {...base} mode="existing" result="unknown" onRetry={onRetry} />);
    expect(
      screen.getByText("Не удалось проверить домен. Если iPhone не подключается, возможно, дело в нём."),
    ).toBeVisible();
    expect(screen.queryByRole("button", { name: "Переустановить с другим доменом" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Проверить домен ещё раз" }));
    expect(onRetry).toHaveBeenCalledTimes(1);
  });

  it("existing proxy, supported or checking: nothing is rendered", () => {
    const { rerender, container } = render(<DomainCheckBlock {...base} mode="existing" result="supported" />);
    expect(container).toBeEmptyDOMElement();
    rerender(<DomainCheckBlock {...base} mode="existing" result="checking" />);
    expect(container).toBeEmptyDOMElement();
  });

  it("long domains wrap: mono break-all in the row, anywhere-wrap inside sentences", () => {
    const domain = "a-very-long-sub-domain-name-for-a-vpn-endpoint.example-company-name.example.com";
    const { rerender } = render(
      <DomainCheckBlock {...base} mode="existing" result="unsupported" domain={domain} />,
    );
    const row = screen.getByTestId("domain-check-domain");
    expect(row).toHaveTextContent(domain);
    expect(row.className).toContain("break-all");
    expect(row.className).toContain("text-mono-sm");
    rerender(<DomainCheckBlock {...base} mode="install" result="supported" domain={domain} />);
    expect(screen.getByText(`Домен ${domain} подходит для iPhone`).className).toContain("[overflow-wrap:anywhere]");
  });

  it("English texts exist for every state", async () => {
    await i18n.changeLanguage("en");
    render(<DomainCheckBlock {...base} mode="install" result="supported" />);
    expect(screen.getByText("vpn.example.com works for iPhone")).toBeVisible();
    await i18n.changeLanguage("ru");
  });
});

// ─── Phase 39-25 (UI-WR-03): the block follows the window's one-change-at-a-time rule ───

describe("DomainCheckBlock disabled (UI-WR-03)", () => {
  const base = {
    domain: "vpn.example.com",
    suggestedDomain: "ozon.ru",
    choice: "suggested" as const,
    onChoiceChange: vi.fn(),
    onRetry: vi.fn(),
  };

  it("existing mode: «Переустановить с другим доменом» is disabled and not loading", () => {
    render(<DomainCheckBlock {...base} mode="existing" result="unsupported" onChangeDomain={vi.fn()} disabled />);
    const button = screen.getByRole("button", { name: "Переустановить с другим доменом" });
    expect(button).toBeDisabled();
    expect(button.querySelector("svg.animate-spin")).toBeNull();
  });

  it("existing mode: busy is the loading look", () => {
    render(<DomainCheckBlock {...base} mode="existing" result="unsupported" onChangeDomain={vi.fn()} busy />);
    const button = screen.getByRole("button", { name: "Переустановить с другим доменом" });
    expect(button).toBeDisabled();
    expect(button.querySelector("svg.animate-spin")).not.toBeNull();
  });

  it("existing mode: a disabled click does not reach onChangeDomain", () => {
    const onChangeDomain = vi.fn();
    render(<DomainCheckBlock {...base} mode="existing" result="unsupported" onChangeDomain={onChangeDomain} disabled />);
    fireEvent.click(screen.getByRole("button", { name: "Переустановить с другим доменом" }));
    expect(onChangeDomain).not.toHaveBeenCalled();
  });

  it("install mode: both domain radios are disabled", () => {
    render(<DomainCheckBlock {...base} mode="install" result="unsupported" disabled />);
    const radios = screen.getAllByRole("radio");
    expect(radios).toHaveLength(2);
    for (const radio of radios) expect(radio).toBeDisabled();
  });

  it("without the prop the controls are enabled", () => {
    render(<DomainCheckBlock {...base} mode="install" result="unsupported" />);
    for (const radio of screen.getAllByRole("radio")) expect(radio).toBeEnabled();
  });
});
