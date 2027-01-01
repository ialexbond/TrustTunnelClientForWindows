import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { MtProtoSection } from "./MtProtoSection";
import type { ProxyWeb } from "./proxyKinds";
import type { MtProtoState, MtProtoStatus, SshParams } from "./useMtProtoState";
import { renderWithProviders as render } from "../../test/test-utils";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn().mockResolvedValue(() => {}) }));
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: vi.fn() }),
}));

const SSH_PARAMS: SshParams = {
  host: "example.com",
  port: 22,
  user: "admin",
  password: "test-section-pass",
};

// Phase 17.1 D-5.5 — 7-step list (telemt rewrite).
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

function mkState(
  statusOverride?: Partial<MtProtoStatus> | null,
): MtProtoState {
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
    loading: false,
    error: null,
    installing: false,
    uninstalling: false,
    currentStep: 0,
    stepStatus: "active",
    steps: STEPS,
    load: vi.fn().mockResolvedValue(undefined),
    install: vi.fn().mockResolvedValue(undefined),
    requestUninstall: vi.fn().mockResolvedValue(undefined),
    change: null,
    changeFailure: null,
    changeKinds: vi.fn().mockResolvedValue(undefined),
    dismissFailure: vi.fn(),
    sshParams: SSH_PARAMS,
    upgradeBusy: false,
    upgradeStep: null,
    upgradeFailure: null,
    upgrade: vi.fn().mockResolvedValue(undefined),
    forceReinstall: vi.fn().mockResolvedValue(undefined),
    statusSettled: true,
    domainCheck: null,
    domainChoice: "suggested",
    setDomainChoice: vi.fn(),
    installTlsDomain: undefined,
    checkDomain: vi.fn().mockResolvedValue(undefined),
    reinstallWithDomain: vi.fn().mockResolvedValue(undefined),
    domainBusy: false,
    foreignBusy: false,
    replaceForeign: vi.fn().mockResolvedValue(undefined),
    reinstallStep: null,
  } as unknown as MtProtoState;
}

beforeEach(() => {
  vi.clearAllMocks();
  void i18n.changeLanguage("ru");
  Object.assign(navigator, {
    clipboard: { writeText: vi.fn().mockResolvedValue(undefined) },
  });
});

describe("MtProtoSection", () => {
  it("renders Card with correct data-testid", () => {
    const state = mkState({ installed: false, active: false });
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    expect(screen.getByTestId("mtproto-section-card")).toBeVisible();
  });

  it("not_installed state shows «Установить» button (primary)", () => {
    const state = mkState({ installed: false, active: false });
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    const btn = screen.getByTestId("mtproto-open-button");
    expect(btn).toBeVisible();
    expect(btn.textContent).toContain("Установить");
  });

  it("installed+active state shows «Настроить» button and success indicator", () => {
    const state = mkState({ installed: true, active: true, port: 4443, managedByUs: true });
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    const btn = screen.getByTestId("mtproto-open-button");
    expect(btn).toBeVisible();
    expect(btn.textContent).toContain("Настроить");
    // StatusIndicator should have success aria-label (содержит "MTProto на порту 4443")
    const indicator = screen.getByRole("img");
    expect(indicator).toBeVisible();
    expect(indicator.getAttribute("aria-label")).toContain("MTProto на порту 4443");
  });

  it("click button opens MtProtoModal (modal install button appears)", () => {
    const state = mkState({ installed: false, active: false });
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    const btn = screen.getByTestId("mtproto-open-button");
    fireEvent.click(btn);
    // After click, MtProtoModal renders install form — install button inside Modal appears
    expect(screen.getByTestId("mtproto-install-button")).toBeInTheDocument();
  });

  // ─── E-12 (09-08): loading gate — no «Установлен, не запущен» cache flash ───
  //
  // Root cause (useMtProtoState.ts:111-124): the hook rehydrates from localStorage
  // with a hardcoded active:false. With no loading gate, the card flashed the
  // cached «Установлен, не запущен» (amber/warning) on every tab open while the
  // real probe was still in flight. Fix: while state.loading is true, the card
  // shows a neutral loading state instead of the stale cached active:false guess.
  it("E-12: while loading, does NOT flash «Установлен, не запущен» from cache", () => {
    // Cached rehydrate look: installed:true + active:false, but probe still loading.
    const state = mkState({ installed: true, active: false, port: 8443 });
    (state as { loading: boolean }).loading = true;
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);

    // The stale cached guess must NOT be shown while the probe is in flight.
    expect(screen.queryByText(/Установлен, не запущен/)).toBeNull();
  });

  it("E-12: after probe resolves active, shows «Работает: MTProto на порту …» (no loading)", () => {
    const state = mkState({ installed: true, active: true, port: 8443, managedByUs: true });
    (state as { loading: boolean }).loading = false;
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);

    // Real status surfaced once loading is done.
    const indicator = screen.getByRole("img");
    expect(indicator.getAttribute("aria-label")).toContain("Работает: MTProto на порту 8443");
  });

  it("E-12: after probe resolves installed-but-stopped, the warning IS shown", () => {
    // Positive control: once loading is false, the legitimate stopped state
    // must still render the warning subtitle — the gate only suppresses the
    // stale flash WHILE loading, not the authoritative stopped status.
    const state = mkState({ installed: true, active: false, port: 8443, managedByUs: true });
    (state as { loading: boolean }).loading = false;
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);

    expect(screen.getByText(/Установлен, не запущен/)).toBeInTheDocument();
  });

  it("a server that did not answer is not called one without a proxy", () => {
    const state = mkState(null);
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("Не удалось проверить состояние")).toBeVisible();
    expect(screen.getByRole("img")).toHaveAttribute("aria-label", "Не удалось проверить состояние");
    expect(screen.queryByText("Не установлен")).not.toBeInTheDocument();
    expect(screen.queryByTestId("mtproto-open-button")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Повторить" }));
    expect(state.load).toHaveBeenCalledTimes(1);
  });

  it("«Повторить» stays in its place while the server is asked again", () => {
    const state = mkState(null);
    (state as { loading: boolean }).loading = true;
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("Проверка состояния…")).toBeVisible();
    expect(screen.getByRole("button", { name: "Повторить" })).toBeDisabled();
    expect(screen.queryByTestId("mtproto-open-button")).not.toBeInTheDocument();
  });

  it("a remembered proxy stays within reach, and nothing is said about whether it runs", () => {
    const state = mkState({ installed: true, active: false, port: 8443, fromCache: true });
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("Не удалось проверить состояние")).toBeVisible();
    expect(screen.queryByText(/не запущен/)).not.toBeInTheDocument();
    expect(screen.getByTestId("mtproto-open-button")).toHaveTextContent("Настроить");
  });

  it("before the first answer the card says that it checks", () => {
    const state = mkState(null);
    (state as { statusSettled: boolean }).statusSettled = false;
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("Проверка состояния…")).toBeVisible();
    expect(screen.queryByRole("button", { name: "Повторить" })).not.toBeInTheDocument();
  });

  // ─── Phase 39-59 (G-39-25, owner rules 2 and 3, D-07): the card marks the update with a dot ───

  it("D-07: an app-installed proxy that needs the upgrade shows a dot on «Настроить» and no notice on the card", () => {
    const state = mkState({ installed: true, active: true, port: 8443, managedByUs: true, needsUpgrade: true });
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);

    expect(screen.queryByTestId("mtproto-upgrade-notice")).not.toBeInTheDocument();
    const dot = screen.getByTestId("service-card-action-dot");
    expect(dot).toBeInTheDocument();
    const open = screen.getByTestId("mtproto-open-button");
    expect(open.textContent).toContain("Настроить");
    expect(dot.parentElement).toContainElement(open);
    expect(open).toHaveAccessibleDescription("Доступно обновление прокси для Telegram");
  });

  it("D-07: clicking «Настроить» opens the window, where the notice is visible", () => {
    const state = mkState({ installed: true, active: true, port: 8443, managedByUs: true, needsUpgrade: true });
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);

    fireEvent.click(screen.getByTestId("mtproto-open-button"));
    expect(screen.getByTestId("mtproto-upgrade-notice")).toBeVisible();
  });

  it.each([
    ["a foreign proxy", { managedByUs: false, needsUpgrade: true }],
    ["a proxy with the fix switched off (needsUpgrade false)", { managedByUs: true, needsUpgrade: false, fixState: "off" as const }],
    ["a proxy that is up to date", { managedByUs: true, needsUpgrade: false, fixState: "on" as const }],
    ["a proxy that is not installed", { installed: false, active: false, managedByUs: false, needsUpgrade: false }],
  ])("E1 empty: %s gets neither a dot nor a notice on the card", (_name, override) => {
    const state = mkState({ installed: true, active: true, port: 8443, ...override });
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    expect(screen.queryByTestId("mtproto-upgrade-notice")).not.toBeInTheDocument();
    expect(screen.queryByTestId("service-card-action-dot")).not.toBeInTheDocument();
  });

  it("while loading with no update due, the card shows no dot", () => {
    const state = mkState({ installed: true, active: true, port: 8443, managedByUs: true, needsUpgrade: false });
    (state as { loading: boolean }).loading = true;
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    expect(screen.queryByTestId("service-card-action-dot")).not.toBeInTheDocument();
  });
});

// ─── Phase 39-43 (G-39-15): the card follows the shared Service-card layout ───

describe("MtProtoSection on ServiceCard", () => {
  const DUE = { installed: true, active: true, port: 8443, managedByUs: true, needsUpgrade: true } as const;
  const bodyOf = (container: HTMLElement) =>
    container.querySelector<HTMLElement>('[data-slot="service-card-body"]');

  it("keeps title, status dot, subtitle and the action in the header row; an update adds no body", () => {
    const { container } = render(<MtProtoSection state={mkState(DUE)} sshParams={SSH_PARAMS} />);
    expect(screen.getByRole("heading", { name: "Прокси для Telegram" })).toBeVisible();
    expect(screen.getByRole("img", { name: /Работает: MTProto на порту 8443/ })).toBeVisible();
    const open = screen.getByTestId("mtproto-open-button");
    expect(open.textContent).toContain("Настроить");
    // The offer lives in the window: the card has no body, so no box and no empty gap under the header.
    expect(bodyOf(container)).toBeNull();
    expect(screen.getByTestId("mtproto-section-card").children).toHaveLength(1);
  });

  it("an up-to-date proxy renders no body, so there is no empty gap", () => {
    const { container } = render(
      <MtProtoSection state={mkState({ ...DUE, needsUpgrade: false })} sshParams={SSH_PARAMS} />,
    );
    expect(bodyOf(container)).toBeNull();
  });

  it("G-39-36: a status with an update due leaves the card without a body or a legacy banner", () => {
    const { container } = render(<MtProtoSection state={mkState(DUE)} sshParams={SSH_PARAMS} />);
    expect(bodyOf(container)).toBeNull();
    expect(screen.queryByTestId("mtproto-section-legacy-banner")).not.toBeInTheDocument();
    expect(screen.getByTestId("service-card-action-dot")).toBeInTheDocument();
  });

  it("the version reason shows its notice in the window, not on the card", () => {
    render(<MtProtoSection state={mkState({ ...DUE, fixState: "on" })} sshParams={SSH_PARAMS} />);
    expect(screen.queryByTestId("mtproto-upgrade-notice")).not.toBeInTheDocument();
    expect(screen.getByTestId("service-card-action-dot")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("mtproto-open-button"));
    expect(screen.getByTestId("mtproto-upgrade-notice")).toBeVisible();
  });

  it("after a failed upgrade the subtitle is the last status, the dot stays, and the failure text lives in the window", () => {
    const state = mkState(DUE);
    (state as { upgradeFailure: unknown }).upgradeFailure = {
      kind: "connection_lost",
      partKey: "connection",
      detail: "",
    };
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("Работает: MTProto на порту 8443")).toBeVisible();
    expect(screen.queryByText("Проверка состояния…")).not.toBeInTheDocument();
    expect(screen.getByTestId("service-card-action-dot")).toBeInTheDocument();
    expect(screen.queryByText("Связь с сервером прервалась")).not.toBeInTheDocument();
    fireEvent.click(screen.getByTestId("mtproto-open-button"));
    expect(screen.getByText("Связь с сервером прервалась")).toBeVisible();
  });
});

// ─── Phase 47: what a running proxy does ───

describe("MtProtoSection — MTProto, WEB or both (phase 47)", () => {
  const ON: ProxyWeb = { ...WEB_READY, on: true, link: "tg://webproxy?server=example.com&secret=cN00" };
  const LOST: ProxyWeb = { ...WEB_READY, lost: "domain", block: "no_domain" };

  it.each([
    ["both", { web: ON }, "Работает: MTProto на порту 8443 и WEB", "success"],
    ["WEB alone", { mtprotoOn: false, web: ON }, "Работает: WEB", "success"],
    ["a lost WEB", { web: LOST }, "MTProto работает, WEB нет", "warning"],
    ["a lost WEB alone", { mtprotoOn: false, web: LOST }, "WEB не работает", "warning"],
    ["neither", { mtprotoOn: false }, "Установлен, оба способа выключены", "warning"],
  ] as const)("%s", (_name, over, label, tone) => {
    render(
      <MtProtoSection
        state={mkState({ installed: true, active: true, port: 8443, managedByUs: true, ...over })}
        sshParams={SSH_PARAMS}
      />,
    );
    expect(screen.getByText(label)).toBeVisible();
    const dot = screen.getByRole("img");
    expect(dot).toHaveAccessibleName(label);
    expect(dot.className).toContain(tone === "success" ? "--color-status-connected" : "--color-status-connecting");
  });
});

describe("MtProtoSection — a WEB that could not be read", () => {
  const UNREAD: ProxyWeb = { ...WEB_READY, block: "unread" };
  const show = (over: Partial<MtProtoStatus>) =>
    render(
      <MtProtoSection
        state={mkState({ installed: true, active: true, port: 8443, managedByUs: true, web: UNREAD, ...over })}
        sshParams={SSH_PARAMS}
      />,
    );

  it("without MTProto the card says that nothing is known, and the window stays within reach", () => {
    show({ mtprotoOn: false });
    expect(screen.getByRole("img")).toHaveAccessibleName("Не удалось проверить состояние");
    expect(screen.getByTestId("mtproto-open-button")).toHaveTextContent("Настроить");
  });

  it("with MTProto it works all the same", () => {
    show({});
    expect(screen.getByRole("img")).toHaveAccessibleName("Работает: MTProto на порту 8443");
  });

  it("a stopped proxy is only stopped", () => {
    show({ active: false, mtprotoOn: false });
    expect(screen.getByRole("img")).toHaveAccessibleName("Установлен, не запущен");
  });
});

// ─── Phase 39 (D-09): a proxy the app did not install ───

describe("MtProtoSection — proxy installed outside the app (D-09)", () => {
  const FOREIGN = { installed: true, active: true, port: 8443, managedByUs: false, needsUpgrade: true } as const;

  it("reads «Установлен вне приложения» with an info indicator and shows no upgrade notice", () => {
    render(<MtProtoSection state={mkState(FOREIGN)} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("Установлен вне приложения")).toBeVisible();
    const indicator = screen.getByRole("img");
    expect(indicator.getAttribute("aria-label")).toBe("Установлен вне приложения");
    expect(indicator.className).toContain("--color-status-info");
    expect(screen.queryByTestId("mtproto-upgrade-notice")).not.toBeInTheDocument();
    expect(screen.queryByText(/Работает/)).not.toBeInTheDocument();
  });

  it("a stopped foreign proxy is still named foreign", () => {
    render(<MtProtoSection state={mkState({ ...FOREIGN, active: false })} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("Установлен вне приложения")).toBeVisible();
    expect(screen.queryByText(/Установлен, не запущен/)).not.toBeInTheDocument();
  });

  it("keeps «Настроить» as the way into the modal", () => {
    render(<MtProtoSection state={mkState(FOREIGN)} sshParams={SSH_PARAMS} />);
    expect(screen.getByTestId("mtproto-open-button").textContent).toContain("Настроить");
  });

  it("a status remembered from the cache is not called foreign before the server answered", () => {
    render(
      <MtProtoSection state={mkState({ ...FOREIGN, fromCache: true, needsUpgrade: false })} sshParams={SSH_PARAMS} />,
    );
    expect(screen.queryByText("Установлен вне приложения")).not.toBeInTheDocument();
  });

  it("while loading the card stays neutral, not foreign", () => {
    const state = mkState(FOREIGN);
    (state as { loading: boolean }).loading = true;
    render(<MtProtoSection state={state} sshParams={SSH_PARAMS} />);
    expect(screen.queryByText("Установлен вне приложения")).not.toBeInTheDocument();
  });

  it("an app-installed proxy keeps its usual subtitle", () => {
    render(
      <MtProtoSection state={mkState({ ...FOREIGN, managedByUs: true, needsUpgrade: false })} sshParams={SSH_PARAMS} />,
    );
    expect(screen.getByText("Работает: MTProto на порту 8443")).toBeVisible();
  });

  it("English text exists", async () => {
    await i18n.changeLanguage("en");
    render(<MtProtoSection state={mkState(FOREIGN)} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("Installed outside the app")).toBeVisible();
    await i18n.changeLanguage("ru");
  });
});

// ─── Phase 39-74 (G-39-36): the official MTProxy is named before any install ───

describe("MtProtoSection — MTProxy the app did not install (G-39-36)", () => {
  const LEGACY = {
    installed: true,
    active: true,
    port: 8443,
    managedByUs: false,
    legacyMtproxy: true,
  } as const;

  it("names MTProxy and its port in the subtitle, with the info indicator", () => {
    render(<MtProtoSection state={mkState(LEGACY)} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("MTProxy не из приложения, порт 8443")).toBeVisible();
    const indicator = screen.getByRole("img");
    expect(indicator.getAttribute("aria-label")).toBe("MTProxy не из приложения, порт 8443");
    expect(indicator.className).toContain("--color-status-info");
    expect(screen.queryByText("Установлен вне приложения")).not.toBeInTheDocument();
  });

  it("omits the port when it is not known", () => {
    render(<MtProtoSection state={mkState({ ...LEGACY, port: 0 })} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("MTProxy не из приложения")).toBeVisible();
  });

  it("offers no plain install: the only way in is «Настроить»", () => {
    render(<MtProtoSection state={mkState(LEGACY)} sshParams={SSH_PARAMS} />);
    const open = screen.getByTestId("mtproto-open-button");
    expect(open.textContent).toContain("Настроить");
    expect(screen.queryByText("Установить")).not.toBeInTheDocument();
  });

  it("a stopped MTProxy is still named", () => {
    render(<MtProtoSection state={mkState({ ...LEGACY, active: false })} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("MTProxy не из приложения, порт 8443")).toBeVisible();
  });

  it("a foreign telemt keeps today's subtitle", () => {
    render(
      <MtProtoSection state={mkState({ ...LEGACY, legacyMtproxy: false })} sshParams={SSH_PARAMS} />,
    );
    expect(screen.getByText("Установлен вне приложения")).toBeVisible();
  });

  it("English text exists", async () => {
    await i18n.changeLanguage("en");
    render(<MtProtoSection state={mkState(LEGACY)} sshParams={SSH_PARAMS} />);
    expect(screen.getByText("MTProxy not from the app, port 8443")).toBeVisible();
    await i18n.changeLanguage("ru");
  });
});
