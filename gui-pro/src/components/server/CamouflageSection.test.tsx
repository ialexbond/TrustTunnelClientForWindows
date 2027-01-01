import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, waitFor, act, within } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import i18n from "../../shared/i18n";
import { CamouflageSection } from "./CamouflageSection";
import {
  useCamouflageState,
  type CamouflageFailure,
  type CamouflageState,
  type CamouflageStatus,
} from "./useCamouflageState";
import { renderWithProviders as render } from "../../test/test-utils";

// D-29: the domain, the SSH password and the host must never reach the activity log.
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: vi.fn() }),
}));

vi.mock("../../shared/utils/openExternalLink", () => ({
  useOpenExternalLink: () => vi.fn().mockResolvedValue(true),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));

const SSH_PARAMS = {
  host: "203.0.113.10",
  port: 22,
  user: "admin",
  password: "test-camouflage-pass",
};

const DOMAIN = "vpn.example.org";

const pushSuccess = vi.fn();

type Handlers = Partial<Record<string, (args: unknown) => unknown>>;

function mockServer(handlers: Handlers) {
  vi.mocked(invoke).mockImplementation(async (cmd: string, args?: unknown) => {
    const handler = handlers[cmd];
    if (!handler) throw new Error(`unexpected command ${cmd}`);
    return handler(args);
  });
}

function status(partial: Partial<CamouflageStatus> & Pick<CamouflageStatus, "status">): CamouflageStatus {
  return { domain: DOMAIN, managedByUs: partial.status !== "manual", ...partial };
}

/** The card over the real hook, the way the Service tab mounts it. */
function Harness({ active }: { active?: boolean }) {
  const state = useCamouflageState(SSH_PARAMS, pushSuccess, active);
  return <CamouflageSection state={state} />;
}

/** The card over a hand-built state, for the views the real hook reaches only through a long script. */
function fakeState(
  statusKind: CamouflageStatus["status"] | null,
  rest: Partial<CamouflageState> = {},
): CamouflageState {
  return {
    status: statusKind === null ? null : status({ status: statusKind }),
    loading: false,
    busy: false,
    operation: null,
    operationLabel: null,
    steps: [],
    cancellable: false,
    cancelling: false,
    cancel: () => Promise.resolve(),
    recheckStopped: false,
    checkNow: () => Promise.resolve(),
    step: null,
    progress: 0,
    failure: null,
    locked: false,
    refresh: () => Promise.resolve(),
    reload: () => Promise.resolve(true),
    enable: () => Promise.resolve(),
    disable: () => Promise.resolve(),
    replaceManual: () => Promise.resolve(),
    inspection: null,
    inspectError: null,
    inspecting: false,
    pickAndInspect: () => Promise.resolve(),
    clearInspection: () => {},
    publishCustom: () => Promise.resolve(),
    restoreBuiltin: () => Promise.resolve(),
    retryRestore: () => Promise.resolve(),
    ...rest,
  };
}

const failure = (kind: CamouflageFailure["kind"]): CamouflageFailure => ({
  kind,
  operation: "enable",
  code: "CAMOUFLAGE_SITE_CHECK_FAILED",
  message: "Сайт не открылся по HTTPS, поэтому настройки возвращены как были.",
  detail: "CAMOUFLAGE_SITE_CHECK_FAILED",
});

const OFF = "Выключена. Сервер отвечает посторонним кодом ошибки.";
const ON_BUILTIN = "Включена. Показывается страница приложения.";
const NEEDS_CHECK = "Требуется проверка сервера";

const card = () => screen.getByTestId("camouflage-section-card");
const configure = () => within(card()).getByRole("button", { name: "Настроить" });
const windowTitle = () => screen.queryByRole("heading", { name: "Маскировка под сайт", level: 2 });
const dot = (label: string) => within(card()).getByRole("img", { name: label });

// The confirm dialog is a role-less Modal, and its «Выключить маскировку» shares a name with the
// footer button of the window, so the footer buttons (testid "camouflage-…") are filtered out.
const confirmButton = (name: string) =>
  waitFor(() => {
    const found = screen
      .getAllByRole("button", { name })
      .find((el) => !(el.getAttribute("data-testid") ?? "").startsWith("camouflage-"));
    if (!found) throw new Error(`no confirm button "${name}"`);
    return found;
  });

beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(listen).mockImplementation((async () => () => {}) as unknown as typeof listen);
  void i18n.changeLanguage("ru");
});

describe("CamouflageSection: a status line and one «Настроить» (G-39-19, owner rule 1)", () => {
  it("off: shows the title, the off subtitle and exactly one button, with no switch and no list", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "off" }) });
    render(<Harness />);

    expect(await screen.findByText(OFF)).toBeVisible();
    expect(within(card()).getByRole("heading", { name: "Маскировка под сайт" })).toBeVisible();
    expect(within(card()).queryAllByRole("button")).toHaveLength(1);
    expect(configure()).toBeEnabled();
    expect(screen.queryByRole("switch")).not.toBeInTheDocument();
    expect(within(card()).queryByRole("list")).not.toBeInTheDocument();
    expect(card().querySelector('[data-slot="service-card-body"]')).toBeNull();
  });

  it("«Настроить» opens the window, and closing it clears the inspected file", async () => {
    const clearInspection = vi.fn();
    render(<CamouflageSection state={fakeState("on_builtin", { clearInspection })} />);
    expect(windowTitle()).not.toBeInTheDocument();

    fireEvent.click(configure());

    expect(await screen.findByRole("heading", { name: "Маскировка под сайт", level: 2 })).toBeVisible();
    expect(clearInspection).not.toHaveBeenCalled();

    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(windowTitle()).not.toBeInTheDocument());
    expect(clearInspection).toHaveBeenCalledTimes(1);
    // The card is still there with its button.
    expect(configure()).toBeVisible();
  });

  it("draws the Globe glyph in the accent colour like the MTProto and BBR cards", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "off" }) });
    render(<Harness />);
    await screen.findByText(OFF);

    const glyph = card().querySelector("span[aria-hidden='true']") as HTMLElement;
    expect(glyph.getAttribute("style")).toContain("--color-accent-interactive");
    expect(glyph.querySelector("svg")).not.toBeNull();
  });
});

describe("CamouflageSection: the window opens from every state, the card holds only that button", () => {
  const VIEWS: Array<[string, CamouflageState]> = [
    ["loading", fakeState(null, { loading: true })],
    [
      "applying",
      fakeState("off", { busy: true, operation: "enable", operationLabel: "Включаем маскировку" }),
    ],
    ["pending", fakeState("pending", { locked: true })],
    ["needs_restore", fakeState("needs_restore", { locked: true })],
    ["failed_not_restored", fakeState("off", { failure: failure("not_restored") })],
    ["failed_restored", fakeState("off", { failure: failure("restored") })],
    ["unknown", fakeState(null)],
    ["off", fakeState("off")],
    ["unavailable", fakeState("unavailable")],
    ["on_builtin", fakeState("on_builtin")],
    ["on_custom", fakeState("on_custom")],
    ["manual", fakeState("manual")],
  ];

  it.each(VIEWS)("%s: one enabled «Настроить», nothing else, and it opens the window", async (_view, state) => {
    render(<CamouflageSection state={state} />);

    expect(within(card()).queryAllByRole("button")).toHaveLength(1);
    expect(configure()).toBeEnabled();
    expect(card().querySelector('[data-slot="service-card-body"]')).toBeNull();
    expect(within(card()).queryByRole("switch")).not.toBeInTheDocument();
    expect(within(card()).queryByRole("alert")).not.toBeInTheDocument();

    fireEvent.click(configure());
    expect(await screen.findByRole("heading", { name: "Маскировка под сайт", level: 2 })).toBeVisible();
  });
});

describe("CamouflageSection: the status line tells the state (T-39-179)", () => {
  const MUTED = "--color-text-muted";
  const CONNECTED = "--color-status-connected";
  const CONNECTING = "--color-status-connecting";
  const INFO = "--color-status-info";

  const LINES: Array<{
    view: string;
    state: CamouflageState;
    subtitle: string;
    colour: string;
    pulse: boolean;
  }> = [
    { view: "loading", state: fakeState(null, { loading: true }), subtitle: "Проверка состояния…", colour: MUTED, pulse: true },
    {
      view: "applying",
      state: fakeState("off", { busy: true, operation: "enable", operationLabel: "Включаем маскировку" }),
      subtitle: "Включаем маскировку",
      colour: CONNECTING,
      pulse: true,
    },
    {
      view: "pending",
      state: fakeState("pending", { locked: true }),
      subtitle: "Изменение ещё выполняется на сервере",
      colour: CONNECTING,
      pulse: true,
    },
    {
      view: "needs_restore",
      state: fakeState("needs_restore", { locked: true }),
      subtitle: "Прежние настройки не вернулись автоматически",
      colour: CONNECTING,
      pulse: false,
    },
    {
      view: "failed_not_restored",
      state: fakeState("off", { failure: failure("not_restored") }),
      subtitle: NEEDS_CHECK,
      colour: CONNECTING,
      pulse: false,
    },
    {
      view: "failed_restored",
      state: fakeState("off", { failure: failure("restored") }),
      subtitle: "Не включилась. Сервер возвращён к прежним настройкам.",
      colour: CONNECTING,
      pulse: false,
    },
    { view: "unknown", state: fakeState(null), subtitle: "Не удалось проверить состояние", colour: MUTED, pulse: false },
    { view: "off", state: fakeState("off"), subtitle: OFF, colour: MUTED, pulse: false },
    {
      view: "unavailable",
      state: fakeState("unavailable"),
      subtitle: "Нужен домен с настоящим сертификатом",
      colour: MUTED,
      pulse: false,
    },
    { view: "on_builtin", state: fakeState("on_builtin"), subtitle: ON_BUILTIN, colour: CONNECTED, pulse: false },
    {
      view: "on_custom",
      state: fakeState("on_custom"),
      subtitle: "Включена. Показывается ваш сайт.",
      colour: CONNECTED,
      pulse: false,
    },
    {
      view: "manual",
      state: fakeState("manual"),
      subtitle: "Сайт настроен вручную, приложение его не меняет",
      colour: INFO,
      pulse: false,
    },
  ];

  it.each(LINES)("$view: the subtitle and the dot match", ({ state, subtitle, colour, pulse }) => {
    render(<CamouflageSection state={state} />);

    expect(within(card()).getByText(subtitle)).toBeVisible();
    const indicator = dot(subtitle);
    expect(indicator.className).toContain(colour);
    expect(indicator.className.includes("animate-pulse")).toBe(pulse);
  });

  it("marks the card busy only while a change runs", () => {
    const { unmount } = render(
      <CamouflageSection
        state={fakeState("off", { busy: true, operation: "enable", operationLabel: "Включаем маскировку" })}
      />,
    );
    expect(card()).toHaveAttribute("aria-busy", "true");
    unmount();

    render(<CamouflageSection state={fakeState("off")} />);
    expect(card()).not.toHaveAttribute("aria-busy");
  });
});

describe("CamouflageSection: tab shown again", () => {
  /** Opens the window and switches on; the server answers that the connection was lost. */
  async function loseConnectionOnEnable() {
    fireEvent.click(await within(card()).findByRole("button", { name: "Настроить" }));
    fireEvent.click(await screen.findByRole("button", { name: "Включить маскировку" }));
    await screen.findByText(/Связь с сервером прервалась/);
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(windowTitle()).not.toBeInTheDocument());
  }

  it("reads the server again and unlocks the actions after a failure that left the server unchecked", async () => {
    let reads = 0;
    mockServer({
      camouflage_get_status: () => {
        reads += 1;
        return status({ status: "off" });
      },
      camouflage_enable: () => {
        throw "CAMOUFLAGE_CONNECTION_LOST";
      },
    });
    const { rerender } = render(<Harness active />);
    await screen.findByText(OFF);
    await loseConnectionOnEnable();
    expect(within(card()).getByText(NEEDS_CHECK)).toBeVisible();
    expect(reads).toBe(1);

    rerender(<Harness active={false} />);
    expect(reads).toBe(1);
    rerender(<Harness active />);

    await waitFor(() => expect(reads).toBe(2));
    expect(await within(card()).findByText(OFF)).toBeVisible();
    fireEvent.click(configure());
    expect(await screen.findByRole("button", { name: "Включить маскировку" })).toBeEnabled();
    expect(screen.queryByText(/Связь с сервером прервалась/)).not.toBeInTheDocument();
  });

  it("does not read the server again when the tab is shown again and nothing is wrong", async () => {
    let reads = 0;
    mockServer({
      camouflage_get_status: () => {
        reads += 1;
        return status({ status: "off" });
      },
    });
    const { rerender } = render(<Harness active />);
    await screen.findByText(OFF);

    rerender(<Harness active={false} />);
    rerender(<Harness active />);

    expect(reads).toBe(1);
  });

  it("reads an unknown status again when the tab is shown again", async () => {
    let reads = 0;
    mockServer({
      camouflage_get_status: () => {
        reads += 1;
        if (reads === 1) throw "SSH_CONNECT_FAILED";
        return status({ status: "off" });
      },
    });
    const { rerender } = render(<Harness active />);
    await screen.findByText("Не удалось проверить состояние");

    rerender(<Harness active={false} />);
    expect(reads).toBe(1);
    rerender(<Harness active />);

    await waitFor(() => expect(reads).toBe(2));
    expect(await screen.findByText(OFF)).toBeVisible();
  });

  it("keeps the known status when the silent re-read after a refused action fails", async () => {
    let reads = 0;
    mockServer({
      camouflage_get_status: () => {
        reads += 1;
        if (reads > 1) throw "SSH_CONNECT_FAILED";
        return status({ status: "on_builtin" });
      },
      camouflage_disable: () => {
        throw "SSH_CONNECT_FAILED";
      },
    });
    render(<Harness />);
    await screen.findByText(ON_BUILTIN);

    fireEvent.click(configure());
    fireEvent.click(await screen.findByRole("button", { name: "Выключить маскировку" }));
    fireEvent.click(await confirmButton("Выключить маскировку"));
    await waitFor(() => expect(reads).toBe(2));
    await act(async () => {});

    expect(within(card()).getByText(ON_BUILTIN)).toBeVisible();
    expect(within(card()).queryByText("Не удалось проверить состояние")).not.toBeInTheDocument();
  });

  it("keeps the lost-connection message when the refresh of a locked card fails", async () => {
    let reads = 0;
    mockServer({
      camouflage_get_status: () => {
        reads += 1;
        if (reads > 1) throw "SSH_CONNECT_FAILED";
        return status({ status: "off" });
      },
      camouflage_enable: () => {
        throw "CAMOUFLAGE_CONNECTION_LOST";
      },
    });
    const { rerender } = render(<Harness active />);
    await screen.findByText(OFF);
    await loseConnectionOnEnable();

    rerender(<Harness active={false} />);
    rerender(<Harness active />);
    await waitFor(() => expect(reads).toBe(2));
    await act(async () => {});

    expect(within(card()).getByText(NEEDS_CHECK)).toBeVisible();
    fireEvent.click(configure());
    expect(await screen.findByText(/Связь с сервером прервалась/)).toBeVisible();
    expect(screen.queryByRole("button", { name: "Включить маскировку" })).not.toBeInTheDocument();
  });

  it("keeps the needs-check message when the refresh of a broken card fails", async () => {
    let reads = 0;
    mockServer({
      camouflage_get_status: () => {
        reads += 1;
        if (reads > 1) throw "SSH_CONNECT_FAILED";
        return status({ status: "broken" });
      },
    });
    const { rerender } = render(<Harness active />);
    await screen.findByText(NEEDS_CHECK);

    rerender(<Harness active={false} />);
    rerender(<Harness active />);
    await waitFor(() => expect(reads).toBe(2));
    await act(async () => {});

    expect(screen.getByText(NEEDS_CHECK)).toBeVisible();
    expect(screen.queryByText("Не удалось проверить состояние")).not.toBeInTheDocument();
  });
});

describe("CamouflageSection: closing the settings window forgets the inspected file (UI-IN-04)", () => {
  const choose = () => screen.findByRole("button", { name: "Обзор" });
  const closeWindow = async () => {
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(windowTitle()).not.toBeInTheDocument());
  };

  it("shows no earlier verdict or publish button when the window is opened again", async () => {
    vi.mocked(open).mockResolvedValue("C:\\Users\\someone\\site.zip");
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => ({
        fileCount: 5,
        totalBytes: 2516582,
        previewSrcdoc: "<html><body>Preview</body></html>",
      }),
    });
    render(<Harness />);

    fireEvent.click(await within(card()).findByRole("button", { name: "Настроить" }));
    fireEvent.click(await choose());
    expect(await screen.findByText("Проверено: 5 файлов, 2,4 МБ")).toBeVisible();
    expect(screen.getByRole("button", { name: "Опубликовать сайт" })).toBeVisible();

    await closeWindow();
    fireEvent.click(configure());
    await choose();

    expect(screen.queryByText(/Проверено:/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Опубликовать сайт" })).not.toBeInTheDocument();
  });

  // R2-UI-WR-02: the window may be closed while the file is still being checked; the late answer
  // belongs to a visit that is over.
  it("drops the answer of a check that finishes after the window was closed", async () => {
    vi.mocked(open).mockResolvedValue("C:\\Users\\someone\\site.zip");
    let answer: (v: unknown) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => new Promise((resolve) => (answer = resolve)),
    });
    render(<Harness />);

    fireEvent.click(await within(card()).findByRole("button", { name: "Настроить" }));
    fireEvent.click(await choose());
    await waitFor(() =>
      expect(vi.mocked(invoke).mock.calls.some(([cmd]) => cmd === "camouflage_inspect_site")).toBe(true),
    );

    await closeWindow();
    await act(async () => {
      answer({
        fileCount: 5,
        totalBytes: 2516582,
        previewSrcdoc: "<html><body>Preview</body></html>",
      });
    });

    fireEvent.click(configure());
    const browse = await choose();

    expect(screen.queryByText(/Проверено:/)).not.toBeInTheDocument();
    expect(screen.queryByTitle("Предпросмотр сайта")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Опубликовать сайт" })).not.toBeInTheDocument();
    // The check is over, so choosing a file works again.
    await waitFor(() => expect(browse).toBeEnabled());
  });

  it("drops the failure of a check that finishes after the window was closed", async () => {
    vi.mocked(open).mockResolvedValue("C:\\Users\\someone\\site.zip");
    let fail: (e: unknown) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => new Promise((_resolve, reject) => (fail = reject)),
    });
    render(<Harness />);

    fireEvent.click(await within(card()).findByRole("button", { name: "Настроить" }));
    fireEvent.click(await choose());
    await waitFor(() =>
      expect(vi.mocked(invoke).mock.calls.some(([cmd]) => cmd === "camouflage_inspect_site")).toBe(true),
    );

    await closeWindow();
    await act(async () => {
      fail("SITE_UNREADABLE");
    });

    fireEvent.click(configure());
    const browse = await choose();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    await waitFor(() => expect(browse).toBeEnabled());
  });

  it("a file chosen in the next visit is checked and shown as usual", async () => {
    vi.mocked(open).mockResolvedValue("C:\\Users\\someone\\site.zip");
    const answers: Array<(v: unknown) => void> = [];
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => new Promise((resolve) => answers.push(resolve)),
    });
    render(<Harness />);

    fireEvent.click(await within(card()).findByRole("button", { name: "Настроить" }));
    fireEvent.click(await choose());
    await waitFor(() => expect(answers).toHaveLength(1));
    await closeWindow();
    await act(async () => {
      answers[0]({ fileCount: 1, totalBytes: 10, previewSrcdoc: "<html></html>" });
    });

    fireEvent.click(configure());
    const browse = await choose();
    await waitFor(() => expect(browse).toBeEnabled());
    fireEvent.click(browse);
    await waitFor(() => expect(answers).toHaveLength(2));
    await act(async () => {
      answers[1]({ fileCount: 5, totalBytes: 2516582, previewSrcdoc: "<html><body>Preview</body></html>" });
    });
    expect(await screen.findByText("Проверено: 5 файлов, 2,4 МБ")).toBeVisible();
    expect(screen.getByRole("button", { name: "Опубликовать сайт" })).toBeEnabled();
  });
});
