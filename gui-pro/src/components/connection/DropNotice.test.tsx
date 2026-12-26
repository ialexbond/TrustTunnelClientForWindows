import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, act, waitFor, within } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { renderWithProviders as render } from "../../test/test-utils";
import { DropNotice } from "./DropNotice";
import StatusPanel from "../StatusPanel";

const { invokeMock, listenMock, saveMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
  saveMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ save: saveMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock, emit: vi.fn() }));
vi.mock("@tauri-apps/api/path", () => ({
  desktopDir: vi.fn().mockResolvedValue("C:/Desktop"),
  join: (...parts: string[]) => Promise.resolve(parts.join("/")),
}));

// Fictional server names: nothing here looks like real data.
// The time has no zone so the screen shows the same clock on every machine.
function dropEntry(overrides: Record<string, unknown> = {}) {
  return {
    id: "aa02",
    at: new Date(Date.now() - 5 * 60_000).toISOString(),
    kind: "drop",
    serverName: "Германия",
    landedServerName: "Польша",
    cause: "tunnel-lost",
    action: "failover",
    protocol: "http3",
    sessionSecs: 320,
    goneMs: 21000,
    ...overrides,
  };
}

let journal: unknown[] = [];
let handlers: Array<(event: { payload: unknown }) => void> = [];
const unlistenMock = vi.fn();

function mockBackend() {
  invokeMock.mockImplementation(async (cmd: string) => {
    switch (cmd) {
      case "get_recent_drops":
        return journal;
      case "report_journal_targets":
        return [{ configId: "s1", name: "Германия", hasSshAccess: false }];
      case "get_logging_enabled":
        return true;
      case "build_incident_report":
        return { text: "REPORT-BODY", fullLogsOff: false, fileName: "trusttunnel-report-demo.txt" };
      default:
        return null;
    }
  });
  listenMock.mockImplementation(async (_event: string, handler: (event: { payload: unknown }) => void) => {
    handlers.push(handler);
    return unlistenMock;
  });
}

/** The backend fires `drop-recorded` once per closed drop; the notice then reads the journal. */
async function fireDropRecorded(id = "aa02") {
  await act(async () => {
    for (const handler of handlers) handler({ payload: id });
  });
}

describe("DropNotice", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    journal = [];
    handlers = [];
    i18n.changeLanguage("ru");
    mockBackend();
  });

  it("shows the newest drop after a drop-recorded event", async () => {
    // Only Date is faked: the entry is recent against this clock, whatever the real day is.
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("2026-10-28T09:50:00.000"));
    try {
      render(<DropNotice />);
      expect(screen.queryByRole("status")).not.toBeInTheDocument();

      journal = [dropEntry({ at: "2026-10-28T09:41:12.000" })];
      await fireDropRecorded();

      const notice = await screen.findByRole("status");
      expect(notice).toBeVisible();
      expect(notice).toHaveTextContent("Связь прерывалась");
      expect(notice).toHaveTextContent("09:41 · Германия · перешли на другой сервер · без интернета 21 с");
      // role="status" already implies a polite live region; a second aria-live would only repeat it.
      expect(notice).not.toHaveAttribute("aria-live");
    } finally {
      vi.useRealTimers();
    }
  });

  it("opens the report dialog with that drop preselected", async () => {
    journal = [dropEntry({ id: "aa02" }), dropEntry({ id: "aa01", serverName: "Польша" })];
    render(<DropNotice />);

    fireEvent.click(await screen.findByRole("button", { name: "Сохранить отчёт" }));

    const dialog = await screen.findByRole("dialog", { name: "Отчёт о сбое" });
    expect(dialog).toBeVisible();
    const radios = await screen.findAllByRole("radio");
    // Drops come first in the list, newest first; the notice's drop is the checked one.
    expect(radios[0]).toBeChecked();
    expect(radios[1]).not.toBeChecked();
  });

  it("preselects the drop the notice is about, not the newest row of the dialog", async () => {
    // A newer drop landed between the notice and the dialog's own read of the journal.
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "get_recent_drops") {
        reads += 1;
        return reads === 1 ? [dropEntry({ id: "aa02" })] : [dropEntry({ id: "aa03" }), dropEntry({ id: "aa02" })];
      }
      if (cmd === "report_journal_targets") return [{ configId: "s1", name: "Германия", hasSshAccess: false }];
      if (cmd === "get_logging_enabled") return true;
      return null;
    });
    render(<DropNotice />);

    fireEvent.click(await screen.findByRole("button", { name: "Сохранить отчёт" }));

    // The dialog lists two drops and three ready periods once its own read of the journal is in.
    await waitFor(() => expect(screen.getAllByRole("radio")).toHaveLength(5));
    const radios = screen.getAllByRole("radio");
    expect(radios[1]).toBeChecked();
    expect(radios[0]).not.toBeChecked();
  });

  it("D-06: never shows a near-drop, even as the newest entry; the older drop is still shown", async () => {
    // A near-drop is not a drop: the session survived, so the notice must not raise it.
    journal = [
      dropEntry({ id: "nd02", kind: "near-drop", action: "kept-session", goneMs: 31400 }),
      dropEntry({ id: "aa02" }),
    ];
    render(<DropNotice />);
    await journalRead();
    await fireDropRecorded("aa02");

    const notice = await screen.findByRole("status");
    expect(notice).toHaveTextContent("Связь прерывалась");
    // The notice is about the older drop: saving a report preselects it, not the near-drop.
    fireEvent.click(within(notice).getByRole("button", { name: "Сохранить отчёт" }));
    await waitFor(() => expect(screen.getAllByRole("radio").length).toBeGreaterThan(2));
    const checked = screen.getAllByRole("radio").filter((radio) => (radio as HTMLInputElement).checked);
    expect(checked).toHaveLength(1);
    expect(checked[0].closest("label")?.textContent ?? "").toContain("Сбой");
    expect(notice).not.toHaveTextContent("Почти обрыв");
  });

  it("D-06: a journal with only a near-drop raises no notice, also after a drop-recorded event", async () => {
    journal = [dropEntry({ id: "nd01", kind: "near-drop", action: "kept-session", goneMs: 31400 })];
    render(<DropNotice />);
    await journalRead();
    expect(screen.queryByRole("status")).toBeNull();

    await fireDropRecorded("nd01");
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("removes the event listener on unmount", async () => {
    const { unmount } = render(<DropNotice />);
    await waitFor(() => expect(listenMock).toHaveBeenCalledWith("drop-recorded", expect.any(Function)));
    unmount();
    await waitFor(() => expect(unlistenMock).toHaveBeenCalledTimes(1));
  });
});

const DISMISSED_KEY = "tt_drop_notice_dismissed";
const HOUR_MS = 3_600_000;

function agoIso(ms: number) {
  return new Date(Date.now() - ms).toISOString();
}

/** The notice reads the journal once on mount; wait for that read to land and render. */
async function journalRead() {
  await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("get_recent_drops"));
  await act(async () => {});
}

describe("DropNotice: stays until handled (E-07)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    saveMock.mockReset();
    localStorage.clear();
    journal = [];
    handlers = [];
    i18n.changeLanguage("ru");
    mockBackend();
  });

  it("stays across re-renders until dismissed", async () => {
    journal = [dropEntry()];
    const { rerender } = render(<DropNotice />);
    expect(await screen.findByRole("status")).toBeVisible();
    rerender(<DropNotice className="other" />);
    expect(screen.getByRole("status")).toBeVisible();
  });

  it("dismiss stores the id and hides the notice", async () => {
    journal = [dropEntry({ id: "aa02" })];
    render(<DropNotice />);
    fireEvent.click(await screen.findByRole("button", { name: "Скрыть уведомление" }));

    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(localStorage.getItem(DISMISSED_KEY)).toBe("aa02");
  });

  it("a dismissed id never shows again, also after a remount", async () => {
    journal = [dropEntry({ id: "aa02" })];
    const first = render(<DropNotice />);
    fireEvent.click(await screen.findByRole("button", { name: "Скрыть уведомление" }));
    first.unmount();
    invokeMock.mockClear();

    render(<DropNotice />);
    await journalRead();
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });

  it("a newer drop shows after an older one was dismissed", async () => {
    localStorage.setItem(DISMISSED_KEY, "aa01");
    journal = [dropEntry({ id: "aa02" })];
    render(<DropNotice />);
    expect(await screen.findByRole("status")).toBeVisible();
  });

  it("ignores a malformed stored value instead of rendering or trusting it", async () => {
    localStorage.setItem(DISMISSED_KEY, '{"id":"aa02","x":["<b>"]}');
    journal = [dropEntry({ id: "aa02" })];
    render(<DropNotice />);
    const notice = await screen.findByRole("status");
    expect(notice).not.toHaveTextContent("<b>");
  });

  it("shows the newest drop younger than 24 hours on mount", async () => {
    journal = [dropEntry({ at: agoIso(23 * HOUR_MS) })];
    render(<DropNotice />);
    expect(await screen.findByRole("status")).toBeVisible();
  });

  it("does not show a drop older than 24 hours", async () => {
    journal = [dropEntry({ at: agoIso(25 * HOUR_MS) })];
    render(<DropNotice />);
    await journalRead();
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });

  it("a saved report hides the notice and stores the id as handled", async () => {
    saveMock.mockResolvedValue("C:/Desktop/trusttunnel-report-demo.txt");
    journal = [dropEntry({ id: "aa02" })];
    render(<DropNotice />);
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить отчёт" }));
    const dialog = await screen.findByRole("dialog", { name: "Отчёт о сбое" });
    const save = within(dialog).getByRole("button", { name: "Сохранить отчёт" });
    await waitFor(() => expect(save).toBeEnabled());
    fireEvent.click(save);

    await waitFor(() => expect(screen.queryByRole("status")).not.toBeInTheDocument());
    expect(localStorage.getItem(DISMISSED_KEY)).toBe("aa02");
  });

  it("a cancelled save keeps the notice and stores nothing", async () => {
    saveMock.mockResolvedValue(null);
    journal = [dropEntry({ id: "aa02" })];
    render(<DropNotice />);
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить отчёт" }));
    const dialog = await screen.findByRole("dialog", { name: "Отчёт о сбое" });
    const save = within(dialog).getByRole("button", { name: "Сохранить отчёт" });
    await waitFor(() => expect(save).toBeEnabled());
    fireEvent.click(save);
    await waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));
    await act(async () => {});

    fireEvent.click(within(screen.getByRole("dialog", { name: "Отчёт о сбое" })).getByRole("button", { name: "Отмена" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(screen.getByRole("status")).toBeVisible();
    expect(localStorage.getItem(DISMISSED_KEY)).toBeNull();
  });

  it("a planned restart never shows the notice, also as the newest entry", async () => {
    journal = [dropEntry({ id: "aa09", kind: "planned-restart", action: "planned-reconnect", goneMs: null })];
    render(<DropNotice />);
    await journalRead();
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });
});

describe("DropNotice: a short drop fixed in place stays quiet (E-14)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    journal = [];
    handlers = [];
    i18n.changeLanguage("ru");
    mockBackend();
  });

  it("recovered with goneMs 14999 shows no notice", async () => {
    journal = [dropEntry({ action: "recovered", goneMs: 14999 })];
    render(<DropNotice />);
    await journalRead();
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });

  it("recovered with goneMs 15000 shows the notice", async () => {
    journal = [dropEntry({ action: "recovered", goneMs: 15000 })];
    render(<DropNotice />);
    expect(await screen.findByRole("status")).toBeVisible();
  });

  it.each(["http2-switch", "failover", "gave-up", "some-future-action"])(
    "action %s shows the notice even for a very short drop",
    async (action) => {
      journal = [dropEntry({ action, goneMs: 100 })];
      render(<DropNotice />);
      expect(await screen.findByRole("status")).toBeVisible();
    },
  );

  // FE-06 (E-14 refined): a drop the user ended or fixed by hand counts as fixed in place.
  it.each(["user-disconnected", "user-connected"])(
    "action %s with goneMs 14999 shows no notice",
    async (action) => {
      journal = [dropEntry({ action, goneMs: 14999 })];
      render(<DropNotice />);
      await journalRead();
      expect(screen.queryByRole("status")).not.toBeInTheDocument();
    },
  );

  it.each(["user-disconnected", "user-connected"])(
    "action %s with goneMs 15000 shows the notice",
    async (action) => {
      journal = [dropEntry({ action, goneMs: 15000 })];
      render(<DropNotice />);
      expect(await screen.findByRole("status")).toBeVisible();
    },
  );

  it.each(["user-disconnected", "user-connected"])(
    "action %s with an unknown duration shows the notice",
    async (action) => {
      journal = [dropEntry({ action, goneMs: null })];
      render(<DropNotice />);
      expect(await screen.findByRole("status")).toBeVisible();
    },
  );

  it("shows the notice when goneMs is missing, without a made-up number of seconds", async () => {
    journal = [dropEntry({ action: "recovered", goneMs: null })];
    render(<DropNotice />);
    const notice = await screen.findByRole("status");
    expect(notice).toHaveTextContent("связь восстановлена");
    expect(notice).not.toHaveTextContent("без интернета");
  });

  it("never prints a raw cause or action code", async () => {
    journal = [dropEntry({ action: "some-future-action", cause: "weird-cause" })];
    render(<DropNotice />);
    const notice = await screen.findByRole("status");
    expect(notice).toHaveTextContent("итог не определён");
    expect(notice).not.toHaveTextContent("some-future-action");
    expect(notice).not.toHaveTextContent("weird-cause");
  });
});

describe("DropNotice in StatusPanel", () => {
  const baseProps = {
    status: "disconnected" as const,
    error: null,
    connectedSince: null,
    onConnect: vi.fn(),
    onDisconnect: vi.fn(),
  };

  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    handlers = [];
    i18n.changeLanguage("ru");
    journal = [dropEntry()];
    mockBackend();
  });

  it("is mounted on the status screen", async () => {
    render(<StatusPanel {...baseProps} />);
    expect(await screen.findByText("Связь прерывалась")).toBeVisible();
  });

  it("yields to the failover-exhausted notice", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "get_recent_drops") return journal;
      if (cmd === "get_failover_walk_report") {
        return { exhausted: true, origin_id: "s1", steps: [{ config_id: "s1", http2: false, reason: "no-answer" }] };
      }
      return null;
    });
    render(<StatusPanel {...baseProps} status="error" error="Ни один сервер не ответил." />);
    expect(await screen.findByText(/Повторить/)).toBeVisible();
    expect(screen.queryByText("Связь прерывалась")).not.toBeInTheDocument();
  });
});
