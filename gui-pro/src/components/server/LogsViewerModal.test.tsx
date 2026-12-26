import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import LogsViewerModalSource from "./LogsViewerModal.tsx?raw";
import { screen, fireEvent, waitFor, act } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { LogsViewerModal } from "./LogsViewerModal";
import { renderWithProviders as render } from "../../test/test-utils";

// ─── Mocks ──────────────────────────────────────────────────────────────────

// D-29: activityLogSpy — security assertion (password / full-log body NEVER logged)
// vi.hoisted ensures mocks are defined before module factory runs.
const { activityLogSpy, invokeMock, saveMock } = vi.hoisted(() => ({
  activityLogSpy: vi.fn(),
  invokeMock: vi.fn(),
  saveMock: vi.fn(),
}));

vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({
  save: saveMock,
}));

// ─── Fixtures ───────────────────────────────────────────────────────────────

const SSH_PARAMS = {
  host: "logs-test.example.com",
  port: 22,
  user: "root",
  password: "testpass-LOGS-XYZ",
};

const SAMPLE_LOGS = [
  "May 17 10:00:01 INFO TrustTunnel started",
  "May 17 10:01:00 ERROR Failed to connect: timeout",
  "May 17 10:02:00 WARN High memory usage: 87%",
].join("\n");

// ─── Suite ──────────────────────────────────────────────────────────────────

describe("LogsViewerModal", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");

    // Default: invoke server_get_logs returns sample logs
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "server_get_logs") return Promise.resolve(SAMPLE_LOGS);
      if (cmd === "write_string_to_path") return Promise.resolve(undefined);
      return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
    });

    // Default: save dialog returns a path
    saveMock.mockResolvedValue("/tmp/trusttunnel-logs-test.txt");

    // Mock clipboard
    Object.assign(navigator, {
      clipboard: {
        writeText: vi.fn().mockResolvedValue(undefined),
      },
    });
  });

  // ─── Test 1: auto-loads on open ──────────────────────────────────────────

  it("auto_loads_on_open — invokes server_get_logs when no initialLogs", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
      />,
    );
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("server_get_logs", SSH_PARAMS);
    });
  });

  // ─── Test 2: renders loaded logs in mono <pre> ───────────────────────────

  it("renders_loaded_logs_with_mono_class — pre element contains log lines", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    const pre = await screen.findByTestId("logs-pre");
    expect(pre).toBeInTheDocument();
    expect(pre.textContent).toContain("INFO TrustTunnel started");
    expect(pre.textContent).toContain("ERROR Failed to connect");
    expect(pre.textContent).toContain("WARN High memory");
  });

  // ─── Test 2b: per-line render (F13) — one row per non-empty line ──────────

  it("renders_one_row_per_line — each non-empty log line is its own data-testid=log-line row", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    const rows = await screen.findAllByTestId("log-line");
    // SAMPLE_LOGS has exactly 3 non-empty lines
    expect(rows.length).toBe(3);
  });

  // ─── Test 2c: severity as data attribute, not whole-line colour (F13) ─────

  it("error_line_carries_severity_attribute — severity read via data-severity, not CSS colour", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    const rows = await screen.findAllByTestId("log-line");
    // Find the ERROR line and assert its severity attribute.
    const errorRow = rows.find((r) =>
      (r.textContent ?? "").includes("ERROR Failed to connect"),
    );
    expect(errorRow).toBeDefined();
    expect(errorRow?.getAttribute("data-severity")).toBe("error");
    // The WARN line is classified as warn.
    const warnRow = rows.find((r) =>
      (r.textContent ?? "").includes("WARN High memory"),
    );
    expect(warnRow?.getAttribute("data-severity")).toBe("warn");
    // A plain info line carries the info severity.
    const infoRow = rows.find((r) =>
      (r.textContent ?? "").includes("INFO TrustTunnel started"),
    );
    expect(infoRow?.getAttribute("data-severity")).toBe("info");
  });

  // ─── Test 2d: corner X present, no labeled close button in footer (F18) ───

  it("has_corner_close_x_and_no_labeled_close_button — canonical close X, footer drops labeled close", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    // Canonical corner X exposes the buttons.close accessible name.
    const closeButtons = await screen.findAllByRole("button", {
      name: i18n.t("buttons.close"),
    });
    // Exactly ONE button carries the buttons.close name (the corner X) —
    // the redundant labeled footer close button is gone (F18).
    expect(closeButtons.length).toBe(1);
  });

  // ─── Test 2e: search highlight still wraps matches in <mark> ──────────────

  it("search_highlight_wraps_matches_in_mark — renderHighlighted still emits mark element", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    const searchInput = screen.getByPlaceholderText(
      i18n.t("server.logs.modal.search_placeholder"),
    );
    fireEvent.change(searchInput, { target: { value: "ERROR" } });
    // Modal renders into a portal on document.body, so query the document, not
    // the render container.
    await waitFor(() => {
      const marks = document.body.querySelectorAll("mark");
      expect(marks.length).toBeGreaterThan(0);
    });
  });

  // ─── Test 3: search filter shows only matching lines ─────────────────────

  it("search_filter_shows_only_matching_lines — filter by 'error' hides other lines", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    const searchInput = screen.getByPlaceholderText(
      i18n.t("server.logs.modal.search_placeholder"),
    );
    fireEvent.change(searchInput, { target: { value: "error" } });

    await waitFor(() => {
      const pre = screen.getByTestId("logs-pre");
      expect(pre.textContent).toContain("ERROR Failed to connect");
      expect(pre.textContent).not.toContain("INFO TrustTunnel started");
      expect(pre.textContent).not.toContain("WARN High memory");
    });
  });

  // IN-08 (whole-phase review): the filter and the highlight use one needle, so a query with
  // stray spaces filters the same lines it highlights.
  it("filters and highlights with the same trimmed query", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    fireEvent.change(
      screen.getByPlaceholderText(i18n.t("server.logs.modal.search_placeholder")),
      { target: { value: "  timeout  " } },
    );
    await waitFor(() => {
      const pre = screen.getByTestId("logs-pre");
      expect(pre.textContent).toContain("Failed to connect: timeout");
      expect(pre.querySelector("mark")?.textContent).toBe("timeout");
    });
  });

  // ─── Test 4: case-insensitive search ─────────────────────────────────────

  it("case_insensitive_search — 'Error' matches same lines as 'error'", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    const searchInput = screen.getByPlaceholderText(
      i18n.t("server.logs.modal.search_placeholder"),
    );
    fireEvent.change(searchInput, { target: { value: "Error" } });

    await waitFor(() => {
      const pre = screen.getByTestId("logs-pre");
      expect(pre.textContent).toContain("ERROR Failed to connect");
      expect(pre.textContent).not.toContain("INFO TrustTunnel started");
    });
  });

  // ─── Test 5: refresh re-invokes server_get_logs ───────────────────────────

  it("refresh_re_invokes_server_get_logs — Refresh button triggers second invoke call", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    // Initial auto-load does NOT happen because _forceState suppresses it
    const refreshBtn = screen.getByText(i18n.t("server.logs.modal.refresh"));
    fireEvent.click(refreshBtn);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("server_get_logs", SSH_PARAMS);
    });
  });

  // ─── Test 6: copy writes full logs to clipboard ───────────────────────────

  it("copy_writes_full_logs_to_clipboard — clipboard.writeText called with full buffer", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    const copyBtn = screen.getByText(i18n.t("server.logs.modal.copy"));
    fireEvent.click(copyBtn);
    await waitFor(() => {
      expect(navigator.clipboard.writeText).toHaveBeenCalledWith(SAMPLE_LOGS);
    });
  });

  // IN-13 / IN-19 (whole-phase review): a copy that fails says so instead of doing nothing.
  it("says when copying the logs failed", async () => {
    vi.mocked(navigator.clipboard.writeText).mockRejectedValueOnce(new Error("denied"));
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    fireEvent.click(screen.getByText(i18n.t("server.logs.modal.copy")));
    expect(await screen.findByText(i18n.t("errors.copy_failed"))).toBeInTheDocument();
  });

  // ─── Test 7: download calls save then write_string_to_path ───────────────

  it("download_calls_save_then_invoke_write_string_to_path", async () => {
    saveMock.mockResolvedValue("/tmp/trusttunnel-logs-logs-test_example_com-20260517-1200.txt");
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    const downloadBtn = screen.getByText(i18n.t("server.logs.modal.download"));
    fireEvent.click(downloadBtn);

    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({
          defaultPath: expect.stringMatching(/^trusttunnel-logs-/),
        }),
      );
    });
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("write_string_to_path", {
        content: SAMPLE_LOGS,
        destination: "/tmp/trusttunnel-logs-logs-test_example_com-20260517-1200.txt",
      });
    });
  });

  // FE-10: the native Save-As window is shown to Russian users, so its filter name is translated.
  it("FE-10: the save dialog filter name is the translated «Текстовый файл», not English", async () => {
    saveMock.mockResolvedValue("/tmp/out.txt");
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    fireEvent.click(screen.getByText(i18n.t("server.logs.modal.download")));
    await waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));
    const options = saveMock.mock.calls[0][0] as { filters: Array<{ name: string; extensions: string[] }> };
    expect(options.filters).toEqual([{ name: "Текстовый файл", extensions: ["txt"] }]);
  });

  it("FE-10: a refusing Save-As window reads as the translated save sentence, never the plugin English", async () => {
    saveMock.mockRejectedValue(new Error("dialog plugin is unavailable on this window"));
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    fireEvent.click(screen.getByText(i18n.t("server.logs.modal.download")));

    // The coded dialog failure reads as its own translated sentence: the window would not open.
    const sentence = await screen.findByText(i18n.t("pathErrors.saveDialogFailed"));
    expect(sentence).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("dialog plugin");
    // The dialog failure is coded, so the activity log carries the code and nothing else (D-29).
    await waitFor(() =>
      expect(activityLogSpy.mock.calls.map((c) => String(c[1]))).toContain(
        "logs.download_failed code=SAVE_DIALOG_FAILED",
      ),
    );
    expect(invokeMock).not.toHaveBeenCalledWith("write_string_to_path", expect.anything());
  });

  // ─── Test 8: download cancelled — write NOT invoked ──────────────────────

  it("download_cancelled_does_not_invoke_write", async () => {
    saveMock.mockResolvedValue(null); // user cancelled native dialog
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    const downloadBtn = screen.getByText(i18n.t("server.logs.modal.download"));
    fireEvent.click(downloadBtn);

    await waitFor(() => {
      expect(saveMock).toHaveBeenCalled();
    });
    // write_string_to_path should NOT have been called
    expect(invokeMock).not.toHaveBeenCalledWith("write_string_to_path", expect.anything());
  });

  // ─── Test 9: D-29 no password in activity log ────────────────────────────

  it("D-29_SECURITY_no_password_in_activity_log", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    // Trigger several actions
    const refreshBtn = screen.getByText(i18n.t("server.logs.modal.refresh"));
    fireEvent.click(refreshBtn);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalled();
    });

    // Verify password NEVER appears in any activityLog call
    expect(activityLogSpy).not.toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("testpass-LOGS-XYZ"),
    );
  });

  // ─── Test 10: D-29 no full logs content in activity log ──────────────────

  it("D-29_SECURITY_no_full_logs_content_in_activity_log", async () => {
    render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={SAMPLE_LOGS}
        _forceState="loaded"
      />,
    );
    // Trigger refresh which logs metadata
    const refreshBtn = screen.getByText(i18n.t("server.logs.modal.refresh"));
    fireEvent.click(refreshBtn);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalled();
    });

    // Logs body content (specific log line) NEVER in activityLog — only metadata (lines=, host=)
    expect(activityLogSpy).not.toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("ERROR Failed to connect"),
    );
    expect(activityLogSpy).not.toHaveBeenCalledWith(
      expect.anything(),
      expect.stringContaining("INFO TrustTunnel started"),
    );
  });

  // ─── Test 11: T-03 no early-return null before Modal ─────────────────────

  it("T-03_SOURCE_early_return_null_absent — source must not contain if(!isOpen) return null pattern", () => {
    // Anti-pattern guard: T-03 — Modal lifecycle destroyed by early return null.
    // Strip comments before checking — JSDoc may legitimately reference the anti-pattern.
    const sourceWithoutComments = LogsViewerModalSource
      // Remove line comments (// ...)
      .replace(/\/\/[^\n]*/g, "")
      // Remove block comments (/* ... */)
      .replace(/\/\*[\s\S]*?\*\//g, "");
    // Code (not comments) must NOT contain the anti-pattern
    expect(sourceWithoutComments).not.toMatch(/if\s*\(!isOpen\)\s+return\s+null/);
    expect(sourceWithoutComments).not.toMatch(/if\s*\(\s*!isOpen\s*\)\s*\{\s*return\s+null/);
    // Positive check: Modal IS always rendered (component renders <Modal isOpen={isOpen})
    expect(sourceWithoutComments).toMatch(/<Modal\s+isOpen=\{isOpen\}/);
  });

  // ─── Test 12: 30.1-05 — the search counter declines in Russian ────────────
  //
  // The reachable Russian grammar defect of phase 30.1. The milestone review's
  // item 5 named two OTHER keys (drop.configs_added,
  // server.security.summary.firewall_subtitle_active_rules) — both unreachable,
  // because all three of their call sites branch `i18n.language === "ru"` and
  // take pluralRu instead. This counter has NO such branch: it hands the raw
  // count straight to t(), so whatever the bundle says is what a Russian user
  // reads. Before the fix the key carried a single form and the screen said
  // «Найдено: 2 строк».
  //
  // Rendered through the component (not by calling t() directly) on purpose:
  // calling t() is exactly how the review reproduced a bug that the app cannot
  // reach, and this test must not repeat that mistake.

  /** N matching lines plus one that never matches, so the filter has to do work. */
  function logsWithMatches(n: number): string {
    const lines: string[] = ["May 17 09:59:59 INFO unrelated startup line"];
    for (let i = 0; i < n; i += 1) {
      lines.push(`May 17 10:00:00 INFO NEEDLE occurrence ${i}`);
    }
    return lines.join("\n");
  }

  async function counterTextFor(n: number): Promise<string> {
    const { unmount } = render(
      <LogsViewerModal
        isOpen={true}
        onClose={() => {}}
        sshParams={SSH_PARAMS}
        initialLogs={logsWithMatches(n)}
        _forceState="loaded"
      />,
    );
    fireEvent.change(
      screen.getByPlaceholderText(i18n.t("server.logs.modal.search_placeholder")),
      { target: { value: "NEEDLE" } },
    );
    const text = await waitFor(() => {
      const el = screen.getByTestId("logs-match-count");
      expect(el.textContent).toBeTruthy();
      return el.textContent as string;
    });
    unmount();
    return text;
  }

  it("match_count_declines_in_russian — counter reads correct Russian at 1/2/3/4/5/11/21/101", async () => {
    await i18n.changeLanguage("ru");
    // one → «строка», few (2-4) → «строки», many (5, 11) → «строк».
    // 21 and 101 end in 1 without being teens, so they take the «one» form —
    // they are here because a naive `count === 1` guard passes 1 and fails 21.
    const expected: Array<[number, string]> = [
      [1, "Найдено: 1 строка"],
      [2, "Найдено: 2 строки"],
      [3, "Найдено: 3 строки"],
      [4, "Найдено: 4 строки"],
      [5, "Найдено: 5 строк"],
      [11, "Найдено: 11 строк"],
      [21, "Найдено: 21 строка"],
      [101, "Найдено: 101 строка"],
    ];
    const actual: Array<[number, string]> = [];
    for (const [count] of expected) {
      actual.push([count, await counterTextFor(count)]);
    }
    expect(actual).toEqual(expected);
  });

  it("match_count_unchanged_in_english — counter still reads English under en", async () => {
    await i18n.changeLanguage("en");
    try {
      expect(await counterTextFor(1)).toBe("Found: 1 line");
      expect(await counterTextFor(3)).toBe("Found: 3 lines");
    } finally {
      await i18n.changeLanguage("ru");
    }
  });

  // ─── FIX-03: errors through the presentation boundary ────────────────────

  describe("FIX-03 error presentation", () => {
    const RAW_LOAD_ERROR =
      "journalctl failed at C:\\Users\\Alice\\AppData\\logs password=hunter22 on 203.0.113.9";

    it("a failed log load shows the action sentence and a copy-details button, never the raw text", async () => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "server_get_logs") return Promise.reject(new Error(RAW_LOAD_ERROR));
        return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
      });
      render(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);

      const sentence = await screen.findByText(i18n.t("errors.action.load_server_logs"));
      expect(sentence).toBeVisible();
      expect(sentence.textContent).toBe("Не удалось загрузить журнал сервера");
      expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
      expect(document.body.textContent).not.toContain("journalctl");
      expect(document.body.textContent).not.toContain("hunter22");
    });

    it("the copy button writes the redacted detail to the clipboard", async () => {
      invokeMock.mockImplementation((cmd: string) =>
        cmd === "server_get_logs"
          ? Promise.reject(new Error(RAW_LOAD_ERROR))
          : Promise.reject(new Error(`Unexpected invoke: ${cmd}`)),
      );
      render(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);
      const copyBtn = await screen.findByRole("button", { name: i18n.t("errors.copy_details") });
      fireEvent.click(copyBtn);
      await waitFor(() => {
        expect(navigator.clipboard.writeText).toHaveBeenCalled();
      });
      const copied = (navigator.clipboard.writeText as ReturnType<typeof vi.fn>).mock.calls[0][0] as string;
      expect(copied).toContain("journalctl failed");
      expect(copied).not.toContain("Alice");
      expect(copied).not.toContain("hunter22");
      expect(copied).not.toContain("203.0.113.9");
    });

    it("D-29: no log line carries the SSH host, and the failure line carries no raw path or secret", async () => {
      invokeMock.mockImplementation((cmd: string) =>
        cmd === "server_get_logs"
          ? Promise.reject(new Error(RAW_LOAD_ERROR))
          : Promise.resolve(undefined),
      );
      render(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);
      await screen.findByText(i18n.t("errors.action.load_server_logs"));

      const lines = activityLogSpy.mock.calls.map((c) => String(c[1]));
      expect(lines.some((l) => l.startsWith("logs.failed"))).toBe(true);
      for (const line of lines) {
        expect(line).not.toContain(SSH_PARAMS.host);
        expect(line).not.toContain("Alice");
        expect(line).not.toContain("hunter22");
        expect(line).not.toContain(SSH_PARAMS.password);
      }
    });

    it("D-29: refresh, copy and download success lines carry no host", async () => {
      saveMock.mockResolvedValue("/tmp/out.txt");
      render(
        <LogsViewerModal
          isOpen={true}
          onClose={() => {}}
          sshParams={SSH_PARAMS}
          initialLogs={SAMPLE_LOGS}
          _forceState="loaded"
        />,
      );
      fireEvent.click(screen.getByText(i18n.t("server.logs.modal.refresh")));
      await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("server_get_logs", expect.anything()));
      fireEvent.click(screen.getByText(i18n.t("server.logs.modal.copy")));
      await waitFor(() => expect(navigator.clipboard.writeText).toHaveBeenCalled());
      fireEvent.click(screen.getByText(i18n.t("server.logs.modal.download")));
      await waitFor(() =>
        expect(invokeMock).toHaveBeenCalledWith("write_string_to_path", expect.anything()),
      );
      await waitFor(() =>
        expect(activityLogSpy.mock.calls.some((c) => String(c[1]).startsWith("logs.downloaded"))).toBe(true),
      );
      for (const call of activityLogSpy.mock.calls) {
        expect(String(call[1])).not.toContain(SSH_PARAMS.host);
        expect(String(call[1])).not.toContain("/tmp/out.txt");
      }
    });

    it("WR-20: a failed load logs a code only, and the copied detail holds no SSH host, user or password", async () => {
      const RAW = `SSH_CONNECT_FAILED|ssh ${SSH_PARAMS.user}@${SSH_PARAMS.host} ${SSH_PARAMS.password}`;
      invokeMock.mockImplementation((cmd: string) =>
        cmd === "server_get_logs" ? Promise.reject(new Error(RAW)) : Promise.resolve(undefined),
      );
      render(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);
      const copyBtn = await screen.findByRole("button", { name: i18n.t("errors.copy_details") });

      const lines = activityLogSpy.mock.calls.map((c) => String(c[1]));
      expect(lines).toContain("logs.failed code=SSH_CONNECT_FAILED");
      for (const line of lines) {
        expect(line).not.toContain("err=");
        expect(line).not.toContain(SSH_PARAMS.host);
        expect(line).not.toContain(SSH_PARAMS.user);
        expect(line).not.toContain(SSH_PARAMS.password);
      }

      fireEvent.click(copyBtn);
      await waitFor(() => expect(navigator.clipboard.writeText).toHaveBeenCalled());
      const copied = (navigator.clipboard.writeText as ReturnType<typeof vi.fn>).mock.calls[0][0] as string;
      expect(copied).not.toContain(SSH_PARAMS.host);
      expect(copied).not.toContain(SSH_PARAMS.user);
      expect(copied).not.toContain(SSH_PARAMS.password);
    });

    it("WR-20: a failed download logs a code only and copies no SSH host, user or password", async () => {
      saveMock.mockResolvedValue("/tmp/out.txt");
      const RAW = `FS_WRITE_FAILED|${SSH_PARAMS.user}@${SSH_PARAMS.host} ${SSH_PARAMS.password}`;
      invokeMock.mockImplementation((cmd: string) =>
        cmd === "write_string_to_path" ? Promise.reject(new Error(RAW)) : Promise.resolve(SAMPLE_LOGS),
      );
      render(
        <LogsViewerModal
          isOpen={true}
          onClose={() => {}}
          sshParams={SSH_PARAMS}
          initialLogs={SAMPLE_LOGS}
          _forceState="loaded"
        />,
      );
      fireEvent.click(screen.getByText(i18n.t("server.logs.modal.download")));
      await screen.findByText(i18n.t("errors.action.save_server_logs"));

      const lines = activityLogSpy.mock.calls.map((c) => String(c[1]));
      expect(lines).toContain("logs.download_failed code=FS_WRITE_FAILED");
      for (const line of lines) {
        expect(line).not.toContain("err=");
        expect(line).not.toContain(SSH_PARAMS.user);
        expect(line).not.toContain(SSH_PARAMS.password);
      }

      fireEvent.click(await screen.findByRole("button", { name: i18n.t("errors.copy_details") }));
      await waitFor(() => expect(navigator.clipboard.writeText).toHaveBeenCalled());
      const copied = (navigator.clipboard.writeText as ReturnType<typeof vi.fn>).mock.calls[0][0] as string;
      expect(copied).not.toContain(SSH_PARAMS.host);
      expect(copied).not.toContain(SSH_PARAMS.user);
      expect(copied).not.toContain(SSH_PARAMS.password);
    });

    it("a failed download shows the save sentence in the snackbar, never the raw text", async () => {
      saveMock.mockResolvedValue("/tmp/out.txt");
      invokeMock.mockImplementation((cmd: string) =>
        cmd === "write_string_to_path"
          ? Promise.reject(new Error("os error 5: Access is denied (C:\\Users\\Alice\\x.txt)"))
          : Promise.resolve(SAMPLE_LOGS),
      );
      render(
        <LogsViewerModal
          isOpen={true}
          onClose={() => {}}
          sshParams={SSH_PARAMS}
          initialLogs={SAMPLE_LOGS}
          _forceState="loaded"
        />,
      );
      fireEvent.click(screen.getByText(i18n.t("server.logs.modal.download")));
      // The snackbar fades in, so its text is asserted by presence, not by visibility.
      const sentence = await screen.findByText(i18n.t("errors.action.save_server_logs"));
      expect(sentence).toBeInTheDocument();
      expect(document.body.textContent).not.toContain("Access is denied");
      expect(document.body.textContent).not.toContain("Alice");
      for (const call of activityLogSpy.mock.calls) {
        expect(String(call[1])).not.toContain("Alice");
      }
    });

    it("Storybook error state shows the same sentence and the copy button", () => {
      render(
        <LogsViewerModal
          isOpen={true}
          onClose={() => {}}
          sshParams={SSH_PARAMS}
          _forceState="error"
        />,
      );
      expect(screen.getByText("Не удалось загрузить журнал сервера")).toBeVisible();
      expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
      expect(document.body.textContent).not.toContain("SSH connection failed");
    });
  });

  // ─── D-11: the endpoint journal for the time of a drop ───────────────────

  describe("drop-window mode (D-11)", () => {
    const NOW_MS = Date.UTC(2026, 9, 28, 12, 0, 0);
    const NOW_SEC = NOW_MS / 1000;
    const WINDOW_TEXT = [
      "Oct 28 11:30:00 endpoint[77]: INFO session opened WINDOW-MARK-1",
      "Oct 28 11:31:00 endpoint[77]: ERROR stream reset WINDOW-MARK-2",
    ].join("\n");

    beforeEach(() => {
      // Only Date is faked: timers stay real so waitFor keeps polling.
      vi.useFakeTimers({ toFake: ["Date"] });
      vi.setSystemTime(NOW_MS);
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "server_get_logs") return Promise.resolve(SAMPLE_LOGS);
        if (cmd === "server_get_journal_window") {
          return Promise.resolve({ text: WINDOW_TEXT, skewSecs: 2, skewNote: false });
        }
        if (cmd === "write_string_to_path") return Promise.resolve(undefined);
        return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
      });
    });

    afterEach(() => {
      vi.useRealTimers();
    });

    const windowCalls = () =>
      invokeMock.mock.calls.filter((c) => c[0] === "server_get_journal_window");

    const openModal = async () => {
      render(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);
      // The default view loads the last lines first.
      await screen.findByText(/TrustTunnel started/);
    };

    it("starts in the recent-lines view and asks for no journal window", async () => {
      await openModal();
      expect(
        screen.getByRole("radio", { name: i18n.t("server.logs.window_recent") }),
      ).toBeChecked();
      expect(windowCalls()).toHaveLength(0);
    });

    it("choosing the drop-window mode reads the last hour once and shows that journal", async () => {
      await openModal();
      fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));

      expect(await screen.findByText(/WINDOW-MARK-1/)).toBeVisible();
      expect(windowCalls()).toHaveLength(1);
      expect(windowCalls()[0][1]).toEqual({
        ...SSH_PARAMS,
        sinceEpoch: NOW_SEC - 3600,
        untilEpoch: NOW_SEC,
      });
      // The recent lines are replaced, not mixed in.
      expect(screen.queryByText(/TrustTunnel started/)).not.toBeInTheDocument();
    });

    it("a failed window read shows the window sentence, never the raw text, and logs a code only", async () => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "server_get_logs") return Promise.resolve(SAMPLE_LOGS);
        if (cmd === "server_get_journal_window") {
          return Promise.reject(
            new Error("journalctl failed at C:\\Users\\Alice\\x password=hunter22 on 203.0.113.9"),
          );
        }
        return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
      });
      await openModal();
      fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));

      const sentence = await screen.findByText(i18n.t("server.logs.window_failed"));
      expect(sentence).toBeVisible();
      expect(document.body.textContent).not.toContain("journalctl");
      expect(document.body.textContent).not.toContain("hunter22");

      const lines = activityLogSpy.mock.calls.map((c) => String(c[1]));
      expect(lines.some((l) => l.startsWith("logs.window_failed code="))).toBe(true);
      for (const line of lines) {
        expect(line).not.toContain("journalctl");
        expect(line).not.toContain("Alice");
        expect(line).not.toContain("hunter22");
        expect(line).not.toContain(SSH_PARAMS.host);
      }
    });

    it("D-29: the journal text never reaches the activity log", async () => {
      await openModal();
      fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));
      await screen.findByText(/WINDOW-MARK-1/);
      for (const call of activityLogSpy.mock.calls) {
        expect(String(call[1])).not.toContain("WINDOW-MARK");
        expect(String(call[1])).not.toContain(SSH_PARAMS.password);
      }
    });

    it("switching back to the recent lines shows today's view unchanged", async () => {
      await openModal();
      fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));
      await screen.findByText(/WINDOW-MARK-1/);

      fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_recent") }));
      expect(await screen.findByText(/TrustTunnel started/)).toBeVisible();
      expect(screen.queryByText(/WINDOW-MARK-1/)).not.toBeInTheDocument();
    });

    // ─── Task 2: period select, clock skew, search and download ───────────

    const DROP_AT = "2026-10-28T11:20:00Z";
    const DROP_EPOCH = Date.UTC(2026, 9, 28, 11, 20, 0) / 1000;
    // L-19: the window of a drop comes from Rust (drop_journal::drop_period), 15 min each side here.
    const DROPS = [
      {
        id: "d2",
        at: DROP_AT,
        kind: "drop",
        serverName: "Berlin",
        cause: "tunnel-lost",
        windowStart: "2026-10-28T11:05:00.000Z",
        windowEnd: "2026-10-28T11:35:00.000Z",
      },
      {
        id: "d1",
        at: "2026-10-28T08:05:00Z",
        kind: "drop",
        serverName: "Helsinki",
        cause: "internet-lost",
        windowStart: "2026-10-28T07:50:00.000Z",
        windowEnd: "2026-10-28T08:20:00.000Z",
      },
    ];

    /** Answers the journal window with `answer` and the recent drops with `drops`. */
    const mockJournal = (
      drops: unknown,
      answer: { text: string; skewSecs: number | null; skewNote: boolean } = {
        text: WINDOW_TEXT,
        skewSecs: 2,
        skewNote: false,
      },
    ) => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "server_get_logs") return Promise.resolve(SAMPLE_LOGS);
        if (cmd === "server_get_journal_window") return Promise.resolve(answer);
        if (cmd === "get_recent_drops") {
          return drops instanceof Error ? Promise.reject(drops) : Promise.resolve(drops);
        }
        if (cmd === "write_string_to_path") return Promise.resolve(undefined);
        return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
      });
    };

    const openWindowMode = async () => {
      await openModal();
      fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));
      await screen.findByText(/WINDOW-MARK-1/);
    };

    const periodSelect = () => screen.getByRole("combobox", { name: i18n.t("server.logs.window_period") });

    const choosePeriod = async (name: string | RegExp) => {
      fireEvent.click(periodSelect());
      fireEvent.click(await screen.findByRole("option", { name }));
    };

    it("the period select lists the recent drops (PC time, server name) and the three ready periods", async () => {
      mockJournal(DROPS);
      await openWindowMode();
      fireEvent.click(periodSelect());
      await screen.findByRole("option", { name: /Berlin/ });

      const labels = screen.getAllByRole("option").map((o) => o.textContent ?? "");
      expect(labels).toHaveLength(5);
      expect(labels[0]).toContain("Berlin");
      expect(labels[1]).toContain("Helsinki");
      expect(labels[2]).toBe(i18n.t("incident.period_last_hour"));
      expect(labels[3]).toBe(i18n.t("incident.period_6h"));
      expect(labels[4]).toBe(i18n.t("incident.period_24h"));
      // No cause code or raw drop id is shown.
      expect(labels.join("|")).not.toContain("tunnel-lost");
      expect(labels.join("|")).not.toContain("d2");
    });

    it("choosing a drop reads the window Rust computed for it", async () => {
      mockJournal(DROPS);
      await openWindowMode();
      await choosePeriod(/Berlin/);

      await waitFor(() => expect(windowCalls()).toHaveLength(2));
      expect(windowCalls()[1][1]).toEqual({
        ...SSH_PARAMS,
        sinceEpoch: DROP_EPOCH - 900,
        untilEpoch: DROP_EPOCH + 900,
      });
    });

    it("the 6 and 24 hour periods send the matching spans from now", async () => {
      mockJournal(DROPS);
      await openWindowMode();

      await choosePeriod(i18n.t("incident.period_6h"));
      await waitFor(() => expect(windowCalls()).toHaveLength(2));
      expect(windowCalls()[1][1]).toMatchObject({
        sinceEpoch: NOW_SEC - 6 * 3600,
        untilEpoch: NOW_SEC,
      });

      await choosePeriod(i18n.t("incident.period_24h"));
      await waitFor(() => expect(windowCalls()).toHaveLength(3));
      expect(windowCalls()[2][1]).toMatchObject({
        sinceEpoch: NOW_SEC - 24 * 3600,
        untilEpoch: NOW_SEC,
      });
    });

    it("with no drops only the ready periods are listed and the last hour is selected", async () => {
      mockJournal([]);
      await openWindowMode();
      expect(periodSelect()).toHaveTextContent(i18n.t("incident.period_last_hour"));

      fireEvent.click(periodSelect());
      const labels = (await screen.findAllByRole("option")).map((o) => o.textContent);
      expect(labels).toEqual([
        i18n.t("incident.period_last_hour"),
        i18n.t("incident.period_6h"),
        i18n.t("incident.period_24h"),
      ]);
    });

    it("a drops list that cannot be read leaves the ready periods working", async () => {
      mockJournal(new Error("DROPS_UNREADABLE"));
      await openWindowMode();
      fireEvent.click(periodSelect());
      expect(await screen.findAllByRole("option")).toHaveLength(3);
    });

    it("a skew note says the server clock differs, with the number of seconds", async () => {
      mockJournal([], { text: WINDOW_TEXT, skewSecs: -125, skewNote: true });
      await openWindowMode();
      expect(
        await screen.findByText(i18n.t("server.logs.window_skew", { seconds: 125 })),
      ).toBeVisible();
    });

    it("no skew note shows no skew line", async () => {
      mockJournal([], { text: WINDOW_TEXT, skewSecs: 3, skewNote: false });
      await openWindowMode();
      expect(screen.queryByText(/Часы сервера расходятся/)).not.toBeInTheDocument();
    });

    it("the search filters the shown journal text", async () => {
      mockJournal([]);
      await openWindowMode();
      fireEvent.change(
        screen.getByPlaceholderText(i18n.t("server.logs.modal.search_placeholder")),
        { target: { value: "MARK-2" } },
      );
      const rows = await screen.findAllByTestId("log-line");
      expect(rows).toHaveLength(1);
      expect(rows[0].textContent).toContain("WINDOW-MARK-2");
    });

    // ─── Task 3 (review of the frontend): empty window, reopen, window end, cut journal ───────

    /** Same answers as `mockJournal`, with the extra fields of the Rust read. */
    const mockRead = (
      answer: { text: string; skewSecs?: number | null; skewNote?: boolean; truncated?: boolean },
      drops: unknown = [],
    ) => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "server_get_logs") return Promise.resolve(SAMPLE_LOGS);
        if (cmd === "server_get_journal_window") return Promise.resolve(answer);
        if (cmd === "get_recent_drops") return Promise.resolve(drops);
        return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
      });
    };
    const goToWindow = async () => {
      await openModal();
      fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));
    };

    describe("FE-04 — a window with no entries", () => {
      it.each([
        ["an empty answer", ""],
        ["a whitespace-only answer", "  \n \n"],
      ])("%s says the server wrote nothing for that time, not «Логи не загружены»", async (_n, text) => {
        mockRead({ text });
        await goToWindow();

        const note = await screen.findByText(i18n.t("server.logs.window_empty"));
        expect(note).toBeVisible();
        expect(screen.queryByText(i18n.t("server.logs.modal.no_data"))).not.toBeInTheDocument();
        expect(screen.queryByText(i18n.t("server.logs.modal.no_matches"))).not.toBeInTheDocument();
      });

      it("the sentence is plain Russian and English, and points to the detailed log", () => {
        expect(i18n.t("server.logs.window_empty", { lng: "ru" })).toBe(
          "За это время в журнале сервера записей нет. На обычном уровне сервер почти ничего не пишет: включите подробный журнал сервера, чтобы разбирать такие сбои",
        );
        expect(i18n.t("server.logs.window_empty", { lng: "en" })).toBe(
          "No server log entries for this time. At the normal level the server writes almost nothing; turn on the detailed server log to investigate drops like this",
        );
      });

      it("a query with no match in a window that has entries still says nothing matched", async () => {
        mockRead({ text: WINDOW_TEXT });
        await goToWindow();
        await screen.findByText(/WINDOW-MARK-1/);
        fireEvent.change(
          screen.getByPlaceholderText(i18n.t("server.logs.modal.search_placeholder")),
          { target: { value: "no-such-text" } },
        );

        expect(await screen.findByText(i18n.t("server.logs.modal.no_matches"))).toBeVisible();
        expect(screen.queryByText(i18n.t("server.logs.window_empty"))).not.toBeInTheDocument();
      });

      it("is not shown while the window is loading or after a failed read", async () => {
        invokeMock.mockImplementation((cmd: string) => {
          if (cmd === "server_get_logs") return Promise.resolve(SAMPLE_LOGS);
          if (cmd === "server_get_journal_window") return Promise.reject(new Error("journalctl failed"));
          if (cmd === "get_recent_drops") return Promise.resolve([]);
          return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
        });
        await goToWindow();

        await screen.findByText(i18n.t("server.logs.window_failed"));
        expect(screen.queryByText(i18n.t("server.logs.window_empty"))).not.toBeInTheDocument();
        expect(screen.queryByText(i18n.t("server.logs.modal.no_data"))).not.toBeInTheDocument();
      });

      // R2-03: a refused sudo or journalctl comes back as its own code, so the viewer says why the
      // journal is missing instead of «записей нет».
      it("a refused journal read says why, in plain Russian and English, never «записей нет»", async () => {
        invokeMock.mockImplementation((cmd: string) => {
          if (cmd === "server_get_logs") return Promise.resolve(SAMPLE_LOGS);
          if (cmd === "server_get_journal_window") return Promise.reject("SSH_JOURNAL_READ_FAILED");
          if (cmd === "get_recent_drops") return Promise.resolve([]);
          return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
        });
        await goToWindow();

        expect(await screen.findByText(i18n.t("sshErrors.journalReadFailed"))).toBeVisible();
        expect(screen.queryByText(i18n.t("server.logs.window_empty"))).not.toBeInTheDocument();
        expect(screen.queryByText(/SSH_JOURNAL_READ_FAILED/)).not.toBeInTheDocument();
        expect(i18n.t("sshErrors.journalReadFailed", { lng: "ru" })).toBe(
          "Сервер не дал прочитать журнал: нужен sudo без пароля для этого пользователя SSH, или journalctl завершился с ошибкой",
        );
        expect(i18n.t("sshErrors.journalReadFailed", { lng: "en" })).toBe(
          "The server did not let the app read its journal: this SSH user needs passwordless sudo, or journalctl failed",
        );
      });

      it("the recent-lines view keeps «Логи не загружены» for an empty buffer", async () => {
        invokeMock.mockImplementation((cmd: string) =>
          cmd === "server_get_logs" ? Promise.resolve("") : Promise.resolve([]),
        );
        render(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);

        expect(await screen.findByText(i18n.t("server.logs.modal.no_data"))).toBeVisible();
        expect(screen.queryByText(i18n.t("server.logs.window_empty"))).not.toBeInTheDocument();
      });
    });

    describe("FE-05 — reopening the viewer", () => {
      const closeAndWait = async (view: ReturnType<typeof render>, open: boolean) => {
        view.rerender(<LogsViewerModal isOpen={open} onClose={() => {}} sshParams={SSH_PARAMS} />);
        // The close cleanup runs after the 200 ms exit animation.
        await act(async () => {
          await new Promise((resolve) => setTimeout(resolve, 260));
        });
      };

      it("reopens on today's last lines, never on an old journal slice under a relative period", async () => {
        mockRead({ text: WINDOW_TEXT, skewSecs: -125, skewNote: true });
        const view = render(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);
        await screen.findByText(/TrustTunnel started/);
        fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));
        await screen.findByText(/WINDOW-MARK-1/);
        expect(screen.getByText(i18n.t("server.logs.window_skew", { seconds: 125 }))).toBeVisible();

        await closeAndWait(view, false);
        view.rerender(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);

        expect(screen.getByRole("radio", { name: i18n.t("server.logs.window_recent") })).toBeChecked();
        expect(await screen.findByText(/TrustTunnel started/)).toBeVisible();
        expect(screen.queryByText(/WINDOW-MARK-1/)).not.toBeInTheDocument();
        expect(screen.queryByText(/Часы сервера расходятся/)).not.toBeInTheDocument();
        expect(
          screen.queryByRole("combobox", { name: i18n.t("server.logs.window_period") }),
        ).not.toBeInTheDocument();
      });

      it("opening the window mode again starts from the last hour, not the old period", async () => {
        mockRead({ text: WINDOW_TEXT });
        const view = render(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);
        await screen.findByText(/TrustTunnel started/);
        fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));
        await screen.findByText(/WINDOW-MARK-1/);
        await choosePeriod(i18n.t("incident.period_6h"));
        await waitFor(() => expect(windowCalls()).toHaveLength(2));

        await closeAndWait(view, false);
        view.rerender(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);
        await screen.findByText(/TrustTunnel started/);
        fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));

        await waitFor(() => expect(windowCalls()).toHaveLength(3));
        expect(windowCalls()[2][1]).toMatchObject({
          sinceEpoch: NOW_SEC - 3600,
          untilEpoch: NOW_SEC,
        });
        expect(periodSelect()).toHaveTextContent(i18n.t("incident.period_last_hour"));
      });

      it("a window read still in flight when the viewer closes never lands in the next opening", async () => {
        let release: (v: unknown) => void = () => {};
        invokeMock.mockImplementation((cmd: string) => {
          if (cmd === "server_get_logs") return Promise.resolve(SAMPLE_LOGS);
          if (cmd === "get_recent_drops") return Promise.resolve([]);
          if (cmd === "server_get_journal_window") {
            return new Promise((resolve) => {
              release = resolve;
            });
          }
          return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
        });
        const view = render(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);
        await screen.findByText(/TrustTunnel started/);
        fireEvent.click(screen.getByRole("radio", { name: i18n.t("server.logs.window_mode") }));
        await waitFor(() => expect(windowCalls()).toHaveLength(1));

        await closeAndWait(view, false);
        await act(async () => {
          release({ text: WINDOW_TEXT, skewSecs: null, skewNote: false });
        });
        view.rerender(<LogsViewerModal isOpen={true} onClose={() => {}} sshParams={SSH_PARAMS} />);

        expect(await screen.findByText(/TrustTunnel started/)).toBeVisible();
        expect(screen.queryByText(/WINDOW-MARK-1/)).not.toBeInTheDocument();
        expect(screen.getByRole("radio", { name: i18n.t("server.logs.window_recent") })).toBeChecked();
      });
    });

    describe("window of a drop comes from Rust (L-19)", () => {
      const pick = async (drop: Record<string, unknown>) => {
        mockRead({ text: WINDOW_TEXT }, [
          { id: "dx", at: "2026-10-28T11:20:00Z", kind: "drop", serverName: "Berlin", cause: "tunnel-lost", ...drop },
        ]);
        await goToWindow();
        await screen.findByText(/WINDOW-MARK-1/);
        await choosePeriod(/Berlin/);
      };

      it("sends exactly the two instants of windowStart and windowEnd as epoch seconds", async () => {
        await pick({
          windowStart: "2026-11-03T14:57:28.000+05:00",
          windowEnd: "2026-11-03T15:28:29.000+05:00",
        });
        await waitFor(() => expect(windowCalls()).toHaveLength(2));
        expect(windowCalls()[1][1]).toMatchObject({
          sinceEpoch: Date.UTC(2026, 10, 3, 9, 57, 28) / 1000,
          untilEpoch: Date.UTC(2026, 10, 3, 10, 28, 29) / 1000,
        });
      });

      it("floors fractional seconds", async () => {
        await pick({
          windowStart: "2026-10-28T11:05:00.900Z",
          windowEnd: "2026-10-28T11:35:00.100Z",
        });
        await waitFor(() => expect(windowCalls()).toHaveLength(2));
        expect(windowCalls()[1][1]).toMatchObject({
          sinceEpoch: Date.UTC(2026, 9, 28, 11, 5, 0) / 1000,
          untilEpoch: Date.UTC(2026, 9, 28, 11, 35, 0) / 1000,
        });
      });

      it.each([
        ["no window at all", {}],
        ["a null windowStart", { windowStart: null, windowEnd: "2026-10-28T11:35:00.000Z" }],
        ["a null windowEnd", { windowStart: "2026-10-28T11:05:00.000Z", windowEnd: null }],
        ["an unparsable windowStart", { windowStart: "soon", windowEnd: "2026-10-28T11:35:00.000Z" }],
      ])("%s fails with the window sentence and sends no read", async (_n, drop) => {
        await pick(drop);
        expect(await screen.findByText(i18n.t("server.logs.window_failed"))).toBeVisible();
        expect(windowCalls()).toHaveLength(1);
        const lines = activityLogSpy.mock.calls.map((c) => String(c[1]));
        expect(lines.some((l) => l === "logs.window_failed code=JOURNAL_WINDOW_INVALID")).toBe(true);
      });
    });

    describe("a near-drop is named in the picker (DD-09, D-06)", () => {
      const NEAR = {
        id: "n1",
        at: "2026-10-28T11:20:00Z",
        kind: "near-drop",
        serverName: "Berlin",
        cause: "probes-failed",
        windowStart: "2026-10-28T11:05:00.000Z",
        windowEnd: "2026-10-28T11:35:00.000Z",
      };

      it("starts the option with the near-drop word, a drop keeps «time · server»", async () => {
        mockRead({ text: WINDOW_TEXT }, [NEAR, DROPS[1]]);
        await goToWindow();
        await screen.findByText(/WINDOW-MARK-1/);
        fireEvent.click(periodSelect());
        const near = await screen.findByRole("option", { name: /Berlin/ });
        expect(near.textContent).toMatch(/^Почти обрыв ·/);
        const plain = screen.getByRole("option", { name: /Helsinki/ });
        expect(plain.textContent).not.toContain("Почти обрыв");
        expect(plain.textContent).toMatch(/ · Helsinki$/);
      });

      it("the English word is «Near-drop», and the option can still be chosen to read its journal", async () => {
        expect(i18n.t("server.logs.near_drop_prefix", { lng: "en" })).toBe("Near-drop");
        expect(i18n.t("server.logs.near_drop_prefix", { lng: "ru" })).toBe("Почти обрыв");
        mockRead({ text: WINDOW_TEXT }, [NEAR]);
        await goToWindow();
        await screen.findByText(/WINDOW-MARK-1/);
        await choosePeriod(/Berlin/);
        await waitFor(() => expect(windowCalls()).toHaveLength(2));
      });
    });

    describe("privacy hint next to copy and download (D-14)", () => {
      it("shows the hint that points to the incident report, in both languages", async () => {
        await openModal();
        expect(screen.getByText(i18n.t("logs.privacy_hint"))).toBeVisible();
        expect(i18n.t("logs.privacy_hint", { lng: "ru" })).toBe(
          "В логах видны адреса сайтов. Чтобы передать логи кому-то, используйте «Отчёт о сбое».",
        );
        expect(i18n.t("logs.privacy_hint", { lng: "en" })).toBe(
          "The logs show the addresses of the sites you visit. To share logs with someone, use «Incident report».",
        );
      });
    });

    describe("a cut journal (LS-01)", () => {
      it("says that only the end of the window is shown when the read was cut", async () => {
        mockRead({ text: WINDOW_TEXT, truncated: true });
        await goToWindow();
        await screen.findByText(/WINDOW-MARK-1/);

        expect(await screen.findByText(i18n.t("server.logs.window_truncated"))).toBeVisible();
      });

      it.each([
        ["false", false],
        ["missing", undefined],
      ])("shows no cut line when the flag is %s", async (_n, truncated) => {
        mockRead({ text: WINDOW_TEXT, truncated });
        await goToWindow();
        await screen.findByText(/WINDOW-MARK-1/);

        expect(screen.queryByText(i18n.t("server.logs.window_truncated"))).not.toBeInTheDocument();
      });

      it("the cut line belongs to its read: a new read without the flag removes it", async () => {
        let cut = true;
        invokeMock.mockImplementation((cmd: string) => {
          if (cmd === "server_get_logs") return Promise.resolve(SAMPLE_LOGS);
          if (cmd === "get_recent_drops") return Promise.resolve([]);
          if (cmd === "server_get_journal_window") {
            return Promise.resolve({ text: WINDOW_TEXT, skewSecs: null, skewNote: false, truncated: cut });
          }
          return Promise.reject(new Error(`Unexpected invoke: ${cmd}`));
        });
        await goToWindow();
        await screen.findByText(i18n.t("server.logs.window_truncated"));

        cut = false;
        await choosePeriod(i18n.t("incident.period_6h"));
        await waitFor(() => expect(windowCalls()).toHaveLength(2));
        await waitFor(() =>
          expect(screen.queryByText(i18n.t("server.logs.window_truncated"))).not.toBeInTheDocument(),
        );
      });

      it("the sentence is plain Russian and English", () => {
        expect(i18n.t("server.logs.window_truncated", { lng: "ru" })).toBe(
          "Показан только конец журнала: за это время записей больше, чем помещается",
        );
        expect(i18n.t("server.logs.window_truncated", { lng: "en" })).toBe(
          "Only the end of the journal is shown: there are more entries for this time than fit",
        );
      });
    });

    it("FE-07: the mode control is named for what it switches, not with the dialog title", async () => {
      mockRead({ text: WINDOW_TEXT });
      await openModal();
      expect(screen.getByRole("radiogroup", { name: i18n.t("server.logs.window_mode_aria") })).toBeVisible();
      expect(i18n.t("server.logs.window_mode_aria", { lng: "ru" })).toBe("Режим журнала");
      expect(i18n.t("server.logs.window_mode_aria", { lng: "en" })).toBe("Log mode");
      expect(
        screen.queryByRole("radiogroup", { name: i18n.t("server.logs.modal.title") }),
      ).not.toBeInTheDocument();
    });

    it("download saves exactly the shown journal text", async () => {
      mockJournal([]);
      saveMock.mockResolvedValue("/tmp/journal.txt");
      await openWindowMode();
      fireEvent.click(screen.getByText(i18n.t("server.logs.modal.download")));
      await waitFor(() =>
        expect(invokeMock).toHaveBeenCalledWith("write_string_to_path", {
          content: WINDOW_TEXT,
          destination: "/tmp/journal.txt",
        }),
      );
    });
  });
});
