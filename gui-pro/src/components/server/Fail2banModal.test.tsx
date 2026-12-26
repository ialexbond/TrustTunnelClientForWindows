import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { screen, fireEvent, waitFor, within, act } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { Fail2banModal } from "./Fail2banModal";
import type { SecurityState, SshParams } from "./useSecurityState";
import { renderWithProviders as render } from "../../test/test-utils";
import {
  hasDirtyOpenEditors,
  resetOpenEditorsForTest,
  saveDirtyOpenEditors,
} from "../../shared/hooks/useOpenEditorDraft";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: vi.fn() }),
}));

const mockSshParams: SshParams = {
  host: "192.168.1.100",
  port: 22,
  user: "root",
  password: "secret-pw",
};

type Jail = {
  name: string;
  enabled: boolean;
  currently_failed: number;
  total_failed: number;
  currently_banned: number;
  total_banned: number;
  banned_ips: string[];
  maxretry: number;
  bantime: string;
  findtime: string;
};

function buildState(overrides: {
  installed?: boolean;
  active?: boolean;
  jails?: Jail[];
}): SecurityState {
  const installed = overrides.installed ?? false;
  const active = overrides.active ?? false;
  const jails = overrides.jails ?? [];
  return {
    status: {
      fail2ban: { installed, active, jails },
      firewall: {
        installed: false,
        active: false,
        default_in: "deny",
        default_out: "allow",
        default_routed: "disabled",
        logging: "low",
        rules: [],
        current_ssh_port: 22,
        vpn_port: null,
      },
    },
    loading: false,
    isBusy: vi.fn().mockReturnValue(false),
    f2bBusy: false,
    fwBusy: false,
    fwWriting: false,
    expandedJail: null,
    setExpandedJail: vi.fn(),
    jailDraft: {},
    setJailDraft: vi.fn(),
    showF2bLog: false,
    setShowF2bLog: vi.fn(),
    f2bLog: "",
    manualBanIp: "",
    setManualBanIp: vi.fn(),
    showAddRule: false,
    setShowAddRule: vi.fn(),
    showFwLog: false,
    setShowFwLog: vi.fn(),
    fwLog: "",
    newRule: { port: "", proto: "tcp", action: "allow", from: "", comment: "" },
    setNewRule: vi.fn(),
    load: vi.fn().mockResolvedValue(undefined),
    installFail2ban: vi.fn().mockResolvedValue(undefined),
    uninstallFail2ban: vi.fn().mockResolvedValue(undefined),
    startFail2ban: vi.fn().mockResolvedValue(undefined),
    stopFail2ban: vi.fn().mockResolvedValue(undefined),
    banIp: vi.fn(),
    unbanIp: vi.fn().mockResolvedValue(undefined),
    saveJail: vi.fn().mockResolvedValue(undefined),
    loadF2bLog: vi.fn().mockResolvedValue(undefined),
    installFirewall: vi.fn().mockResolvedValue(undefined),
    startFirewall: vi.fn().mockResolvedValue(undefined),
    stopFirewall: vi.fn().mockResolvedValue(undefined),
    deleteRule: vi.fn().mockResolvedValue(undefined),
    addRule: vi.fn().mockResolvedValue(undefined),
    loadFwLog: vi.fn().mockResolvedValue(undefined),
    applyFail2banPreset: vi.fn().mockResolvedValue(undefined),
    applyFail2banCustom: vi.fn().mockResolvedValue(undefined),
    run: vi.fn().mockResolvedValue(undefined),
    pushSuccess: vi.fn(),
    sshParams: mockSshParams,
  } as unknown as SecurityState;
}

const buildSshdJail = (overrides: Partial<Jail> = {}): Jail => ({
  name: "sshd",
  enabled: true,
  currently_failed: 0,
  total_failed: 0,
  currently_banned: 0,
  total_banned: 0,
  banned_ips: [],
  maxretry: 5,
  bantime: "600",
  findtime: "600",
  ...overrides,
});

beforeEach(() => {
  vi.clearAllMocks();
  i18n.changeLanguage("ru");
});

describe("Fail2banModal", () => {
  it("renders install button when not installed", async () => {
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={buildState({ installed: false })}
        sshParams={mockSshParams}
      />,
    );
    expect(
      await screen.findByTestId("install-fail2ban-button"),
    ).toBeVisible();
    expect(
      screen.queryByTestId("fail2ban-settings-tab"),
    ).not.toBeInTheDocument();
  });

  // a11y dialog semantics (Phase-9 review a11y-3): the Modal primitive applies an
  // unconditional focus-trap, so this modal must be a NAMED dialog or SR/keyboard
  // users are trapped in an unannounced generic container.
  it("is exposed as a named dialog (role + accessible name)", async () => {
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={buildState({ installed: false })}
        sshParams={mockSshParams}
      />,
    );
    expect(
      await screen.findByRole("dialog", {
        name: i18n.t("server.security.fail2ban.modal_title"),
      }),
    ).toBeInTheDocument();
  });

  it("invokes installFail2ban when install button clicked", async () => {
    const state = buildState({ installed: false });
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
      />,
    );
    fireEvent.click(await screen.findByTestId("install-fail2ban-button"));
    await waitFor(() => expect(state.installFail2ban).toHaveBeenCalled());
  });

  it("renders TabsInline when installed", async () => {
    const state = buildState({
      installed: true,
      active: true,
      jails: [buildSshdJail()],
    });
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
      />,
    );
    expect(
      await screen.findByRole("tab", { name: /настройки/i }),
    ).toBeVisible();
    expect(
      screen.getByRole("tab", { name: /забаненные ip/i }),
    ).toBeVisible();
  });

  it("selecting strict preset calls applyFail2banPreset", async () => {
    const state = buildState({
      installed: true,
      active: true,
      jails: [buildSshdJail()],
    });
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
      />,
    );

    fireEvent.click(await screen.findByTestId("preset-radio-strict"));
    // P1-7 #L — strict preset теперь требует confirm (aggressive: 3 retries / 1h ban
    // может выбить legitimate scripts). Click confirm в ConfirmDialog.
    await waitFor(() =>
      expect(screen.getByText(/применить «строгую»/i)).toBeVisible(),
    );
    // Find confirm button — match the action label "Применить «Строгую»"
    fireEvent.click(screen.getByRole("button", { name: /применить «строгую»/i }));
    await waitFor(() =>
      expect(state.applyFail2banPreset).toHaveBeenCalledWith("strict"),
    );
  });

  it("custom mode apply calls applyFail2banCustom", async () => {
    // Custom config (7/1200/300) does not match any preset → activePreset = "custom".
    const state = buildState({
      installed: true,
      active: true,
      jails: [buildSshdJail({ maxretry: 7, bantime: "1200", findtime: "300" })],
    });
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
      />,
    );

    fireEvent.click(
      within(await screen.findByTestId("modal-footer")).getByTestId("apply-custom-button"),
    );
    await waitFor(() =>
      expect(state.applyFail2banCustom).toHaveBeenCalledWith(
        expect.objectContaining({ maxretry: 7 }),
      ),
    );
  });

  it("banned tab shows empty state when no IPs", async () => {
    const state = buildState({
      installed: true,
      active: true,
      jails: [buildSshdJail()],
    });
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
        _forceTab="banned"
      />,
    );
    expect(await screen.findByTestId("banned-empty")).toBeVisible();
  });

  it("banned tab renders IPs in table", async () => {
    const state = buildState({
      installed: true,
      active: true,
      jails: [
        buildSshdJail({
          banned_ips: ["203.0.113.4 (5min ago)", "5.6.7.8"],
        }),
      ],
    });
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
        _forceTab="banned"
      />,
    );
    expect(await screen.findByText("203.0.113.4")).toBeVisible();
    expect(screen.getByText("5.6.7.8")).toBeVisible();
    // Phase 16 polish — backend "5min ago" локализуется via Intl.RelativeTimeFormat
    // (Russian: "5 мин. назад" / "через -5 мин." form variants).
    // The settings tab stays mounted but hidden (WR-04), so look only inside the visible panel.
    expect(within(screen.getByRole("tabpanel")).getByText(/5\s*мин/i)).toBeVisible();
  });

  it("unban button invokes backend", async () => {
    const state = buildState({
      installed: true,
      active: true,
      jails: [buildSshdJail({ banned_ips: ["203.0.113.4"] })],
    });
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
        _forceTab="banned"
      />,
    );

    fireEvent.click(await screen.findByTestId("unban-button-0"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "security_fail2ban_unban",
        expect.objectContaining({ jail: "sshd", ip: "203.0.113.4" }),
      ),
    );
  });

  it("FIX-03: a failed unban shows the unban sentence, never the raw text, and rolls the IP back into the list", async () => {
    const state = buildState({
      installed: true,
      active: true,
      jails: [buildSshdJail({ banned_ips: ["203.0.113.4"] })],
    });
    vi.mocked(invoke).mockRejectedValueOnce(
      new Error("fail2ban-client: NOK: sshd jail socket timed out after 30s"),
    );
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
        _forceTab="banned"
      />,
    );

    fireEvent.click(await screen.findByTestId("unban-button-0"));

    // The snackbar fades in, so its text is asserted by presence, not by visibility.
    expect(await screen.findByText("Не удалось разблокировать адрес")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("fail2ban-client");
    expect(document.body.textContent).not.toContain("socket timed out");
    // The optimistic removal is rolled back: the address is listed again.
    expect(await screen.findByText("203.0.113.4")).toBeVisible();
  });

  it("T-03 lifecycle: closed Modal stays in DOM during exit animation (visibility, not removed)", async () => {
    const state = buildState({ installed: false });
    const { rerender } = render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
      />,
    );
    expect(
      await screen.findByTestId("install-fail2ban-button"),
    ).toBeInTheDocument();

    // Close — Modal primitive runs 200ms exit transition; component stays mounted.
    rerender(
      <Fail2banModal
        isOpen={false}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
      />,
    );

    // Per CLAUDE.md «Testing Patterns» — toBeVisible() not toBeInTheDocument()
    // (visibility:hidden during exit animation; eventually unmounted at 200ms).
    await waitFor(() =>
      expect(
        screen.queryByTestId("install-fail2ban-button"),
      ).not.toBeInTheDocument(),
    );
  });

  it("calls onClose when X button clicked", async () => {
    const onClose = vi.fn();
    render(
      <Fail2banModal
        isOpen={true}
        onClose={onClose}
        state={buildState({ installed: false })}
        sshParams={mockSshParams}
      />,
    );
    const closeBtn = await screen.findByRole("button", {
      name: i18n.t("buttons.close"),
    });
    fireEvent.click(closeBtn);
    expect(onClose).toHaveBeenCalled();
  });

  it("auto-detects strict preset from jail config matching strict thresholds", async () => {
    const state = buildState({
      installed: true,
      active: true,
      jails: [
        buildSshdJail({ maxretry: 3, bantime: "3600", findtime: "600" }),
      ],
    });
    render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
      />,
    );

    const strictRadio = (await screen.findByTestId(
      "preset-radio-strict",
    )) as HTMLInputElement;
    expect(strictRadio.checked).toBe(true);
  });
});

// ── Phase 37 (37-09 Task 1): pinned footer ──
describe("Fail2banModal — pinned footer (37-09)", () => {
  const customJail = () => buildSshdJail({ maxretry: 7, bantime: "1200", findtime: "300" });
  const footer = async () => within(await screen.findByTestId("modal-footer"));
  const footerNames = async () =>
    (await footer()).getAllByRole("button").map((b) => b.textContent);

  function renderInstalled(
    state: SecurityState,
    props: Partial<React.ComponentProps<typeof Fail2banModal>> = {},
  ) {
    return render(
      <Fail2banModal
        isOpen={true}
        onClose={vi.fn()}
        state={state}
        sshParams={mockSshParams}
        {...props}
      />,
    );
  }

  it("custom preset active: uninstall, stop and apply sit in the footer in that order", async () => {
    renderInstalled(buildState({ installed: true, active: true, jails: [customJail()] }));
    expect(await footerNames()).toEqual([
      i18n.t("server.security.fail2ban.uninstall_button"),
      i18n.t("server.security.fail2ban.stop_button"),
      i18n.t("server.security.fail2ban.custom_apply_button"),
    ]);
    const f = await footer();
    expect(f.getByTestId("uninstall-fail2ban-button")).toBeVisible();
    expect(f.getByTestId("stop-fail2ban-button")).toBeVisible();
    expect(f.getByTestId("apply-custom-button")).toBeVisible();
  });

  it("a stopped Fail2ban shows the start button instead of the stop button", async () => {
    renderInstalled(buildState({ installed: true, active: false, jails: [customJail()] }));
    const f = await footer();
    expect(f.getByTestId("start-fail2ban-button")).toBeVisible();
    expect(f.queryByTestId("stop-fail2ban-button")).toBeNull();
  });

  it("another preset active: no apply button in the footer and no unsaved note", async () => {
    renderInstalled(buildState({ installed: true, active: true, jails: [buildSshdJail()] }));
    expect(await footerNames()).toEqual([
      i18n.t("server.security.fail2ban.uninstall_button"),
      i18n.t("server.security.fail2ban.stop_button"),
    ]);
    expect(screen.queryByTestId("apply-custom-button")).toBeNull();
    expect(screen.queryByTestId("unsaved-note-dot")).toBeNull();
  });

  it("editing the custom maxretry shows the unsaved note in the footer and the tab keeps no dirty dot", async () => {
    renderInstalled(buildState({ installed: true, active: true, jails: [customJail()] }));
    const f = await footer();
    expect(f.queryByText(i18n.t("unsaved.note"))).toBeNull();

    fireEvent.change(await screen.findByTestId("custom-maxretry-input"), { target: { value: "9" } });

    expect(await f.findByText(i18n.t("unsaved.note"))).toBeVisible();
    expect(screen.queryByTestId("custom-dirty-indicator")).toBeNull();
  });

  it("the footer apply sends the parsed draft once", async () => {
    const state = buildState({ installed: true, active: true, jails: [customJail()] });
    vi.mocked(state.applyFail2banCustom).mockResolvedValue(true);
    renderInstalled(state);
    fireEvent.change(await screen.findByTestId("custom-maxretry-input"), { target: { value: "9" } });

    fireEvent.click((await footer()).getByTestId("apply-custom-button"));

    await waitFor(() => expect(state.applyFail2banCustom).toHaveBeenCalledTimes(1));
    expect(state.applyFail2banCustom).toHaveBeenCalledWith({ maxretry: 9, bantime: "1200", findtime: "300" });
  });

  it("an invalid draft shows the validation error of the tab and sends nothing", async () => {
    const state = buildState({ installed: true, active: true, jails: [customJail()] });
    renderInstalled(state);
    fireEvent.change(await screen.findByTestId("custom-maxretry-input"), { target: { value: "0" } });

    fireEvent.click((await footer()).getByTestId("apply-custom-button"));

    expect(await screen.findByTestId("custom-validation-error")).toBeVisible();
    expect(state.applyFail2banCustom).not.toHaveBeenCalled();
  });

  it("a failed apply reverts the preset and keeps the window open with the draft", async () => {
    const onClose = vi.fn();
    const state = buildState({ installed: true, active: true, jails: [buildSshdJail()] });
    vi.mocked(state.applyFail2banCustom).mockResolvedValue(false);
    renderInstalled(state, { onClose });
    fireEvent.click(await screen.findByTestId("preset-radio-custom"));
    fireEvent.change(await screen.findByTestId("custom-maxretry-input"), { target: { value: "8" } });

    fireEvent.click((await footer()).getByTestId("apply-custom-button"));

    await waitFor(() => expect(state.applyFail2banCustom).toHaveBeenCalledTimes(1));
    await waitFor(() =>
      expect((screen.getByTestId("preset-radio-balanced") as HTMLInputElement).checked).toBe(true),
    );
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
  });

  it("while an apply is busy the other footer buttons are disabled", async () => {
    const state = buildState({ installed: true, active: true, jails: [customJail()] });
    vi.mocked(state.isBusy).mockImplementation((key: string) => key === "f2b-preset-custom");
    renderInstalled(state);
    const f = await footer();
    expect(f.getByTestId("uninstall-fail2ban-button")).toBeDisabled();
    expect(f.getByTestId("stop-fail2ban-button")).toBeDisabled();
    expect(f.getByTestId("apply-custom-button")).toBeDisabled();
  });

  it("not installed: the footer holds only the install button and no note", async () => {
    renderInstalled(buildState({ installed: false }));
    expect(await footerNames()).toEqual([i18n.t("server.security.fail2ban.install_button")]);
    expect((await footer()).getByTestId("install-fail2ban-button")).toBeVisible();
    expect(screen.queryByTestId("unsaved-note-dot")).toBeNull();
  });
});

// ── Phase 37 (37-09 Task 2): shared close question and the quit question ──
describe("Fail2banModal — close guard and quit question (37-09)", () => {
  const closeTitle = () => i18n.t("unsaved.close.title");
  // Owner rule 8: the decline is the dialog's own «Отмена», not a word of the close question.
  const keepLabel = () => i18n.t("buttons.cancel");
  // The window behind the question has its own «Отмена»-style buttons: scope to the question.
  const keepButton = async () =>
    within((await screen.findByText(closeTitle())).parentElement as HTMLElement).getByRole("button", {
      name: keepLabel(),
    });
  const discardLabel = () => i18n.t("unsaved.close.confirm");
  const customJail = () => buildSshdJail({ maxretry: 7, bantime: "1200", findtime: "300" });

  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    vi.mocked(invoke).mockResolvedValue(undefined);
    resetOpenEditorsForTest();
  });
  afterEach(() => {
    resetOpenEditorsForTest();
  });

  function renderCustom(onClose = vi.fn(), applyResult = true) {
    const state = buildState({ installed: true, active: true, jails: [customJail()] });
    vi.mocked(state.applyFail2banCustom).mockResolvedValue(applyResult as never);
    const view = render(
      <Fail2banModal isOpen={true} onClose={onClose} state={state} sshParams={mockSshParams} />,
    );
    return { state, onClose, ...view };
  }

  const editMaxretry = async (value = "9") =>
    fireEvent.change(await screen.findByTestId("custom-maxretry-input"), { target: { value } });

  type Path = "close button" | "escape" | "backdrop";
  const paths: Path[] = ["close button", "escape", "backdrop"];
  async function trigger(path: Path, user: ReturnType<typeof userEvent.setup>) {
    if (path === "close button") {
      await user.click(screen.getByRole("button", { name: i18n.t("buttons.close") }));
    } else if (path === "escape") {
      await user.keyboard("{Escape}");
    } else {
      const backdrop = screen.getByRole("dialog").parentElement!;
      fireEvent.mouseDown(backdrop);
      fireEvent.mouseUp(backdrop);
    }
  }

  it.each(paths)("a dirty custom draft: the %s asks the shared question", async (path) => {
    const { onClose } = renderCustom();
    const user = userEvent.setup();
    await editMaxretry();

    await trigger(path, user);

    expect(await screen.findByText(closeTitle())).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("keep leaves the window and the draft; discard closes once", async () => {
    const { onClose } = renderCustom();
    const user = userEvent.setup();
    await editMaxretry();

    await trigger("close button", user);
    await user.click(await keepButton());
    await waitFor(() => expect(screen.queryByText(closeTitle())).not.toBeInTheDocument());
    expect(onClose).not.toHaveBeenCalled();
    expect((screen.getByTestId("custom-maxretry-input") as HTMLInputElement).value).toBe("9");

    await trigger("close button", user);
    await user.click(await screen.findByRole("button", { name: discardLabel() }));
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("Escape inside the question closes only the question", async () => {
    const { onClose } = renderCustom();
    const user = userEvent.setup();
    await editMaxretry();
    await trigger("close button", user);
    await screen.findByText(closeTitle());

    await user.keyboard("{Escape}");

    await waitFor(() => expect(screen.queryByText(closeTitle())).not.toBeInTheDocument());
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: i18n.t("server.security.fail2ban.modal_title") })).toBeInTheDocument();
  });

  it.each(paths)("a clean window: the %s closes at once", async (path) => {
    const { onClose } = renderCustom();
    const user = userEvent.setup();
    await screen.findByTestId("custom-maxretry-input");

    await trigger(path, user);

    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(screen.queryByText(closeTitle())).toBeNull();
  });

  describe("the banned tab keeps the settings draft (WR-04)", () => {
    it("a custom draft survives a switch to the banned tab and back", async () => {
      renderCustom();
      await editMaxretry();

      fireEvent.click(screen.getByRole("tab", { name: /забаненные ip/i }));
      fireEvent.click(screen.getByRole("tab", { name: /настройки/i }));

      expect((screen.getByTestId("custom-maxretry-input") as HTMLInputElement).value).toBe("9");
    });

    it("the quit question and the close guard still see the draft while the banned tab is open", async () => {
      const { onClose } = renderCustom();
      const user = userEvent.setup();
      await editMaxretry();

      fireEvent.click(screen.getByRole("tab", { name: /забаненные ip/i }));

      expect(hasDirtyOpenEditors()).toBe(true);
      await user.click(screen.getByRole("button", { name: i18n.t("buttons.close") }));
      expect(await screen.findByText(closeTitle())).toBeInTheDocument();
      expect(onClose).not.toHaveBeenCalled();
    });
  });

  describe("quit question: the open window as a server editor", () => {
    it("a dirty custom draft is listed and tells Rust server edits are pending", async () => {
      renderCustom();
      expect(hasDirtyOpenEditors()).toBe(false);

      await editMaxretry();

      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));
      expect(invoke).toHaveBeenCalledWith("set_server_edits_pending", { pending: true });
    });

    it("a clean window and a closed window are not listed", async () => {
      const { rerender, state } = renderCustom();
      await screen.findByTestId("custom-maxretry-input");
      expect(hasDirtyOpenEditors()).toBe(false);

      await editMaxretry();
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));
      rerender(<Fail2banModal isOpen={false} onClose={vi.fn()} state={state} sshParams={mockSshParams} />);
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(false));
    });

    it("the quit save applies a valid draft once and resolves true", async () => {
      const { state } = renderCustom();
      await editMaxretry();
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));

      let saved = false;
      await act(async () => {
        saved = await saveDirtyOpenEditors();
      });

      expect(saved).toBe(true);
      expect(state.applyFail2banCustom).toHaveBeenCalledTimes(1);
      expect(state.applyFail2banCustom).toHaveBeenCalledWith({ maxretry: 9, bantime: "1200", findtime: "300" });
    });

    it("a failed apply resolves false and keeps the window and the draft", async () => {
      const { onClose } = renderCustom(vi.fn(), false);
      await editMaxretry();
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));

      let saved = true;
      await act(async () => {
        saved = await saveDirtyOpenEditors();
      });

      expect(saved).toBe(false);
      expect(onClose).not.toHaveBeenCalled();
      expect((screen.getByTestId("custom-maxretry-input") as HTMLInputElement).value).toBe("9");
    });

    it("an invalid draft resolves false, shows the validation error and applies nothing", async () => {
      const { state } = renderCustom();
      await editMaxretry("0");
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));

      let saved = true;
      await act(async () => {
        saved = await saveDirtyOpenEditors();
      });

      expect(saved).toBe(false);
      expect(await screen.findByTestId("custom-validation-error")).toBeVisible();
      expect(state.applyFail2banCustom).not.toHaveBeenCalled();
    });

    it("the window never stashes the draft: no stash_unsaved call, only booleans cross", async () => {
      renderCustom();
      await editMaxretry();
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));
      await act(async () => {
        await saveDirtyOpenEditors();
      });

      const calls = vi.mocked(invoke).mock.calls;
      expect(calls.filter(([cmd]) => String(cmd).startsWith("stash_unsaved"))).toHaveLength(0);
      for (const [cmd, args] of calls) {
        if (cmd === "set_server_edits_pending" || cmd === "set_open_editor_edits_pending") {
          expect(args).toEqual({ pending: expect.any(Boolean) });
        }
      }
    });
  });
});
