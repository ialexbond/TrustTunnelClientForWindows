import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, waitFor, act, within } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import i18n from "../../shared/i18n";
import { CamouflageModal } from "./CamouflageModal";
import {
  useCamouflageState,
  type CamouflageStatus,
  type SiteInspection,
} from "./useCamouflageState";
import { renderWithProviders as render } from "../../test/test-utils";

// D-29: neither the chosen path nor its file name may reach the activity log, a banner or the page.
const activityLogSpy = vi.fn();
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

const openLinkSpy = vi.fn().mockResolvedValue(true);
vi.mock("../../shared/utils/openExternalLink", () => ({
  useOpenExternalLink: () => openLinkSpy,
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
// A synthetic path with a recognisable file name: the tests prove it is never shown or logged.
const PATH = "C:\\Users\\someone\\private-site-name.zip";

const pushSuccess = vi.fn();
const onClose = vi.fn();

let emitStep: ((payload: { step: string; status: string }) => void) | null = null;

type Handlers = Partial<Record<string, (args: unknown) => unknown>>;

function mockServer(handlers: Handlers) {
  vi.mocked(invoke).mockImplementation(async (cmd: string, args?: unknown) => {
    const handler = handlers[cmd];
    if (!handler) throw new Error(`unexpected command ${cmd}`);
    return handler(args);
  });
}

function status(partial: Partial<CamouflageStatus> & Pick<CamouflageStatus, "status">): CamouflageStatus {
  return { domain: DOMAIN, managedByUs: true, ...partial };
}

function inspection(partial: Partial<SiteInspection> = {}): SiteInspection {
  return {
    fileCount: 5,
    totalBytes: 2516582,
    previewSrcdoc: "<!doctype html><html><body><h1>Preview</h1></body></html>",
    ...partial,
  };
}

function Harness() {
  const state = useCamouflageState(SSH_PARAMS, pushSuccess);
  return <CamouflageModal isOpen onClose={onClose} state={state} />;
}

// The short value of the «Страница для посторонних» row (39-47): it replaces «Сейчас показывается: …».
const PAGE_BUILTIN = "Страница приложения, у каждого сервера своя";
const PAGE_CUSTOM = "Ваш сайт";

// A settings row is the flex box with the 44 px minimum height that SettingsRow draws.
const rowOf = (text: string) => {
  const row = screen.getByText(text).closest<HTMLElement>("[class*='min-h-[44px]']");
  if (!row) throw new Error(`no settings row around "${text}"`);
  return row;
};

const chooseButton = () => screen.getByRole("button", { name: "Обзор" });

async function chooseFile(result: SiteInspection) {
  vi.mocked(open).mockResolvedValue(PATH);
  mockServer({
    camouflage_get_status: () => status({ status: "on_builtin" }),
    camouflage_inspect_site: () => result,
  });
  render(<Harness />);
  await screen.findByText(PAGE_BUILTIN);
  fireEvent.click(chooseButton());
}

beforeEach(() => {
  vi.clearAllMocks();
  emitStep = null;
  vi.mocked(listen).mockImplementation((async (_name: string, cb: (e: { payload: unknown }) => void) => {
    emitStep = (payload) => cb({ payload });
    return () => {};
  }) as unknown as typeof listen);
  void i18n.changeLanguage("ru");
});

describe("CamouflageModal: before a file is chosen", () => {
  it("shows the page row with a short value and «Открыть сайт» on its right, and the picker", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_builtin" }) });
    render(<Harness />);

    expect(await screen.findByText(PAGE_BUILTIN)).toBeVisible();
    const row = rowOf("Страница для посторонних");
    expect(within(row).getByText(PAGE_BUILTIN)).toBeVisible();
    expect(within(row).getByRole("button", { name: "Открыть сайт" })).toBeVisible();
    expect(screen.queryByText(/Сейчас показывается/)).not.toBeInTheDocument();
    expect(
      screen.queryByText("У каждого сервера своя страница, поэтому серверы не похожи друг на друга."),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "Маскировка под сайт" })).toBeVisible();
    expect(chooseButton()).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Опубликовать сайт" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Отменить выбор файла" })).not.toBeInTheDocument();
    expect(screen.queryByTitle("Предпросмотр сайта")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Вернуть встроенную страницу" })).not.toBeInTheDocument();
  });

  it("puts the short hint and «Обзор» in the «Загрузить ваш сайт» row and lists no file types", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_builtin" }) });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    const row = rowOf("Загрузить ваш сайт");
    expect(
      within(row).getByText("Статический сайт: index.html или ZIP до 10 МБ"),
    ).toBeVisible();
    expect(within(row).getByRole("button", { name: "Обзор" })).toBeEnabled();
    expect(screen.queryByText(/HTML, CSS, JS/)).not.toBeInTheDocument();
  });

  it("CB-14: names the user's own site in the page row, and keeps the row without a domain", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_custom", domain: null }) });
    render(<Harness />);

    expect(await screen.findByText(PAGE_CUSTOM)).toBeVisible();
    const row = rowOf("Страница для посторонних");
    expect(within(row).getByText(PAGE_CUSTOM)).toBeVisible();
    expect(within(row).queryByRole("button", { name: "Открыть сайт" })).not.toBeInTheDocument();
  });

  it("opens the system dialog for html, htm and zip only, and does nothing when it is cancelled", async () => {
    vi.mocked(open).mockResolvedValue(null);
    mockServer({ camouflage_get_status: () => status({ status: "on_builtin" }) });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    fireEvent.click(chooseButton());

    await waitFor(() => expect(open).toHaveBeenCalledTimes(1));
    expect(open).toHaveBeenCalledWith(
      expect.objectContaining({
        multiple: false,
        filters: [{ name: expect.any(String), extensions: ["html", "htm", "zip"] }],
      }),
    );
    expect(vi.mocked(invoke).mock.calls.some(([cmd]) => cmd === "camouflage_inspect_site")).toBe(false);
    expect(screen.queryByText(/Проверено:/)).not.toBeInTheDocument();
  });
});

describe("CamouflageModal: the one-line verdict", () => {
  it("reads «Проверено: 5 файлов, 2,4 МБ» and hands the chosen path only to the inspect command", async () => {
    await chooseFile(inspection());

    expect(await screen.findByText("Проверено: 5 файлов, 2,4 МБ")).toBeVisible();
    expect(invoke).toHaveBeenCalledWith("camouflage_inspect_site", { path: PATH });
  });

  it.each([
    [1, 524288, "Проверено: 1 файл, 512 КБ"],
    [2, 2516582, "Проверено: 2 файла, 2,4 МБ"],
    [5, 1572864, "Проверено: 5 файлов, 1,5 МБ"],
    [21, 300, "Проверено: 21 файл, 0,3 КБ"],
  ])("uses the Russian plural form for %i files", async (fileCount, totalBytes, line) => {
    await chooseFile(inspection({ fileCount, totalBytes }));

    expect(await screen.findByText(line)).toBeVisible();
  });

  it("shows the picker button as busy while the file is checked", async () => {
    vi.mocked(open).mockResolvedValue(PATH);
    let finish: (value: SiteInspection) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => new Promise<SiteInspection>((resolve) => (finish = resolve)),
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    fireEvent.click(chooseButton());

    await waitFor(() => expect(chooseButton()).toBeDisabled());
    await act(async () => finish(inspection()));
    expect(await screen.findByText("Проверено: 5 файлов, 2,4 МБ")).toBeVisible();
    expect(chooseButton()).toBeEnabled();
  });

  it.each([
    ["SITE_NO_INDEX", "В архиве нет файла index.html в корне."],
    ["SITE_TOO_BIG", "Файл больше 10 МБ."],
    ["SITE_FORBIDDEN_TYPE", "В архиве есть файлы недопустимого типа. Разрешены HTML, CSS, JS, картинки и шрифты."],
    ["SITE_UNSAFE_NAME", "В архиве есть недопустимые имена файлов или ссылки."],
    ["SITE_TOO_MANY_FILES", "В архиве слишком много файлов (допустимо до 300)."],
    ["SITE_UNREADABLE", "Не удалось прочитать архив. Проверьте, что это обычный ZIP."],
  ])("maps %s to its sentence and offers no publish", async (code, sentence) => {
    vi.mocked(open).mockResolvedValue(PATH);
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => {
        throw code;
      },
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    fireEvent.click(chooseButton());

    expect(await screen.findByText(sentence)).toBeVisible();
    expect(screen.queryByText(/Проверено:/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Опубликовать сайт" })).not.toBeInTheDocument();
    expect(screen.queryByText(code)).not.toBeInTheDocument();
  });

  it("never shows or logs the file name or path", async () => {
    await chooseFile(inspection());
    await screen.findByText("Проверено: 5 файлов, 2,4 МБ");

    expect(document.body.textContent).not.toContain("private-site-name");
    expect(document.body.textContent).not.toContain("someone");
    expect(JSON.stringify(activityLogSpy.mock.calls)).not.toContain("private-site-name");
    expect(activityLogSpy).not.toHaveBeenCalled();
  });
});

describe("CamouflageModal: no preview frame (G-39-39, C4)", () => {
  it("shows only the check line and the two buttons after a successful inspection", async () => {
    vi.mocked(open).mockResolvedValue(PATH);
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => inspection({ previewSrcdoc: "<html><body>Preview body</body></html>" }),
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    fireEvent.click(chooseButton());

    expect(await screen.findByText("Проверено: 5 файлов, 2,4 МБ")).toBeVisible();
    expect(screen.getByRole("button", { name: "Опубликовать сайт" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Отменить выбор файла" })).toBeEnabled();
    expect(document.querySelector("iframe")).toBeNull();
    expect(screen.queryByTitle("Предпросмотр сайта")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Предпросмотр без скриптов. На сервере страница будет работать полностью."),
    ).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Отменить выбор файла" }));
    expect(screen.queryByText("Проверено: 5 файлов, 2,4 МБ")).not.toBeInTheDocument();
  });

  it("shows no preview when the file is refused", async () => {
    vi.mocked(open).mockResolvedValue(PATH);
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => {
        throw "SITE_NO_INDEX";
      },
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    fireEvent.click(chooseButton());

    await screen.findByText("В архиве нет файла index.html в корне.");
    expect(screen.queryByTitle("Предпросмотр сайта")).not.toBeInTheDocument();
  });
});

describe("CamouflageModal: publish and discard", () => {
  it("publishes the chosen file without a confirm, then clears the verdict", async () => {
    vi.mocked(open).mockResolvedValue(PATH);
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => inspection(),
      camouflage_publish_custom: () => status({ status: "on_custom" }),
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);
    fireEvent.click(chooseButton());
    await screen.findByText("Проверено: 5 файлов, 2,4 МБ");

    fireEvent.click(screen.getByRole("button", { name: "Опубликовать сайт" }));

    await waitFor(() =>
      expect(vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "camouflage_publish_custom")).toHaveLength(1),
    );
    expect(invoke).toHaveBeenCalledWith(
      "camouflage_publish_custom",
      expect.objectContaining({ path: PATH, host: SSH_PARAMS.host, user: SSH_PARAMS.user }),
    );
    // A confirm dialog is a role-less Modal; it always carries «Отмена».
    expect(screen.queryByRole("button", { name: "Отмена" })).not.toBeInTheDocument();
    await waitFor(() => expect(pushSuccess).toHaveBeenCalledTimes(1));
    expect(await screen.findByText(PAGE_CUSTOM)).toBeVisible();
    expect(screen.queryByText(/Проверено:/)).not.toBeInTheDocument();
    expect(activityLogSpy).not.toHaveBeenCalled();
  });

  it("clears the verdict on «Отменить выбор файла» and calls nothing", async () => {
    await chooseFile(inspection());
    await screen.findByText("Проверено: 5 файлов, 2,4 МБ");
    const callsBefore = vi.mocked(invoke).mock.calls.length;

    fireEvent.click(screen.getByRole("button", { name: "Отменить выбор файла" }));

    expect(screen.queryByText(/Проверено:/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Опубликовать сайт" })).not.toBeInTheDocument();
    expect(vi.mocked(invoke).mock.calls).toHaveLength(callsBefore);
  });

  it("disables the close button and Escape while publishing and shows the step list", async () => {
    vi.mocked(open).mockResolvedValue(PATH);
    let finish: (value: CamouflageStatus) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => inspection(),
      camouflage_publish_custom: () => new Promise<CamouflageStatus>((resolve) => (finish = resolve)),
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);
    fireEvent.click(chooseButton());
    await screen.findByText("Проверено: 5 файлов, 2,4 МБ");

    fireEvent.click(screen.getByRole("button", { name: "Опубликовать сайт" }));

    await waitFor(() => expect(screen.getByRole("button", { name: "Закрыть" })).toBeDisabled());
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    await waitFor(() => expect(emitStep).not.toBeNull());
    act(() => emitStep?.({ step: "connect_site", status: "running" }));
    const list = await screen.findByRole("list", { name: "Ход изменения" });
    expect(within(list).getByText("Подключаем сайт").closest("li")).toHaveAttribute("aria-current", "step");
    expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();
    expect(screen.queryByText(/до 2 минут/)).not.toBeInTheDocument();

    await act(async () => finish(status({ status: "on_custom" })));
    await waitFor(() => expect(screen.getByRole("button", { name: "Закрыть" })).toBeEnabled());
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("says the old page stayed when the publish was undone, with copyable details", async () => {
    vi.mocked(open).mockResolvedValue(PATH);
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => inspection(),
      camouflage_publish_custom: () => {
        throw "CAMOUFLAGE_PUBLISH_FAILED|restored";
      },
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);
    fireEvent.click(chooseButton());
    await screen.findByText("Проверено: 5 файлов, 2,4 МБ");

    fireEvent.click(screen.getByRole("button", { name: "Опубликовать сайт" }));

    expect(await screen.findAllByText("Сайт не опубликован, прежняя страница осталась.")).not.toHaveLength(0);
    expect(screen.getByText(PAGE_BUILTIN)).toBeVisible();
    expect(screen.getByRole("button", { name: /Скопировать/ })).toBeVisible();
    expect(document.body.textContent).not.toContain("CAMOUFLAGE_PUBLISH_FAILED");
    expect(document.body.textContent).not.toContain("private-site-name");
  });
});

describe("CamouflageModal: back to the built-in page", () => {
  it("CB-14: «Вернуть» is offered only for the user's own site and asks first", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "on_custom" }),
      camouflage_restore_builtin: () => status({ status: "on_builtin" }),
    });
    render(<Harness />);
    expect(await screen.findByText(PAGE_CUSTOM)).toBeVisible();

    const row = rowOf("Встроенная страница");
    expect(
      within(row).getByText("Ваш сайт будет удалён с сервера"),
    ).toBeVisible();
    expect(within(row).getByRole("button", { name: "Вернуть встроенную страницу" })).toHaveTextContent(/^Вернуть$/);

    fireEvent.click(screen.getByRole("button", { name: "Вернуть встроенную страницу" }));
    expect(await screen.findByText("Вернуть встроенную страницу?")).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Отмена" }));
    await waitFor(() => expect(screen.queryByText("Вернуть встроенную страницу?")).not.toBeInTheDocument());
    expect(vi.mocked(invoke).mock.calls.some(([cmd]) => cmd === "camouflage_restore_builtin")).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "Вернуть встроенную страницу" }));
    fireEvent.click(await screen.findByRole("button", { name: "Вернуть страницу" }));

    await waitFor(() =>
      expect(vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "camouflage_restore_builtin")).toHaveLength(1),
    );
    expect(invoke).toHaveBeenCalledWith(
      "camouflage_restore_builtin",
      expect.objectContaining({ host: SSH_PARAMS.host, user: SSH_PARAMS.user }),
    );
    expect(await screen.findByText(PAGE_BUILTIN)).toBeVisible();
    expect(screen.queryByRole("button", { name: "Вернуть встроенную страницу" })).not.toBeInTheDocument();
  });

  it("has its own sentence when the way back was undone", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "on_custom" }),
      camouflage_restore_builtin: () => {
        throw "CAMOUFLAGE_PUBLISH_FAILED|restored";
      },
    });
    render(<Harness />);
    await screen.findByText(PAGE_CUSTOM);

    fireEvent.click(screen.getByRole("button", { name: "Вернуть встроенную страницу" }));
    fireEvent.click(await screen.findByRole("button", { name: "Вернуть страницу" }));

    expect(
      await screen.findAllByText("Встроенную страницу вернуть не удалось, ваш сайт остался на месте."),
    ).not.toHaveLength(0);
  });
});

describe("CamouflageModal: open the site", () => {
  it("CB-13: opens https://<domain>/ when the server has a domain, from the one «Открыть сайт»", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_builtin" }) });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    expect(screen.getAllByRole("button", { name: "Открыть сайт" })).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Открыть сайт" }));

    expect(openLinkSpy).toHaveBeenCalledWith(`https://${DOMAIN}/`);
  });

  it("CB-13: hides «Открыть сайт» without a domain", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_builtin", domain: null }) });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    expect(screen.queryByRole("button", { name: "Открыть сайт" })).not.toBeInTheDocument();
  });
});

// D-17: a server whose state is unverified is never changed again until the card has read it.
// The probe adds raw buttons that call the hook directly, so a disabled attribute alone cannot
// hide a missing guard in the hook (UI-WR-01).
function Probe() {
  const state = useCamouflageState(SSH_PARAMS, pushSuccess);
  return (
    <>
      <CamouflageModal isOpen onClose={onClose} state={state} />
      <button type="button" data-testid="raw-pick" onClick={() => void state.pickAndInspect()} />
      <button type="button" data-testid="raw-publish" onClick={() => void state.publishCustom()} />
      <button type="button" data-testid="raw-restore" onClick={() => void state.restoreBuiltin()} />
      <button type="button" data-testid="raw-disable" onClick={() => void state.disable()} />
      <button type="button" data-testid="raw-replace" onClick={() => void state.replaceManual()} />
    </>
  );
}

const callsOf = (cmd: string) => vi.mocked(invoke).mock.calls.filter(([c]) => c === cmd).length;

describe("CamouflageModal: a locked card cannot be driven from its window (UI-WR-01)", () => {
  it.each(["CAMOUFLAGE_ROLLBACK_FAILED", "CAMOUFLAGE_CONNECTION_LOST"])(
    "offers only «Попробовать снова» after a publish failed with %s and the hook refuses the rest",
    async (code) => {
      vi.mocked(open).mockResolvedValue(PATH);
      mockServer({
        camouflage_get_status: () => status({ status: "on_custom" }),
        camouflage_inspect_site: () => inspection(),
        camouflage_publish_custom: () => {
          throw code;
        },
        camouflage_restore_builtin: () => status({ status: "on_builtin" }),
      });
      render(<Probe />);
      await screen.findByText(PAGE_CUSTOM);
      fireEvent.click(chooseButton());
      await screen.findByText("Проверено: 5 файлов, 2,4 МБ");
      fireEvent.click(screen.getByRole("button", { name: "Опубликовать сайт" }));
      await screen.findByTestId("camouflage-modal-failure");

      // A locked window draws no control that could change the server (owner rule 2026-11-12:
      // one banner, one way out). The hook's own guard still refuses the raw calls below.
      for (const name of [
        "Обзор",
        "Опубликовать сайт",
        "Отменить выбор файла",
        "Вернуть встроенную страницу",
        "Выключить маскировку",
      ]) {
        expect(screen.queryByRole("button", { name })).not.toBeInTheDocument();
      }
      expect(screen.getByRole("button", { name: "Попробовать снова" })).toBeEnabled();

      fireEvent.click(screen.getByTestId("raw-pick"));
      fireEvent.click(screen.getByTestId("raw-publish"));
      fireEvent.click(screen.getByTestId("raw-restore"));
      await act(async () => {});
      expect(open).toHaveBeenCalledTimes(1);
      expect(callsOf("camouflage_publish_custom")).toBe(1);
      expect(callsOf("camouflage_restore_builtin")).toBe(0);
      // A confirm dialog is a role-less Modal; it always carries «Отмена».
    expect(screen.queryByRole("button", { name: "Отмена" })).not.toBeInTheDocument();
    },
  );

  it.each(["broken", "pending", "needs_restore"])(
    "draws no picker and keeps the hook idle while the server status is %s",
    async (kind) => {
      vi.mocked(open).mockResolvedValue(PATH);
      mockServer({
        camouflage_get_status: () => status({ status: kind as CamouflageStatus["status"] }),
        camouflage_disable: () => status({ status: "off" }),
        camouflage_restore_builtin: () => status({ status: "on_builtin" }),
      });
      render(<Probe />);
      await waitFor(() => expect(callsOf("camouflage_get_status")).toBe(1));
      // The locked views draw no picker at all; the bar going away is the sign the status is read.
      await waitFor(() => expect(screen.queryByRole("progressbar")).not.toBeInTheDocument());
      expect(screen.queryByRole("button", { name: "Обзор" })).not.toBeInTheDocument();

      fireEvent.click(screen.getByTestId("raw-pick"));
      fireEvent.click(screen.getByTestId("raw-disable"));
      fireEvent.click(screen.getByTestId("raw-restore"));
      await act(async () => {});
      expect(open).not.toHaveBeenCalled();
      // A confirm dialog is a role-less Modal; it always carries «Отмена».
    expect(screen.queryByRole("button", { name: "Отмена" })).not.toBeInTheDocument();
      expect(callsOf("camouflage_disable")).toBe(0);
      expect(callsOf("camouflage_restore_builtin")).toBe(0);
    },
  );
});

describe("CamouflageModal: one confirm, one change (UI-IN-06)", () => {
  it("shows one confirm and runs one restore when the way back is activated twice at once", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "on_custom" }),
      camouflage_restore_builtin: () => status({ status: "on_builtin" }),
    });
    render(<Probe />);
    await screen.findByText(PAGE_CUSTOM);

    fireEvent.click(screen.getByTestId("raw-restore"));
    fireEvent.click(screen.getByTestId("raw-restore"));
    expect(await screen.findAllByText("Вернуть встроенную страницу?")).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "Вернуть страницу" }));

    await waitFor(() => expect(callsOf("camouflage_restore_builtin")).toBe(1));
    await screen.findByText(PAGE_BUILTIN);
    // The dialog leaves with its exit animation; a queued second confirm would stay on screen.
    await waitFor(() => expect(screen.queryByText("Вернуть встроенную страницу?")).not.toBeInTheDocument());
    expect(callsOf("camouflage_restore_builtin")).toBe(1);
  });
});

describe("CamouflageModal: dialog severity (UI-IN-03)", () => {
  it("asks for the way back to the built-in page with the danger dialog", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_custom" }) });
    render(<Probe />);
    await screen.findByText(PAGE_CUSTOM);

    fireEvent.click(screen.getByTestId("raw-restore"));

    const confirmButton = await screen.findByRole("button", { name: "Вернуть страницу" });
    expect(confirmButton).toHaveAttribute("data-variant", "danger");
  });

  it("asks for switching the camouflage off with the danger dialog (G-39-30)", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_builtin" }) });
    render(<Probe />);
    await screen.findByText(PAGE_BUILTIN);

    fireEvent.click(screen.getByTestId("raw-disable"));

    const confirm = await confirmButton("Выключить маскировку");
    expect(confirm).toHaveAttribute("data-variant", "danger");
  });

  it("keeps the warning dialog for the other camouflage confirmations", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "needs_restore" }) });
    render(<Harness />);

    fireEvent.click(await screen.findByTestId("camouflage-restore-button"));

    const confirm = await confirmButton("Вернуть настройки");
    expect(confirm).toHaveAttribute("data-variant", "primary");
  });
});

describe("CamouflageModal: progress (UI-IN-01)", () => {
  it("shows switching off as the shared step list and never as a bar", async () => {
    let finish: (value: CamouflageStatus) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_disable: () => new Promise<CamouflageStatus>((resolve) => (finish = resolve)),
    });
    render(<Probe />);
    await screen.findByText(PAGE_BUILTIN);
    fireEvent.click(screen.getByTestId("raw-disable"));
    fireEvent.click(await confirmButton("Выключить маскировку"));
    await waitFor(() => expect(emitStep).not.toBeNull());

    act(() => emitStep?.({ step: "restore_settings", status: "done" }));
    const list = await screen.findByRole("list", { name: "Ход изменения" });
    const items = within(list).getAllByRole("listitem");
    expect(items).toHaveLength(3);
    expect(items[0]).toHaveTextContent("Возвращаем прежние настройки");
    expect(items[0]).toHaveTextContent("готово");
    expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();

    await act(async () => finish(status({ status: "off" })));
  });
});

describe("CamouflageModal: one failure banner", () => {
  it("shows a failed publish once, in this window", async () => {
    vi.mocked(open).mockResolvedValue(PATH);
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => inspection(),
      camouflage_publish_custom: () => {
        throw "CAMOUFLAGE_PUBLISH_FAILED|restored";
      },
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);
    fireEvent.click(chooseButton());
    await screen.findByText("Проверено: 5 файлов, 2,4 МБ");
    fireEvent.click(screen.getByRole("button", { name: "Опубликовать сайт" }));

    await screen.findByTestId("camouflage-modal-failure");
    expect(screen.getAllByText("Сайт не опубликован, прежняя страница осталась.")).toHaveLength(1);
  });
});

// ---------------------------------------------------------------------------------------------
// 39-56: the window holds the whole service (G-39-19). The card keeps only a status line and
// «Настроить», so every behaviour the card used to test is proven here, with the real hook.
// ---------------------------------------------------------------------------------------------

const OFF_HINT = "Посторонние увидят обычный сайт вместо кода ошибки.";
const RESTART_NOTE = "Сервер перезапустится на несколько секунд.";

const enableButton = () => screen.getByRole("button", { name: "Включить маскировку" });
const stepList = () => screen.findByRole("list", { name: "Ход изменения" });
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
const confirmInDialog = async (name: string) => fireEvent.click(await confirmButton(name));

describe("CamouflageModal: switching on from the window (owner rules 7, 8)", () => {
  it("CB-01: starts the pipeline once, without a question, with the stages and a success note", async () => {
    let finish: (s: CamouflageStatus) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "off" }),
      camouflage_enable: () => new Promise<CamouflageStatus>((resolve) => (finish = resolve)),
    });
    render(<Harness />);

    expect(await screen.findByText(OFF_HINT)).toBeVisible();
    const note = screen.getByText(RESTART_NOTE);
    expect(note).toBeVisible();
    // The restart line describes the button that causes the restart.
    expect(enableButton().getAttribute("aria-describedby")).toBe(note.id);
    expect(note.id).not.toBe("");

    fireEvent.click(enableButton());

    await waitFor(() => expect(callsOf("camouflage_enable")).toBe(1));
    // A confirm dialog is a role-less Modal; it always carries «Отмена».
    expect(screen.queryByRole("button", { name: "Отмена" })).not.toBeInTheDocument();
    expect(invoke).toHaveBeenCalledWith(
      "camouflage_enable",
      expect.objectContaining({ host: SSH_PARAMS.host, user: SSH_PARAMS.user }),
    );
    await waitFor(() => expect(emitStep).not.toBeNull());
    act(() => emitStep?.({ step: "preflight", status: "running" }));
    expect(await stepList()).toBeVisible();
    // The stages replace the captions: nothing else stays in the body, and no timer runs.
    expect(screen.queryByText(OFF_HINT)).not.toBeInTheDocument();
    expect(screen.queryByText(RESTART_NOTE)).not.toBeInTheDocument();
    expect(screen.queryByRole("timer")).not.toBeInTheDocument();
    expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();

    await act(async () => finish(status({ status: "on_builtin" })));
    expect(await screen.findByText(PAGE_BUILTIN)).toBeVisible();
    expect(pushSuccess).toHaveBeenCalledWith("Маскировка включена. Сайт открывается, VPN работает.");
    expect(callsOf("camouflage_enable")).toBe(1);
  });

  it("CB-02: an undone switch-on shows the reason and copyable details above «Включить маскировку»", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "off" }),
      camouflage_enable: () => {
        throw "CAMOUFLAGE_SITE_CHECK_FAILED|restored";
      },
    });
    render(<Harness />);
    await screen.findByText(OFF_HINT);

    fireEvent.click(enableButton());

    expect(await screen.findByText("Сайт не открылся по HTTPS, поэтому настройки возвращены как были.")).toBeVisible();
    expect(screen.getByRole("button", { name: "Скопировать подробности" })).toBeVisible();
    expect(enableButton()).toBeEnabled();
    // The raw code is never shown to the user.
    expect(screen.queryByText(/CAMOUFLAGE_/)).not.toBeInTheDocument();
  });
});

describe("CamouflageModal: the stages of a running change (owner rules 7, 9; G-39-9)", () => {
  async function startEnable() {
    let rejectEnable: (e: unknown) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "off" }),
      camouflage_enable: () => new Promise<CamouflageStatus>((_resolve, reject) => (rejectEnable = reject)),
      camouflage_cancel: () => undefined,
    });
    render(<Harness />);
    await screen.findByText(OFF_HINT);
    fireEvent.click(enableButton());
    await waitFor(() => expect(emitStep).not.toBeNull());
    act(() => emitStep?.({ step: "install_web_server", status: "running" }));
    return { settle: (e: unknown) => act(async () => rejectEnable(e)) };
  }

  it("CB-20: names all seven steps with their marks and shows no time", async () => {
    await startEnable();
    act(() => emitStep?.({ step: "preflight", status: "done" }));

    const items = within(await stepList()).getAllByRole("listitem");
    expect(items).toHaveLength(7);
    expect(items[0]).toHaveTextContent("Проверяем сервер готово");
    expect(items[1]).toHaveTextContent("Ставим веб-сервер выполняется");
    expect(items[1]).toHaveAttribute("aria-current", "step");
    expect(items[2]).toHaveTextContent("Готовим страницу впереди");
    expect(within(items[1]).queryByRole("timer")).not.toBeInTheDocument();
  });

  it("CB-20: explains the slow web-server download only while that step runs", async () => {
    await startEnable();
    const note = /Сервер скачивает веб-сервер из репозитория пакетов/;
    expect(await screen.findByText(note)).toBeVisible();

    act(() => emitStep?.({ step: "install_web_server", status: "done" }));
    act(() => emitStep?.({ step: "prepare_page", status: "running" }));
    expect(screen.queryByText(note)).not.toBeInTheDocument();
  });

  it("CB-20: «Отменить включение» stays visible but disabled once the restart is reported", async () => {
    await startEnable();
    act(() => emitStep?.({ step: "connect_site", status: "running" }));
    const cancel = await screen.findByRole("button", { name: "Отменить включение" });
    expect(cancel).toBeEnabled();
    expect(cancel).toHaveAttribute("data-variant", "danger-outline");

    act(() => emitStep?.({ step: "restart", status: "running" }));

    expect(screen.getByRole("button", { name: "Отменить включение" })).toBeDisabled();
  });

  it("CB-20: a switch-off lists its stages and offers no cancel", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_disable: () => new Promise<CamouflageStatus>(() => {}),
    });
    render(<Probe />);
    await screen.findByText(PAGE_BUILTIN);
    fireEvent.click(screen.getByTestId("raw-disable"));
    fireEvent.click(await confirmButton("Выключить маскировку"));
    await waitFor(() => expect(emitStep).not.toBeNull());
    act(() => emitStep?.({ step: "restore_settings", status: "running" }));

    expect(await stepList()).toBeVisible();
    expect(screen.queryByRole("button", { name: /Отменить/ })).not.toBeInTheDocument();
  });

  it("CB-20: «Отменить замену» is offered while a hand-made site is replaced", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "manual", managedByUs: false }),
      camouflage_replace_manual: () => new Promise<CamouflageStatus>(() => {}),
    });
    render(<Probe />);
    await waitFor(() => expect(callsOf("camouflage_get_status")).toBe(1));
    fireEvent.click(screen.getByTestId("raw-replace"));
    fireEvent.click(await screen.findByRole("button", { name: "Заменить сайт" }));
    await waitFor(() => expect(emitStep).not.toBeNull());
    act(() => emitStep?.({ step: "save_manual", status: "running" }));

    expect(await screen.findByRole("button", { name: "Отменить замену" })).toBeEnabled();
    expect(within(await stepList()).getAllByRole("listitem")).toHaveLength(8);
  });

  it("CB-19: «Отменить включение» calls camouflage_cancel once and shows the waiting state", async () => {
    await startEnable();

    fireEvent.click(await screen.findByRole("button", { name: "Отменить включение" }));

    const cancelling = await screen.findByRole("button", { name: "Отменяем…" });
    expect(cancelling).toBeDisabled();
    expect(cancelling).toHaveAttribute("aria-busy", "true");
    expect(screen.getByText("Дождёмся конца текущего шага и вернём прежние настройки.")).toBeVisible();
    // A second click on the disabled button cannot reach the server.
    fireEvent.click(cancelling);
    expect(callsOf("camouflage_cancel")).toBe(1);
    expect(invoke).toHaveBeenCalledWith("camouflage_cancel");
  });

  it("CB-19: a restored cancel ends with a success note, no banner and a silent re-read", async () => {
    const { settle } = await startEnable();
    fireEvent.click(await screen.findByRole("button", { name: "Отменить включение" }));
    await screen.findByRole("button", { name: "Отменяем…" });
    expect(callsOf("camouflage_get_status")).toBe(1);

    await settle("CAMOUFLAGE_CANCELLED|restored");

    await waitFor(() => expect(pushSuccess).toHaveBeenCalledWith("Включение отменено. Прежние настройки на месте."));
    expect(screen.queryByTestId("camouflage-modal-failure")).not.toBeInTheDocument();
    await waitFor(() => expect(callsOf("camouflage_get_status")).toBe(2));
    expect(await screen.findByText(OFF_HINT)).toBeVisible();
    expect(enableButton()).toBeEnabled();
  });

  it("CB-19: a bare CAMOUFLAGE_CANCELLED ends the same way", async () => {
    const { settle } = await startEnable();
    fireEvent.click(await screen.findByRole("button", { name: "Отменить включение" }));

    await settle("CAMOUFLAGE_CANCELLED");

    await waitFor(() => expect(pushSuccess).toHaveBeenCalledWith("Включение отменено. Прежние настройки на месте."));
    expect(screen.queryByTestId("camouflage-modal-failure")).not.toBeInTheDocument();
    expect(await screen.findByText(OFF_HINT)).toBeVisible();
  });

  it("CB-19: a failed way back after a cancel keeps the not-restored banner", async () => {
    const { settle } = await startEnable();
    fireEvent.click(await screen.findByRole("button", { name: "Отменить включение" }));

    await settle("CAMOUFLAGE_ROLLBACK_FAILED");

    expect(
      await screen.findByText("Не удалось автоматически вернуть прежние настройки. Скопируйте подробности и проверьте сервер."),
    ).toBeVisible();
    expect(pushSuccess).not.toHaveBeenCalledWith("Включение отменено. Прежние настройки на месте.");
  });

  it("owner rule 9: while a change runs the cross and Escape are blocked and only the cancel is live", async () => {
    await startEnable();

    expect(screen.getByRole("button", { name: "Закрыть" })).toBeDisabled();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Отменить включение" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Включить маскировку" })).not.toBeInTheDocument();
  });
});

describe("CamouflageModal: the switched-on window (owner rules 2, 4, 5, 6, 9)", () => {
  // By test id: while the confirm dialog fades out it holds a second button with the same name.
  const disableButton = () => screen.getByTestId("camouflage-disable-button");

  it("G-39-30: «Выключить маскировку» is a danger-outline button like «Удалить MTProto»", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_builtin" }) });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    expect(disableButton()).toHaveAttribute("data-variant", "danger-outline");
  });

  it("puts «Выключить маскировку» in the footer and no switch-on action beside it", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_builtin" }) });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    const footer = screen.getByTestId("modal-footer");
    expect(within(footer).getByRole("button", { name: "Выключить маскировку" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Включить маскировку" })).not.toBeInTheDocument();
    expect(screen.queryByText(OFF_HINT)).not.toBeInTheDocument();
  });

  it("CB-06: asks with «Отмена» first, runs camouflage_disable on confirm and says it is off", async () => {
    let state: CamouflageStatus = status({ status: "on_builtin" });
    mockServer({
      camouflage_get_status: () => state,
      camouflage_disable: () => {
        state = status({ status: "off" });
        return state;
      },
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    fireEvent.click(disableButton());
    expect(await screen.findByText("Выключить маскировку?")).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Отмена" }));
    await waitFor(() => expect(screen.queryByText("Выключить маскировку?")).not.toBeInTheDocument());
    expect(callsOf("camouflage_disable")).toBe(0);

    fireEvent.click(disableButton());
    await confirmInDialog("Выключить маскировку");

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("camouflage_disable", expect.objectContaining({ host: SSH_PARAMS.host })),
    );
    expect(await screen.findByText(OFF_HINT)).toBeVisible();
    expect(pushSuccess).toHaveBeenCalledWith("Маскировка выключена.");
    expect(enableButton()).toBeEnabled();
  });

  it("CB-07: an undone switch-off keeps the site on, explains once and keeps the footer action", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_disable: () => {
        throw "CAMOUFLAGE_VPN_CHECK_FAILED|restored";
      },
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    fireEvent.click(disableButton());
    await confirmInDialog("Выключить маскировку");

    expect(
      await screen.findByText(
        "После выключения маскировки VPN перестал принимать подключения, поэтому настройки возвращены как были.",
      ),
    ).toBeVisible();
    expect(screen.getByText(PAGE_BUILTIN)).toBeVisible();
    expect(disableButton()).toBeEnabled();
    expect(screen.getAllByRole("alert")).toHaveLength(1);
  });

  it("puts «Открыть сайт» once on the page row and the own-site row under it with «Обзор»", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_builtin" }) });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);

    const page = rowOf("Страница для посторонних");
    expect(within(page).getByRole("button", { name: "Открыть сайт" })).toBeVisible();
    const own = rowOf("Загрузить ваш сайт");
    expect(within(own).getByRole("button", { name: "Обзор" })).toBeVisible();
    expect(within(own).queryByRole("button", { name: "Открыть сайт" })).not.toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: "Открыть сайт" })).toHaveLength(1);
  });

  it("C1: every row of the window centres its control against its one- or two-line description", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_custom" }) });
    render(<Harness />);
    await screen.findByText(PAGE_CUSTOM);

    for (const label of ["Страница для посторонних", "Загрузить ваш сайт", "Встроенная страница"]) {
      const control = within(rowOf(label)).getByRole("button").closest<HTMLElement>("[class*='self-start']");
      expect(control).toBeNull();
    }
  });

  it("G-39-39, C5: nothing between the own-site row and the next row or the footer reserves space", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "on_custom" }) });
    render(<Harness />);
    await screen.findByText(PAGE_CUSTOM);

    // The polite region stays so a check result is announced, but it is empty and has no size.
    const region = screen.getByTestId("camouflage-site-result");
    expect(region).toHaveAttribute("aria-live", "polite");
    expect(region).toBeEmptyDOMElement();
    expect(region.className).not.toMatch(/(^|\s)(min-h|p[btxy]?)-/);
    expect(region.parentElement?.className ?? "").not.toMatch(/(^|\s)(pb|gap)-/);
  });

  it("right-aligns «Опубликовать сайт» and «Отменить выбор файла» under the check line", async () => {
    await chooseFile(inspection());
    await screen.findByText("Проверено: 5 файлов, 2,4 МБ");

    const actions = screen.getByRole("button", { name: "Опубликовать сайт" }).parentElement as HTMLElement;
    expect(actions.className).toContain("justify-end");
    expect(within(actions).getByRole("button", { name: "Отменить выбор файла" })).toBeVisible();
  });

  it("owner rule 9: publishing spins its own button and disables every other action alike", async () => {
    vi.mocked(open).mockResolvedValue(PATH);
    let finish: (value: CamouflageStatus) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_inspect_site: () => inspection(),
      camouflage_publish_custom: () => new Promise<CamouflageStatus>((resolve) => (finish = resolve)),
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);
    fireEvent.click(chooseButton());
    await screen.findByText("Проверено: 5 файлов, 2,4 МБ");

    fireEvent.click(screen.getByRole("button", { name: "Опубликовать сайт" }));

    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Опубликовать сайт" })).toHaveAttribute("aria-busy", "true"),
    );
    expect(screen.getByRole("button", { name: "Опубликовать сайт" })).toBeDisabled();
    expect(chooseButton()).toBeDisabled();
    expect(screen.getByRole("button", { name: "Отменить выбор файла" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Выключить маскировку" })).toBeDisabled();
    expect(screen.queryByRole("button", { name: /Отменить (включение|замену)/ })).not.toBeInTheDocument();
    await waitFor(() => expect(emitStep).not.toBeNull());
    act(() => emitStep?.({ step: "connect_site", status: "running" }));
    expect(await stepList()).toBeVisible();

    await act(async () => finish(status({ status: "on_custom" })));
  });

  it("owner rule 9: going back spins «Вернуть», disables the rest and offers no cancel", async () => {
    let finish: (value: CamouflageStatus) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "on_custom" }),
      camouflage_restore_builtin: () => new Promise<CamouflageStatus>((resolve) => (finish = resolve)),
    });
    render(<Harness />);
    await screen.findByText(PAGE_CUSTOM);

    fireEvent.click(screen.getByRole("button", { name: "Вернуть встроенную страницу" }));
    await confirmInDialog("Вернуть страницу");

    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Вернуть встроенную страницу" })).toHaveAttribute("aria-busy", "true"),
    );
    expect(chooseButton()).toBeDisabled();
    expect(screen.getByRole("button", { name: "Выключить маскировку" })).toBeDisabled();
    expect(await stepList()).toBeVisible();
    expect(screen.queryByRole("button", { name: /Отменить/ })).not.toBeInTheDocument();

    await act(async () => finish(status({ status: "on_builtin" })));
  });
});

describe("CamouflageModal: the other whole-window states", () => {
  it("CB-08: without a real certificate «Включить маскировку» is disabled and described by the reason (D-25)", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "unavailable", domain: null }) });
    render(<Harness />);

    const line = await screen.findByText("Выпустите сертификат для домена во вкладке «Безопасность».");
    expect(line).toBeVisible();
    expect(enableButton()).toBeDisabled();
    expect(enableButton().getAttribute("aria-describedby")).toBe(line.id);
    expect(line.id).not.toBe("");
    expect(screen.queryByText(RESTART_NOTE)).not.toBeInTheDocument();
  });

  it("CB-09: a hand-made site offers only «Заменить сайтом приложения» and asks before replacing it (D-18)", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "manual", managedByUs: false }),
      camouflage_replace_manual: () => status({ status: "on_builtin" }),
    });
    render(<Harness />);

    expect(await screen.findByText("Сайт настроен вручную, приложение его не меняет")).toBeVisible();
    expect(screen.queryByRole("button", { name: "Включить маскировку" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Выключить маскировку" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Обзор" })).not.toBeInTheDocument();
    const replace = within(screen.getByTestId("modal-footer")).getByRole("button", {
      name: "Заменить сайтом приложения",
    });

    fireEvent.click(replace);
    expect(await screen.findByText("Заменить сайт, настроенный вручную?")).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Отмена" }));
    await waitFor(() => expect(screen.queryByText("Заменить сайт, настроенный вручную?")).not.toBeInTheDocument());
    expect(callsOf("camouflage_replace_manual")).toBe(0);

    fireEvent.click(replace);
    await confirmInDialog("Заменить сайт");

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "camouflage_replace_manual",
        expect.objectContaining({ host: SSH_PARAMS.host }),
      ),
    );
    expect(await screen.findByText(PAGE_BUILTIN)).toBeVisible();
  });

  it("CB-11: while the status loads it shows «Проверка состояния…» with the animated bar and no action", async () => {
    mockServer({ camouflage_get_status: () => new Promise(() => {}) });
    render(<Harness />);

    const bar = await screen.findByRole("progressbar", { name: "Проверка состояния…" });
    expect(bar).toHaveAttribute("aria-busy", "true");
    expect(bar).not.toHaveAttribute("aria-valuenow");
    expect(screen.queryByTestId("camouflage-skeleton")).not.toBeInTheDocument();
    expect(screen.queryByTestId("modal-footer")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Обзор" })).not.toBeInTheDocument();
  });
});

const ROLLBACK_FAILED =
  "Не удалось автоматически вернуть прежние настройки. Скопируйте подробности и проверьте сервер.";
const retryButton = () => screen.getByRole("button", { name: "Попробовать снова" });

describe("CamouflageModal: states that need a check (G-39-19, D-17)", () => {
  // The locked windows draw no control that could change the server.
  const expectNoServerChange = () => {
    for (const name of ["Включить маскировку", "Выключить маскировку", "Обзор", "Заменить сайтом приложения"]) {
      expect(screen.queryByRole("button", { name })).not.toBeInTheDocument();
    }
  };

  it("CB-03: a failed way back asks for a server check and locks the actions", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "off" }),
      camouflage_enable: () => {
        throw "CAMOUFLAGE_ROLLBACK_FAILED";
      },
    });
    render(<Harness />);
    await screen.findByText(OFF_HINT);

    fireEvent.click(enableButton());

    expect(await screen.findByText(ROLLBACK_FAILED)).toBeVisible();
    expect(screen.getByTestId("camouflage-modal-failure")).toHaveAttribute("role", "alert");
    expect(retryButton()).toBeEnabled();
    expectNoServerChange();
  });

  it("CB-04: a lost connection says to wait and retry, and locks the actions", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "off" }),
      camouflage_enable: () => {
        throw "CAMOUFLAGE_CONNECTION_LOST";
      },
    });
    render(<Harness />);
    await screen.findByText(OFF_HINT);

    fireEvent.click(enableButton());

    expect(
      await screen.findByText(
        "Связь с сервером прервалась. Подождите минуту и обновите вкладку: приложение проверит, в каком состоянии сервер.",
      ),
    ).toBeVisible();
    expect(retryButton()).toBeEnabled();
    expectNoServerChange();
  });

  it("CB-05: the domain, the host and the password never reach the activity log or the page (D-29)", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "off" }),
      camouflage_enable: () => {
        throw `CAMOUFLAGE_SITE_CHECK_FAILED|restored|${DOMAIN}|${SSH_PARAMS.password}|${SSH_PARAMS.host}`;
      },
    });
    render(<Harness />);
    await screen.findByText(OFF_HINT);

    fireEvent.click(enableButton());
    await screen.findByText("Сайт не открылся по HTTPS, поэтому настройки возвращены как были.");

    const logged = JSON.stringify(activityLogSpy.mock.calls);
    expect(logged).not.toContain(SSH_PARAMS.password);
    expect(logged).not.toContain(SSH_PARAMS.host);
    expect(logged).not.toContain(DOMAIN);
    expect(JSON.stringify(pushSuccess.mock.calls)).not.toContain(SSH_PARAMS.password);
    expect(document.body.textContent).not.toContain(SSH_PARAMS.password);
    expect(document.body.textContent).not.toContain(SSH_PARAMS.host);
  });

  it("CB-10: a broken status asks for a server check and locks the actions", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "broken" }) });
    render(<Harness />);

    expect(await screen.findByText(ROLLBACK_FAILED)).toBeVisible();
    expect(retryButton()).toBeEnabled();
    expectNoServerChange();
  });

  it("CB-12: an unread status claims no state and offers «Попробовать снова»", async () => {
    mockServer({
      camouflage_get_status: () => {
        throw "SSH_CONNECT_FAILED";
      },
    });
    render(<Harness />);

    expect(await screen.findByText("Не удалось проверить состояние")).toBeVisible();
    expect(retryButton()).toBeEnabled();
    expect(screen.queryByText(OFF_HINT)).not.toBeInTheDocument();
    expect(screen.queryByText(PAGE_BUILTIN)).not.toBeInTheDocument();
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expectNoServerChange();
  });

  it("CB-18: an unknown status reads the server again on «Попробовать снова»", async () => {
    let reads = 0;
    mockServer({
      camouflage_get_status: () => {
        reads += 1;
        if (reads === 1) throw "SSH_CONNECT_FAILED";
        return status({ status: "off" });
      },
    });
    render(<Harness />);
    await screen.findByText("Не удалось проверить состояние");

    fireEvent.click(retryButton());

    expect(await screen.findByText(OFF_HINT)).toBeVisible();
    expect(reads).toBe(2);
    expect(enableButton()).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Попробовать снова" })).not.toBeInTheDocument();
  });

  it("CB-16: after a lost connection «Попробовать снова» reads again and a good read unlocks", async () => {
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
    render(<Harness />);
    await screen.findByText(OFF_HINT);
    fireEvent.click(enableButton());
    await screen.findByText(/Связь с сервером прервалась/);
    expect(reads).toBe(1);

    fireEvent.click(retryButton());

    await waitFor(() => expect(reads).toBe(2));
    expect(await screen.findByText(OFF_HINT)).toBeVisible();
    expect(enableButton()).toBeEnabled();
    expect(screen.queryByText(/Связь с сервером прервалась/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Попробовать снова" })).not.toBeInTheDocument();
  });
});

describe("CamouflageModal: a change that is still running on the server (gap 4)", () => {
  it("CB-15: says the change still runs, shows no banner and offers «Проверить сейчас» only", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "pending" }) });
    render(<Harness />);

    expect(await screen.findByText("Сервер заканчивает изменение. Проверяем каждые 15 секунд.")).toBeVisible();
    expect(screen.queryAllByRole("alert")).toHaveLength(0);
    expect(screen.getByRole("button", { name: "Проверить сейчас" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Вернуть прежние настройки" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Попробовать снова" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Обзор" })).not.toBeInTheDocument();
  });

  it("CB-15: «Проверить сейчас» reads the server again and leaves the pending view", async () => {
    let reads = 0;
    mockServer({
      camouflage_get_status: () => {
        reads += 1;
        return status({ status: reads === 1 ? "pending" : "on_builtin" });
      },
    });
    render(<Harness />);
    await screen.findByText("Сервер заканчивает изменение. Проверяем каждые 15 секунд.");
    expect(callsOf("camouflage_get_status")).toBe(1);

    fireEvent.click(screen.getByRole("button", { name: "Проверить сейчас" }));

    expect(await screen.findByText(PAGE_BUILTIN)).toBeVisible();
    expect(callsOf("camouflage_get_status")).toBe(2);
    expect(screen.queryByRole("button", { name: "Проверить сейчас" })).not.toBeInTheDocument();
  });

  it("CB-21: says the change takes longer than usual after 5 minutes, and «Проверить сейчас» restarts the re-check", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"] });
    try {
      mockServer({ camouflage_get_status: () => status({ status: "pending" }) });
      render(<Harness />);
      await act(async () => {});
      for (let i = 0; i < 20; i += 1) {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(15_000);
        });
      }

      expect(screen.getByText("Изменение идёт дольше обычного. Проверьте сервер ещё раз чуть позже.")).toBeVisible();
      expect(screen.queryByText("Сервер заканчивает изменение. Проверяем каждые 15 секунд.")).not.toBeInTheDocument();
      expect(screen.queryAllByRole("alert")).toHaveLength(0);

      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: "Проверить сейчас" }));
      });
      expect(screen.getByText("Сервер заканчивает изменение. Проверяем каждые 15 секунд.")).toBeVisible();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("CamouflageModal: an unfinished change needs its restore (gap 4)", () => {
  const restoreButton = () => screen.getByRole("button", { name: "Вернуть прежние настройки" });

  it("CB-17: shows one banner, asks first, runs the restore once, shows the stages and the result", async () => {
    let finish: (s: CamouflageStatus) => void = () => {};
    mockServer({
      camouflage_get_status: () => status({ status: "needs_restore" }),
      camouflage_retry_restore: () => new Promise<CamouflageStatus>((resolve) => (finish = resolve)),
    });
    render(<Harness />);

    expect(await screen.findByText(ROLLBACK_FAILED)).toBeVisible();
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(screen.queryByRole("button", { name: "Попробовать снова" })).not.toBeInTheDocument();

    fireEvent.click(restoreButton());
    expect(await screen.findByText("Вернуть прежние настройки?")).toBeVisible();
    expect(await confirmButton("Вернуть настройки")).toHaveAttribute("data-variant", "primary");
    fireEvent.click(screen.getByRole("button", { name: "Отмена" }));
    await waitFor(() => expect(screen.queryByText("Вернуть прежние настройки?")).not.toBeInTheDocument());
    expect(callsOf("camouflage_retry_restore")).toBe(0);

    fireEvent.click(restoreButton());
    await confirmInDialog("Вернуть настройки");
    await waitFor(() => expect(callsOf("camouflage_retry_restore")).toBe(1));
    expect(invoke).toHaveBeenCalledWith(
      "camouflage_retry_restore",
      expect.objectContaining({ host: SSH_PARAMS.host, user: SSH_PARAMS.user }),
    );
    await waitFor(() => expect(emitStep).not.toBeNull());
    act(() => emitStep?.({ step: "restore_settings", status: "running" }));
    expect(await stepList()).toBeVisible();
    // The pressed footer button spins and nothing can be cancelled.
    expect(restoreButton()).toHaveAttribute("aria-busy", "true");
    expect(restoreButton()).toBeDisabled();
    expect(screen.queryByRole("button", { name: /Отменить/ })).not.toBeInTheDocument();

    await act(async () => finish(status({ status: "off" })));
    expect(await screen.findByText(OFF_HINT)).toBeVisible();
    expect(pushSuccess).toHaveBeenCalledWith("Прежние настройки возвращены.");
    expect(screen.queryByRole("button", { name: "Вернуть прежние настройки" })).not.toBeInTheDocument();
    expect(enableButton()).toBeEnabled();
  });

  it("CB-17: stays offered, with the banner, when the restore fails again", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "needs_restore" }),
      camouflage_retry_restore: () => {
        throw "CAMOUFLAGE_ROLLBACK_FAILED";
      },
    });
    render(<Harness />);
    await screen.findByText(ROLLBACK_FAILED);

    fireEvent.click(restoreButton());
    await confirmInDialog("Вернуть настройки");

    await waitFor(() => expect(callsOf("camouflage_retry_restore")).toBe(1));
    expect(await screen.findByText(ROLLBACK_FAILED)).toBeVisible();
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(restoreButton()).toBeEnabled();
  });

  it("CB-17: is offered after a failure that left the server unchecked, once the server answers needs_restore", async () => {
    let reads = 0;
    mockServer({
      camouflage_get_status: () => {
        reads += 1;
        return status({ status: reads === 1 ? "off" : "needs_restore" });
      },
      camouflage_enable: () => {
        throw "CAMOUFLAGE_ROLLBACK_FAILED";
      },
    });
    render(<Harness />);
    await screen.findByText(OFF_HINT);
    fireEvent.click(enableButton());
    await screen.findByText(ROLLBACK_FAILED);
    expect(screen.queryByRole("button", { name: "Вернуть прежние настройки" })).not.toBeInTheDocument();

    fireEvent.click(retryButton());

    expect(await screen.findByRole("button", { name: "Вернуть прежние настройки" })).toBeVisible();
    expect(screen.queryByRole("button", { name: "Попробовать снова" })).not.toBeInTheDocument();
  });
});

describe("CamouflageModal: one message at a time (G-39-14)", () => {
  it("CB-21: shows a single banner for a switch-on that was undone", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "off" }),
      camouflage_enable: () => {
        throw "CAMOUFLAGE_SITE_CHECK_FAILED|restored";
      },
    });
    render(<Harness />);
    await screen.findByText(OFF_HINT);

    fireEvent.click(enableButton());

    await screen.findByTestId("camouflage-modal-failure");
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(enableButton()).toBeEnabled();
  });

  it("CB-21: shows a single banner when the way back failed and when the server needs its restore", async () => {
    mockServer({ camouflage_get_status: () => status({ status: "needs_restore" }) });
    render(<Harness />);

    await screen.findByTestId("camouflage-modal-failure");
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(screen.getByRole("button", { name: "Вернуть прежние настройки" })).toBeVisible();
  });

  it("a refused replacement of a hand-made site shows one banner above the hand-made line", async () => {
    mockServer({
      camouflage_get_status: () => status({ status: "manual", managedByUs: false }),
      camouflage_replace_manual: () => {
        throw "CAMOUFLAGE_UPLOAD_FAILED|restored";
      },
    });
    render(<Harness />);
    await screen.findByText("Сайт настроен вручную, приложение его не меняет");

    fireEvent.click(screen.getByTestId("camouflage-replace-button"));
    await confirmInDialog("Заменить сайт");

    expect(
      await screen.findByText("Не удалось передать страницу на сервер. Сервер возвращён к прежним настройкам."),
    ).toBeVisible();
    expect(screen.getByText("Сайт настроен вручную, приложение его не меняет")).toBeVisible();
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(screen.getByTestId("camouflage-replace-button")).toBeEnabled();
  });

  it("a file that fails its check replaces an older failure banner instead of stacking with it", async () => {
    vi.mocked(open).mockResolvedValue(PATH);
    mockServer({
      camouflage_get_status: () => status({ status: "on_builtin" }),
      camouflage_disable: () => {
        throw "CAMOUFLAGE_VPN_CHECK_FAILED|restored";
      },
      camouflage_inspect_site: () => {
        throw "SITE_NO_INDEX";
      },
    });
    render(<Harness />);
    await screen.findByText(PAGE_BUILTIN);
    fireEvent.click(screen.getByTestId("camouflage-disable-button"));
    await confirmInDialog("Выключить маскировку");
    await screen.findByTestId("camouflage-modal-failure");

    fireEvent.click(chooseButton());

    expect(await screen.findByText("В архиве нет файла index.html в корне.")).toBeVisible();
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(screen.queryByTestId("camouflage-modal-failure")).not.toBeInTheDocument();
  });

  it("names the own-site row with the same «ваш сайт» as the page row and the card (one term, 39-62)", () => {
    const title = i18n.t("server.service.camouflage.modal.custom_title", { lng: "ru" });
    expect(title).toBe("Загрузить ваш сайт");
    expect(title.toLowerCase()).toContain(i18n.t("server.service.camouflage.modal.page_custom", { lng: "ru" }).toLowerCase());
    expect(title).not.toMatch(/свой/i);
  });
});
