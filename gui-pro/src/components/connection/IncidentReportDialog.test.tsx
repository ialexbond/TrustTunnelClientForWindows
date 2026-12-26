import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, waitFor, act } from "@testing-library/react";
import i18n from "../../shared/i18n";
import ru from "../../shared/i18n/locales/ru.json";
import en from "../../shared/i18n/locales/en.json";
import { renderWithProviders as render } from "../../test/test-utils";
import { IncidentReportDialog } from "./IncidentReportDialog";

// D-29: the activity log must never see the report text; the spy is the proof.
const { activityLogSpy, invokeMock, saveMock, desktopDirMock } = vi.hoisted(() => ({
  activityLogSpy: vi.fn(),
  invokeMock: vi.fn(),
  saveMock: vi.fn(),
  desktopDirMock: vi.fn(),
}));

vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ save: saveMock }));
vi.mock("@tauri-apps/api/path", () => ({
  desktopDir: desktopDirMock,
  join: (...parts: string[]) => Promise.resolve(parts.join("/")),
}));

const REPORT_TEXT = "REPORT-BODY-MARKER-4471 secret-looking text";
const FILE_NAME = "trusttunnel-report-2026-10-28-0930.txt";
const TARGETS_WITH_SSH = [{ configId: "s1", name: "Германия", hasSshAccess: true }];
const TARGETS_NO_SSH = [{ configId: "s1", name: "Германия", hasSshAccess: false }];

type PeriodArg = { kind: string; dropId?: string };

interface Backend {
  targets?: unknown;
  /** Answers per period; wins over `targets` when given. */
  targetsFor?: (period: PeriodArg) => unknown;
  build?: () => unknown;
  write?: () => unknown;
  drops?: unknown;
  loggingEnabled?: unknown;
  setLogging?: () => unknown;
}

function mockBackend({
  targets = TARGETS_WITH_SSH,
  targetsFor,
  build,
  write,
  drops = [],
  loggingEnabled = true,
  setLogging,
}: Backend = {}) {
  invokeMock.mockImplementation(async (cmd: string, args?: { period?: PeriodArg }) => {
    switch (cmd) {
      case "report_journal_targets":
        return targetsFor && args?.period ? targetsFor(args.period) : targets;
      case "build_incident_report":
        return build
          ? build()
          : { text: REPORT_TEXT, fullLogsOff: false, fileName: FILE_NAME };
      case "write_string_to_path":
        return write ? write() : undefined;
      case "get_recent_drops":
        return drops;
      case "get_logging_enabled":
        return loggingEnabled;
      case "set_logging_enabled":
        return setLogging ? setLogging() : undefined;
      default:
        return null;
    }
  });
}

function calls(cmd: string) {
  return invokeMock.mock.calls.filter((c) => c[0] === cmd);
}

function lastCall(cmd: string) {
  const all = calls(cmd);
  return all[all.length - 1];
}

async function openDialog(props: Partial<React.ComponentProps<typeof IncidentReportDialog>> = {}) {
  const onClose = props.onClose ?? vi.fn();
  render(<IncidentReportDialog open onClose={onClose} {...props} />);
  await screen.findByRole("dialog", { name: "Отчёт о сбое" });
  return { onClose };
}

/** The save button is enabled once the dialog knows whether a server journal is possible. */
async function readySaveButton() {
  const button = screen.getByRole("button", { name: "Сохранить отчёт" });
  await waitFor(() => expect(button).toBeEnabled());
  return button;
}

describe("IncidentReportDialog: build and save (D-20, D-22)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    invokeMock.mockReset();
    saveMock.mockReset();
    desktopDirMock.mockReset();
    desktopDirMock.mockResolvedValue("C:/Users/demo/Desktop");
    activityLogSpy.mockReset();
    i18n.changeLanguage("ru");
    mockBackend();
  });

  it("has a dialog named «Отчёт о сбое» with save and cancel buttons", async () => {
    await openDialog();
    const dialog = screen.getByRole("dialog", { name: "Отчёт о сбое" });
    expect(dialog).toHaveAttribute("aria-modal", "true");
    expect(screen.getByRole("button", { name: "Сохранить отчёт" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Отмена" })).toBeInTheDocument();
  });

  it("builds once, asks where to save, writes the text and tells the user", async () => {
    saveMock.mockResolvedValue("C:/Users/demo/Desktop/" + FILE_NAME);
    const onSaved = vi.fn();
    const { onClose } = await openDialog({ onSaved });
    fireEvent.click(await readySaveButton());

    await waitFor(() => expect(calls("write_string_to_path")).toHaveLength(1));
    expect(calls("build_incident_report")).toHaveLength(1);
    expect(calls("build_incident_report")[0][1]).toEqual({
      request: {
        period: { kind: "last-hour" },
        includeServerJournal: true,
        buildLabel: __BUILD_HASH__ || null,
      },
    });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const options = saveMock.mock.calls[0][0] as {
      defaultPath: string;
      filters: Array<{ name: string; extensions: string[] }>;
    };
    expect(options.defaultPath).toBe("C:/Users/demo/Desktop/" + FILE_NAME);
    expect(options.filters[0].extensions).toEqual(["txt"]);
    // FE-10: the native Save-As window shows this name to the user, so it is translated.
    expect(options.filters[0].name).toBe("Текстовый файл");
    expect(calls("write_string_to_path")[0][1]).toEqual({
      content: REPORT_TEXT,
      destination: "C:/Users/demo/Desktop/" + FILE_NAME,
    });
    expect(await screen.findByText("Отчёт сохранён")).toBeInTheDocument();
    expect(onSaved).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("falls back to the bare file name when the Desktop folder cannot be resolved", async () => {
    desktopDirMock.mockRejectedValue(new Error("no desktop"));
    saveMock.mockResolvedValue(null);
    await openDialog();
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));
    expect((saveMock.mock.calls[0][0] as { defaultPath: string }).defaultPath).toBe(FILE_NAME);
  });

  it("writes nothing and shows no error when the save dialog is cancelled", async () => {
    saveMock.mockResolvedValue(null);
    const onSaved = vi.fn();
    const { onClose } = await openDialog({ onSaved });
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));
    // The busy state ends: the save button works again.
    await waitFor(() => expect(screen.getByRole("button", { name: "Сохранить отчёт" })).toBeEnabled());
    expect(calls("write_string_to_path")).toHaveLength(0);
    expect(screen.queryByText("Не удалось собрать отчёт")).not.toBeInTheDocument();
    expect(screen.queryByText("Отчёт сохранён")).not.toBeInTheDocument();
    expect(onSaved).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("shows a busy state while building and ignores a second press", async () => {
    let finish: (value: unknown) => void = () => {};
    mockBackend({
      build: () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    });
    saveMock.mockResolvedValue(null);
    await openDialog();
    const button = await readySaveButton();
    fireEvent.click(button);

    const busy = await screen.findByRole("button", { name: "Собираем отчёт…" });
    expect(busy).toBeDisabled();
    expect(busy).toHaveAttribute("aria-busy", "true");
    fireEvent.click(busy);
    fireEvent.click(busy);
    expect(calls("build_incident_report")).toHaveLength(1);

    await act(async () => {
      finish({ text: REPORT_TEXT, fullLogsOff: false, fileName: FILE_NAME });
    });
    await waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));
  });

  it("shows a translated sentence when the build fails and logs only the code", async () => {
    mockBackend({
      build: () => {
        throw "REPORT_BAD_REQUEST";
      },
    });
    const onSaved = vi.fn();
    const { onClose } = await openDialog({ onSaved });
    fireEvent.click(await readySaveButton());

    expect(await screen.findByText("Не удалось собрать отчёт")).toBeInTheDocument();
    expect(screen.queryByText(/REPORT_BAD_REQUEST/)).not.toBeInTheDocument();
    expect(saveMock).not.toHaveBeenCalled();
    expect(onSaved).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
    expect(activityLogSpy).toHaveBeenCalledWith("ERROR", "report.failed code=REPORT_BAD_REQUEST");
    // The button is usable again after a failure.
    expect(screen.getByRole("button", { name: "Сохранить отчёт" })).toBeEnabled();
  });

  it("says the file could not be saved when the write fails, without raw text", async () => {
    saveMock.mockResolvedValue("C:/Users/demo/Desktop/" + FILE_NAME);
    mockBackend({
      write: () => {
        throw "WRITE_FAILED|disk is full";
      },
    });
    const onSaved = vi.fn();
    await openDialog({ onSaved });
    fireEvent.click(await readySaveButton());

    expect(await screen.findByText("Не удалось сохранить отчёт")).toBeInTheDocument();
    expect(screen.queryByText(/disk is full/)).not.toBeInTheDocument();
    expect(onSaved).not.toHaveBeenCalled();
  });

  it("never lets the report text reach the activity log or the screen (D-29)", async () => {
    saveMock.mockResolvedValue("C:/Users/demo/Desktop/" + FILE_NAME);
    await openDialog();
    fireEvent.click(await readySaveButton());
    await screen.findByText("Отчёт сохранён");

    expect(activityLogSpy).toHaveBeenCalledWith("STATE", "report.saved");
    const logged = activityLogSpy.mock.calls.flat().filter((a): a is string => typeof a === "string");
    expect(logged.some((line) => line.includes("REPORT-BODY-MARKER"))).toBe(false);
    expect(document.body.textContent).not.toContain("REPORT-BODY-MARKER");
  });

  it("includes the server journal by default when a server has saved SSH access", async () => {
    await openDialog();
    const box = screen.getByRole("checkbox", { name: "Добавить журнал сервера" });
    await waitFor(() => expect(box).toHaveAttribute("aria-checked", "true"));
    expect(box).toBeEnabled();
  });

  it("lets the user leave the server journal out", async () => {
    saveMock.mockResolvedValue(null);
    await openDialog();
    const box = screen.getByRole("checkbox", { name: "Добавить журнал сервера" });
    await waitFor(() => expect(box).toHaveAttribute("aria-checked", "true"));
    fireEvent.click(box);
    expect(box).toHaveAttribute("aria-checked", "false");
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(1));
    expect(
      (calls("build_incident_report")[0][1] as { request: { includeServerJournal: boolean } }).request
        .includeServerJournal,
    ).toBe(false);
  });

  it("disables the server journal with a plain hint when no server has SSH access", async () => {
    mockBackend({ targets: TARGETS_NO_SSH });
    saveMock.mockResolvedValue(null);
    await openDialog();
    const box = screen.getByRole("checkbox", { name: "Добавить журнал сервера" });
    expect(await screen.findByText("Нет сохранённого SSH-доступа к серверу")).toBeInTheDocument();
    expect(box).toBeDisabled();
    expect(box).toHaveAttribute("aria-checked", "false");
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(1));
    expect(
      (calls("build_incident_report")[0][1] as { request: { includeServerJournal: boolean } }).request
        .includeServerJournal,
    ).toBe(false);
  });

  // Owner UAT 2026-10-28: switching the period made the hint vanish and come back, so the dialog
  // jumped under the user's click. The last answer stays on screen while Save waits for the new one.
  it("keeps the server journal hint on screen while a new period's answer is loading", async () => {
    let release: (value: unknown) => void = () => {};
    let calls_ = 0;
    mockBackend({
      targetsFor: () => {
        calls_ += 1;
        return calls_ === 1 ? TARGETS_NO_SSH : new Promise((resolve) => (release = resolve));
      },
    });
    await openDialog();
    expect(await screen.findByText("Нет сохранённого SSH-доступа к серверу")).toBeVisible();
    fireEvent.click(screen.getByRole("radio", { name: "Последние 6 часов" }));
    expect(screen.getByText("Нет сохранённого SSH-доступа к серверу")).toBeVisible();
    expect(screen.getByRole("button", { name: "Сохранить отчёт" })).toBeDisabled();
    await act(async () => release(TARGETS_NO_SSH));
    await readySaveButton();
  });
});

// ── The drop list, ready periods and the full-logs-off offer ──────────────────────────────────────

/** Local wall times, so the HH:MM on screen is the same in every time zone. */
function drop(over: Record<string, unknown> = {}) {
  return {
    id: "aa01",
    at: "2026-10-28T09:41:12.000",
    kind: "drop",
    serverName: "Германия",
    landedServerName: null,
    cause: "tunnel-lost",
    action: "recovered",
    protocol: "http3",
    sessionSecs: 600,
    goneMs: 4000,
    ...over,
  };
}

// Newest first, as `get_recent_drops` returns them.
const THREE_DROPS = [
  drop({ id: "aa03", at: "2026-10-28T09:41:12.000", serverName: "Германия", cause: "tunnel-lost" }),
  drop({ id: "aa02", at: "2026-10-28T08:15:03.000", serverName: "Польша", cause: "internet-lost" }),
  drop({ id: "aa01", at: "2026-10-27T22:02:40.000", serverName: "Финляндия", cause: "core-exited" }),
];

function radio(name: string | RegExp) {
  return screen.getByRole("radio", { name });
}

function lastBuildPeriod() {
  const all = calls("build_incident_report");
  return (all[all.length - 1][1] as { request: { period: unknown } }).request.period;
}

describe("IncidentReportDialog: the period choice (D-21, E-07)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    invokeMock.mockReset();
    saveMock.mockReset();
    desktopDirMock.mockReset();
    desktopDirMock.mockResolvedValue("C:/Users/demo/Desktop");
    activityLogSpy.mockReset();
    i18n.changeLanguage("ru");
    saveMock.mockResolvedValue(null);
  });

  it("lists every recent drop with time, server and translated cause, newest first and preselected", async () => {
    mockBackend({ drops: THREE_DROPS });
    await openDialog();
    expect(await screen.findByRole("radiogroup", { name: "За какое время" })).toBeInTheDocument();
    const newest = await screen.findByRole("radio", { name: "Сбой 09:41 · Германия · туннель оборвался" });
    expect(newest).toBeChecked();
    expect(radio("Сбой 08:15 · Польша · пропал интернет")).not.toBeChecked();
    expect(radio("Сбой 22:02 · Финляндия · ядро остановилось")).not.toBeChecked();
    // No raw code reaches the screen.
    expect(document.body.textContent).not.toMatch(/tunnel-lost|internet-lost|core-exited/);
    // The drops come before the ready periods.
    const labels = screen.getAllByRole("radio").map((r) => r.closest("label")?.textContent ?? "");
    expect(labels.slice(-3)).toEqual(["Последний час", "Последние 6 часов", "Последние 24 часа"]);
  });

  it("names a reconnect for silent site names in words, not by its code (CONN-DNS-03)", async () => {
    mockBackend({
      drops: [drop({ id: "cc01", at: "2026-10-28T09:41:12.000", serverName: "Германия", cause: "names-lost" })],
    });
    await openDialog();
    expect(
      await screen.findByRole("radio", { name: /Германия.*сайты не открывались по именам/ }),
    ).toBeInTheDocument();
    expect(document.body.textContent).not.toMatch(/names-lost/);
  });

  it("builds the report for the drop the user picked", async () => {
    mockBackend({ drops: THREE_DROPS });
    await openDialog();
    fireEvent.click(await screen.findByRole("radio", { name: "Сбой 08:15 · Польша · пропал интернет" }));
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(1));
    expect(lastBuildPeriod()).toEqual({ kind: "drop", dropId: "aa02" });
  });

  it("starts on preselectedDropId, not on the newest drop", async () => {
    mockBackend({ drops: THREE_DROPS });
    await openDialog({ preselectedDropId: "aa01" });
    const chosen = await screen.findByRole("radio", { name: "Сбой 22:02 · Финляндия · ядро остановилось" });
    expect(chosen).toBeChecked();
    expect(radio("Сбой 09:41 · Германия · туннель оборвался")).not.toBeChecked();
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(1));
    expect(lastBuildPeriod()).toEqual({ kind: "drop", dropId: "aa01" });
  });

  it("falls back to the newest drop when preselectedDropId is not in the journal any more", async () => {
    mockBackend({ drops: THREE_DROPS });
    await openDialog({ preselectedDropId: "ffff" });
    expect(await screen.findByRole("radio", { name: "Сбой 09:41 · Германия · туннель оборвался" })).toBeChecked();
  });

  it("says the list is loading while the journal is read, then replaces the line with the list", async () => {
    let release: (value: unknown) => void = () => {};
    mockBackend();
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd: string, args?: unknown) =>
      cmd === "get_recent_drops" ? new Promise((resolve) => (release = resolve)) : base(cmd, args),
    );
    await openDialog();
    expect(screen.getByText("Загружаем список…")).toBeVisible();
    expect(screen.getByRole("button", { name: "Сохранить отчёт" })).toBeDisabled();
    await act(async () => release([]));
    expect(await screen.findByText("Сбоев пока не было")).toBeVisible();
    expect(screen.queryByText("Загружаем список…")).not.toBeInTheDocument();
    expect(ru.incident.loading).toBe("Загружаем список…");
    expect(en.incident.loading).toBe("Loading the list…");
  });

  it("says there were no drops and preselects the last hour", async () => {
    mockBackend({ drops: [] });
    await openDialog();
    expect(await screen.findByText("Сбоев пока не было")).toBeInTheDocument();
    expect(radio("Последний час")).toBeChecked();
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(1));
    expect(lastBuildPeriod()).toEqual({ kind: "last-hour" });
  });

  it("sends the 6-hour and 24-hour period kinds", async () => {
    mockBackend({ drops: [] });
    await openDialog();
    fireEvent.click(await screen.findByRole("radio", { name: "Последние 6 часов" }));
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(1));
    expect(lastBuildPeriod()).toEqual({ kind: "last6h" });

    fireEvent.click(screen.getByRole("radio", { name: "Последние 24 часа" }));
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(2));
    expect(lastBuildPeriod()).toEqual({ kind: "last24h" });
  });

  it("lists a planned restart under its own name, never as a «Сбой», and lets the user pick it", async () => {
    mockBackend({
      drops: [drop({ id: "bb01", kind: "planned-restart", cause: "client-verbose", action: "planned-reconnect" })],
    });
    await openDialog();
    const planned = await screen.findByRole("radio", { name: "Плановый перезапуск 09:41 · Германия" });
    expect(document.body.textContent).not.toContain("Сбой 09:41");
    fireEvent.click(planned);
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(1));
    expect(lastBuildPeriod()).toEqual({ kind: "drop", dropId: "bb01" });
  });

  it("FE-09: preselects the newest real drop, not a newer planned restart", async () => {
    mockBackend({
      drops: [
        drop({ id: "bb01", kind: "planned-restart", cause: "server-verbose", action: "planned-reconnect", at: "2026-10-28T10:30:00.000" }),
        drop({ id: "aa02", at: "2026-10-28T08:15:03.000", serverName: "Польша", cause: "internet-lost" }),
      ],
    });
    await openDialog();
    expect(await screen.findByRole("radio", { name: "Сбой 08:15 · Польша · пропал интернет" })).toBeChecked();
    expect(screen.getByRole("radio", { name: /^Плановый перезапуск/ })).not.toBeChecked();
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(1));
    expect(lastBuildPeriod()).toEqual({ kind: "drop", dropId: "aa02" });
  });

  it("FE-09: with only planned restarts the last hour is preselected", async () => {
    mockBackend({
      drops: [drop({ id: "bb01", kind: "planned-restart", cause: "client-verbose", action: "planned-reconnect" })],
    });
    await openDialog();
    await screen.findByRole("radio", { name: /^Плановый перезапуск/ });
    expect(radio("Последний час")).toBeChecked();
  });

  it("FE-09: a planned restart opened from a notice (preselectedDropId) is still honoured", async () => {
    mockBackend({
      drops: [drop({ id: "bb01", kind: "planned-restart", cause: "client-verbose", action: "planned-reconnect" })],
    });
    await openDialog({ preselectedDropId: "bb01" });
    expect(await screen.findByRole("radio", { name: /^Плановый перезапуск/ })).toBeChecked();
  });

  it("FE-09: the planned restart label reads in English too", async () => {
    i18n.changeLanguage("en");
    mockBackend({
      drops: [drop({ id: "bb01", kind: "planned-restart", cause: "server-verbose", action: "planned-reconnect" })],
    });
    render(<IncidentReportDialog open onClose={vi.fn()} />);
    expect(await screen.findByRole("radio", { name: "Planned restart 09:41 · Германия" })).toBeInTheDocument();
  });

  it("D-06: lists a near-drop under its own name with the seconds the probes failed, never as a «Сбой»", async () => {
    mockBackend({
      drops: [
        drop({ id: "nd01", kind: "near-drop", cause: "tunnel-lost", action: "kept-session", goneMs: 31400, serverName: "Server A" }),
      ],
    });
    await openDialog();
    const near = await screen.findByRole("radio", { name: "Почти обрыв 09:41 · Server A · проверки не проходили 31 с" });
    expect(near).toBeVisible();
    expect(near.closest("label")?.textContent ?? "").not.toContain("Сбой");
    // A near-drop is not a drop: the default stays on the last hour.
    expect(radio("Последний час")).toBeChecked();
    fireEvent.click(near);
    fireEvent.click(await readySaveButton());
    await waitFor(() => expect(calls("build_incident_report")).toHaveLength(1));
    expect(lastBuildPeriod()).toEqual({ kind: "drop", dropId: "nd01" });
  });

  it("D-06: the near-drop label reads in English too", async () => {
    i18n.changeLanguage("en");
    mockBackend({
      drops: [
        drop({ id: "nd01", kind: "near-drop", cause: "tunnel-lost", action: "kept-session", goneMs: 31400, serverName: "Server A" }),
      ],
    });
    render(<IncidentReportDialog open onClose={vi.fn()} />);
    const near = await screen.findByRole("radio", { name: "Near-drop 09:41 · Server A · probes failed for 31 s" });
    expect(near).toBeInTheDocument();
    expect(near.closest("label")?.textContent ?? "").not.toContain("Drop ");
  });

  it("D-06: a near-drop without goneMs shows a question mark, never NaN", async () => {
    mockBackend({ drops: [drop({ id: "nd01", kind: "near-drop", action: "kept-session", goneMs: null })] });
    await openDialog();
    expect(
      await screen.findByRole("radio", { name: "Почти обрыв 09:41 · Германия · проверки не проходили ? с" }),
    ).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("NaN");
  });

  it("names a missing server and an unknown cause in words, never as a code", async () => {
    mockBackend({ drops: [drop({ serverName: null, cause: "brand-new-cause" })] });
    await openDialog();
    expect(
      await screen.findByRole("radio", { name: "Сбой 09:41 · сервер не указан · причина не определена" }),
    ).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("brand-new-cause");
  });

  it("shows the time in the PC zone for a timestamp with an offset", async () => {
    const at = "2026-10-28T09:41:12.000+05:00";
    mockBackend({ drops: [drop({ at })] });
    await openDialog();
    const expected = new Intl.DateTimeFormat("ru", { hour: "2-digit", minute: "2-digit", hour12: false }).format(
      new Date(at),
    );
    expect(
      await screen.findByRole("radio", { name: `Сбой ${expected} · Германия · туннель оборвался` }),
    ).toBeInTheDocument();
  });

  it("writes the labels in English when the interface is English", async () => {
    await i18n.changeLanguage("en");
    mockBackend({ drops: THREE_DROPS });
    render(<IncidentReportDialog open onClose={vi.fn()} />);
    expect(await screen.findByRole("radio", { name: "Drop 09:41 · Германия · tunnel lost" })).toBeChecked();
    expect(radio("Last 6 hours")).toBeInTheDocument();
    await i18n.changeLanguage("ru");
  });

  it("asks for the server journal again when the period changes and follows the answer", async () => {
    mockBackend({
      drops: THREE_DROPS,
      targetsFor: (period) => (period.kind === "drop" && period.dropId === "aa03" ? TARGETS_WITH_SSH : TARGETS_NO_SSH),
    });
    await openDialog();
    const box = screen.getByRole("checkbox", { name: "Добавить журнал сервера" });
    await waitFor(() => expect(box).toHaveAttribute("aria-checked", "true"));
    expect(lastCall("report_journal_targets")[1]).toEqual({ period: { kind: "drop", dropId: "aa03" } });

    fireEvent.click(radio("Сбой 08:15 · Польша · пропал интернет"));
    await waitFor(() =>
      expect(lastCall("report_journal_targets")[1]).toEqual({ period: { kind: "drop", dropId: "aa02" } }),
    );
    expect(await screen.findByText("Нет сохранённого SSH-доступа к серверу")).toBeInTheDocument();
    expect(box).toBeDisabled();
    expect(box).toHaveAttribute("aria-checked", "false");
  });
});

describe("IncidentReportDialog: full logs off (D-24)", () => {
  const NOTE = "Полные логи выключены — в отчёт попадёт только журнал сбоев";

  beforeEach(() => {
    vi.clearAllMocks();
    invokeMock.mockReset();
    saveMock.mockReset();
    desktopDirMock.mockReset();
    desktopDirMock.mockResolvedValue("C:/Users/demo/Desktop");
    activityLogSpy.mockReset();
    i18n.changeLanguage("ru");
  });

  it("says only the drop journal is included and offers to turn collection on", async () => {
    mockBackend({ loggingEnabled: false });
    await openDialog();
    expect(await screen.findByText(NOTE)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Включить сбор логов" })).toBeInTheDocument();
  });

  it("turns collection on in place and hides the note", async () => {
    mockBackend({ loggingEnabled: false });
    await openDialog();
    fireEvent.click(await screen.findByRole("button", { name: "Включить сбор логов" }));
    await waitFor(() => expect(calls("set_logging_enabled")).toHaveLength(1));
    expect(calls("set_logging_enabled")[0][1]).toEqual({ enabled: true });
    await waitFor(() => expect(screen.queryByText(NOTE)).not.toBeInTheDocument());
    expect(screen.queryByRole("button", { name: "Включить сбор логов" })).not.toBeInTheDocument();
  });

  it("keeps the note and says so when the switch is refused", async () => {
    mockBackend({
      loggingEnabled: false,
      setLogging: () => {
        throw "LOG_RETENTION_INVALID";
      },
    });
    await openDialog();
    fireEvent.click(await screen.findByRole("button", { name: "Включить сбор логов" }));
    expect(await screen.findByText("Не удалось включить сбор логов")).toBeInTheDocument();
    expect(screen.getByText(NOTE)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Включить сбор логов" })).toBeEnabled();
    expect(document.body.textContent).not.toContain("LOG_RETENTION_INVALID");
  });

  it("shows no note when full logs are on", async () => {
    mockBackend({ loggingEnabled: true });
    await openDialog();
    await waitFor(() => expect(calls("get_logging_enabled")).toHaveLength(1));
    expect(screen.queryByText(NOTE)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Включить сбор логов" })).not.toBeInTheDocument();
  });
});
