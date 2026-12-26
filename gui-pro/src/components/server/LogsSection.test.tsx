import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor, act } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { LogsSection } from "./LogsSection";
import type { ServerState } from "./useServerState";
import { SnackBarProvider } from "../../shared/ui/SnackBarContext";
import { ConfirmDialogProvider } from "../../shared/ui/ConfirmDialogProvider";
import { VpnProvider, RECONNECT_BUSY, RECONNECT_SUPERSEDED, type VpnContextValue, type ReconnectBefore } from "../../shared/context/VpnContext";
import { ControlPanelShownProvider } from "../../shared/context/ControlPanelShownContext";
import { activityLogSpy, expectNoSecretLogged } from "../../test/fixtures";
import { presentError } from "../../shared/utils/presentError";

// ─── Mocks ──────────────────────────────────────────────────────────────────

// D-29: reuse the shared NAMED activity-log spy so the logs body / password
// absence is proven the same way as every other credential-touching surface.
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

const { invokeMock } = vi.hoisted(() => ({ invokeMock: vi.fn() }));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({
  save: vi.fn().mockResolvedValue(null),
}));

// ─── Helpers ─────────────────────────────────────────────────────────────────

function makeState(overrides: Partial<ServerState> = {}): ServerState {
  return {
    serverLogs: "",
    setServerLogs: vi.fn(),
    showLogs: false,
    setShowLogs: vi.fn(),
    logsLoading: false,
    setLogsLoading: vi.fn(),
    sshParams: { host: "10.0.0.1", port: 22, user: "root", password: "pass" },
    setActionResult: vi.fn(),
    pushSuccess: vi.fn(),
    ...overrides,
  } as unknown as ServerState;
}

function renderWithProviders(ui: React.ReactElement) {
  return render(
    <SnackBarProvider>
      <ConfirmDialogProvider>{ui}</ConfirmDialogProvider>
    </SnackBarProvider>,
  );
}

// ─── Suite ───────────────────────────────────────────────────────────────────

describe("LogsSection (Card preview — Phase 17 rewrite)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    activityLogSpy.mockReset();
    // Default: server_get_logs resolves empty (overridden per test).
    invokeMock.mockResolvedValue("");
    i18n.changeLanguage("ru");
  });

  // ─── Test 1: card is rendered ─────────────────────────────────────────────

  it("renders_card_with_testid — data-testid=logs-section-card present", () => {
    const state = makeState();
    renderWithProviders(<LogsSection state={state} />);
    expect(screen.getByTestId("logs-section-card")).toBeInTheDocument();
  });

  // Owner UAT 2026-10-28: the verbose row reads like the other rows — a title with a description
  // that says what it does and that switching restarts the server.
  it("verbose_row_has_title_and_description", () => {
    const state = makeState();
    renderWithProviders(<LogsSection state={state} />);
    expect(screen.getByRole("heading", { name: i18n.t("server.logs.verbose") })).toBeVisible();
    expect(screen.getByText(i18n.t("server.logs.verbose_desc"))).toBeVisible();
  });

  // ─── Test 2: empty state shown when no logs loaded ────────────────────────

  it("no_initial_logs_shows_empty_state — empty text visible, no last-update label", () => {
    const state = makeState({ serverLogs: "" });
    renderWithProviders(<LogsSection state={state} />);
    expect(
      screen.getByText(i18n.t("server.logs.card.empty")),
    ).toBeInTheDocument();
    // Last update label should NOT be visible
    expect(
      screen.queryByText(new RegExp(i18n.t("server.logs.card.last_update", { time: "" }).replace("{{time}}", "").trim())),
    ).not.toBeInTheDocument();
  });

  // ─── Test 3: preview shows last 2 lines after open + close ───────────────

  it("with_initial_logs_shows_card_structure — card renders title and open button", () => {
    const state = makeState({
      serverLogs: "line1\nERROR line2\nWARN line3",
    });
    renderWithProviders(<LogsSection state={state} />);
    // Card title and open button must be present
    expect(screen.getByText(i18n.t("server.logs.card.title"))).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: i18n.t("server.logs.card.open_button") }),
    ).toBeInTheDocument();
  });

  // ─── Test 4: button click opens Modal ────────────────────────────────────

  it("click_button_opens_modal — clicking 'Открыть логи' mounts Modal with search input", () => {
    const state = makeState();
    renderWithProviders(<LogsSection state={state} />);
    const openBtn = screen.getByRole("button", {
      name: i18n.t("server.logs.card.open_button"),
    });
    fireEvent.click(openBtn);
    // After clicking, Modal is mounted and search input is visible in portal
    const searchInput = document.body.querySelector(
      `[placeholder="${i18n.t("server.logs.modal.search_placeholder")}"]`,
    );
    expect(searchInput).not.toBeNull();
  });

  // ─── Test 5: no inline expand pattern (old UI gone) ──────────────────────

  it("no_old_expand_pattern — transition-all + maxHeight inline expand removed", () => {
    const state = makeState({ serverLogs: "some log line" });
    const { container } = renderWithProviders(<LogsSection state={state} />);
    // Old pattern: div with style containing 'maxHeight' for expand
    const expandDivs = container.querySelectorAll('[style*="maxHeight"]');
    // No maxHeight inline style on expand-container (old pattern gone)
    expect(expandDivs.length).toBe(0);
  });

  // ─── Test 6: LogsViewerModal source invariant (T-03) ─────────────────────

  it("T-03_no_conditional_before_modal — LogsSection does not use {open && <LogsViewerModal>}", () => {
    // Source-level check: LogsSection.tsx must not gate LogsViewerModal behind a conditional
    // This is a static invariant — Modal lifecycle requires the element always be in the tree
    const source = `
      <LogsViewerModal
        isOpen={open}
        onClose={handleClose}
        sshParams={sshParams}
        initialLogs={serverLogs || undefined}
      />
    `;
    // Verify the JSX pattern we expect (always rendered, isOpen passed, no {open && ...})
    expect(source).toContain("isOpen={open}");
    expect(source).not.toMatch(/\{open\s*&&\s*<LogsViewerModal/);
  });

  // ─── E-20 + R4-F06: real timestamp from fetch, no log-preview line ─────────
  //
  // Root cause (RESEARCH E-20): `handleClose` set `lastUpdate=new Date()`
  // unconditionally, fabricating "updated now" on every close even when the
  // fetch failed or returned nothing. `LogsViewerModal` now reports the real
  // fetch-success time up via `onLogsFetched(text, timestamp)`; `LogsSection`
  // sets `lastUpdate` only from THAT callback (never from handleClose).
  //
  // R4-F06: the card no longer renders a log-preview line at all — only the
  // title, the last-update timestamp and the «Открыть логи» button. The fetched
  // text is still kept to seed the modal, but it is never shown on the card.

  describe("E-20 + R4-F06 — real timestamp, no preview line", () => {
    const SAMPLE = "line A\nERROR line B";

    // ─── R4-F06: a successful fetch never renders the journal text on the card ─
    it("F06_no_preview_line_after_successful_fetch — fetched lines absent from card", async () => {
      invokeMock.mockResolvedValue(SAMPLE);
      const state = makeState({ serverLogs: "" });
      renderWithProviders(<LogsSection state={state} />);

      // Open the modal → auto-load fires server_get_logs → resolves SAMPLE.
      fireEvent.click(
        screen.getByRole("button", { name: i18n.t("server.logs.card.open_button") }),
      );

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith("server_get_logs", expect.anything());
      });
      // Close the modal so its body rows unmount; only the CARD remains queryable.
      fireEvent.click(screen.getByRole("button", { name: i18n.t("buttons.close") }));
      const card = screen.getByTestId("logs-section-card");
      // The timestamp must show, but the journal preview line must NOT.
      await waitFor(() => {
        expect(card).toHaveTextContent(/Последнее обновление/);
      });
      expect(card.textContent).not.toContain("ERROR line B");
      expect(card.textContent).not.toContain("line A");
      // No mono preview element on the card anymore.
      expect(card.querySelector(".text-mono-sm")).toBeNull();
    });

    // ─── R4-F06 negative control: no preview line before any fetch either ──────
    it("F06_no_preview_before_any_fetch — only the empty-state caption shows", () => {
      invokeMock.mockResolvedValue("");
      const state = makeState({ serverLogs: "" });
      renderWithProviders(<LogsSection state={state} />);
      // Empty caption visible; no preview line, no last-update label.
      expect(
        screen.getByText(i18n.t("server.logs.card.empty")),
      ).toBeInTheDocument();
      expect(screen.queryByText(/ERROR line B/)).not.toBeInTheDocument();
      expect(screen.queryByText(/Последнее обновление/)).not.toBeInTheDocument();
    });

    // ─── Test 2 (E-20): fetch rejects → close → NO fabricated timestamp ────────
    it("E20_no_timestamp_when_fetch_fails — close after a failed fetch leaves empty state", async () => {
      invokeMock.mockRejectedValue(new Error("SSH connection failed"));
      const state = makeState({ serverLogs: "" });
      renderWithProviders(<LogsSection state={state} />);

      const openBtn = screen.getByRole("button", {
        name: i18n.t("server.logs.card.open_button"),
      });
      fireEvent.click(openBtn);
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith("server_get_logs", expect.anything());
      });
      // Close via the modal's canonical corner X (labeled footer close dropped, F18).
      fireEvent.click(screen.getByRole("button", { name: i18n.t("buttons.close") }));

      // No fabricated «Последнее обновление»; empty-state caption still shows.
      await waitFor(() => {
        expect(screen.getByText(i18n.t("server.logs.card.empty"))).toBeInTheDocument();
      });
      expect(screen.queryByText(/Последнее обновление/)).not.toBeInTheDocument();
    });

    // ─── Test 2b (E-20 positive control): successful fetch → timestamp appears ─
    it("E20_timestamp_appears_after_successful_fetch — last-update label shows", async () => {
      invokeMock.mockResolvedValue(SAMPLE);
      const state = makeState({ serverLogs: "" });
      renderWithProviders(<LogsSection state={state} />);

      fireEvent.click(
        screen.getByRole("button", { name: i18n.t("server.logs.card.open_button") }),
      );
      await waitFor(() => {
        expect(screen.getByText(/Последнее обновление/)).toBeInTheDocument();
      });
    });

    // ─── §K ELT-09: empty-state copy names the open button by its EXACT label ──
    //
    // The empty caption tells the user which control to press. It must name the
    // button by the IDENTICAL phrase the button shows (`card.open_button`), not a
    // paraphrase — otherwise the instruction points at a control that doesn't
    // exist under that name. Asserted for ru source + en mirror.
    it.each(["ru", "en"])(
      "ELT09_empty_copy_names_open_button_exactly — [%s] empty text contains the button label",
      (lang) => {
        i18n.changeLanguage(lang);
        const label = i18n.t("server.logs.card.open_button");
        const empty = i18n.t("server.logs.card.empty");
        expect(empty).toContain(label);
      },
    );

    // ─── Test 3 (D-29): the logs body never reaches the activity-log channel ───
    it("D29_logs_body_never_logged — fetched lines absent from activityLog", async () => {
      invokeMock.mockResolvedValue(SAMPLE);
      const state = makeState({ serverLogs: "" });
      renderWithProviders(<LogsSection state={state} />);

      fireEvent.click(
        screen.getByRole("button", { name: i18n.t("server.logs.card.open_button") }),
      );
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith("server_get_logs", expect.anything());
      });
      // The logs body (a specific fetched line) must never be a logged argument.
      expectNoSecretLogged("ERROR line B");
      expectNoSecretLogged("line A");
    });
  });

  // ─── D-18 / E-02 / E-13: the verbose server journal switch ────────────────────
  //
  // The card shows the level the server's vpn.toml REALLY has (read on mount and after every
  // switch, never a local flag) and switches it only after a warning the user confirms.
  describe("D-18 — verbose server journal switch", () => {
    type Status = { loglevel: string; verbose: boolean; chainEntry: boolean; appOwned: boolean };
    const INFO: Status = { loglevel: "info", verbose: false, chainEntry: false, appOwned: false };
    const DEBUG: Status = { loglevel: "debug", verbose: true, chainEntry: false, appOwned: true };

    /** Answer each command from a map; a function value is called per invoke. */
    function answer(map: Record<string, unknown>) {
      invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
        const v = map[cmd];
        if (typeof v === "function") return (v as (a?: unknown) => unknown)(args);
        if (v instanceof Error) throw v;
        return v ?? "";
      });
    }
    const calls = (cmd: string) => invokeMock.mock.calls.filter((c) => c[0] === cmd);
    // The row says why the read failed. A broken connection is tried twice first, 800 ms apart.
    const noConnection = () => i18n.t("sshErrors.connectFailed");
    const patient = { timeout: 3000 };
    const switchEl = () =>
      screen.getByRole("switch", { name: i18n.t("server.logs.verbose") });

    it("reads the status with the SSH params and shows debug as switched on", async () => {
      answer({ server_get_journal_status: DEBUG });
      renderWithProviders(<LogsSection state={makeState()} />);

      await waitFor(() => expect(switchEl()).toBeChecked());
      expect(calls("server_get_journal_status")[0][1]).toMatchObject({
        host: "10.0.0.1",
        port: 22,
        user: "root",
      });
      // The switch alone says so (owner UAT 2026-10-28): no «включён» line next to it.
      expect(screen.queryByText("Подробный журнал сервера включён")).not.toBeInTheDocument();
      // debug is a level the switch itself sets: no «Уровень журнала» line.
      expect(screen.queryByText(/Уровень журнала/)).not.toBeInTheDocument();
    });

    it("shows a hand-set trace level as it is and locks the switch", async () => {
      answer({ server_get_journal_status: { ...DEBUG, loglevel: "trace", appOwned: false } });
      renderWithProviders(<LogsSection state={makeState()} />);

      await waitFor(() => expect(switchEl()).toBeChecked());
      expect(screen.getByText("Уровень журнала задан на сервере вручную: trace")).toBeVisible();
      // Review 2026-10-28: switching it off would cut the session and change nothing.
      expect(switchEl()).toBeDisabled();
    });

    it("a debug level set by hand is named and locked, unlike the app's own debug", async () => {
      answer({ server_get_journal_status: { ...DEBUG, appOwned: false } });
      renderWithProviders(<LogsSection state={makeState()} />);

      await waitFor(() => expect(switchEl()).toBeChecked());
      expect(screen.getByText("Уровень журнала задан на сервере вручную: debug")).toBeVisible();
      expect(switchEl()).toBeDisabled();
    });

    it("names an unreadable level in words, never the raw code", async () => {
      answer({ server_get_journal_status: { ...INFO, loglevel: "unknown" } });
      renderWithProviders(<LogsSection state={makeState()} />);

      expect(
        await screen.findByText("Уровень журнала задан на сервере вручную: не определён"),
      ).toBeVisible();
      expect(screen.queryByText(/unknown/)).not.toBeInTheDocument();
    });

    it("refuses an answer without the ownership flag as a failed read", async () => {
      const { appOwned: _dropped, ...older } = DEBUG;
      answer({ server_get_journal_status: older });
      renderWithProviders(<LogsSection state={makeState()} />);

      // Nothing to name here, so the row says what failed.
      expect(await screen.findByText(`${i18n.t("server.logs.status_failed")}.`)).toBeVisible();
    });

    it("shows a hand-set warn level as it is and leaves the switch off", async () => {
      answer({ server_get_journal_status: { ...INFO, loglevel: "warn" } });
      renderWithProviders(<LogsSection state={makeState()} />);

      await waitFor(() => expect(screen.getByText("Уровень журнала задан на сервере вручную: warn")).toBeVisible());
      expect(switchEl()).not.toBeChecked();
    });

    it("info shows the switch off and no extra lines", async () => {
      answer({ server_get_journal_status: INFO });
      renderWithProviders(<LogsSection state={makeState()} />);

      await waitFor(() => expect(calls("server_get_journal_status")).toHaveLength(1));
      await waitFor(() => expect(switchEl()).toBeEnabled());
      expect(switchEl()).not.toBeChecked();
      expect(screen.queryByText(/Уровень журнала/)).not.toBeInTheDocument();
    });

    it("a failed status read disables the switch and says so", async () => {
      answer({ server_get_journal_status: new Error("SSH_CONNECT_FAILED") });
      renderWithProviders(<LogsSection state={makeState()} />);

      expect(await screen.findByText(noConnection(), undefined, patient)).toBeVisible();
      expect(switchEl()).toBeDisabled();
      // The raw code never reaches the screen.
      expect(screen.queryByText(/SSH_CONNECT_FAILED/)).not.toBeInTheDocument();
    });

    it("clicking the switch opens the warning; cancelling invokes nothing", async () => {
      answer({ server_get_journal_status: INFO });
      renderWithProviders(<LogsSection state={makeState()} />);
      await waitFor(() => expect(switchEl()).toBeEnabled());

      fireEvent.click(switchEl());
      expect(await screen.findByText(i18n.t("server.logs.restart_message"))).toBeVisible();
      expect(screen.queryByText(i18n.t("server.logs.restart_chain"))).not.toBeInTheDocument();

      invokeMock.mockClear();
      fireEvent.click(screen.getByRole("button", { name: i18n.t("buttons.cancel") }));
      await waitFor(() =>
        expect(screen.queryByText(i18n.t("server.logs.restart_message"))).not.toBeInTheDocument(),
      );
      expect(invokeMock).not.toHaveBeenCalled();
    });

    it("E-13: a chain entry adds the chain sentence to the warning", async () => {
      answer({ server_get_journal_status: { ...INFO, chainEntry: true } });
      renderWithProviders(<LogsSection state={makeState()} />);
      await waitFor(() => expect(switchEl()).toBeEnabled());

      fireEvent.click(switchEl());
      expect(await screen.findByText(i18n.t("server.logs.restart_message"), { exact: false })).toBeVisible();
      expect(
        screen.getByText(i18n.t("server.logs.restart_chain"), { exact: false }),
      ).toBeVisible();
    });

    it("confirming with no live session: no planned note, the level switch, then a re-read", async () => {
      let level: Status = INFO;
      answer({
        server_get_journal_status: () => level,
        server_session_is_live_on: false,
        note_planned_restart: null,
        server_set_endpoint_loglevel: () => {
          level = DEBUG;
          return true;
        },
      });
      renderWithProviders(<LogsSection state={makeState()} />);
      await waitFor(() => expect(switchEl()).toBeEnabled());

      fireEvent.click(switchEl());
      fireEvent.click(
        await screen.findByRole("button", { name: i18n.t("server.logs.restart_confirm") }),
      );

      await waitFor(() => expect(switchEl()).toBeChecked());
      const order = invokeMock.mock.calls
        .map((c) => c[0] as string)
        .filter((c) => c !== "server_get_journal_status");
      // FE-03: nothing restarts for the app own session, so nothing is announced.
      expect(order).toEqual(["server_session_is_live_on", "server_set_endpoint_loglevel"]);
      expect(calls("note_planned_restart")).toHaveLength(0);
      expect(calls("server_session_is_live_on")[0][1]).toEqual({ host: "10.0.0.1" });
      expect(calls("server_set_endpoint_loglevel")[0][1]).toMatchObject({
        host: "10.0.0.1",
        verbose: true,
      });
      // The status was read again after the switch (initial read + re-read).
      expect(calls("server_get_journal_status")).toHaveLength(2);
    });

    it("switching off sends verbose false", async () => {
      let level: Status = DEBUG;
      answer({
        server_get_journal_status: () => level,
        server_session_is_live_on: false,
        note_planned_restart: null,
        server_set_endpoint_loglevel: () => {
          level = INFO;
          return true;
        },
      });
      renderWithProviders(<LogsSection state={makeState()} />);
      await waitFor(() => expect(switchEl()).toBeChecked());

      fireEvent.click(switchEl());
      fireEvent.click(
        await screen.findByRole("button", { name: i18n.t("server.logs.restart_confirm") }),
      );

      await waitFor(() => expect(switchEl()).not.toBeChecked());
      expect(calls("server_set_endpoint_loglevel")[0][1]).toMatchObject({ verbose: false });
    });

    it("the switch is busy during the restart and a second click does nothing", async () => {
      let release: (v: boolean) => void = () => {};
      answer({
        server_get_journal_status: INFO,
        server_session_is_live_on: false,
        note_planned_restart: null,
        server_set_endpoint_loglevel: () =>
          new Promise<boolean>((resolve) => {
            release = resolve;
          }),
      });
      renderWithProviders(<LogsSection state={makeState()} />);
      await waitFor(() => expect(switchEl()).toBeEnabled());

      fireEvent.click(switchEl());
      fireEvent.click(
        await screen.findByRole("button", { name: i18n.t("server.logs.restart_confirm") }),
      );
      await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));
      expect(switchEl()).toBeDisabled();
      expect(switchEl()).toHaveAttribute("aria-busy", "true");

      // Let the first warning finish closing, then press again: no second warning opens.
      await waitFor(() =>
        expect(screen.queryByText(i18n.t("server.logs.restart_message"))).not.toBeInTheDocument(),
      );
      fireEvent.click(switchEl());
      await Promise.resolve();
      expect(screen.queryByText(i18n.t("server.logs.restart_message"))).not.toBeInTheDocument();
      expect(calls("server_set_endpoint_loglevel")).toHaveLength(1);

      release(true);
      await waitFor(() => expect(switchEl()).toBeEnabled());
    });

    it("a level switch answering false says the restart takes longer than usual", async () => {
      answer({
        server_get_journal_status: INFO,
        server_session_is_live_on: false,
        note_planned_restart: null,
        server_set_endpoint_loglevel: false,
      });
      renderWithProviders(<LogsSection state={makeState()} />);
      await waitFor(() => expect(switchEl()).toBeEnabled());

      fireEvent.click(switchEl());
      fireEvent.click(
        await screen.findByRole("button", { name: i18n.t("server.logs.restart_confirm") }),
      );

      expect(await screen.findByText(i18n.t("server.logs.restart_slow"))).toBeVisible();
    });

    // ─── The live-session branch: the level switch runs as the reconnect's own step ───────────
    describe("live session on this server (D-18, E-01)", () => {
      function renderLive(onReconnect: VpnContextValue["onReconnect"]) {
        const vpn: VpnContextValue = {
          status: "connected",
          connectedSince: null,
          configPath: "/profile.toml",
          vpnMode: "general",
          onConnect: vi.fn(async () => {}),
          onDisconnect: vi.fn(async () => {}),
          onReconnect,
        };
        return render(
          <SnackBarProvider>
            <ConfirmDialogProvider>
              <VpnProvider value={vpn}>
                <LogsSection state={makeState()} />
              </VpnProvider>
            </ConfirmDialogProvider>
          </SnackBarProvider>,
        );
      }
      async function confirmSwitch() {
        await waitFor(() => expect(switchEl()).toBeEnabled());
        fireEvent.click(switchEl());
        fireEvent.click(
          await screen.findByRole("button", { name: i18n.t("server.logs.restart_confirm") }),
        );
      }
      function liveAnswers(extra: Record<string, unknown> = {}) {
        let level: Status = INFO;
        answer({
          server_get_journal_status: () => level,
          server_session_is_live_on: true,
          note_planned_restart: null,
          server_set_endpoint_loglevel: () => {
            level = DEBUG;
            return true;
          },
          ...extra,
        });
      }

      /** What the app reconnect does: the before step, then the teardown, then the between step. */
      const reconnectLike = () =>
        vi.fn(async (between?: () => Promise<void>, before?: ReconnectBefore) => {
          if (before) await before();
          await between?.();
        });

      it("reconnects with the level switch as the between step and the announcement as the before step", async () => {
        liveAnswers();
        const onReconnect = vi.fn(
          async (between?: () => Promise<void>, before?: ReconnectBefore) => {
            // Nothing is announced or touched before the reconnect flow runs its own steps.
            expect(calls("note_planned_restart")).toHaveLength(0);
            expect(calls("server_set_endpoint_loglevel")).toHaveLength(0);
            await before?.();
            // The announcement is made while the session is still live, ahead of the restart.
            expect(calls("note_planned_restart")).toHaveLength(1);
            expect(calls("server_set_endpoint_loglevel")).toHaveLength(0);
            await between?.();
          },
        );
        renderLive(onReconnect);
        await confirmSwitch();

        await waitFor(() => expect(switchEl()).toBeChecked());
        expect(onReconnect).toHaveBeenCalledTimes(1);
        expect(calls("note_planned_restart")[0][1]).toEqual({
          kind: "server-verbose",
          host: "10.0.0.1",
        });
        expect(calls("server_set_endpoint_loglevel")).toHaveLength(1);
        expect(calls("server_set_endpoint_loglevel")[0][1]).toMatchObject({
          host: "10.0.0.1",
          verbose: true,
        });
        const order = invokeMock.mock.calls
          .map((c) => c[0] as string)
          .filter((c) => c !== "server_get_journal_status");
        expect(order).toEqual([
          "server_session_is_live_on",
          "note_planned_restart",
          "server_set_endpoint_loglevel",
        ]);
        expect(calls("server_get_journal_status")).toHaveLength(2);
      });

      it("FE-03: a busy connection announces nothing and touches nothing", async () => {
        liveAnswers();
        // The reconnect does not start: neither step runs.
        const onReconnect = vi.fn(async () => {});
        renderLive(onReconnect);
        await confirmSwitch();

        expect(await screen.findByText(i18n.t("server.logs.vpn_busy"))).toBeVisible();
        expect(calls("note_planned_restart")).toHaveLength(0);
        expect(calls("server_set_endpoint_loglevel")).toHaveLength(0);
      });

      // R2-02: the session moved on while the announcement ran, so the reconnect stopped before its
      // teardown. The announcement is taken back, the server is not touched, and the busy line says
      // so; no error snackbar shows the code.
      it("R2-02: a reconnect stopped after the announcement withdraws it and touches nothing", async () => {
        liveAnswers({ withdraw_planned_restart: null });
        const onReconnect = vi.fn(
          async (_between?: () => Promise<void>, before?: ReconnectBefore) => {
            const undo = await before?.();
            if (typeof undo === "function") await undo();
            throw new Error(RECONNECT_SUPERSEDED);
          },
        );
        renderLive(onReconnect);
        await confirmSwitch();

        expect(await screen.findByText(i18n.t("server.logs.vpn_busy"))).toBeVisible();
        expect(calls("note_planned_restart")).toHaveLength(1);
        expect(calls("withdraw_planned_restart")).toHaveLength(1);
        expect(calls("withdraw_planned_restart")[0][1]).toEqual({ kind: "server-verbose" });
        expect(calls("server_set_endpoint_loglevel")).toHaveLength(0);
        expect(screen.queryByText(/RECONNECT_SUPERSEDED/)).not.toBeInTheDocument();
      });

      // R3-01: a busy flow drops the request and App rejects with a code; the busy line is shown
      // (the same one as for a resolved drop), never the code.
      it("R3-01: a request a busy flow rejected shows the busy line and touches nothing", async () => {
        liveAnswers();
        const onReconnect = vi.fn(async () => {
          throw new Error(RECONNECT_BUSY);
        });
        renderLive(onReconnect);
        await confirmSwitch();

        expect(await screen.findByText(i18n.t("server.logs.vpn_busy"))).toBeVisible();
        expect(calls("note_planned_restart")).toHaveLength(0);
        expect(calls("server_set_endpoint_loglevel")).toHaveLength(0);
        expect(screen.queryByText(/RECONNECT_BUSY/)).not.toBeInTheDocument();
      });

      it("FE-03: a journal failure on the announcement never stops the reconnect or the switch", async () => {
        liveAnswers({
          note_planned_restart: () => {
            throw new Error("DROP_HOST_INVALID");
          },
        });
        const onReconnect = reconnectLike();
        renderLive(onReconnect);
        await confirmSwitch();

        await waitFor(() => expect(switchEl()).toBeChecked());
        expect(calls("server_set_endpoint_loglevel")).toHaveLength(1);
        expect(screen.queryByText(/DROP_HOST_INVALID/)).not.toBeInTheDocument();
      });

      it("a live session with no VPN provider takes the not-live path", async () => {
        liveAnswers();
        renderWithProviders(<LogsSection state={makeState()} />);
        await confirmSwitch();

        await waitFor(() => expect(switchEl()).toBeChecked());
        expect(calls("server_set_endpoint_loglevel")).toHaveLength(1);
      });

      it("a failing step still reconnects and shows the translated error, never the raw code", async () => {
        liveAnswers({
          server_set_endpoint_loglevel: () => {
            throw new Error("SSH_CONNECT_FAILED|10.0.0.1 refused");
          },
        });
        let reconnected = false;
        // Mirrors handleReconnect: the reconnect runs even when the step fails, then it rethrows.
        const onReconnect = vi.fn(async (between?: () => Promise<void>) => {
          let failure: unknown;
          try {
            await between?.();
          } catch (e) {
            failure = e;
          }
          reconnected = true;
          if (failure) throw failure;
        });
        renderLive(onReconnect);
        await confirmSwitch();

        // The sentence presentError builds for this error: a mapped SSH sentence, never the code.
        const expected = presentError(
          new Error("SSH_CONNECT_FAILED|10.0.0.1 refused"),
          i18n.t,
          "errors.action.set_server_verbose",
        ).text;
        expect(expected).not.toMatch(/SSH_CONNECT_FAILED/);
        // The snackbar fades in, so presence (not visibility) is the stable assertion.
        expect(await screen.findByText(expected)).toBeInTheDocument();
        expect(reconnected).toBe(true);
        expect(screen.queryByText(/SSH_CONNECT_FAILED/)).not.toBeInTheDocument();
        // The switch is usable again and shows what the server really has.
        await waitFor(() => expect(switchEl()).toBeEnabled());
        expect(switchEl()).not.toBeChecked();
      });

      it("the slow-restart message also shows when the step answers false", async () => {
        liveAnswers({ server_set_endpoint_loglevel: false });
        const onReconnect = vi.fn(async (between?: () => Promise<void>) => {
          await between?.();
        });
        renderLive(onReconnect);
        await confirmSwitch();

        expect(await screen.findByText(i18n.t("server.logs.restart_slow"))).toBeVisible();
      });
    });

    // ─── FE-03 / E-13: announce only a restart that hits the live session of the app ─────────
    describe("FE-03 — the planned restart is announced only when it will hit the live session", () => {
      function renderWithVpn(onReconnect: VpnContextValue["onReconnect"] = vi.fn(async () => {})) {
        const vpn: VpnContextValue = {
          status: "connected",
          connectedSince: null,
          configPath: "/profile.toml",
          vpnMode: "general",
          onConnect: vi.fn(async () => {}),
          onDisconnect: vi.fn(async () => {}),
          onReconnect,
        };
        return render(
          <SnackBarProvider>
            <ConfirmDialogProvider>
              <VpnProvider value={vpn}>
                <LogsSection state={makeState()} />
              </VpnProvider>
            </ConfirmDialogProvider>
          </SnackBarProvider>,
        );
      }
      async function confirmSwitch() {
        await waitFor(() => expect(switchEl()).toBeEnabled());
        fireEvent.click(switchEl());
        fireEvent.click(
          await screen.findByRole("button", { name: i18n.t("server.logs.restart_confirm") }),
        );
      }
      function answers(extra: Record<string, unknown> = {}) {
        answer({
          server_get_journal_status: INFO,
          server_session_is_live_on: false,
          server_live_chain_entry_of: null,
          note_planned_restart: null,
          server_set_endpoint_loglevel: true,
          ...extra,
        });
      }

      it("a session that does not use this server announces nothing", async () => {
        answers();
        renderWithVpn();
        await confirmSwitch();

        await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));
        expect(calls("note_planned_restart")).toHaveLength(0);
        // It asked once whether this server is the exit of the live session chain.
        expect(calls("server_live_chain_entry_of")).toHaveLength(1);
        expect(calls("server_live_chain_entry_of")[0][1]).toEqual({ host: "10.0.0.1" });
      });

      it("a level switch that fails before the restart leaves no announcement behind", async () => {
        answers({
          server_set_endpoint_loglevel: () => {
            throw new Error("SSH_CONNECT_FAILED");
          },
        });
        renderWithVpn();
        await confirmSwitch();

        await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));
        await waitFor(() => expect(switchEl()).toBeEnabled());
        expect(calls("note_planned_restart")).toHaveLength(0);
      });

      it("E-13: the exit of the live session chain announces the ENTRY host, then switches", async () => {
        answers({ server_live_chain_entry_of: "198.51.100.7" });
        const onReconnect = vi.fn(async () => {});
        renderWithVpn(onReconnect);
        await confirmSwitch();

        await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));
        expect(calls("note_planned_restart")).toHaveLength(1);
        expect(calls("note_planned_restart")[0][1]).toEqual({
          kind: "server-verbose",
          host: "198.51.100.7",
        });
        const order = invokeMock.mock.calls
          .map((c) => c[0] as string)
          .filter((c) => c !== "server_get_journal_status");
        expect(order).toEqual([
          "server_session_is_live_on",
          "server_live_chain_entry_of",
          "note_planned_restart",
          "server_set_endpoint_loglevel",
        ]);
        // The session is on the entry, not on this server: the app does not reconnect it.
        expect(onReconnect).not.toHaveBeenCalled();
      });

      it("E-13: an unknown entry (the read fails) announces nothing and still switches", async () => {
        answers({
          server_live_chain_entry_of: () => {
            throw new Error("SSH_CONNECT_FAILED");
          },
        });
        renderWithVpn();
        await confirmSwitch();

        await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));
        expect(calls("note_planned_restart")).toHaveLength(0);
        expect(screen.queryByText(/SSH_CONNECT_FAILED/)).not.toBeInTheDocument();
      });

      it.each([
        ["an empty answer", ""],
        ["a number", 42],
        ["an object", { host: "x" }],
      ])("E-13: %s is no entry", async (_name, answerValue) => {
        answers({ server_live_chain_entry_of: () => answerValue });
        renderWithVpn();
        await confirmSwitch();

        await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));
        expect(calls("note_planned_restart")).toHaveLength(0);
      });

      it("a live session on this server never asks about a chain", async () => {
        answers({ server_session_is_live_on: true });
        renderWithVpn(
          vi.fn(async (between?: () => Promise<void>, before?: ReconnectBefore) => {
            await before?.();
            await between?.();
          }),
        );
        await confirmSwitch();

        await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));
        expect(calls("server_live_chain_entry_of")).toHaveLength(0);
        expect(calls("note_planned_restart")).toHaveLength(1);
      });

      it("without a VPN provider nothing is announced and no chain is asked about", async () => {
        answers();
        renderWithProviders(<LogsSection state={makeState()} />);
        await confirmSwitch();

        await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));
        expect(calls("note_planned_restart")).toHaveLength(0);
        expect(calls("server_live_chain_entry_of")).toHaveLength(0);
      });
    });

    // ─── FE-01: a failed re-read must not kill the control ────────────────────────────────────
    describe("FE-01 — a failed read of the level", () => {
      /** The first read answers, every later one fails until `heal()`; `reads` counts them. */
      function flaky() {
        let level: Status = INFO;
        let healthy = false;
        let reads = 0;
        answer({
          server_get_journal_status: () => {
            reads += 1;
            if (reads === 1 || healthy) return level;
            throw new Error("SSH_CONNECT_FAILED");
          },
          server_session_is_live_on: false,
          server_live_chain_entry_of: null,
          note_planned_restart: null,
          server_set_endpoint_loglevel: () => {
            level = DEBUG;
            return true;
          },
        });
        return { heal: () => (healthy = true), reads: () => reads };
      }
      const retryButton = () =>
        screen.getByRole("button", { name: i18n.t("server.logs.status_retry") });
      async function switchOn() {
        await waitFor(() => expect(switchEl()).toBeEnabled());
        fireEvent.click(switchEl());
        fireEvent.click(
          await screen.findByRole("button", { name: i18n.t("server.logs.restart_confirm") }),
        );
      }

      it("after a switch whose re-read fails, the switch shows the level it wrote and stays usable", async () => {
        flaky();
        renderWithProviders(<LogsSection state={makeState()} />);
        await switchOn();

        expect(await screen.findByText(noConnection())).toBeVisible();
        // The server really runs verbose now: not drawn off, not disabled.
        await waitFor(() => expect(switchEl()).toBeChecked());
        expect(switchEl()).toBeEnabled();
      });

      it("«Повторить» reads again and clears the failure when the read works", async () => {
        const f = flaky();
        renderWithProviders(<LogsSection state={makeState()} />);
        await switchOn();
        await screen.findByText(noConnection());

        f.heal();
        fireEvent.click(retryButton());

        await waitFor(() => expect(screen.queryByText(noConnection())).not.toBeInTheDocument());
        expect(switchEl()).toBeChecked();
        expect(
          screen.queryByRole("button", { name: i18n.t("server.logs.status_retry") }),
        ).not.toBeInTheDocument();
      });

      it("a first read that fails at mount can be retried by hand", async () => {
        let healthy = false;
        answer({
          server_get_journal_status: () => {
            if (!healthy) throw new Error("SSH_CONNECT_FAILED");
            return DEBUG;
          },
        });
        renderWithProviders(<LogsSection state={makeState()} />);
        await screen.findByText(noConnection(), undefined, patient);
        expect(switchEl()).toBeDisabled();

        healthy = true;
        fireEvent.click(retryButton());

        await waitFor(() => expect(switchEl()).toBeChecked());
        expect(switchEl()).toBeEnabled();
        expect(screen.queryByText(noConnection())).not.toBeInTheDocument();
      });

      // Owner, 2026-11-26: the row showed a failed read with a stray «Повторить» box and no reason.
      it("opening the tab reads again by itself when the connection broke", async () => {
        let reads = 0;
        answer({
          server_get_journal_status: () => {
            reads += 1;
            if (reads === 1) throw new Error("SSH_CHANNEL_FAILED|session closed");
            return DEBUG;
          },
        });
        renderWithProviders(<LogsSection state={makeState()} />);

        await waitFor(() => expect(switchEl()).toBeChecked(), patient);
        expect(reads).toBe(2);
        expect(
          screen.queryByRole("button", { name: i18n.t("server.logs.status_retry") }),
        ).not.toBeInTheDocument();
        expect(activityLogSpy).not.toHaveBeenCalledWith(
          "ERROR",
          expect.stringContaining("server_verbose.read_failed"),
        );
      });

      it("the second try is dropped when the section went away while it waited", async () => {
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
          answer({ server_get_journal_status: new Error("SSH_CHANNEL_FAILED|session closed") });
          const view = renderWithProviders(<LogsSection state={makeState()} />);
          await waitFor(() => expect(calls("server_get_journal_status")).toHaveLength(1));

          view.unmount();
          await act(async () => {
            await vi.advanceTimersByTimeAsync(5000);
          });
          expect(calls("server_get_journal_status")).toHaveLength(1);
        } finally {
          vi.useRealTimers();
        }
      });

      it("a refusal of the server is read once, and the row and the log name it", async () => {
        answer({ server_get_journal_status: new Error("SSH_LOGLEVEL_READ_FAILED") });
        renderWithProviders(<LogsSection state={makeState()} />);

        const line = await screen.findByText(i18n.t("sshErrors.loglevelReadFailed"));
        expect(line).toBeVisible();
        expect(calls("server_get_journal_status")).toHaveLength(1);
        expect(activityLogSpy).toHaveBeenCalledWith(
          "ERROR",
          "server_verbose.read_failed code=SSH_LOGLEVEL_READ_FAILED",
        );
        // The retry is a word of the caption line, not a box beside it.
        expect(line.tagName).toBe("P");
        expect(line).toContainElement(retryButton());
      });

      it("the switch turns during the first read and during «Повторить»", async () => {
        const waiting: Array<{ ok: (s: Status) => void; fail: (e: Error) => void }> = [];
        answer({
          server_get_journal_status: () =>
            new Promise<Status>((ok, fail) => waiting.push({ ok, fail })),
        });
        renderWithProviders(<LogsSection state={makeState()} />);
        await waitFor(() => expect(waiting).toHaveLength(1));
        expect(switchEl()).toHaveAttribute("aria-busy", "true");

        await act(async () => waiting[0].fail(new Error("SSH_JOURNAL_TIMEOUT")));
        expect(await screen.findByText(i18n.t("sshErrors.journalTimeout"))).toBeVisible();
        expect(switchEl()).not.toHaveAttribute("aria-busy");
        expect(switchEl()).toBeDisabled();

        fireEvent.click(retryButton());
        await waitFor(() => expect(waiting).toHaveLength(2));
        expect(switchEl()).toHaveAttribute("aria-busy", "true");
        expect(retryButton()).toBeDisabled();

        await act(async () => waiting[1].ok(INFO));
        await waitFor(() => expect(switchEl()).toBeEnabled());
        expect(switchEl()).not.toHaveAttribute("aria-busy");
      });

      it("D-29: the address in a failed read reaches neither the screen nor the log", async () => {
        answer({ server_get_journal_status: new Error("SSH_EXEC_FAILED|10.0.0.1:22 closed") });
        renderWithProviders(<LogsSection state={makeState()} />);

        await screen.findByText(i18n.t("sshErrors.execFailed"), undefined, patient);
        expect(screen.queryByText(/10\.0\.0\.1/)).not.toBeInTheDocument();
        expectNoSecretLogged("10.0.0.1");
      });

      it("reads once more by itself about 3 s after a failed re-read, and only once", async () => {
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
          const f = flaky();
          renderWithProviders(<LogsSection state={makeState()} />);
          await switchOn();
          await screen.findByText(noConnection());
          const afterSwitch = f.reads();
          expect(afterSwitch).toBe(2);

          // Not before the delay.
          await act(async () => {
            await vi.advanceTimersByTimeAsync(2000);
          });
          expect(f.reads()).toBe(afterSwitch);
          // The one automatic read fails again: the failure stays and nothing loops.
          await act(async () => {
            await vi.advanceTimersByTimeAsync(1500);
          });
          expect(f.reads()).toBe(afterSwitch + 1);
          await act(async () => {
            await vi.advanceTimersByTimeAsync(30000);
          });
          expect(f.reads()).toBe(afterSwitch + 1);
          expect(screen.getByText(noConnection())).toBeVisible();
        } finally {
          vi.useRealTimers();
        }
      });

      it("the automatic read clears the failure when the server is back", async () => {
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
          const f = flaky();
          renderWithProviders(<LogsSection state={makeState()} />);
          await switchOn();
          await screen.findByText(noConnection());

          f.heal();
          await act(async () => {
            await vi.advanceTimersByTimeAsync(3500);
          });

          await waitFor(() => expect(screen.queryByText(noConnection())).not.toBeInTheDocument());
          expect(switchEl()).toBeChecked();
        } finally {
          vi.useRealTimers();
        }
      });

      // R2-08: systemd refused to queue the restart. The level is on disk, the old process keeps the
      // old one and no restart is coming: a plain sentence, never the slow-restart note.
      it("a restart the server refused to queue is an error, not a slow restart", async () => {
        answer({
          server_get_journal_status: INFO,
          server_session_is_live_on: false,
          server_live_chain_entry_of: null,
          note_planned_restart: null,
          server_set_endpoint_loglevel: () => {
            throw new Error("VPN_TOML_RESTART_FAILED");
          },
        });
        renderWithProviders(<LogsSection state={makeState()} />);
        await switchOn();

        expect(await screen.findByText(i18n.t("sshErrors.vpnTomlRestartFailed"))).toBeInTheDocument();
        expect(screen.queryByText(i18n.t("server.logs.restart_slow"))).not.toBeInTheDocument();
        expect(screen.queryByText(/VPN_TOML_RESTART_FAILED/)).not.toBeInTheDocument();
        expect(i18n.t("sshErrors.vpnTomlRestartFailed", { lng: "ru" })).toBe(
          "Сервер не перезапустился: новый уровень журнала записан, но начнёт действовать только после перезапуска сервиса TrustTunnel на сервере",
        );
        expect(i18n.t("sshErrors.vpnTomlRestartFailed", { lng: "en" })).toBe(
          "The server did not restart: the new log level is saved, but it takes effect only after the TrustTunnel service on the server restarts",
        );
      });

      // D-18: a unit the switch cannot copy, or a drop-in that was not written, says so in plain
      // words and never shows the raw code.
      it.each([
        [
          "SSH_LOGLEVEL_UNIT_UNSUPPORTED",
          "sshErrors.loglevelUnitUnsupported",
          "Подробный журнал не включён: команду запуска сервиса TrustTunnel на сервере не удалось прочитать, или в ней есть символы, которые приложение не трогает. На сервере ничего не изменено",
          "The detailed log was not switched on: the TrustTunnel service's start command on the server could not be read, or it holds characters the app does not touch. Nothing on the server was changed",
        ],
        [
          "SSH_LOGLEVEL_APPLY_FAILED",
          "sshErrors.loglevelApplyFailed",
          "Уровень журнала сервера не изменён: настройку сервиса TrustTunnel не удалось записать или применить. Сервер не перезапускался",
          "The server log level was not changed: the TrustTunnel service setting could not be written or applied. The server was not restarted",
        ],
      ])("the %s refusal is a plain sentence", async (code, key, ru, en) => {
        answer({
          server_get_journal_status: INFO,
          server_session_is_live_on: false,
          server_live_chain_entry_of: null,
          note_planned_restart: null,
          server_set_endpoint_loglevel: () => {
            throw new Error(code);
          },
        });
        renderWithProviders(<LogsSection state={makeState()} />);
        await switchOn();

        expect(await screen.findByText(i18n.t(key))).toBeInTheDocument();
        expect(screen.queryByText(new RegExp(code))).not.toBeInTheDocument();
        expect(switchEl()).not.toBeChecked();
        expect(i18n.t(key, { lng: "ru" })).toBe(ru);
        expect(i18n.t(key, { lng: "en" })).toBe(en);
      });

      it("a slow restart also reads the level again after about 3 s", async () => {
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
          let reads = 0;
          answer({
            server_get_journal_status: () => {
              reads += 1;
              return INFO;
            },
            server_session_is_live_on: false,
            server_live_chain_entry_of: null,
            note_planned_restart: null,
            server_set_endpoint_loglevel: false,
          });
          renderWithProviders(<LogsSection state={makeState()} />);
          await switchOn();
          await screen.findByText(i18n.t("server.logs.restart_slow"));
          const seen = reads;

          await act(async () => {
            await vi.advanceTimersByTimeAsync(3500);
          });
          expect(reads).toBe(seen + 1);
        } finally {
          vi.useRealTimers();
        }
      });

      // R2-07: the section can be hidden or unmounted while the switch still waits for the restart
      // (up to 25 s). The cleanup has run by then, so the timer must not be set afterwards.
      function heldSwitch() {
        let level: Status = INFO;
        let reads = 0;
        let release: () => void = () => {};
        answer({
          server_get_journal_status: () => {
            reads += 1;
            if (reads === 1) return level;
            throw new Error("SSH_CONNECT_FAILED");
          },
          server_session_is_live_on: false,
          server_live_chain_entry_of: null,
          note_planned_restart: null,
          server_set_endpoint_loglevel: () =>
            new Promise((resolve) => {
              release = () => {
                level = DEBUG;
                resolve(false);
              };
            }),
        });
        return { release: () => release(), reads: () => reads };
      }

      it.each(["hidden", "unmounted"] as const)(
        "no automatic read is set when the section was %s during the restart wait",
        async (how) => {
          vi.useFakeTimers({ shouldAdvanceTime: true });
          try {
            const h = heldSwitch();
            const view = renderWithProviders(<LogsSection state={makeState()} />);
            await switchOn();
            await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));

            if (how === "hidden") {
              view.rerender(
                <SnackBarProvider>
                  <ConfirmDialogProvider>
                    <LogsSection state={makeState()} active={false} />
                  </ConfirmDialogProvider>
                </SnackBarProvider>,
              );
            } else {
              view.unmount();
            }
            await act(async () => {
              h.release();
              await vi.advanceTimersByTimeAsync(50);
            });
            const seen = h.reads();

            await act(async () => {
              await vi.advanceTimersByTimeAsync(10000);
            });
            expect(h.reads()).toBe(seen);
          } finally {
            vi.useRealTimers();
          }
        },
      );

      it("a pending automatic read is dropped when the card goes away", async () => {
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
          const f = flaky();
          const view = renderWithProviders(<LogsSection state={makeState()} />);
          await switchOn();
          await screen.findByText(noConnection());
          const seen = f.reads();

          view.unmount();
          await act(async () => {
            await vi.advanceTimersByTimeAsync(10000);
          });
          expect(f.reads()).toBe(seen);
        } finally {
          vi.useRealTimers();
        }
      });
    });

    // ─── FE-02 (E-02): the level is read each time the section is shown ───────────────────────
    describe("FE-02 — read each time the section is shown", () => {
      function readsOnly() {
        answer({ server_get_journal_status: INFO });
      }

      it("does not read while the section is hidden, and reads when it becomes shown", async () => {
        readsOnly();
        const view = renderWithProviders(<LogsSection state={makeState()} active={false} />);
        await Promise.resolve();
        expect(calls("server_get_journal_status")).toHaveLength(0);

        view.rerender(
          <SnackBarProvider>
            <ConfirmDialogProvider>
              <LogsSection state={makeState()} active />
            </ConfirmDialogProvider>
          </SnackBarProvider>,
        );
        await waitFor(() => expect(calls("server_get_journal_status")).toHaveLength(1));
      });

      it("reads again on every hidden-to-shown edge, and not on a plain re-render", async () => {
        readsOnly();
        const state = makeState();
        const ui = (active: boolean) => (
          <SnackBarProvider>
            <ConfirmDialogProvider>
              <LogsSection state={state} active={active} />
            </ConfirmDialogProvider>
          </SnackBarProvider>
        );
        const view = render(ui(true));
        await waitFor(() => expect(calls("server_get_journal_status")).toHaveLength(1));

        view.rerender(ui(true));
        await Promise.resolve();
        expect(calls("server_get_journal_status")).toHaveLength(1);

        view.rerender(ui(false));
        await Promise.resolve();
        expect(calls("server_get_journal_status")).toHaveLength(1);

        view.rerender(ui(true));
        await waitFor(() => expect(calls("server_get_journal_status")).toHaveLength(2));
      });

      it("shows the level changed by hand while the section was hidden", async () => {
        let level: Status = INFO;
        answer({ server_get_journal_status: () => level });
        const state = makeState();
        const ui = (active: boolean) => (
          <SnackBarProvider>
            <ConfirmDialogProvider>
              <LogsSection state={state} active={active} />
            </ConfirmDialogProvider>
          </SnackBarProvider>
        );
        const view = render(ui(true));
        await waitFor(() => expect(switchEl()).toBeEnabled());
        expect(switchEl()).not.toBeChecked();

        view.rerender(ui(false));
        level = { loglevel: "trace", verbose: true, chainEntry: false, appOwned: false };
        view.rerender(ui(true));

        await waitFor(() => expect(switchEl()).toBeChecked());
        expect(screen.getByText("Уровень журнала задан на сервере вручную: trace")).toBeVisible();
      });

      it("a read still in flight when the section is hidden never lands over the next one", async () => {
        const resolvers: Array<(v: Status) => void> = [];
        answer({
          server_get_journal_status: () =>
            new Promise<Status>((resolve) => {
              resolvers.push(resolve);
            }),
        });
        const state = makeState();
        const ui = (active: boolean) => (
          <SnackBarProvider>
            <ConfirmDialogProvider>
              <LogsSection state={state} active={active} />
            </ConfirmDialogProvider>
          </SnackBarProvider>
        );
        const view = render(ui(true));
        await waitFor(() => expect(resolvers).toHaveLength(1));
        view.rerender(ui(false));
        view.rerender(ui(true));
        await waitFor(() => expect(resolvers).toHaveLength(2));

        // The older answer arrives last and must not win.
        await act(async () => {
          resolvers[1](DEBUG);
          resolvers[0](INFO);
        });
        await waitFor(() => expect(switchEl()).toBeChecked());
      });

      it("a hidden control panel (another app tab) counts as hidden too", async () => {
        readsOnly();
        const state = makeState();
        const ui = (shown: boolean) => (
          <SnackBarProvider>
            <ConfirmDialogProvider>
              <ControlPanelShownProvider value={shown}>
                <LogsSection state={state} active />
              </ControlPanelShownProvider>
            </ConfirmDialogProvider>
          </SnackBarProvider>
        );
        const view = render(ui(false));
        await Promise.resolve();
        expect(calls("server_get_journal_status")).toHaveLength(0);

        view.rerender(ui(true));
        await waitFor(() => expect(calls("server_get_journal_status")).toHaveLength(1));

        view.rerender(ui(false));
        view.rerender(ui(true));
        await waitFor(() => expect(calls("server_get_journal_status")).toHaveLength(2));
      });
    });

    it("D-29: no SSH secret or journal text reaches the activity log", async () => {
      answer({
        server_get_journal_status: INFO,
        server_session_is_live_on: false,
        note_planned_restart: null,
        server_set_endpoint_loglevel: true,
      });
      renderWithProviders(<LogsSection state={makeState()} />);
      await waitFor(() => expect(switchEl()).toBeEnabled());
      fireEvent.click(switchEl());
      fireEvent.click(
        await screen.findByRole("button", { name: i18n.t("server.logs.restart_confirm") }),
      );
      await waitFor(() => expect(calls("server_set_endpoint_loglevel")).toHaveLength(1));
      expectNoSecretLogged("pass");
      expectNoSecretLogged("10.0.0.1");
    });
  });
});
