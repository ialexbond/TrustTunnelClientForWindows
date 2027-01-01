import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, act, waitFor } from "@testing-library/react";
import i18n from "../shared/i18n";
import StatusPanel from "./StatusPanel";
import type { VpnStatus } from "../shared/types";
import { __resetAdguardWaitForTests, setAdguardWait } from "../shared/hooks/useAdguardWait";
import { __resetNetworkWaitForTests, setNetworkWait } from "../shared/hooks/useConnectWait";

// 02-09 (UAT Gap #3): the error-banner dismiss must call the backend clear_vpn_error
// command (so the clear broadcasts to ALL windows), not just flip local state. Mock the
// Tauri invoke so the test can assert the IPC call.
const invokeMock = vi.fn().mockResolvedValue(undefined);
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

// 40-14: the hold flag is mocked so the REAL `heldView` still decides when the held layout shows.
let mockHeld = false;
vi.mock("../shared/hooks/useVpnHeld", async (orig) => ({
  ...(await orig<typeof import("../shared/hooks/useVpnHeld")>()),
  useVpnHeld: () => ({ held: mockHeld }),
}));

describe("StatusPanel", () => {
  const defaultProps = {
    status: "disconnected" as VpnStatus,
    error: null,
    connectedSince: null,
    onConnect: vi.fn(),
    onDisconnect: vi.fn(),
  };

  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  it("renders disconnected state with connect button", () => {
    render(<StatusPanel {...defaultProps} />);
    expect(screen.getByText("Отключен")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Подключить/ })).toBeInTheDocument();
  });

  it("renders connected state with disconnect button", () => {
    render(
      <StatusPanel
        {...defaultProps}
        status="connected"
        connectedSince={new Date()}
      />
    );
    expect(screen.getByText("Подключен")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Отключить/ })).toBeInTheDocument();
  });

  it("says that a connect waits for AdGuard instead of the general words", () => {
    render(<StatusPanel {...defaultProps} status="connecting" />);
    act(() => setAdguardWait(true));
    expect(screen.getByText("Ждём AdGuard")).toBeVisible();
    expect(screen.queryByText("Подготавливаем подключение и списки сайтов…")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Отмена/ })).toBeEnabled();
    act(() => setAdguardWait(false));
    expect(screen.getByText("Подготавливаем подключение и списки сайтов…")).toBeVisible();
    __resetAdguardWaitForTests();
  });

  it("says that a connect waits for the network, and only while it connects", () => {
    const { rerender } = render(<StatusPanel {...defaultProps} status="connecting" />);
    act(() => setNetworkWait(true));
    expect(screen.getByText("Ждём сеть")).toBeVisible();
    expect(screen.getByRole("button", { name: /Отмена/ })).toBeEnabled();
    rerender(<StatusPanel {...defaultProps} status="disconnected" />);
    expect(screen.queryByText("Ждём сеть")).not.toBeInTheDocument();
    __resetNetworkWaitForTests();
  });

  it("renders connecting state with cancel button", () => {
    render(<StatusPanel {...defaultProps} status="connecting" />);
    // Status label appears in badge only; button shows "Cancel"
    expect(screen.getByText("Подключение")).toBeInTheDocument();
    expect(screen.getByText("Подготавливаем подключение и списки сайтов…")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    const btn = screen.getByRole("button", { name: /Отмена/ });
    expect(btn).toBeEnabled();
  });

  it("renders disconnecting state with disabled button", () => {
    render(<StatusPanel {...defaultProps} status="disconnecting" />);
    const texts = screen.getAllByText("Отключение");
    expect(texts.length).toBe(2);
    const btn = screen.getByRole("button", { name: /Отключение/ });
    expect(btn).toBeDisabled();
  });

  it("renders the «Отключение» badge in the GRAY variant, not yellow (WR-04 / SPEC §1)", () => {
    // WR-04: `disconnecting` is teardown-in-flight → ⚪ gray per SPEC §1 (matching the
    // tray `off` bucket), NOT the yellow «connecting» (actively-trying) variant. The
    // StatusBadge dot carries a variant-specific class: the gray `disconnected` variant
    // uses --color-text-muted; the yellow `connecting` variant uses
    // --color-status-connecting. Assert the dot is the gray one — a regression mapping
    // disconnecting back to "connecting" would flip the class and fail here.
    render(<StatusPanel {...defaultProps} status="disconnecting" />);
    const dot = screen.getByTestId("status-dot");
    expect(dot.className).toContain("var(--color-text-muted)");
    expect(dot.className).not.toContain("var(--color-status-connecting)");
  });

  it("renders recovering state with an ENABLED «Отмена» button (SPEC §4)", () => {
    // 02-20 SPEC §4: «Восстановление» is an actively-trying state — the user can abort
    // the wait, so the toggle is «Отмена» (enabled), not a disabled spinner.
    render(<StatusPanel {...defaultProps} status="recovering" />);
    // The badge shows «Восстановление» …
    expect(screen.getByText("Восстановление")).toBeInTheDocument();
    // … and the descriptive sub-text explains the local-net wait.
    expect(
      screen.getByText("Соединение с интернетом потеряно. Восстановление, подождите…"),
    ).toBeInTheDocument();
    const btn = screen.getByRole("button", { name: /Отмена/ });
    expect(btn).toBeEnabled();
  });

  it("renders a LIVE «Отмена» while a BACKEND auto-reconnect runs (owner UAT 2026-08-26)", () => {
    // `reconnecting` used to be treated as AMBIGUOUS — it is set BOTH by the backend auto-retry
    // supervisor (reconnectResolve null → the cancel is safe) AND by a FE save-and-reconnect whose
    // teardown ARMS the shared latch (the cancel would be INERT, and resolving that latch early is
    // the BUG-A double-spawn storm). Hiding it in both cases meant an automatic reconnect could only
    // be stopped from the tray menu, which the owner hit ten attempts deep.
    //
    // The two cases ARE separable: a FE save-and-reconnect raises `connectPending` for exactly its
    // own span, a backend auto-retry raises nothing. Without `connectPending` this is the backend's
    // reconnect and the cancel lands.
    render(<StatusPanel {...defaultProps} status="reconnecting" />);
    expect(screen.getByTestId("status-dot")).toBeInTheDocument();
    const cancel = screen.getByRole("button", { name: /Отмена/ });
    expect(cancel).toBeEnabled();
    fireEvent.click(cancel);
    expect(defaultProps.onDisconnect).toHaveBeenCalled();
  });

  it("keeps the INERT spinner for a FE save-and-reconnect (reconnecting + connectPending)", () => {
    // The other half of the same rule, and the reason the discriminator is `connectPending` rather
    // than «show it whenever the status is reconnecting»: here the App's shared latch is armed, so a
    // live button would be a dead no-op — the exact thing BUG-A2 forbids.
    render(<StatusPanel {...defaultProps} status="reconnecting" connectPending />);
    expect(screen.queryByRole("button", { name: /Отмена/ })).not.toBeInTheDocument();
    const btn = screen.getByRole("button", { name: /Переподключение/ });
    expect(btn).toBeDisabled();
  });

  it("shows ONLY the «Попытка N/3» counter (no «Связь с сервером потеряна» sub-text) during a server-lost reconnect", () => {
    // 02-20: a server-lost auto-retry carries the per-attempt counter on the payload.
    // WR-01: the «Связь с сервером потеряна» sentence now lives SOLELY in the error
    // BANNER (useVpnEvents sets errors.server_connection_lost on a `tunnel-lost` drop),
    // so StatusPanel must NOT also render it as a sub-text — otherwise the same line
    // appears twice. StatusPanel renders ONLY the «Попытка N из M» progress line here.
    render(
      <StatusPanel
        {...defaultProps}
        status="reconnecting"
        reconnectProgress={{ attempt: 2, max: 3 }}
      />
    );
    expect(screen.queryByText("Связь с сервером потеряна")).not.toBeInTheDocument();
    expect(screen.getByText("Попытка 2 из 3")).toBeInTheDocument();
  });

  it("names the SERVER, not the attempt, while a failover walk is running", () => {
    // Owner UAT 2026-08-26. On a walk every candidate gets exactly one attempt, so the retry
    // wording rendered «Попытка 1 из 1» on server after server — a counter that never moved,
    // describing a process the person could not see. With `failover` the same two numbers are the
    // QUEUE position, and the line answers the question actually being asked: how far along is
    // this, and how much is left.
    render(
      <StatusPanel
        {...defaultProps}
        status="reconnecting"
        reconnectProgress={{ attempt: 2, max: 4, failover: true }}
      />
    );
    expect(screen.getByText("Пробую сервер 2 из 4")).toBeInTheDocument();
    // …and the retry wording must NOT also appear — the two readings are mutually exclusive.
    expect(screen.queryByText(/Попытка/)).not.toBeInTheDocument();
  });

  it("does NOT show any sub-text for a manual reconnect (no counter)", () => {
    // A manual save+reconnect is also `reconnecting` but carries no attempt counter —
    // nothing was lost, so neither the «Связь…» line (WR-01: banner-only) nor the
    // «Попытка» counter must appear.
    render(<StatusPanel {...defaultProps} status="reconnecting" />);
    expect(screen.queryByText("Связь с сервером потеряна")).not.toBeInTheDocument();
    expect(screen.queryByText(/Попытка/)).not.toBeInTheDocument();
  });

  it("clicking «Отмена» during recovering calls onDisconnect (cancel/stop)", () => {
    // BUG-A2: `recovering` is a reconnectResolve-null state, so it keeps the LIVE, working «Отмена».
    // (`reconnecting` keeps it too now, unless a FE save-and-reconnect is what raised it — above.)
    render(<StatusPanel {...defaultProps} status="recovering" />);
    fireEvent.click(screen.getByRole("button", { name: /Отмена/ }));
    expect(defaultProps.onDisconnect).toHaveBeenCalledOnce();
  });

  // BUG-A2 (17-uat): the live «Отмена» SHOWS during a plain connect EVEN WHILE connectPending is
  // true. handleConnectActive raises pendingConnectPath (→ connectPending) for the WHOLE connecting
  // span, and handleUserCancel is SAFE during connecting/recovering (reconnectResolve null), so
  // hiding it there is the exact "нет кнопки отмены при обычном подключении" bug. This is the
  // dead-window the old F6 tests missed (they only tested connectPending=false).
  for (const status of ["connecting", "recovering"] as VpnStatus[]) {
    it(`BUG-A2: shows a LIVE, working «Отмена» when connectPending + status = ${status} (plain connect)`, () => {
      render(<StatusPanel {...defaultProps} status={status} connectPending />);
      const cancel = screen.getByRole("button", { name: /Отмена/ });
      expect(cancel).toBeEnabled();
      fireEvent.click(cancel);
      expect(defaultProps.onDisconnect).toHaveBeenCalledOnce();
    });
  }

  it("BUG-A2: shows a LIVE, working «Отмена» for an ordinary connecting (connectPending absent)", () => {
    render(<StatusPanel {...defaultProps} status="connecting" />);
    const btn = screen.getByRole("button", { name: /Отмена/ });
    expect(btn).toBeEnabled();
    fireEvent.click(btn);
    expect(defaultProps.onDisconnect).toHaveBeenCalledOnce();
  });

  // BUG-A2: during a seamless switch's `connecting` leg isSwitching is held, and handleUserCancel is
  // INERT then (isSwitching gate) — so the live «Отмена» must be HIDDEN (inert spinner), never a dead
  // button. This is the StatusPanel dead-window guard the coordinator flagged.
  it("BUG-A2: HIDES the live «Отмена» during a switch's connecting leg (switching=true → inert spinner)", () => {
    render(<StatusPanel {...defaultProps} status="connecting" switching />);
    expect(screen.queryByRole("button", { name: /Отмена/ })).not.toBeInTheDocument();
    // The only action button is the disabled spinner.
    const buttons = screen.getAllByRole("button");
    expect(buttons).toHaveLength(1);
    expect(buttons[0]).toBeDisabled();
  });

  // F3: a seamless switch transiently passes through `disconnected` (the ~1.5s post-teardown
  // probe window) and `connected` (A live during teardown / A reconnected on revert). Without the
  // `!switching` gates, the connect/disconnect button AND the `switching` inert spinner both rendered
  // → TWO buttons. Assert EXACTLY ONE action button (the inert spinner) for every switch-transient status.
  for (const status of ["connected", "disconnected", "error", "connecting"] as VpnStatus[]) {
    it(`F3: renders exactly ONE (inert) action button while switching + status = ${status} (no duplicate)`, () => {
      render(<StatusPanel {...defaultProps} status={status} switching connectedSince={new Date()} />);
      const buttons = screen.getAllByRole("button");
      // Exactly one action button, and it is the disabled inert spinner (no live cancel, no connect,
      // no disconnect — the switch owns the control face).
      expect(buttons).toHaveLength(1);
      expect(buttons[0]).toBeDisabled();
      expect(screen.queryByRole("button", { name: /Отмена/ })).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: /Подключить/ })).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: /Отключить/ })).not.toBeInTheDocument();
    });
  }

  it("renders error state with error message", () => {
    render(
      <StatusPanel {...defaultProps} status="error" error="Test error message" />
    );
    expect(screen.getByText("Ошибка")).toBeInTheDocument();
    expect(screen.getByText("Test error message")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Подключить/ })).toBeInTheDocument();
  });

  it("calls onConnect when connect button clicked", () => {
    render(<StatusPanel {...defaultProps} />);
    fireEvent.click(screen.getByRole("button", { name: /Подключить/ }));
    expect(defaultProps.onConnect).toHaveBeenCalledOnce();
  });

  it("calls onDisconnect when disconnect button clicked", () => {
    render(
      <StatusPanel
        {...defaultProps}
        status="connected"
        connectedSince={new Date()}
      />
    );
    fireEvent.click(screen.getByRole("button", { name: /Отключить/ }));
    expect(defaultProps.onDisconnect).toHaveBeenCalledOnce();
  });

  it("shows uptime counter when connected", () => {
    render(
      <StatusPanel
        {...defaultProps}
        status="connected"
        connectedSince={new Date(Date.now() - 3661000)} // 1h 1m 1s ago
      />
    );
    expect(screen.getByText(/01:01:0/)).toBeInTheDocument();
  });

  it("does not show uptime when disconnected", () => {
    render(<StatusPanel {...defaultProps} />);
    expect(screen.queryByText(/\d{2}:\d{2}:\d{2}/)).not.toBeInTheDocument();
  });

  it("invokes clear_vpn_error (not just local state) when the error banner is dismissed", () => {
    // 02-09 (UAT Gap #3): dismissing the error must clear it in EVERY window via the
    // backend command, so a stale window can't keep showing it and the snapshot can't
    // re-surface it. Assert the dismiss button fires the clear_vpn_error IPC call — a
    // local-only setErrorDismissed(true) path would NOT call this and the test fails.
    render(
      <StatusPanel {...defaultProps} status="error" error="Test error message" />
    );
    fireEvent.click(screen.getByRole("button", { name: "Закрыть" }));
    expect(invokeMock).toHaveBeenCalledWith("clear_vpn_error");
    // The banner is optimistically hidden locally too.
    expect(screen.queryByText("Test error message")).not.toBeInTheDocument();
  });

  it("offers a LOCAL dismiss (X) while status is 'recovering' — hides the banner WITHOUT calling clear_vpn_error (F2)", () => {
    // F2: the recovering/reconnecting banner carries a system message that
    // clear_vpn_error would no-op on (its is_error guard fails while the live status is
    // not Error). The old code therefore showed NO X at all — but the user reported
    // wanting to close it ("крестик не закрывает"). We now offer a LOCAL-only dismiss:
    // the X is present, and clicking it hides the banner locally WITHOUT an IPC call.
    render(
      <StatusPanel
        {...defaultProps}
        status="recovering"
        error="Переподключение после потери сети"
      />
    );
    // The banner (message) is shown with a dismiss X.
    expect(
      screen.getByText("Переподключение после потери сети")
    ).toBeInTheDocument();
    const dismissBtn = screen.getByRole("button", { name: "Закрыть" });
    expect(dismissBtn).toBeInTheDocument();

    // Clicking it hides the banner locally...
    fireEvent.click(dismissBtn);
    expect(
      screen.queryByText("Переподключение после потери сети")
    ).not.toBeInTheDocument();
    // ...but does NOT call the backend clear (a no-op in this state — local hide only).
    expect(invokeMock).not.toHaveBeenCalledWith("clear_vpn_error");
  });

  it("offers the dismiss (X) when status is 'error' (WR-03 positive control)", () => {
    // Positive control proving the previous test fails for the right reason: in the
    // genuine 'error' state the dismiss X IS rendered.
    render(
      <StatusPanel {...defaultProps} status="error" error="Test error message" />
    );
    expect(
      screen.getByRole("button", { name: "Закрыть" })
    ).toBeInTheDocument();
  });

  // Phase 36 (D-15, E-10): the exhausted-walk notice replaces the plain banner, in the error
  // state only, and only when the backend still holds an exhausted report.
  describe("failover exhausted notice", () => {
    const EXHAUSTED = {
      exhausted: true,
      origin_id: "a",
      steps: [
        { config_id: "a", http2: false, reason: "no-answer" },
        { config_id: "b", http2: false, reason: "auth-failed" },
      ],
    };
    const NOTICE_TITLE = "Не удалось подключиться ни к одному из 2 серверов";
    const reportCalls = () =>
      invokeMock.mock.calls.filter(([cmd]) => cmd === "get_failover_walk_report");

    const answerReport = (report: unknown) => {
      invokeMock.mockImplementation((cmd: string) =>
        Promise.resolve(cmd === "get_failover_walk_report" ? report : undefined),
      );
    };

    afterEach(() => {
      invokeMock.mockReset();
      invokeMock.mockResolvedValue(undefined);
    });

    it("shows the notice with «Повторить» instead of the plain banner text after an exhausted walk", async () => {
      answerReport(EXHAUSTED);
      render(
        <StatusPanel {...defaultProps} status="error" error="Ни один сервер не ответил." configs={[]} />,
      );
      expect(await screen.findByText(NOTICE_TITLE)).toBeVisible();
      expect(screen.getByRole("button", { name: "Повторить" })).toBeVisible();
      expect(screen.queryByText("Ни один сервер не ответил.")).not.toBeInTheDocument();
    });

    it("keeps the plain error banner when there is no report", async () => {
      answerReport(null);
      render(<StatusPanel {...defaultProps} status="error" error="Test error message" />);
      await waitFor(() => expect(reportCalls()).toHaveLength(1));
      expect(screen.getByText("Test error message")).toBeVisible();
      expect(screen.queryByRole("button", { name: "Повторить" })).not.toBeInTheDocument();
    });

    it("keeps the plain error banner when the report is not exhausted or cannot be read", async () => {
      answerReport({ ...EXHAUSTED, exhausted: false });
      const { unmount } = render(
        <StatusPanel {...defaultProps} status="error" error="Test error message" />,
      );
      await waitFor(() => expect(reportCalls()).toHaveLength(1));
      expect(screen.getByText("Test error message")).toBeVisible();
      expect(screen.queryByRole("button", { name: "Повторить" })).not.toBeInTheDocument();
      unmount();

      invokeMock.mockReset();
      invokeMock.mockImplementation((cmd: string) =>
        cmd === "get_failover_walk_report" ? Promise.reject("boom") : Promise.resolve(undefined),
      );
      render(<StatusPanel {...defaultProps} status="error" error="Test error message" />);
      await waitFor(() => expect(reportCalls()).toHaveLength(1));
      expect(screen.getByText("Test error message")).toBeVisible();
    });

    it.each(["connecting", "connected", "reconnecting", "recovering", "disconnecting"] as VpnStatus[])(
      "never shows the notice or «Повторить» while the status is %s (E-10)",
      async (status) => {
        answerReport(EXHAUSTED);
        render(<StatusPanel {...defaultProps} status={status} connectedSince={new Date()} />);
        await act(async () => {});
        expect(screen.queryByText(NOTICE_TITLE)).not.toBeInTheDocument();
        expect(screen.queryByRole("button", { name: "Повторить" })).not.toBeInTheDocument();
      },
    );

    it("never shows the notice while a switch is in flight, even in the error status (E-10)", async () => {
      answerReport(EXHAUSTED);
      render(<StatusPanel {...defaultProps} status="error" error="x" switching />);
      await act(async () => {});
      expect(screen.queryByRole("button", { name: "Повторить" })).not.toBeInTheDocument();
    });

    it("removes the notice when the status leaves error", async () => {
      answerReport(EXHAUSTED);
      const { rerender } = render(<StatusPanel {...defaultProps} status="error" error="x" />);
      expect(await screen.findByText(NOTICE_TITLE)).toBeVisible();
      rerender(<StatusPanel {...defaultProps} status="disconnected" error={null} />);
      expect(screen.queryByText(NOTICE_TITLE)).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "Повторить" })).not.toBeInTheDocument();
    });

    it("reads the report once per entry into the error state, not on every render", async () => {
      answerReport(EXHAUSTED);
      const { rerender } = render(<StatusPanel {...defaultProps} status="error" error="x" />);
      await screen.findByText(NOTICE_TITLE);
      rerender(<StatusPanel {...defaultProps} status="error" error="x" connectPending />);
      rerender(<StatusPanel {...defaultProps} status="error" error="y" />);
      expect(reportCalls()).toHaveLength(1);

      rerender(<StatusPanel {...defaultProps} status="disconnected" error={null} />);
      rerender(<StatusPanel {...defaultProps} status="error" error="x" />);
      await screen.findByText(NOTICE_TITLE);
      expect(reportCalls()).toHaveLength(2);
    });

    it("dismisses the notice through clear_vpn_error like the plain banner", async () => {
      answerReport(EXHAUSTED);
      render(<StatusPanel {...defaultProps} status="error" error="x" />);
      await screen.findByText(NOTICE_TITLE);
      fireEvent.click(screen.getByRole("button", { name: "Закрыть" }));
      expect(invokeMock).toHaveBeenCalledWith("clear_vpn_error");
      expect(screen.queryByText(NOTICE_TITLE)).not.toBeInTheDocument();
    });
  });

  describe("«Включить HTTP/3 и подключиться»", () => {
    const PATH = "C:\\data\\home.toml";
    const failed = { ...defaultProps, status: "error" as VpnStatus, error: "x", activeConfigPath: PATH, offersHttp3: true };
    const enable = () => screen.queryByRole("button", { name: "Включить HTTP/3 и подключиться" });

    it("stands in the error banner and names the active profile", () => {
      const onTryHttp3 = vi.fn();
      render(<StatusPanel {...failed} onTryHttp3={onTryHttp3} />);
      expect(screen.getByRole("alert")).toContainElement(enable());
      fireEvent.click(enable()!);
      expect(onTryHttp3).toHaveBeenCalledWith(PATH);
    });

    it("is locked while a connect is on its way", () => {
      render(<StatusPanel {...failed} onTryHttp3={vi.fn()} connectPending />);
      expect(enable()).toBeDisabled();
    });

    it.each([
      ["another error", { offersHttp3: false }],
      ["no active profile", { activeConfigPath: null }],
      ["a session that is being restored", { status: "recovering" as VpnStatus }],
      ["a switch in flight", { switching: true }],
    ])("is not offered for %s", (_label, props) => {
      render(<StatusPanel {...failed} onTryHttp3={vi.fn()} {...props} />);
      expect(enable()).toBeNull();
    });
  });

  // D-06: a connect that found no stored password offers one button that leads to the editor's
  // password field. The question goes to the backend command `endpoint_password_problem`.
  describe("«Ввести пароль» (D-06)", () => {
    const PATH = "C:\\data\\home.toml";
    const PW_ERROR = "Пароль для этого подключения не найден на этом компьютере";
    const missingCalls = () =>
      invokeMock.mock.calls.filter(([cmd]) => cmd === "endpoint_password_problem");
    const answerMissing = (answer: "true" | "false" | "reject") => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "endpoint_password_problem") {
          return answer === "reject"
            ? Promise.reject("boom")
            : Promise.resolve(answer === "true" ? "profile-password-missing" : null);
        }
        return Promise.resolve(undefined);
      });
    };

    afterEach(() => {
      invokeMock.mockReset();
      invokeMock.mockResolvedValue(undefined);
    });

    it("shows the button under the error banner and calls onEnterPassword with the active path", async () => {
      answerMissing("true");
      const onEnterPassword = vi.fn();
      render(
        <StatusPanel
          {...defaultProps}
          status="error"
          error={PW_ERROR}
          activeConfigPath={PATH}
          onEnterPassword={onEnterPassword}
        />,
      );
      const button = await screen.findByRole("button", { name: "Ввести пароль" });
      expect(button).toBeVisible();
      expect(invokeMock).toHaveBeenCalledWith("endpoint_password_problem", { configPath: PATH });
      fireEvent.click(button);
      expect(onEnterPassword).toHaveBeenCalledWith(PATH);
    });

    // SEC-BIND-01: the way out is the same button; the editor says what to do about the change.
    it("offers the button also when the server was changed outside the app", async () => {
      invokeMock.mockImplementation((cmd: string) =>
        Promise.resolve(cmd === "endpoint_password_problem" ? "profile-endpoint-changed" : undefined),
      );
      render(
        <StatusPanel
          {...defaultProps}
          status="error"
          error={i18n.t("errors.profile_endpoint_changed")}
          activeConfigPath={PATH}
          onEnterPassword={vi.fn()}
        />,
      );
      expect(await screen.findByRole("button", { name: "Ввести пароль" })).toBeVisible();
      expect(screen.getByText(i18n.t("errors.profile_endpoint_changed"))).toBeVisible();
    });

    it("names the button in English", async () => {
      await i18n.changeLanguage("en");
      answerMissing("true");
      render(
        <StatusPanel
          {...defaultProps}
          status="error"
          error="x"
          activeConfigPath={PATH}
          onEnterPassword={vi.fn()}
        />,
      );
      expect(await screen.findByRole("button", { name: "Enter password" })).toBeVisible();
    });

    it.each(["false", "reject"] as const)("shows no button when the read answers %s", async (answer) => {
      answerMissing(answer);
      render(
        <StatusPanel
          {...defaultProps}
          status="error"
          error={PW_ERROR}
          activeConfigPath={PATH}
          onEnterPassword={vi.fn()}
        />,
      );
      await waitFor(() => expect(missingCalls()).toHaveLength(1));
      await act(async () => {});
      expect(screen.queryByRole("button", { name: "Ввести пароль" })).not.toBeInTheDocument();
    });

    it("shows no button and makes no read while connecting", async () => {
      answerMissing("true");
      render(
        <StatusPanel
          {...defaultProps}
          status="connecting"
          activeConfigPath={PATH}
          onEnterPassword={vi.fn()}
        />,
      );
      await act(async () => {});
      expect(missingCalls()).toHaveLength(0);
      expect(screen.queryByRole("button", { name: "Ввести пароль" })).not.toBeInTheDocument();
    });

    // 38-10 review: a failover walk is still trying servers, so it offers no way out yet.
    it.each([
      ["a failover walk is reconnecting", { status: "reconnecting", reconnectProgress: { attempt: 2, max: 4, failover: true } }],
      ["a switch is in flight on an error", { status: "error", error: PW_ERROR, switching: true }],
    ] as const)("shows no button and makes no read while %s", async (_label, state) => {
      answerMissing("true");
      render(<StatusPanel {...defaultProps} {...state} activeConfigPath={PATH} onEnterPassword={vi.fn()} />);
      await act(async () => {});
      expect(missingCalls()).toHaveLength(0);
      expect(screen.queryByRole("button", { name: "Ввести пароль" })).not.toBeInTheDocument();
    });

    it("makes no read without the handler or the path (other surfaces)", async () => {
      answerMissing("true");
      render(<StatusPanel {...defaultProps} status="error" error="x" />);
      await act(async () => {});
      expect(missingCalls()).toHaveLength(0);
      expect(screen.queryByRole("button", { name: "Ввести пароль" })).not.toBeInTheDocument();
    });

    it("reads once per entry into the error state, not on every render", async () => {
      answerMissing("true");
      const props = { ...defaultProps, activeConfigPath: PATH, onEnterPassword: vi.fn() };
      const { rerender } = render(<StatusPanel {...props} status="error" error="x" />);
      await screen.findByRole("button", { name: "Ввести пароль" });
      rerender(<StatusPanel {...props} status="error" error="x" connectPending />);
      rerender(<StatusPanel {...props} status="error" error="y" />);
      expect(missingCalls()).toHaveLength(1);

      rerender(<StatusPanel {...props} status="disconnected" error={null} />);
      expect(screen.queryByRole("button", { name: "Ввести пароль" })).not.toBeInTheDocument();
      rerender(<StatusPanel {...props} status="error" error="x" />);
      await screen.findByRole("button", { name: "Ввести пароль" });
      expect(missingCalls()).toHaveLength(2);
    });

    // 38-10 review: a save of the active profile bumps the key; the strip asks again and the button
    // leaves without a new connect. Until the new answer it keeps the old one, so nothing blinks.
    it("asks again when passwordCheckKey changes and drops the button once the password is found", async () => {
      let answerAgain: (problem: string | null) => void = () => {};
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd !== "endpoint_password_problem") return Promise.resolve(undefined);
        if (missingCalls().length === 1) return Promise.resolve("profile-password-missing");
        return new Promise<string | null>((resolve) => {
          answerAgain = resolve;
        });
      });
      const props = { ...defaultProps, status: "error" as const, error: PW_ERROR, activeConfigPath: PATH, onEnterPassword: vi.fn() };
      const { rerender } = render(<StatusPanel {...props} passwordCheckKey={0} />);
      await screen.findByRole("button", { name: "Ввести пароль" });

      rerender(<StatusPanel {...props} passwordCheckKey={1} />);
      await waitFor(() => expect(missingCalls()).toHaveLength(2));
      expect(screen.getByRole("button", { name: "Ввести пароль" })).toBeVisible();

      await act(async () => answerAgain(null));
      expect(screen.queryByRole("button", { name: "Ввести пароль" })).not.toBeInTheDocument();
    });

    it("hides the button after the banner is dismissed", async () => {
      answerMissing("true");
      render(
        <StatusPanel
          {...defaultProps}
          status="error"
          error={PW_ERROR}
          activeConfigPath={PATH}
          onEnterPassword={vi.fn()}
        />,
      );
      await screen.findByRole("button", { name: "Ввести пароль" });
      fireEvent.click(screen.getByRole("button", { name: "Закрыть" }));
      expect(screen.queryByRole("button", { name: "Ввести пароль" })).not.toBeInTheDocument();
    });
  });
});

// 40-14 (S1, S2, D-12..D-14): the status panel matches the lead card while the Kill Switch holds the
// internet closed: «Нет связи» / «Интернет закрыт», one danger «Отключить», one banner (the Wi-Fi hint).
describe("StatusPanel — held layout (40-14)", () => {
  const heldProps = {
    status: "reconnecting" as VpnStatus,
    error: null,
    connectedSince: null,
    onConnect: vi.fn(),
    onDisconnect: vi.fn(),
  };
  const HINT = "Сервер не отвечает. Чтобы открыть интернет без VPN, нажмите «Отключить»";

  beforeEach(() => {
    vi.clearAllMocks();
    mockHeld = false;
    void i18n.changeLanguage("ru");
  });

  it("shows the held badge, the line, the danger «Отключить» (no «Отмена») and the Wi-Fi hint", () => {
    mockHeld = true;
    render(<StatusPanel {...heldProps} reconnectProgress={{ attempt: 2, max: 5 }} />);
    expect(screen.getByText("Нет связи")).toBeVisible();
    expect(screen.getByText("Интернет закрыт")).toBeVisible();
    expect(screen.queryByText(/Попытка/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Отмена" })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Отключить" })).toBeEnabled();
    expect(screen.getByText(HINT)).toBeVisible();
  });

  it("shows the hint as the only banner: the server-lost error is not rendered while held", () => {
    mockHeld = true;
    render(<StatusPanel {...heldProps} error="Связь с сервером потеряна" />);
    expect(screen.getByText(HINT)).toBeVisible();
    expect(screen.queryByText("Связь с сервером потеряна")).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("calls onDisconnect once with no dialog, then shows loading and ignores a second press", () => {
    mockHeld = true;
    const onDisconnect = vi.fn();
    render(<StatusPanel {...heldProps} onDisconnect={onDisconnect} />);
    fireEvent.click(screen.getByRole("button", { name: "Отключить" }));
    expect(onDisconnect).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    const pressed = screen.getByRole("button", { name: "Отключить" });
    expect(pressed).toBeDisabled();
    fireEvent.click(pressed);
    expect(onDisconnect).toHaveBeenCalledTimes(1);
  });

  it("swaps the icon for the spinner when pressed: one svg, busy, fixed width (40-21)", () => {
    mockHeld = true;
    render(<StatusPanel {...heldProps} />);
    const idle = screen.getByRole("button", { name: "Отключить" });
    expect(idle.className).toContain("min-w-[9rem]");
    fireEvent.click(idle);
    const pressed = screen.getByRole("button", { name: "Отключить" });
    expect(pressed).toHaveAttribute("aria-busy", "true");
    expect(pressed.querySelectorAll("svg")).toHaveLength(1);
  });

  it("works while recovering too", () => {
    mockHeld = true;
    render(<StatusPanel {...heldProps} status="recovering" />);
    expect(screen.getByText("Нет связи")).toBeVisible();
    expect(screen.getByText(HINT)).toBeVisible();
  });

  it("shows today's connected panel when the flag is stale on a connected status", () => {
    mockHeld = true;
    render(<StatusPanel {...heldProps} status="connected" connectedSince={new Date()} />);
    expect(screen.getByText("Подключен")).toBeVisible();
    expect(screen.queryByText("Нет связи")).not.toBeInTheDocument();
    expect(screen.queryByText(HINT)).not.toBeInTheDocument();
  });

  it("shows the error banner again after the hold, and the attempt line returns", () => {
    mockHeld = true;
    const props = { ...heldProps, error: "Связь с сервером потеряна", reconnectProgress: { attempt: 2, max: 5 } };
    const { rerender } = render(<StatusPanel {...props} />);
    expect(screen.queryByText("Связь с сервером потеряна")).not.toBeInTheDocument();
    mockHeld = false;
    rerender(<StatusPanel {...props} />);
    expect(screen.getByText("Связь с сервером потеряна")).toBeVisible();
    expect(screen.getByRole("button", { name: "Отмена" })).toBeVisible();
    expect(screen.queryByText(HINT)).not.toBeInTheDocument();
  });

  it("resets the pressed state when the hold ends", () => {
    mockHeld = true;
    const { rerender } = render(<StatusPanel {...heldProps} />);
    fireEvent.click(screen.getByRole("button", { name: "Отключить" }));
    mockHeld = false;
    rerender(<StatusPanel {...heldProps} />);
    mockHeld = true;
    rerender(<StatusPanel {...heldProps} />);
    expect(screen.getByRole("button", { name: "Отключить" })).toBeEnabled();
  });
});
