import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, waitFor, within, cleanup } from "@testing-library/react";
import MtProtoModalSource from "./MtProtoModal.tsx?raw";
import i18n from "../../shared/i18n";
import { MtProtoModal } from "./MtProtoModal";
import { invoke } from "@tauri-apps/api/core";
import { useMtProtoState, type DomainCheck, type MtProtoState, type MtProtoStatus, type ProxyChange, type SshParams } from "./useMtProtoState";
import type { ProxyWeb } from "./proxyKinds";
import type { PresentedError } from "../../shared/utils/presentError";
import { renderWithProviders as render } from "../../test/test-utils";

// ─── Mocks ──────────────────────────────────────────

// D-29: activityLogSpy для security verification — никакие passwords
// и proxy_link-и не должны попадать в activityLog
const activityLogSpy = vi.fn();
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

// MTP-04: the credit link goes through the app's one https-only opener.
const openLinkSpy = vi.fn().mockResolvedValue(true);
vi.mock("../../shared/utils/openExternalLink", () => ({
  useOpenExternalLink: () => openLinkSpy,
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn().mockResolvedValue(() => {}),
}));

// useConfirm — auto-confirm by default (override in specific tests)
const confirmMock = vi.fn().mockResolvedValue(true);
vi.mock("../../shared/ui/useConfirm", () => ({
  useConfirm: () => confirmMock,
}));

// ─── Fixtures ───────────────────────────────────────

const SSH_PARAMS: SshParams = {
  host: "example.com",
  port: 22,
  user: "admin",
  password: "testpass-MTProto-XYZ",
};

// Phase 17.1 D-5.5 — 7-step fixture (telemt). Labels берутся из ru.json
// (i18n активирован в beforeEach). STEPS здесь — это уже "translated" array
// который реальный hook возвращает в `steps` поле.
const STEPS = [
  { key: "cleanup_legacy", label: "Очистка старого MTProxy" },
  { key: "download_binary", label: "Скачивание бинаря telemt" },
  { key: "create_user", label: "Создание пользователя" },
  { key: "configure_telemt", label: "Настройка telemt.toml" },
  { key: "start_service", label: "Запуск сервиса" },
  { key: "open_firewall", label: "Открытие порта firewall" },
  { key: "complete", label: "Готово" },
];

const WEB_READY: ProxyWeb = { on: false, link: null, block: null, needs: [], lost: null };

function mkState(statusOverride?: Partial<MtProtoStatus> | null, extras?: Partial<{
  installing: boolean;
  uninstalling: boolean;
  toggling: boolean;
  anyBusy: boolean;
  loading: boolean;
  statusSettled: boolean;
  error: PresentedError | null;
  currentStep: number;
  stepStatus: "active" | "error" | "completed";
  install: ReturnType<typeof vi.fn>;
  requestUninstall: ReturnType<typeof vi.fn>;
  cancelInstall: ReturnType<typeof vi.fn>;
  change: ProxyChange | null;
  changeFailure: PresentedError | null;
  changeKinds: ReturnType<typeof vi.fn>;
  dismissFailure: ReturnType<typeof vi.fn>;
  fixBusy: boolean;
  setFixEnabled: ReturnType<typeof vi.fn>;
  upgradeBusy: boolean;
  upgrade: ReturnType<typeof vi.fn>;
  domainCheck: DomainCheck | null;
  domainChoice: "suggested" | "keep";
  setDomainChoice: ReturnType<typeof vi.fn>;
  checkDomain: ReturnType<typeof vi.fn>;
  reinstallWithDomain: ReturnType<typeof vi.fn>;
  domainBusy: boolean;
  foreignBusy: boolean;
  replaceForeign: ReturnType<typeof vi.fn>;
  reinstallStep: number | null;
}>): MtProtoState {
  const status: MtProtoStatus | null =
    statusOverride === null
      ? null
      : {
          installed: false,
          active: false,
          port: 0,
          secret: "",
          proxy_link: "",
          managedByUs: false,
          legacyMtproxy: false,
          telemtVersion: null,
          fixState: "unknown",
          fixReason: null,
          needsUpgrade: false,
          tlsDomain: "",
          // An installed proxy has MTProto unless the test says otherwise; WEB could be switched on.
          mtprotoOn: Boolean(statusOverride?.installed),
          web: WEB_READY,
          ...(statusOverride ?? {}),
        };

  return {
    status,
    loading: extras?.loading ?? false,
    statusSettled: extras?.statusSettled ?? true,
    error: extras?.error ?? null,
    installing: extras?.installing ?? false,
    uninstalling: extras?.uninstalling ?? false,
    toggling: extras?.toggling ?? false,
    // The hook derives this from every running change; the fixture does the same from its flags.
    anyBusy:
      extras?.anyBusy ??
      Boolean(
        extras?.installing || extras?.change || extras?.uninstalling || extras?.toggling || extras?.fixBusy ||
          extras?.upgradeBusy || extras?.domainBusy || extras?.foreignBusy,
      ),
    currentStep: extras?.currentStep ?? 0,
    stepStatus: extras?.stepStatus ?? "active",
    steps: STEPS,
    load: vi.fn().mockResolvedValue(undefined),
    install: extras?.install ?? vi.fn().mockResolvedValue(undefined),
    requestUninstall: extras?.requestUninstall ?? vi.fn().mockResolvedValue(undefined),
    cancelInstall: extras?.cancelInstall ?? vi.fn().mockResolvedValue(undefined),
    change: extras?.change ?? null,
    changeFailure: extras?.changeFailure ?? null,
    changeKinds: extras?.changeKinds ?? vi.fn().mockResolvedValue(undefined),
    dismissFailure: extras?.dismissFailure ?? vi.fn(),
    sshParams: SSH_PARAMS,
    fixBusy: extras?.fixBusy ?? false,
    setFixEnabled: extras?.setFixEnabled ?? vi.fn().mockResolvedValue(undefined),
    upgradeBusy: extras?.upgradeBusy ?? false,
    upgradeStep: null,
    upgradeFailure: null,
    upgrade: extras?.upgrade ?? vi.fn().mockResolvedValue(undefined),
    forceReinstall: vi.fn().mockResolvedValue(undefined),
    domainCheck: extras?.domainCheck ?? null,
    domainChoice: extras?.domainChoice ?? "suggested",
    setDomainChoice: extras?.setDomainChoice ?? vi.fn(),
    checkDomain: extras?.checkDomain ?? vi.fn().mockResolvedValue(undefined),
    reinstallWithDomain: extras?.reinstallWithDomain ?? vi.fn().mockResolvedValue(undefined),
    domainBusy: extras?.domainBusy ?? false,
    foreignBusy: extras?.foreignBusy ?? false,
    replaceForeign: extras?.replaceForeign ?? vi.fn().mockResolvedValue(undefined),
    reinstallStep: extras?.reinstallStep ?? null,
    installTlsDomain: undefined,
  } as unknown as MtProtoState;
}

// ─── Setup ──────────────────────────────────────────

beforeEach(() => {
  vi.clearAllMocks();
  activityLogSpy.mockClear();
  confirmMock.mockResolvedValue(true);
  void i18n.changeLanguage("ru");
  Object.assign(navigator, {
    clipboard: { writeText: vi.fn().mockResolvedValue(undefined) },
  });
});

// ─── Tests ──────────────────────────────────────────

describe("MtProtoModal", () => {
  // Test 1: install view when not installed
  it("renders_install_view_when_not_installed — port input + Install button visible", () => {
    const state = mkState({ installed: false, active: false });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    expect(screen.getByPlaceholderText("8443")).toBeInTheDocument();
    expect(screen.getByTestId("mtproto-install-button")).toBeInTheDocument();
  });

  // Test 2: configured view when installed
  it("renders_configured_view_when_installed — port + proxy_link + Copy + Uninstall", () => {
    const state = mkState({
      installed: true,
      active: true,
      port: 4443,
      proxy_link: "tg://proxy?server=example.com&port=4443&secret=aabb",
      managedByUs: true,
    });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    // Port number visible in mono
    expect(screen.getByText("4443")).toBeInTheDocument();
    // Proxy link visible — now a read-only <input>, so assert its display value.
    expect(
      screen.getByDisplayValue("tg://proxy?server=example.com&port=4443&secret=aabb"),
    ).toBeInTheDocument();
    // Buttons
    expect(screen.getByRole("button", { name: "Скопировать ссылку MTProto" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /удалить/i })).toBeInTheDocument();
  });

  // Test 3: default port on open = 8443 (Phase 17.1 D-2.3 / D-2.4)
  it("default_port_on_open — port input initialized с 8443 (telemt default)", () => {
    const state = mkState({ installed: false });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    const input = screen.getByPlaceholderText("8443") as HTMLInputElement;
    expect(input.value).toBe("8443");
  });

  // Test 4: install click calls state.install with port number
  it("install_click_calls_state_install_with_port — type 5555 → install called with 5555", async () => {
    const installFn = vi.fn().mockResolvedValue(undefined);
    const state = mkState({ installed: false }, { install: installFn });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    const input = screen.getByPlaceholderText("8443") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "5555" } });
    fireEvent.click(screen.getByRole("switch", { name: "WEB" }));
    fireEvent.click(screen.getByTestId("mtproto-install-button"));
    await waitFor(() => {
      expect(installFn).toHaveBeenCalledWith(5555, false);
    });
  });

  // Test 5: uninstall click calls requestUninstall (confirm dialog)
  it("uninstall_click_confirms_then_calls_state_requestUninstall", async () => {
    const requestUninstall = vi.fn().mockResolvedValue(undefined);
    const state = mkState(
      { installed: true, active: true, port: 4443, proxy_link: "tg://proxy?x=1", managedByUs: true },
      { requestUninstall },
    );
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /удалить/i }));
    await waitFor(() => {
      expect(requestUninstall).toHaveBeenCalledTimes(1);
    });
  });

  // IN-13 / IN-19 (whole-phase review): a copy that fails says so instead of doing nothing.
  it("says when copying the proxy link failed", async () => {
    vi.mocked(navigator.clipboard.writeText).mockRejectedValueOnce(new Error("denied"));
    const state = mkState({
      installed: true,
      active: true,
      port: 4443,
      proxy_link: "tg://proxy?server=example.com&port=4443&secret=deadbeef",
      managedByUs: true,
    });
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
    fireEvent.click(screen.getByRole("button", { name: /скопировать/i }));
    expect(await screen.findByText(i18n.t("errors.copy_failed"))).toBeInTheDocument();
  });

  // Test 6: Copy button writes proxy_link to clipboard
  it("copy_button_writes_to_clipboard — clipboard.writeText called with proxy_link", async () => {
    const proxyLink = "tg://proxy?server=example.com&port=4443&secret=deadbeef";
    const state = mkState({
      installed: true,
      active: true,
      port: 4443,
      proxy_link: proxyLink,
      managedByUs: true,
    });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /скопировать/i }));
    await waitFor(() => {
      expect(navigator.clipboard.writeText).toHaveBeenCalledWith(proxyLink);
    });
  });

  // Test 7: T-03 SOURCE — anti-pattern guard: no early return null before <Modal> in non-comment code
  it("T-03 SOURCE early_return_null_absent — MtProtoModal.tsx has no early return null in code", () => {
    const source = MtProtoModalSource as string;
    // Strip single-line comments and block JSDoc comments, then check no runtime early-return
    const withoutComments = source
      .replace(/\/\*[\s\S]*?\*\//g, "") // remove block comments (JSDoc)
      .replace(/\/\/[^\n]*/g, "");      // remove single-line comments
    expect(withoutComments).not.toMatch(/if\s*\(!isOpen\)\s*return\s+null/);
  });

  // Test 8: D-29 SECURITY — password NEVER in activityLog
  it("D-29 SECURITY no_password_in_activity_log — testpass-MTProto-XYZ absent from log calls", async () => {
    const installFn = vi.fn().mockResolvedValue(undefined);
    const requestUninstall = vi.fn().mockResolvedValue(undefined);
    const proxyLink = "tg://proxy?server=example.com&port=4443&secret=s3cr3t";

    // Phase 1: install flow
    const stateInstall = mkState({ installed: false }, { install: installFn });
    const { unmount } = render(
      <MtProtoModal
        isOpen={true}
        onClose={vi.fn()}
        state={stateInstall}
        sshParams={SSH_PARAMS}
      />,
    );
    const input = screen.getByPlaceholderText("8443") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "4443" } });
    fireEvent.click(screen.getByTestId("mtproto-install-button"));
    await waitFor(() => expect(installFn).toHaveBeenCalled());
    unmount();

    // Phase 2: uninstall flow
    const stateUninstall = mkState(
      { installed: true, active: true, port: 4443, proxy_link: proxyLink, managedByUs: true },
      { requestUninstall },
    );
    const { unmount: unmount2 } = render(
      <MtProtoModal
        isOpen={true}
        onClose={vi.fn()}
        state={stateUninstall}
        sshParams={SSH_PARAMS}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: /удалить/i }));
    await waitFor(() => expect(requestUninstall).toHaveBeenCalled());
    unmount2();

    // Phase 3: copy flow
    const stateCopy = mkState(
      { installed: true, active: true, port: 4443, proxy_link: proxyLink, managedByUs: true },
    );
    render(
      <MtProtoModal
        isOpen={true}
        onClose={vi.fn()}
        state={stateCopy}
        sshParams={SSH_PARAMS}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: /скопировать/i }));
    await waitFor(() => expect(navigator.clipboard.writeText).toHaveBeenCalled());

    // D-29 assertion: password NEVER logged
    expect(activityLogSpy).not.toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("testpass-MTProto-XYZ"),
    );

    // WR-19: the typed SSH host is never logged; the port number stays.
    const lines = activityLogSpy.mock.calls.map((c) => String(c[1]));
    expect(lines).toContain("mtproto.install.start port=4443 web=on");
    expect(lines).toContain("mtproto.uninstall.start");
    expect(lines).toContain("mtproto.link.copied");
    for (const line of lines) {
      expect(line).not.toContain(SSH_PARAMS.host);
      expect(line).not.toContain("host=");
    }
  });

  // Test 9: D-29 SECURITY — proxy_link (contains MTProto secret) NEVER in activityLog
  it("D-29 SECURITY no_proxy_link_in_activity_log — tg://proxy secret absent from log calls", async () => {
    const proxyLink = "tg://proxy?server=example.com&port=4443&secret=s3cr3t";
    const state = mkState({
      installed: true,
      active: true,
      port: 4443,
      proxy_link: proxyLink,
      managedByUs: true,
    });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /скопировать/i }));
    await waitFor(() => expect(navigator.clipboard.writeText).toHaveBeenCalled());

    // D-29: proxy_link content NEVER appears in activityLog (contains MTProto secret)
    expect(activityLogSpy).not.toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("tg://proxy"),
    );
  });

  // ─── E-14 (09-08): another attempt goes through the same port check, never with port 0 ───

  it("E-14: after a failed install a cleared port is refused, not sent as 0", () => {
    const install = vi.fn().mockResolvedValue(undefined);
    const state = mkState({ installed: false }, { error: { text: "network down" }, install });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    fireEvent.change(screen.getByPlaceholderText("8443"), { target: { value: "" } });
    fireEvent.click(screen.getByTestId("mtproto-install-button"));

    expect(screen.getByText(i18n.t("server.service.mtproto.port_validation_error"))).toBeVisible();
    expect(install).not.toHaveBeenCalled();
  });

  it("E-14 positive control: another attempt takes the port that stands in the field", () => {
    const install = vi.fn().mockResolvedValue(undefined);
    const state = mkState({ installed: false }, { error: { text: "network down" }, install });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    fireEvent.change(screen.getByPlaceholderText("8443"), { target: { value: "9443" } });
    fireEvent.click(screen.getByTestId("mtproto-install-button"));
    expect(install).toHaveBeenCalledWith(9443, true);
  });

  // ─── 09-25: footer standard (owner §6) ───

  // Configured-view footer carries NO labeled «Закрыть» text button — the
  // corner × is the close affordance instead (F18 / owner §6.5).
  it("09-25 configured footer has NO «Закрыть» text button", () => {
    const state = mkState({
      installed: true,
      active: true,
      port: 4443,
      proxy_link: "tg://proxy?x=1",
      managedByUs: true,
    });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    // The corner × uses aria-label buttons.close ("Закрыть") — so query the
    // labeled FOOTER button specifically: a button whose visible TEXT is
    // «Закрыть». The corner × has no text content.
    const labeledClose = screen
      .queryAllByRole("button")
      .filter((b) => b.textContent?.trim() === i18n.t("buttons.close"));
    expect(labeledClose).toHaveLength(0);
  });

  // Canonical corner × is present (queryable by its close aria-label).
  it("09-25 renders the canonical corner close button", () => {
    const state = mkState({ installed: true, active: true, port: 4443, proxy_link: "tg://proxy?x=1", managedByUs: true });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    expect(
      screen.getByRole("button", { name: i18n.t("buttons.close") }),
    ).toBeInTheDocument();
  });

  // ─── 18-UAT: point of no return (cancel only before start_service) ───

  it("18-UAT cancelable stage (before start_service): Cancel enabled, close × disabled", () => {
    // currentStep 1 = download_binary → before start_service (idx 4): cancelable.
    const state = mkState({}, { installing: true, currentStep: 1 });
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
    expect(screen.getByTestId("mtproto-cancel-install-button")).toBeEnabled();
    // The corner × stays VISIBLE but DISABLED during install (canonical in-flight pattern).
    expect(screen.getByRole("button", { name: i18n.t("buttons.close") })).toBeDisabled();
  });

  it("18-UAT point of no return (start_service on): Cancel disabled, close × disabled", () => {
    // currentStep 4 = start_service → the proxy is up, install is committed.
    const state = mkState({}, { installing: true, currentStep: 4 });
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
    // «Отмена» stays visible but goes disabled — no separate «finalizing» label.
    expect(screen.getByTestId("mtproto-cancel-install-button")).toBeDisabled();
    expect(screen.getByRole("button", { name: i18n.t("buttons.close") })).toBeDisabled();
  });

  // ─── 18-UAT: friendly error mapping ───

  it("18-UAT the modal shows the friendly download-failed text, not the raw code", () => {
    const friendly = i18n.t("server.service.mtproto.errors.TELEMT_DOWNLOAD_FAILED");
    const state = mkState({}, { error: { text: friendly } });
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
    expect(screen.getByText(friendly)).toBeVisible();
    expect(screen.queryByText("TELEMT_DOWNLOAD_FAILED")).not.toBeInTheDocument();
  });

  it("FIX-03 the inline error shows the sentence and a copy button, never the raw detail", () => {
    const state = mkState({}, {
      error: {
        text: "Не удалось запустить прокси",
        detail: "Job for telemt.service failed",
      },
    });
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("Не удалось запустить прокси")).toBeVisible();
    expect(
      screen.getByRole("button", { name: i18n.t("errors.copy_details") }),
    ).toBeVisible();
    expect(screen.queryByText(/telemt\.service/)).not.toBeInTheDocument();
  });

  it("FIX-03 an inline error without detail has no copy button", () => {
    const state = mkState({}, { error: { text: "Не удалось запустить прокси" } });
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
    expect(
      screen.queryByRole("button", { name: i18n.t("errors.copy_details") }),
    ).not.toBeInTheDocument();
  });

  // G-39-13: stopping is reversible, so the stop control is variant=secondary; when inactive
  // the start control is variant=primary (solid teal). The only red control is «Удалить».
  it("09-25 stop=secondary when active", () => {
    const state = mkState({ installed: true, active: true, port: 4443, proxy_link: "tg://proxy?x=1", managedByUs: true });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    expect(screen.getByTestId("mtproto-stop-button")).toHaveAttribute("data-variant", "secondary");
  });

  it("09-25 start=primary when inactive", () => {
    const state = mkState({ installed: true, active: false, port: 4443, managedByUs: true });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    expect(screen.getByTestId("mtproto-start-button")).toHaveAttribute("data-variant", "primary");
  });

  // Test 10: port validation rejects out-of-range
  it("port_validation_rejects_out_of_range — invalid port 100 does NOT call state.install", async () => {
    const installFn = vi.fn().mockResolvedValue(undefined);
    const state = mkState({ installed: false }, { install: installFn });
    render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />,
    );
    const input = screen.getByPlaceholderText("8443") as HTMLInputElement;
    // Enter out-of-range port
    fireEvent.change(input, { target: { value: "100" } });
    fireEvent.click(screen.getByTestId("mtproto-install-button"));
    // install should NOT be called — validation fails
    await waitFor(() => {
      expect(installFn).not.toHaveBeenCalled();
    });
    // Validation error message visible
    expect(screen.getByRole("alert")).toBeInTheDocument();
  });
});

// Phase 37 (D-18): the window actions sit in Modal's pinned footer, same buttons and handlers.
describe("MtProtoModal pinned footer", () => {
  it("keeps Uninstall and Stop in the footer of a running proxy, the title in the header", async () => {
    const requestUninstall = vi.fn().mockResolvedValue(undefined);
    const state = mkState(
      { installed: true, active: true, port: 4443, proxy_link: "tg://proxy?x=1", managedByUs: true },
      { requestUninstall },
    );
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);

    const footer = await screen.findByTestId("modal-footer");
    expect(within(footer).getByTestId("mtproto-stop-button")).toHaveAttribute("data-variant", "secondary");
    const uninstall = within(footer).getByRole("button", { name: i18n.t("server.service.mtproto.uninstall") });
    expect(uninstall).toHaveAttribute("data-variant", "danger-outline");
    fireEvent.click(uninstall);
    await waitFor(() => expect(requestUninstall).toHaveBeenCalledTimes(1));
    expect(within(screen.getByTestId("modal-header")).getByRole("heading", { level: 2 })).toHaveTextContent(
      "Прокси для Telegram",
    );
    expect(within(screen.getByTestId("modal-body")).queryByTestId("mtproto-stop-button")).not.toBeInTheDocument();
  });

  it("G-39-13: Uninstall is the only red control in the footer, for a running and a stopped proxy", async () => {
    const running = mkState({ installed: true, active: true, port: 4443, proxy_link: "tg://proxy?x=1", managedByUs: true });
    const { unmount } = render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={running} sshParams={SSH_PARAMS} />,
    );
    const redOf = (footer: HTMLElement) =>
      within(footer)
        .getAllByRole("button")
        .filter((b) => (b.getAttribute("data-variant") ?? "").startsWith("danger"))
        .map((b) => b.textContent);
    expect(redOf(await screen.findByTestId("modal-footer"))).toEqual([i18n.t("server.service.mtproto.uninstall")]);
    unmount();
    render(
      <MtProtoModal
        isOpen={true}
        onClose={vi.fn()}
        state={mkState({ installed: true, active: false, port: 4443, managedByUs: true })}
        sshParams={SSH_PARAMS}
      />,
    );
    const footer = await screen.findByTestId("modal-footer");
    expect(redOf(footer)).toEqual([i18n.t("server.service.mtproto.uninstall")]);
    expect(within(footer).getByTestId("mtproto-start-button")).toHaveAttribute("data-variant", "primary");
  });

  it("keeps Start in the footer of a stopped proxy", async () => {
    const state = mkState({ installed: true, active: false, port: 4443, managedByUs: true });
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);

    expect(within(await screen.findByTestId("modal-footer")).getByTestId("mtproto-start-button")).toBeEnabled();
  });

  it("keeps Install in the footer before installation", async () => {
    const { unmount } = render(
      <MtProtoModal isOpen={true} onClose={vi.fn()} state={mkState({ installed: false })} sshParams={SSH_PARAMS} />,
    );
    expect(within(await screen.findByTestId("modal-footer")).getByTestId("mtproto-install-button")).toHaveTextContent(
      i18n.t("server.service.mtproto.install"),
    );
    unmount();
  });

  it("keeps the cancel-install button in the footer while installing", async () => {
    const state = mkState({}, { installing: true, currentStep: 1 });
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);

    const footer = await screen.findByTestId("modal-footer");
    expect(within(footer).getByTestId("mtproto-cancel-install-button")).toBeEnabled();
    expect(within(footer).queryByTestId("mtproto-install-button")).not.toBeInTheDocument();
  });

  it("scrolls the body, not the panel", async () => {
    const state = mkState({ installed: true, active: true, port: 4443, proxy_link: "tg://proxy?x=1", managedByUs: true });
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);

    await screen.findByTestId("modal-footer");
    expect(screen.getByTestId("modal-body")).toHaveClass("overflow-y-auto");
  });
});

// Phase 39 (D-06, MTP-02, G-39-13): the connection fix is one row with its switch in plain sight.
describe("MtProtoModal connection fix (D-06, G-39-13)", () => {
  const FIX_SUMMARY = "Ограничивает частоту новых подключений и сбрасывает зависшие.";
  // Read after the file-level beforeEach has switched the language to Russian.
  let ROW = "";
  let ADVANCED = "";
  beforeEach(() => {
    ROW = i18n.t("server.service.mtproto.fix.row");
    ADVANCED = i18n.t("server.service.mtproto.advanced_title");
  });

  function renderConfigured(
    status: Partial<MtProtoStatus>,
    extras?: Parameters<typeof mkState>[1],
  ) {
    const state = mkState(
      { installed: true, active: true, port: 4443, proxy_link: "tg://proxy?x=1", managedByUs: true, ...status },
      extras,
    );
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
    return state;
  }

  it("shows the fix switch checked and visible at once when the fix is on, with no «Дополнительно» and no chip", () => {
    renderConfigured({ fixState: "on" });
    const row = screen.getByTestId("mtproto-fix-row");
    expect(row).toBeVisible();
    expect(within(row).getByText(ROW)).toBeVisible();
    expect(within(row).getByText(FIX_SUMMARY)).toBeVisible();
    expect(within(row).getByRole("switch", { name: ROW })).toBeChecked();
    expect(screen.queryByText(ADVANCED)).not.toBeInTheDocument();
    expect(screen.queryByText("Включено")).not.toBeInTheDocument();
  });

  it("asks the hook to switch the fix off when the switch is clicked, with no confirm", () => {
    const setFixEnabled = vi.fn().mockResolvedValue(undefined);
    renderConfigured({ fixState: "on" }, { setFixEnabled });
    fireEvent.click(screen.getByRole("switch", { name: ROW }));
    expect(setFixEnabled).toHaveBeenCalledWith(false);
    expect(confirmMock).not.toHaveBeenCalled();
  });

  it("shows an unchecked switch and no chip when the fix is off, and the switch turns it on again", () => {
    const setFixEnabled = vi.fn().mockResolvedValue(undefined);
    renderConfigured({ fixState: "off" }, { setFixEnabled });
    const toggle = screen.getByRole("switch", { name: ROW });
    expect(toggle).not.toBeChecked();
    expect(screen.queryByText("Выключено")).not.toBeInTheDocument();
    fireEvent.click(toggle);
    expect(setFixEnabled).toHaveBeenCalledWith(true);
  });

  it.each([
    ["nft_missing", "На сервере не нашлось nftables, и установить его не удалось. Прокси работает, но без исправления."],
    ["apply_failed", "Исправление не удалось применить, прокси работает без него. Выключите и снова включите переключатель."],
  ] as const)("a fix that was not applied (%s) shows its reason as the row description", (reason, text) => {
    renderConfigured({ fixState: "not_applied", fixReason: reason });
    const row = screen.getByTestId("mtproto-fix-row");
    expect(within(row).getByText(text)).toBeVisible();
    expect(within(row).queryByText(FIX_SUMMARY)).not.toBeInTheDocument();
    expect(within(row).getByRole("switch", { name: ROW })).not.toBeChecked();
    expect(screen.queryByText("Не применено")).not.toBeInTheDocument();
    expect(screen.queryByText(/Дополнительно/)).not.toBeInTheDocument();
  });

  it("shows the switch busy in place while the hook applies the change", () => {
    renderConfigured({ fixState: "on" }, { fixBusy: true });
    const toggle = screen.getByRole("switch", { name: ROW });
    expect(toggle).toBeChecked();
    expect(toggle).toHaveAttribute("aria-busy", "true");
  });

  it("disables the switch while another server change runs", () => {
    renderConfigured({ fixState: "on" }, { toggling: true });
    expect(screen.getByRole("switch", { name: ROW })).toBeDisabled();
  });

  it("renders no fix row when the state is unknown", () => {
    renderConfigured({ fixState: "unknown" });
    expect(screen.queryByTestId("mtproto-fix-row")).not.toBeInTheDocument();
    expect(screen.queryByRole("switch", { name: ROW })).not.toBeInTheDocument();
  });

  it("renders no fix row for a proxy the app did not install", () => {
    renderConfigured({ fixState: "on", managedByUs: false });
    expect(screen.queryByTestId("mtproto-fix-row")).not.toBeInTheDocument();
    expect(screen.queryByRole("switch", { name: ROW })).not.toBeInTheDocument();
  });

  it("puts the MEKO credit after the fix row in the configured view", () => {
    renderConfigured({ fixState: "on" });
    const fixRow = screen.getByTestId("mtproto-fix-row");
    const credit = screen.getByTestId("mtproto-credit");
    expect(fixRow.compareDocumentPosition(credit) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(screen.getByRole("button", { name: "Открыть репозиторий MEKO в браузере" })).toBeVisible();
  });

  // 39-UI-SPEC C1 (G-39-31): a row with a one- or two-line description centres its control on the
  // whole text block; only a three-line row pins it to the title (`self-start`).
  it("C1: the switch is centred on its two-line row, not pinned to the title line", () => {
    renderConfigured({ fixState: "on" });
    const control = screen.getByRole("switch", { name: ROW });
    expect(control.closest("div[class*='self-start']")).toBeNull();
    expect(control.closest("[data-testid='mtproto-fix-row'] > div")?.className).toContain("items-center");
  });

  it("C1: the port value is centred on its two-line row, not pinned to the title line", () => {
    renderConfigured({ fixState: "on", port: 4443 });
    const value = screen.getByText("4443");
    expect(value.closest("div[class*='self-start']")).toBeNull();
    expect(value.parentElement?.parentElement?.className).toContain("items-center");
  });
});

// Phase 39 (D-10, D-11, D-12, MTP-04): blocked-port hint, MEKO credit, uninstall wording.
describe("MtProtoModal port hint and MEKO credit", () => {
  const REPO = "https://github.com/Mekotofeuka/MTPROTO_FIX_By_MEKO";
  const CREDIT = "Используется модифицированный метод MEKO.";
  const HINT = "Если Telegram не подключается, переустановите прокси на другом порту, например 9443.";

  function renderConfigured() {
    render(
      <MtProtoModal
        isOpen={true}
        onClose={vi.fn()}
        state={mkState({ installed: true, active: true, port: 4443, proxy_link: "tg://proxy?x=1", managedByUs: true })}
        sshParams={SSH_PARAMS}
      />,
    );
  }

  it("D-10 / G-39-13: the port row carries the blocked-port hint as its visible description, with no port-change control", () => {
    renderConfigured();
    const hint = screen.getByText(HINT);
    expect(hint).toBeVisible();
    // Label, hint and value share one row.
    const row = hint.parentElement?.parentElement as HTMLElement;
    expect(within(row).getByText(i18n.t("server.service.mtproto.port_label"))).toBeVisible();
    expect(within(row).getByText("4443")).toBeVisible();
    expect(screen.queryByRole("spinbutton")).not.toBeInTheDocument();
  });

  it("G-39-13: the old long hint paragraph is gone", () => {
    renderConfigured();
    expect(screen.queryByText(/Никакие настройки сервера/)).not.toBeInTheDocument();
  });

  it("G-39-20 (owner rule 5): orders the configured view: notice, link, fix row, port row, domain row, credit", () => {
    const state = mkState(
      {
        installed: true,
        active: true,
        port: 8443,
        proxy_link: "tg://proxy?x=1",
        managedByUs: true,
        fixState: "on",
        needsUpgrade: true,
      },
      { domainCheck: { result: "unsupported", domain: "vpn.example.com", suggestedDomain: "front.example.org", isIp: false } },
    );
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
    const chain = [
      screen.getByTestId("mtproto-upgrade-notice"),
      screen.getByTestId("mtproto-proxy-link"),
      screen.getByTestId("mtproto-fix-row"),
      screen.getByText(HINT),
      screen.getByTestId("domain-check-existing"),
      screen.getByTestId("mtproto-credit"),
    ];
    for (let i = 0; i < chain.length - 1; i += 1) {
      expect(chain[i].compareDocumentPosition(chain[i + 1]) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    }
  });

  it("G-39-20: the stopped line is one short sentence and comes before the fix and port rows", () => {
    render(
      <MtProtoModal
        isOpen={true}
        onClose={vi.fn()}
        state={mkState({ installed: true, active: false, port: 4443, managedByUs: true })}
        sshParams={SSH_PARAMS}
      />,
    );
    const banner = screen.getByTestId("mtproto-stopped-banner");
    expect(banner).toHaveTextContent("Прокси установлен, но не запущен.");
    expect(banner.compareDocumentPosition(screen.getByText(HINT)) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("G-39-20 (owner rule 5): with no notice the first row of the body is MTProto with its link", () => {
    render(
      <MtProtoModal
        isOpen={true}
        onClose={vi.fn()}
        state={mkState({ installed: true, active: true, port: 4443, proxy_link: "tg://proxy?x=1", managedByUs: true })}
        sshParams={SSH_PARAMS}
      />,
    );
    const words = screen.getByTestId("modal-body").textContent ?? "";
    expect(words.startsWith("MTProto")).toBe(true);
    const link = screen.getByTestId("mtproto-proxy-link");
    const web = screen.getByRole("switch", { name: "WEB" });
    expect(link.compareDocumentPosition(web) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("does not show the blocked-port hint before the proxy is installed", () => {
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={mkState({ installed: false })} sshParams={SSH_PARAMS} />);
    expect(screen.queryByText(HINT)).not.toBeInTheDocument();
  });

  it("D-12: credits the modified MEKO method in one line in the configured view", () => {
    renderConfigured();
    expect(screen.getByTestId("mtproto-credit")).toBeVisible();
    expect(screen.getByTestId("mtproto-credit")).toHaveTextContent(CREDIT);
    expect(screen.getByTestId("mtproto-credit").tagName).toBe("P");
  });

  it("D-12: shows the same credit in the install flow", () => {
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={mkState({ installed: false })} sshParams={SSH_PARAMS} />);
    expect(screen.getByTestId("mtproto-credit")).toHaveTextContent(CREDIT);
  });

  it("D-12: the credit is the last element of the body", () => {
    renderConfigured();
    const body = screen.getByTestId("modal-body");
    const credit = screen.getByTestId("mtproto-credit");
    expect(body.lastElementChild?.contains(credit) || body.lastElementChild === credit).toBe(true);
  });

  it("opens the MEKO repository through the https-only opener", () => {
    renderConfigured();
    const link = screen.getByRole("button", { name: "Открыть репозиторий MEKO в браузере" });
    expect(link).toBeVisible();
    fireEvent.click(link);
    expect(openLinkSpy).toHaveBeenCalledWith(REPO);
  });

  it("keeps the credit link out of the activity log", () => {
    renderConfigured();
    fireEvent.click(screen.getByRole("button", { name: "Открыть репозиторий MEKO в браузере" }));
    expect(activityLogSpy).not.toHaveBeenCalled();
  });

  it("D-11: the uninstall dialog names the firewall rules of MTProto", () => {
    expect(i18n.t("server.uninstall.components.mtproto")).toBe("Прокси для Telegram и его правила брандмауэра");
    void i18n.changeLanguage("en");
    expect(i18n.t("server.uninstall.components.mtproto")).toBe("Telegram proxy and its firewall rules");
  });

  // ─── Phase 39 (D-07): the upgrade notice in the configured view ───

  const OLD_PROXY = {
    installed: true,
    active: true,
    port: 8443,
    proxy_link: "tg://proxy?server=example.com&port=8443&secret=ee00",
    managedByUs: true,
    needsUpgrade: true,
  } as const;

  it("D-07: an app-installed proxy that needs the upgrade shows the notice at the top", () => {
    const upgrade = vi.fn().mockResolvedValue(undefined);
    render(
      <MtProtoModal
        isOpen={true}
        onClose={vi.fn()}
        state={mkState(OLD_PROXY, { upgrade })}
        sshParams={SSH_PARAMS}
      />,
    );
    const notice = screen.getByTestId("mtproto-upgrade-notice");
    expect(notice).toBeVisible();
    const body = screen.getByTestId("modal-body");
    expect(body.firstElementChild?.contains(notice) || body.firstElementChild === notice).toBe(true);
    fireEvent.click(within(notice).getByRole("button", { name: "Обновить прокси" }));
    expect(upgrade).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["a foreign proxy", { managedByUs: false }],
    ["an up-to-date proxy", { needsUpgrade: false }],
  ])("E1 empty: %s gets no notice", (_name, override) => {
    render(
      <MtProtoModal
        isOpen={true}
        onClose={vi.fn()}
        state={mkState({ ...OLD_PROXY, ...override })}
        sshParams={SSH_PARAMS}
      />,
    );
    expect(screen.queryByTestId("mtproto-upgrade-notice")).not.toBeInTheDocument();
  });

  it("T-39-43: while the upgrade runs the close button, Escape and «Удалить» are disabled", () => {
    const onClose = vi.fn();
    render(
      <MtProtoModal
        isOpen={true}
        onClose={onClose}
        state={mkState(OLD_PROXY, { upgradeBusy: true })}
        sshParams={SSH_PARAMS}
      />,
    );
    expect(screen.getByRole("button", { name: i18n.t("buttons.close") })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Удалить" })).toBeDisabled();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
  });
});

// ─── Phase 39 (D-05): the domain check in the modal ───

describe("MtProtoModal — domain check (D-05)", () => {
  const UNSUPPORTED: DomainCheck = {
    result: "unsupported",
    domain: "vpn.example.com",
    suggestedDomain: "ozon.ru",
    isIp: false,
  };
  const MANAGED = {
    installed: true,
    active: true,
    port: 8443,
    proxy_link: "tg://proxy?server=example.com&port=8443&secret=ee00",
    managedByUs: true,
    fixState: "on",
    telemtVersion: "3.4.11",
  } as const;

  function renderModal(state: MtProtoState, isOpen = true) {
    return render(<MtProtoModal isOpen={isOpen} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
  }

  it("opening the install flow runs the check once and shows the block under the port field", () => {
    const checkDomain = vi.fn().mockResolvedValue(undefined);
    renderModal(mkState({ installed: false }, { checkDomain, domainCheck: UNSUPPORTED }));
    expect(checkDomain).toHaveBeenCalledTimes(1);
    const recommended = screen.getByRole("radio", { name: "Использовать ozon.ru (рекомендуем)" });
    expect(recommended).toBeChecked();
    const port = screen.getByPlaceholderText("8443");
    expect(port.compareDocumentPosition(recommended) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("a closed modal runs no check", () => {
    const checkDomain = vi.fn().mockResolvedValue(undefined);
    renderModal(mkState({ installed: false }, { checkDomain }), false);
    expect(checkDomain).not.toHaveBeenCalled();
  });

  it("choosing to keep the typed domain reports the choice", () => {
    const setDomainChoice = vi.fn();
    renderModal(mkState({ installed: false }, { domainCheck: UNSUPPORTED, setDomainChoice }));
    fireEvent.click(screen.getByRole("radio", { name: "Оставить vpn.example.com" }));
    expect(setDomainChoice).toHaveBeenCalledWith("keep");
  });

  it("the retry of an unknown result checks again", () => {
    const checkDomain = vi.fn().mockResolvedValue(undefined);
    renderModal(
      mkState({ installed: false }, { checkDomain, domainCheck: { ...UNSUPPORTED, result: "unknown" } }),
    );
    expect(checkDomain).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "Проверить домен ещё раз" }));
    expect(checkDomain).toHaveBeenCalledTimes(2);
  });

  it.each(["checking", "supported", "unsupported", "unknown"] as const)(
    "Install stays enabled while the result is %s",
    (result) => {
      renderModal(mkState({ installed: false }, { domainCheck: { ...UNSUPPORTED, result } }));
      expect(screen.getByTestId("mtproto-install-button")).toBeEnabled();
    },
  );

  it("an app-installed proxy is checked once per open and shows the domain row after the fix row", () => {
    const checkDomain = vi.fn().mockResolvedValue(undefined);
    renderModal(mkState(MANAGED, { checkDomain, domainCheck: UNSUPPORTED }));
    expect(checkDomain).toHaveBeenCalledTimes(1);
    expect(screen.getByText("Домен маскировки")).toBeVisible();
    expect(screen.getByTestId("domain-check-domain")).toHaveTextContent("vpn.example.com");
    const fixRow = screen.getByTestId("mtproto-fix-row");
    const domainRow = screen.getByTestId("domain-check-existing");
    const credit = screen.getByTestId("mtproto-credit");
    expect(fixRow.compareDocumentPosition(domainRow) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(domainRow.compareDocumentPosition(credit) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(screen.queryAllByRole("radio")).toHaveLength(0);
  });

  it("a supported domain adds no domain row to the configured view", () => {
    renderModal(mkState(MANAGED, { domainCheck: { ...UNSUPPORTED, result: "supported" } }));
    expect(screen.queryByText("Домен маскировки")).not.toBeInTheDocument();
  });

  it("a proxy the app did not install is not checked and has no domain row", () => {
    const checkDomain = vi.fn().mockResolvedValue(undefined);
    renderModal(mkState({ ...MANAGED, managedByUs: false }, { checkDomain, domainCheck: UNSUPPORTED }));
    expect(checkDomain).not.toHaveBeenCalled();
    expect(screen.queryByText("Домен маскировки")).not.toBeInTheDocument();
  });

  it("«Переустановить с другим доменом» hands over to the hook action (the confirm lives there)", () => {
    const reinstallWithDomain = vi.fn().mockResolvedValue(undefined);
    renderModal(mkState(MANAGED, { domainCheck: UNSUPPORTED, reinstallWithDomain }));
    fireEvent.click(screen.getByRole("button", { name: "Переустановить с другим доменом" }));
    expect(reinstallWithDomain).toHaveBeenCalledTimes(1);
  });

  it("while the domain reinstall runs the close button, Escape and «Удалить» are disabled", () => {
    const onClose = vi.fn();
    render(
      <MtProtoModal
        isOpen={true}
        onClose={onClose}
        state={mkState(MANAGED, { domainCheck: UNSUPPORTED, domainBusy: true })}
        sshParams={SSH_PARAMS}
      />,
    );
    expect(screen.getByRole("button", { name: i18n.t("buttons.close") })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Удалить" })).toBeDisabled();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
  });
});

// The real hook and the real modal together: the danger confirm gates the link-changing reinstall.
describe("MtProtoModal with the real hook — changing the domain of an installed proxy (T-39-58)", () => {
  const mockInvoke = vi.mocked(invoke) as unknown as ReturnType<typeof vi.fn>;
  const PROXY = {
    installed: true,
    active: true,
    port: 8443,
    secret: "ee00",
    proxy_link: "tg://proxy?server=example.com&port=8443&secret=ee00",
    managedByUs: true,
    telemtVersion: "3.4.11",
    fixState: "on",
    fixReason: null,
    needsUpgrade: false,
    tlsDomain: "vpn.example.com",
    mtprotoOn: true,
    web: WEB_READY,
  };

  function Connected() {
    const state = useMtProtoState(SSH_PARAMS, vi.fn());
    return <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />;
  }

  function reinstallCalls() {
    return mockInvoke.mock.calls.filter((c) => c[0] === "mtproto_reinstall_clean");
  }

  beforeEach(() => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") return PROXY;
      if (cmd === "mtproto_check_domain") {
        return { domain: "vpn.example.com", result: "unsupported", suggestedDomain: "ozon.ru", isIp: false };
      }
      if (cmd === "mtproto_reinstall_clean") return { ...PROXY, tlsDomain: "ozon.ru" };
      return null;
    });
  });

  it("the modal runs the check on open and the row appears for an unsupported domain", async () => {
    render(<Connected />);
    expect(await screen.findByText("Домен маскировки")).toBeVisible();
    expect(mockInvoke.mock.calls.filter((c) => c[0] === "mtproto_check_domain")).toHaveLength(1);
  });

  it("declining the domain change in the danger dialog calls nothing", async () => {
    confirmMock.mockResolvedValueOnce(false);
    render(<Connected />);
    fireEvent.click(await screen.findByRole("button", { name: "Переустановить с другим доменом" }));
    await waitFor(() => expect(confirmMock).toHaveBeenCalledTimes(1));
    expect(confirmMock).toHaveBeenCalledWith(
      expect.objectContaining({
        variant: "danger",
        title: "Переустановить с другим доменом?",
        confirmText: "Переустановить прокси",
      }),
    );
    expect(confirmMock.mock.calls[0][0]).not.toHaveProperty("cancelText");
    expect(reinstallCalls()).toHaveLength(0);
  });

  it("confirming reinstalls on the same port with the suggested domain", async () => {
    render(<Connected />);
    fireEvent.click(await screen.findByRole("button", { name: "Переустановить с другим доменом" }));
    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith(
        "mtproto_reinstall_clean",
        expect.objectContaining({ mtprotoPort: 8443, tlsDomain: "ozon.ru" }),
      ),
    );
  });

  it("D-29: no domain reaches the activity log", async () => {
    render(<Connected />);
    fireEvent.click(await screen.findByRole("button", { name: "Переустановить с другим доменом" }));
    await waitFor(() => expect(reinstallCalls()).toHaveLength(1));
    const logged = JSON.stringify(activityLogSpy.mock.calls);
    expect(logged).not.toContain("vpn.example.com");
    expect(logged).not.toContain("ozon.ru");
  });
});

// ─── Phase 39 (D-09): a proxy the app did not install ───

describe("MtProtoModal — proxy installed outside the app (D-09)", () => {
  const FOREIGN = {
    installed: true,
    active: true,
    port: 8443,
    proxy_link: "tg://proxy?server=example.com&port=8443&secret=ee00",
    managedByUs: false,
    needsUpgrade: true,
  } as const;
  const NOTE = "Этот прокси установлен не из приложения.";
  const footerButtons = () =>
    within(screen.getByTestId("modal-footer"))
      .getAllByRole("button")
      .map((b) => b.textContent?.trim());

  function renderModal(state: MtProtoState) {
    return render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
  }

  it("G-39-20: the body shows one short info notice with no button, and no upgrade notice", () => {
    renderModal(mkState(FOREIGN));
    const body = screen.getByTestId("modal-body");
    expect(within(body).getByText(NOTE)).toBeVisible();
    expect(within(body).queryByRole("button", { name: "Заменить прокси" })).not.toBeInTheDocument();
    expect(within(screen.getByTestId("mtproto-foreign")).queryByRole("button")).not.toBeInTheDocument();
    expect(screen.queryByTestId("mtproto-upgrade-notice")).not.toBeInTheDocument();
    expect(screen.queryByTestId("mtproto-fix-row")).not.toBeInTheDocument();
  });

  it("G-39-46: the footer of a foreign proxy is exactly «Заменить прокси»", () => {
    renderModal(mkState(FOREIGN));
    expect(footerButtons()).toEqual(["Заменить прокси"]);
    expect(screen.getByTestId("mtproto-replace-foreign-button")).toBeVisible();
    expect(screen.getByTestId("mtproto-replace-foreign-button")).toBeEnabled();
  });

  it("G-39-46: a stopped foreign proxy has the same one-button footer, no Start", () => {
    renderModal(mkState({ ...FOREIGN, active: false }));
    expect(footerButtons()).toEqual(["Заменить прокси"]);
  });

  it("G-39-46: the one footer button sits in the right-aligned branch, not the full-width stack", () => {
    renderModal(mkState(FOREIGN));
    const footer = screen.getByTestId("modal-footer");
    const button = screen.getByTestId("mtproto-replace-foreign-button");
    expect(button.closest(".justify-end")).not.toBeNull();
    expect(footer.querySelector(".flex-col-reverse")).toBeNull();
  });

  it("G-39-46 (T-39-222): no link row, no skeleton, no credit and no port hint; the port stays", () => {
    renderModal(mkState(FOREIGN));
    expect(screen.queryByTestId("mtproto-proxy-link")).not.toBeInTheDocument();
    expect(screen.queryByTestId("mtproto-proxy-link-skeleton")).not.toBeInTheDocument();
    expect(screen.queryByText("Получаем ссылку от прокси…")).not.toBeInTheDocument();
    expect(screen.queryByTestId("mtproto-credit")).not.toBeInTheDocument();
    expect(screen.queryByText(/на другом порту/)).not.toBeInTheDocument();
    expect(screen.getByText("Порт")).toBeVisible();
    expect(screen.getByText("8443")).toBeVisible();
    expect(screen.getByTestId("mtproto-foreign")).toBeVisible();
  });

  it("a port nobody could read is not shown as 0", () => {
    renderModal(mkState({ ...FOREIGN, port: 0 }));
    expect(screen.getByTestId("mtproto-foreign")).toBeVisible();
    expect(screen.queryByText("Порт")).not.toBeInTheDocument();
  });

  it("G-39-46: a foreign proxy without a link yet shows no skeleton either", () => {
    renderModal(mkState({ ...FOREIGN, proxy_link: "" }));
    expect(screen.queryByTestId("mtproto-proxy-link-skeleton")).not.toBeInTheDocument();
  });

  it("the footer click hands over to the hook action (probe and confirm live there)", () => {
    const replaceForeign = vi.fn().mockResolvedValue(undefined);
    renderModal(mkState(FOREIGN, { replaceForeign }));
    fireEvent.click(screen.getByTestId("mtproto-replace-foreign-button"));
    expect(replaceForeign).toHaveBeenCalledTimes(1);
  });

  it("owner rule 9: during the replacement the button shows its spinner, is disabled, and so is the close button", () => {
    renderModal(mkState(FOREIGN, { foreignBusy: true }));
    const replace = screen.getByTestId("mtproto-replace-foreign-button");
    expect(replace).toBeDisabled();
    expect(replace.querySelector("svg.animate-spin")).not.toBeNull();
    expect(footerButtons()).toEqual(["Заменить прокси"]);
    expect(screen.getByRole("button", { name: i18n.t("buttons.close") })).toBeDisabled();
  });

  it.each([
    ["an upgrade", { upgradeBusy: true }],
    ["a fix change", { fixBusy: true }],
    ["a domain reinstall", { domainBusy: true }],
    ["a start or stop", { toggling: true }],
    ["an uninstall", { uninstalling: true }],
  ])("T-39-181: during %s the footer action of a foreign proxy is not clickable", (_name, extras) => {
    renderModal(mkState(FOREIGN, extras));
    const footer = within(screen.getByTestId("modal-footer"));
    for (const button of footer.getAllByRole("button")) {
      expect(button).toBeDisabled();
    }
  });

  it("T-39-181: nothing running leaves the footer action enabled", () => {
    renderModal(mkState(FOREIGN));
    const footer = within(screen.getByTestId("modal-footer"));
    for (const button of footer.getAllByRole("button")) {
      expect(button).toBeEnabled();
    }
  });

  it("a running replacement shows its install step", () => {
    renderModal(mkState(FOREIGN, { foreignBusy: true, reinstallStep: 2 }));
    const running = screen.getAllByRole("listitem").filter((row) => row.getAttribute("aria-current") === "step");
    expect(running).toHaveLength(1);
    expect(running[0]).toHaveTextContent(STEPS[2].label);
  });

  it.each([
    ["an app-installed proxy", { managedByUs: true }],
    ["a remembered guess that was not read from the server", { fromCache: true }],
  ])("%s gets no foreign banner", (_name, override) => {
    renderModal(mkState({ ...FOREIGN, ...override }));
    expect(screen.queryByText(NOTE)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Заменить прокси" })).not.toBeInTheDocument();
  });

  it("no proxy at all gets no foreign banner", () => {
    renderModal(mkState({ installed: false }));
    expect(screen.queryByText(NOTE)).not.toBeInTheDocument();
  });

  it("a foreign proxy is not checked for the iPhone domain", () => {
    const checkDomain = vi.fn().mockResolvedValue(undefined);
    renderModal(mkState(FOREIGN, { checkDomain }));
    expect(checkDomain).not.toHaveBeenCalled();
  });

  it("English texts exist", async () => {
    await i18n.changeLanguage("en");
    renderModal(mkState(FOREIGN));
    expect(screen.getByText("This proxy was not installed by the app.")).toBeVisible();
    expect(screen.getByRole("button", { name: "Replace proxy" })).toBeVisible();
    await i18n.changeLanguage("ru");
  });
});

// ─── Phase 39-74 (G-39-36): the official MTProxy shows as foreign in the window ───

describe("MtProtoModal — MTProxy the app did not install (G-39-36)", () => {
  const LEGACY = {
    installed: true,
    active: true,
    port: 8443,
    managedByUs: false,
    legacyMtproxy: true,
  } as const;
  const LEGACY_NOTE =
    "На сервере работает MTProxy, установленный не из приложения. Его можно заменить прокси приложения.";

  function renderModal(state: MtProtoState) {
    return render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
  }

  it("the foreign notice names MTProxy and has no button of its own", () => {
    renderModal(mkState(LEGACY));
    const notice = screen.getByTestId("mtproto-foreign");
    expect(within(notice).getByText(LEGACY_NOTE)).toBeVisible();
    expect(within(notice).queryByRole("button")).not.toBeInTheDocument();
    expect(screen.queryByText("Этот прокси установлен не из приложения.")).not.toBeInTheDocument();
  });

  it("G-39-46: the footer is exactly «Заменить прокси» and it hands over to the hook", () => {
    const replaceForeign = vi.fn().mockResolvedValue(undefined);
    renderModal(mkState(LEGACY, { replaceForeign }));
    const labels = within(screen.getByTestId("modal-footer"))
      .getAllByRole("button")
      .map((b) => b.textContent?.trim());
    expect(labels).toEqual(["Заменить прокси"]);
    fireEvent.click(screen.getByTestId("mtproto-replace-foreign-button"));
    expect(replaceForeign).toHaveBeenCalledTimes(1);
  });

  it("TG-04: shows its link when it is clear", () => {
    const link = "tg://proxy?server=203.0.113.7&port=8443&secret=dd00";
    renderModal(mkState({ ...LEGACY, proxy_link: link }));
    expect(screen.getByRole("textbox", { name: i18n.t("server.service.mtproto.proxy_link_label") })).toHaveValue(link);
    expect(screen.getByRole("button", { name: i18n.t("server.service.mtproto.copy") })).toBeVisible();
  });

  it("TG-04: without a clear link there is no row and nothing is awaited", () => {
    renderModal(mkState({ ...LEGACY, proxy_link: "" }));
    expect(screen.queryByTestId("mtproto-proxy-link")).not.toBeInTheDocument();
    expect(screen.queryByTestId("mtproto-proxy-link-skeleton")).not.toBeInTheDocument();
  });

  it("offers no install form", () => {
    renderModal(mkState(LEGACY));
    expect(screen.queryByTestId("mtproto-install-button")).not.toBeInTheDocument();
  });

  it("shows no «Старый MTProxy был обнаружен и удалён» banner, during or after an install", () => {
    renderModal(mkState({ installed: false }, { installing: true, currentStep: 1 }));
    expect(screen.queryByTestId("mtproto-legacy-banner")).not.toBeInTheDocument();
    expect(screen.queryByText(/Старый MTProxy/)).not.toBeInTheDocument();
    cleanup();
    renderModal(mkState({ installed: true, active: true, port: 8443, managedByUs: true }));
    expect(screen.queryByTestId("mtproto-legacy-banner")).not.toBeInTheDocument();
    expect(screen.queryByText(/Старый MTProxy/)).not.toBeInTheDocument();
  });

  it("a foreign telemt keeps today's notice", () => {
    renderModal(mkState({ ...LEGACY, legacyMtproxy: false }));
    expect(screen.getByText("Этот прокси установлен не из приложения.")).toBeVisible();
    expect(screen.queryByText(LEGACY_NOTE)).not.toBeInTheDocument();
  });

  it("English text exists", async () => {
    await i18n.changeLanguage("en");
    renderModal(mkState(LEGACY));
    expect(
      screen.getByText("An MTProxy not installed by the app is running on the server. The app can replace it with its own proxy."),
    ).toBeVisible();
    await i18n.changeLanguage("ru");
  });
});

// The real hook and the real modal: the replacement happens only after the user's confirm.
describe("MtProtoModal with the real hook — replacing a foreign proxy (T-39-58, T-39-60)", () => {
  const mockInvoke = vi.mocked(invoke) as unknown as ReturnType<typeof vi.fn>;
  const FOREIGN_STATUS = {
    installed: true,
    active: true,
    port: 8443,
    secret: "",
    proxy_link: "",
    managedByUs: false,
    telemtVersion: null,
    fixState: "unknown",
    fixReason: null,
    needsUpgrade: false,
    tlsDomain: "",
    mtprotoOn: true,
    web: WEB_READY,
  };
  const PROBE = {
    installed: true,
    managedByUs: false,
    readable: true,
    port: 8443,
    userCount: 1,
    mekoRules: false,
    mekoSysctl: false,
    hasMssOrSynlimit: false,
  };
  let probe: () => Promise<unknown>;

  function Connected() {
    const state = useMtProtoState(SSH_PARAMS, vi.fn());
    return <MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />;
  }

  function callsOf(cmd: string) {
    return mockInvoke.mock.calls.filter((c) => c[0] === cmd);
  }

  beforeEach(() => {
    localStorage.clear();
    probe = async () => PROBE;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mtproto_get_status") return FOREIGN_STATUS;
      if (cmd === "mtproto_probe_foreign") return probe();
      if (cmd === "mtproto_replace_foreign") {
        return { ...FOREIGN_STATUS, managedByUs: true, fixState: "on", telemtVersion: "3.4.11" };
      }
      return null;
    });
  });

  it("a readable config opens the warning dialog naming the kept port, and cancel replaces nothing", async () => {
    confirmMock.mockResolvedValueOnce(false);
    render(<Connected />);
    fireEvent.click(await screen.findByRole("button", { name: "Заменить прокси" }));
    await waitFor(() => expect(confirmMock).toHaveBeenCalledTimes(1));
    const opts = confirmMock.mock.calls[0][0];
    expect(opts.variant).toBe("warning");
    expect(opts.message).toContain("порт 8443");
    expect(callsOf("mtproto_replace_foreign")).toHaveLength(0);
  });

  it("confirming replaces the proxy and the card turns into the app's own", async () => {
    render(<Connected />);
    fireEvent.click(await screen.findByRole("button", { name: "Заменить прокси" }));
    await waitFor(() => expect(callsOf("mtproto_replace_foreign")).toHaveLength(1));
    await waitFor(() => expect(screen.queryByRole("button", { name: "Заменить прокси" })).not.toBeInTheDocument());
    expect(await screen.findByTestId("mtproto-fix-row")).toBeVisible();
  });

  it("an unreadable config opens the danger dialog with the long confirm label", async () => {
    probe = async () => ({ ...PROBE, readable: false, userCount: 2 });
    confirmMock.mockResolvedValueOnce(false);
    render(<Connected />);
    fireEvent.click(await screen.findByRole("button", { name: "Заменить прокси" }));
    await waitFor(() => expect(confirmMock).toHaveBeenCalledTimes(1));
    expect(confirmMock.mock.calls[0][0]).toEqual(
      expect.objectContaining({
        variant: "danger",
        confirmText: "Заменить и выпустить новые ссылки",
      }),
    );
    expect(confirmMock.mock.calls[0][0]).not.toHaveProperty("cancelText");
    expect(callsOf("mtproto_replace_foreign")).toHaveLength(0);
  });

  it("a failed probe asks nothing and leaves the foreign proxy in place", async () => {
    probe = async () => {
      throw new Error("SSH_CONNECT_FAILED");
    };
    render(<Connected />);
    fireEvent.click(await screen.findByRole("button", { name: "Заменить прокси" }));
    await waitFor(() => expect(callsOf("mtproto_probe_foreign")).toHaveLength(1));
    await waitFor(() => expect(screen.getByRole("button", { name: "Заменить прокси" })).toBeEnabled());
    expect(confirmMock).not.toHaveBeenCalled();
    expect(callsOf("mtproto_replace_foreign")).toHaveLength(0);
  });

  it("D-29: neither the port nor a link reaches the activity log", async () => {
    render(<Connected />);
    fireEvent.click(await screen.findByRole("button", { name: "Заменить прокси" }));
    await waitFor(() => expect(callsOf("mtproto_replace_foreign")).toHaveLength(1));
    expect(JSON.stringify(activityLogSpy.mock.calls)).not.toContain("tg://");
  });
});

// ─── Phase 39-25 (UI-WR-03): one server change at a time, window held open ───

describe("MtProtoModal — one server change at a time (UI-WR-03)", () => {
  const UNSUPPORTED: DomainCheck = {
    result: "unsupported",
    domain: "vpn.example.com",
    suggestedDomain: "ozon.ru",
    isIp: false,
  };
  const MANAGED = {
    installed: true,
    active: true,
    port: 8443,
    proxy_link: "tg://proxy?server=example.com&port=8443&secret=ee00",
    managedByUs: true,
    fixState: "on",
    telemtVersion: "3.4.11",
    needsUpgrade: true,
  } as const;
  const FOREIGN = { ...MANAGED, managedByUs: false, fixState: "unknown", needsUpgrade: false } as const;

  function renderModal(state: MtProtoState, onClose = vi.fn()) {
    render(<MtProtoModal isOpen={true} onClose={onClose} state={state} sshParams={SSH_PARAMS} />);
    return onClose;
  }
  const fixSwitch = () => screen.getByRole("switch", { name: i18n.t("server.service.mtproto.fix.row") });

  it("while the upgrade runs Stop, Uninstall, the fix switch, the domain change and the corner × are disabled", () => {
    renderModal(mkState(MANAGED, { upgradeBusy: true, domainCheck: UNSUPPORTED }));
    expect(screen.getByTestId("mtproto-stop-button")).toBeDisabled();
    expect(screen.getByRole("button", { name: "Удалить" })).toBeDisabled();
    expect(fixSwitch()).toBeDisabled();
    expect(screen.getByRole("button", { name: "Переустановить с другим доменом" })).toBeDisabled();
    expect(screen.getByRole("button", { name: i18n.t("buttons.close") })).toBeDisabled();
  });

  it("while the stopped proxy is being started the others are disabled", () => {
    renderModal(mkState({ ...MANAGED, active: false }, { toggling: true, domainCheck: UNSUPPORTED }));
    expect(screen.getByRole("button", { name: "Удалить" })).toBeDisabled();
    expect(fixSwitch()).toBeDisabled();
    expect(screen.getByRole("button", { name: "Переустановить с другим доменом" })).toBeDisabled();
  });

  it("while the fix switch runs Uninstall and Stop are disabled", () => {
    renderModal(mkState(MANAGED, { fixBusy: true }));
    expect(screen.getByRole("button", { name: "Удалить" })).toBeDisabled();
    expect(screen.getByTestId("mtproto-stop-button")).toBeDisabled();
  });

  it("while a domain change runs the fix switch is disabled and the running button keeps its loading look", () => {
    renderModal(mkState(MANAGED, { domainBusy: true, domainCheck: UNSUPPORTED }));
    expect(fixSwitch()).toBeDisabled();
    const change = screen.getByRole("button", { name: "Переустановить с другим доменом" });
    expect(change).toBeDisabled();
    expect(change.querySelector("svg.animate-spin")).not.toBeNull();
  });

  it("while an uninstall runs the other controls are disabled", () => {
    renderModal(mkState(MANAGED, { uninstalling: true, domainCheck: UNSUPPORTED }));
    expect(screen.getByTestId("mtproto-stop-button")).toBeDisabled();
    expect(fixSwitch()).toBeDisabled();
    expect(screen.getByRole("button", { name: "Переустановить с другим доменом" })).toBeDisabled();
  });

  it("«Заменить прокси» is disabled while another change runs", () => {
    renderModal(mkState(FOREIGN, { toggling: true }));
    expect(screen.getByRole("button", { name: "Заменить прокси" })).toBeDisabled();
  });

  it("nothing running: the controls are enabled", () => {
    renderModal(mkState(MANAGED, { domainCheck: UNSUPPORTED }));
    expect(screen.getByTestId("mtproto-stop-button")).toBeEnabled();
    expect(screen.getByRole("button", { name: "Удалить" })).toBeEnabled();
    expect(fixSwitch()).toBeEnabled();
    expect(screen.getByRole("button", { name: "Переустановить с другим доменом" })).toBeEnabled();
    expect(screen.getByRole("button", { name: i18n.t("buttons.close") })).toBeEnabled();
  });

  it.each([
    ["the fix switch", { fixBusy: true }],
    ["the uninstall", { uninstalling: true }],
    ["the start or stop", { toggling: true }],
  ])("window_stays_open_while_a_server_change_runs: %s", (_name, extras) => {
    const onClose = renderModal(mkState(MANAGED, extras));
    fireEvent.keyDown(document, { key: "Escape" });
    const panel = screen.getByTestId("modal-body").closest("div[class*='max-w']")!;
    const overlay = panel.parentElement!;
    fireEvent.mouseDown(overlay);
    fireEvent.mouseUp(overlay);
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: i18n.t("buttons.close") })).toBeDisabled();
  });

  it("when nothing runs, Escape closes the window once", () => {
    const onClose = renderModal(mkState(MANAGED));
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});

describe("MtProtoModal before and without an answer of the server", () => {
  const again = () => screen.getByRole("button", { name: "Повторить" });
  const show = (state: MtProtoState) =>
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);

  it("offers no install over a proxy that may be there", () => {
    const state = mkState(null);
    show(state);
    expect(screen.getByRole("heading", { name: "Прокси для Telegram" })).toBeVisible();
    expect(screen.getByText("Не удалось проверить состояние")).toBeVisible();
    expect(screen.queryByTestId("mtproto-install-button")).not.toBeInTheDocument();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(state.checkDomain).not.toHaveBeenCalled();

    vi.mocked(state.load).mockClear(); // the opening reads the server too
    fireEvent.click(again());
    expect(state.load).toHaveBeenCalledTimes(1);
  });

  it("the install waits for the first answer", () => {
    show(mkState(null, { statusSettled: false, loading: true }));
    expect(screen.getByTestId("mtproto-install-button")).toBeDisabled();
    expect(screen.getByText("Проверка состояния…")).toBeVisible();
    expect(screen.queryByRole("switch")).not.toBeInTheDocument(); // nothing is known to choose from
  });

  it.each([
    [false, "Не удалось проверить состояние"],
    [true, "Проверка состояния…"],
  ])("a remembered proxy keeps its link and is not called stopped (asked again: %s)", (loading, sentence) => {
    const link = "tg://proxy?server=example.com&port=8443&secret=ee00";
    show(mkState({ installed: true, port: 8443, proxy_link: link, fromCache: true }, { loading }));
    expect(screen.getByText(sentence)).toBeVisible();
    expect(screen.getByTestId("mtproto-proxy-link")).toHaveValue(link);
    expect(screen.queryByTestId("mtproto-stopped-banner")).not.toBeInTheDocument();
    for (const id of ["mtproto-start-button", "mtproto-stop-button"]) {
      expect(screen.queryByTestId(id)).not.toBeInTheDocument();
    }
    expect((again() as HTMLButtonElement).disabled).toBe(loading);
  });
});

// ─── Phase 47: MTProto, WEB or both ───

describe("MtProtoModal — MTProto, WEB or both (phase 47)", () => {
  const LINK = "tg://proxy?server=proxy.example.com&port=8443&secret=ee0011";
  const WEB_LINK = "tg://webproxy?server=proxy.example.com%2Fa1b2c3&secret=cN0011";
  const WEB_ON: ProxyWeb = { ...WEB_READY, on: true, link: WEB_LINK };
  const RUNNING: Partial<MtProtoStatus> = {
    installed: true, active: true, port: 8443, managedByUs: true, fixState: "on", proxy_link: LINK,
  };
  const BOTH = { mtproto: true, web: true };
  const way = (name: "MTProto" | "WEB") => screen.getByRole("switch", { name });
  const show = (state: MtProtoState) =>
    render(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} sshParams={SSH_PARAMS} />);
  const lines = () => activityLogSpy.mock.calls.map(([, line]) => String(line));

  describe("before the install", () => {
    it("offers both, and names what WEB brings to the server whatever its switch says", () => {
      const state = mkState({ installed: false, web: { ...WEB_READY, needs: ["program", "site"] } });
      show(state);
      const needs = i18n.t("server.service.mtproto.web.needs.both");
      expect(way("MTProto")).toBeChecked();
      expect(way("WEB")).toBeChecked();
      expect(screen.getByText(needs)).toBeVisible();

      fireEvent.click(way("WEB"));
      expect(way("WEB")).not.toBeChecked();
      expect(screen.getByText(needs)).toBeVisible();
      fireEvent.click(screen.getByTestId("mtproto-install-button"));
      expect(state.install).toHaveBeenCalledWith(8443, false);
      expect(lines()).toContain("mtproto.install.start port=8443");
    });

    it("without MTProto the port keeps its place, and the install sends none", () => {
      const state = mkState({ installed: false });
      show(state);
      const port = screen.getByPlaceholderText("8443");
      fireEvent.change(port, { target: { value: "100" } });
      fireEvent.click(way("MTProto"));
      expect(port).toBeVisible();
      expect(port).toBeDisabled();
      fireEvent.click(screen.getByTestId("mtproto-install-button"));
      expect(state.install).toHaveBeenCalledWith(null, true);
      expect(lines()).toContain("mtproto.install.start port=none web=on");
    });

    it("the last way cannot be switched off", async () => {
      show(mkState({ installed: false }));
      fireEvent.click(way("WEB"));
      fireEvent.click(way("MTProto"));
      expect(way("MTProto")).toBeChecked();
      expect(await screen.findByText("Хотя бы один способ должен быть включён.")).toBeInTheDocument();
    });

    it("a server that cannot have WEB gets MTProto, with the reason in the row", () => {
      const state = mkState({ installed: false, web: { ...WEB_READY, block: "no_domain", needs: ["site"] } });
      show(state);
      expect(way("WEB")).not.toBeChecked();
      expect(way("WEB")).toBeDisabled();
      expect(way("WEB")).toHaveAccessibleDescription(i18n.t("server.service.mtproto.web.block.no_domain"));
      expect(screen.queryByText(i18n.t("server.service.mtproto.web.needs.site"))).not.toBeInTheDocument();
      fireEvent.click(screen.getByTestId("mtproto-install-button"));
      expect(state.install).toHaveBeenCalledWith(8443, false);
    });
  });

  describe("on a server with the proxy", () => {
    it("every way shows its link, and a switch changes the server at once", () => {
      const state = mkState({ ...RUNNING, web: WEB_ON });
      show(state);
      expect(screen.getByTestId("mtproto-proxy-link")).toHaveValue(LINK);
      expect(screen.getByTestId("mtproto-web-link")).toHaveValue(WEB_LINK);
      fireEvent.click(way("MTProto"));
      expect(state.changeKinds).toHaveBeenCalledExactlyOnceWith({ mtproto: false, web: true }, "mtproto");
      expect(lines()).toContain("mtproto.kinds.change mtproto=off web=on");
    });

    it("the last way cannot be switched off", async () => {
      const state = mkState(RUNNING);
      show(state);
      fireEvent.click(way("MTProto"));
      expect(await screen.findByText("Хотя бы один способ должен быть включён.")).toBeInTheDocument();
      expect(state.changeKinds).not.toHaveBeenCalled();
    });

    it("nothing can be switched while WEB could not be read: a change would switch it off", () => {
      const state = mkState({ ...RUNNING, mtprotoOn: false, web: { ...WEB_READY, block: "unread" } });
      show(state);
      expect(way("MTProto")).toBeDisabled();
      expect(way("WEB")).toBeDisabled();
      expect(way("WEB")).toHaveAccessibleDescription(i18n.t("server.service.mtproto.web.block.unread"));
    });

    it("without a link the field stays and says what to do", () => {
      show(mkState({ ...RUNNING, mtprotoOn: false, proxy_link: "", web: WEB_ON }));
      expect(screen.getByTestId("mtproto-proxy-link")).toBeDisabled();
      expect(screen.getByPlaceholderText("Включите MTProto, и здесь появится ссылка")).toBeVisible();
      expect(screen.queryByRole("button", { name: "Скопировать ссылку MTProto" })).not.toBeInTheDocument();
    });

    it("the rows of MTProto keep their places without it, and do nothing", () => {
      const domainCheck: DomainCheck = {
        result: "unsupported", domain: "vpn.example.com", suggestedDomain: "example.org", isIp: false,
      };
      const state = mkState({ ...RUNNING, mtprotoOn: false, web: WEB_ON }, { domainCheck });
      show(state);
      expect(screen.getByRole("switch", { name: "Исправление подключения" })).toBeDisabled();
      expect(screen.getByText("8443")).toBeVisible();
      expect(screen.getByRole("button", { name: /другим доменом/ }).closest("[inert]")).not.toBeNull();
      expect(state.checkDomain).not.toHaveBeenCalled();
    });

    it("a stopped proxy is started before anything else", () => {
      show(mkState({ ...RUNNING, active: false, web: { ...WEB_ON, link: null } }));
      for (const name of ["MTProto", "WEB"] as const) expect(way(name)).toBeDisabled();
      expect(screen.getAllByPlaceholderText("Запустите прокси, и здесь появится ссылка")).toHaveLength(2);
      expect(screen.getByTestId("mtproto-start-button")).toBeEnabled();
    });

    it("D-29: copying the WEB link logs that it was copied, never the link", async () => {
      show(mkState({ ...RUNNING, web: WEB_ON }));
      fireEvent.click(screen.getByRole("button", { name: "Скопировать ссылку WEB" }));
      await waitFor(() => expect(navigator.clipboard.writeText).toHaveBeenCalledWith(WEB_LINK));
      await waitFor(() => expect(lines()).toContain("mtproto.web_link.copied"));
      expect(JSON.stringify(activityLogSpy.mock.calls)).not.toMatch(/tg:|a1b2c3|cN0011|proxy\.example/);
    });

    it("every opening reads the server again and closes the last notice", () => {
      const state = mkState(RUNNING);
      const { rerender } = render(<MtProtoModal isOpen={false} onClose={vi.fn()} state={state} />);
      expect(state.load).not.toHaveBeenCalled();
      rerender(<MtProtoModal isOpen={true} onClose={vi.fn()} state={state} />);
      rerender(<MtProtoModal isOpen={true} onClose={vi.fn()} state={{ ...state }} />);
      expect(state.load).toHaveBeenCalledExactlyOnceWith({ silent: true });
      expect(state.dismissFailure).toHaveBeenCalledTimes(1);
    });
  });

  describe("while a change runs", () => {
    const run = (extras: Partial<ProxyChange>): ProxyChange => ({
      kinds: BOTH, pressed: "web", long: false, steps: [{ step: "check", status: "running" }], ...extras,
    });
    const LONG = run({
      long: true,
      steps: [
        { step: "check", status: "done" },
        { step: "program", status: "running" },
        { step: "site", status: "pending" },
        { step: "settings", status: "pending" },
      ],
    });

    it("a short one keeps the window as it is: the pressed switch waits where it was moved to", () => {
      show(mkState(RUNNING, { change: run({}) }));
      expect(way("WEB")).toBeChecked();
      expect(way("WEB")).toHaveAttribute("aria-busy", "true");
      expect(way("MTProto")).toBeDisabled();
      expect(screen.getByTestId("mtproto-proxy-link")).toHaveValue(LINK);
      expect(screen.getByTestId("mtproto-stop-button")).toBeDisabled();
      expect(screen.queryByTestId("mtproto-cancel-install-button")).not.toBeInTheDocument();
    });

    it("a long one shows its steps and can be stopped once", () => {
      const state = mkState(RUNNING, { change: LONG });
      show(state);
      const steps = screen.getByRole("list", { name: i18n.t("server.service.mtproto.change.steps_label") });
      expect(within(steps).getAllByRole("listitem")).toHaveLength(4);
      expect(within(steps).getByText("Ставим мод сервера")).toBeVisible();
      expect(screen.queryByRole("switch")).not.toBeInTheDocument();

      fireEvent.click(screen.getByTestId("mtproto-cancel-install-button"));
      expect(state.cancelInstall).toHaveBeenCalledTimes(1);
      expect(screen.getByTestId("mtproto-cancel-install-button")).toHaveTextContent("Отменяем…");
      expect(screen.getByTestId("mtproto-cancel-install-button")).toBeDisabled();
      expect(screen.getByText(i18n.t("server.service.mtproto.change.cancel_note"))).toBeVisible();
    });

    it("the new settings are the point of no return", () => {
      const steps = LONG.steps.map((row) => ({ ...row, status: row.step === "settings" ? "running" : "done" }) as const);
      show(mkState(RUNNING, { change: { ...LONG, steps } }));
      expect(screen.getByTestId("mtproto-cancel-install-button")).toBeDisabled();
    });

    it("a failed one says why until it is closed", () => {
      const text = "WEB не прошёл проверку. Прокси работает как раньше.";
      const state = mkState(RUNNING, { changeFailure: { text, detail: "WEB_CHECK_FAILED|restored" } });
      show(state);
      vi.mocked(state.dismissFailure).mockClear();
      const notice = screen.getByTestId("mtproto-failure");
      expect(notice).toHaveTextContent(text);
      expect(notice).not.toHaveTextContent("WEB_CHECK_FAILED");
      fireEvent.click(within(notice).getByRole("button", { name: i18n.t("buttons.close") }));
      expect(state.dismissFailure).toHaveBeenCalledTimes(1);
    });
  });

  describe("a WEB that stopped working", () => {
    const LOST: Partial<MtProtoStatus> = { ...RUNNING, web: { ...WEB_READY, needs: ["site"], lost: "site" } };

    it("says why, and one button brings it back", () => {
      const state = mkState(LOST);
      show(state);
      expect(way("WEB")).toBeChecked();
      expect(screen.getByTestId("mtproto-web-lost")).toHaveTextContent(
        "WEB не работает: выключена маскировка под сайт.",
      );
      fireEvent.click(screen.getByTestId("mtproto-web-restore-button"));
      expect(state.changeKinds).toHaveBeenCalledExactlyOnceWith(BOTH, "web");
    });

    it("its switch gives it up, and the notice can be closed", () => {
      const state = mkState(LOST);
      show(state);
      const notice = screen.getByTestId("mtproto-web-lost");
      fireEvent.click(within(notice).getByRole("button", { name: i18n.t("buttons.close") }));
      expect(screen.queryByTestId("mtproto-web-lost")).not.toBeInTheDocument();
      fireEvent.click(way("WEB"));
      expect(state.changeKinds).toHaveBeenCalledExactlyOnceWith({ mtproto: true, web: false }, "web");
    });

    it("something in its way is named instead of the button, and does not hold up the other way", () => {
      const blocked: ProxyWeb = { ...WEB_READY, block: "own_site", needs: ["site"], lost: "site" };
      const state = mkState({ ...LOST, mtprotoOn: false, web: blocked });
      show(state);
      expect(screen.getByTestId("mtproto-web-lost")).toHaveTextContent(
        i18n.t("server.service.mtproto.web.block.own_site"),
      );
      expect(screen.queryByTestId("mtproto-web-restore-button")).not.toBeInTheDocument();
      fireEvent.click(way("MTProto"));
      expect(state.changeKinds).toHaveBeenCalledExactlyOnceWith({ mtproto: true, web: false }, "mtproto");
    });

    it("a stopped proxy says only that it is stopped", () => {
      show(mkState({ ...LOST, active: false }));
      expect(screen.getByTestId("mtproto-stopped-banner")).toBeVisible();
      expect(screen.queryByTestId("mtproto-web-lost")).not.toBeInTheDocument();
    });
  });
});

// Owner rule 5 (2026-11-12, «ошибки текстовые тоже проверить»): the Russian copy of the MTProto
// screen uses one term per thing and shows no command to the user (39-62 proofread).
describe("MtProtoModal Russian copy (39-62)", () => {
  const ru = (key: string) => i18n.t(key, { lng: "ru" });
  const en = (key: string) => i18n.t(key, { lng: "en" });

  it("calls the firewall «брандмауэр» in its step, and the uninstall confirmation speaks of the port", () => {
    const message = ru("server.service.mtproto.confirm_uninstall_message");
    expect(message).toContain("порт закроется");
    expect(message).not.toMatch(/файрвол/i);
    expect(ru("server.service.mtproto.step.open_firewall")).toContain("брандмауэра");
  });

  it.each([ru, en])("shows no shell command or raw state word when the proxy does not start", (t) => {
    const message = t("server.service.mtproto.snack.start_failed");
    expect(message).not.toMatch(/journalctl|sudo|\bactive\b/i);
  });

  it("names the proxy «Прокси» in its start and download errors, never «Сервис» or «протокол»", () => {
    expect(ru("server.service.mtproto.snack.start_failed")).toMatch(/^Прокси не запустился/);
    expect(ru("server.service.mtproto.errors.TELEMT_START_FAILED")).toMatch(/^Прокси не запустился/);
    expect(ru("server.service.mtproto.errors.TELEMT_DOWNLOAD_FAILED")).toContain("скачать прокси");
    expect(ru("server.service.mtproto.errors.TELEMT_DOWNLOAD_FAILED")).not.toContain("протокол");
    expect(en("server.service.mtproto.errors.TELEMT_DOWNLOAD_FAILED")).not.toContain("protocol");
  });
});
