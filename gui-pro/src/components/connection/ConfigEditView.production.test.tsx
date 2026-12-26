import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { renderWithProviders } from "../../test/test-utils";
import { ConfigEditView } from "./ConfigEditView";
import type { VpnStatus } from "../../shared/types";
import ru from "../../shared/i18n/locales/ru.json";
import en from "../../shared/i18n/locales/en.json";
import {
  hasDirtyOpenEditors,
  resetOpenEditorsForTest,
  saveDirtyOpenEditors,
} from "../../shared/hooks/useOpenEditorDraft";
import { getUnsavedSnapshot, publishUnsaved } from "../../shared/utils/saveCoordinator";
import { activityLogSpy, expectNoSecretLogged, installActivityLogSpy } from "../../test/fixtures";

// ── Tauri mocks ──────────────────────────────────────────────────────────────
// invoke is the single IPC seam: read_client_config (load) / save_client_config (save) /
// the shell open (folder). The config returned carries a REAL password so the D-29 spy can
// prove it never leaks to the DOM or any log sink.
const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

// D-29 (37.2 D-13): the named spy replaces the activity log so a reveal that logged the password
// would be caught by expectNoSecretLogged.
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

const openPathMock = vi.fn();
vi.mock("@tauri-apps/plugin-shell", () => ({
  open: (...args: unknown[]) => openPathMock(...args),
}));

// The REAL secret the config carries. The D-29 invariant: this value must NEVER appear in
// the rendered DOM, and no log/sanitize sink may ever be called with it.
const REAL_PASSWORD = "s3cr3t-Pa55w0rd-do-not-leak";
const MASKED = "••••••••••";

function configFixture() {
  return {
    loglevel: "info",
    vpn_mode: "general",
    killswitch_enabled: false,
    post_quantum_group_enabled: false,
    endpoint: {
      hostname: "de1.example.com",
      addresses: ["198.51.100.10:443"],
      upstream_protocol: "http2",
      anti_dpi: true,
      skip_verification: false,
      custom_sni: "",
      has_ipv6: false,
      username: "swift-fox",
      password: REAL_PASSWORD,
      dns_upstreams: ["1.1.1.1"],
    },
    listener: {
      tun: { mtu_size: 1280, change_system_dns: true, included_routes: [], excluded_routes: [] as string[] },
    },
  };
}

const L = {
  title: i18n.t("connection.editView.title"),
  save: i18n.t("connection.editView.save"),
  saveReconnect: i18n.t("connection.editView.save_and_reconnect"),
  close: i18n.t("connection.editView.close"),
  loadError: i18n.t("connection.editView.load_error"),
  passwordAria: i18n.t("connection.editView.credentials_password_aria"),
  // D-06: the editable field (password missing on this computer) has its own name, without «read-only».
  passwordEditAria: i18n.t("connection.editView.password_aria"),
  showPassword: i18n.t("common.show_password"),
};

// The password field under either of its names: the editor is loaded once it shows.
const anyPasswordLabel = (label: string) => label === L.passwordAria || label === L.passwordEditAria;

type EditorProps = Parameters<typeof ConfigEditView>[0];

function setup(props?: Partial<EditorProps>) {
  const onClose = vi.fn();
  const onReconnect = vi.fn().mockResolvedValue(undefined);
  const onConfigChange = vi.fn();
  const base: EditorProps = {
    isOpen: true,
    onClose,
    configPath: "C:/app/configs/germany.toml",
    configId: "cfg-germany",
    configName: "Германия — Frankfurt",
    isActiveConfig: true,
    status: "connected",
    onReconnect,
    onConfigChange,
    ...props,
  };
  const view = renderWithProviders(<ConfigEditView {...base} />);
  // Re-renders with changed props, as the parent does when it flips isOpen.
  const rerender = (next: Partial<EditorProps>) => view.rerender(<ConfigEditView {...base} {...next} />);
  return { onClose, onReconnect, onConfigChange, rerender };
}

const L37 = {
  cancel: i18n.t("connection.editView.cancel"),
  note: i18n.t("unsaved.note"),
  appliesNext: i18n.t("unsaved.saved_applies_next"),
  settingsSaved: i18n.t("messages.settings_saved"),
};
const saveCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === "save_client_config");

async function openEditor(props?: Partial<EditorProps>) {
  const { default: userEvent } = await import("@testing-library/user-event");
  const user = userEvent.setup();
  const handlers = setup(props);
  await screen.findByLabelText(anyPasswordLabel);
  const footer = () => within(screen.getByTestId("modal-footer"));
  return { user, footer, ...handlers };
}

// Types the value, then leaves the field: NumberInput flags a bad value on blur.
async function changeMtu(user: Awaited<ReturnType<typeof openEditor>>["user"], value = "1400") {
  const field = screen.getByLabelText(i18n.t("connection.editView.mtu"));
  await user.clear(field);
  await user.type(field, value);
  await user.tab();
}

describe("ConfigEditView (production)", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    openPathMock.mockReset();
    installActivityLogSpy();
    // Default: read_client_config resolves with the fixture (carrying the real password).
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "read_client_config") return Promise.resolve(configFixture());
      if (cmd === "reveal_endpoint_password") return Promise.resolve(REAL_PASSWORD);
      if (cmd === "save_client_config") return Promise.resolve(undefined);
      return Promise.resolve(undefined);
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("renders the dialog with the accessible name «Настройки конфигурации»", async () => {
    setup();
    const dialog = await screen.findByRole("dialog", { name: L.title });
    expect(dialog).toBeInTheDocument();
  });

  it("shows 1350 when MTU is absent without changing or saving the configuration", async () => {
    const config = configFixture();
    const { mtu_size: _mtu, ...tun } = config.listener.tun;
    const withoutMtu = { ...config, listener: { tun } };
    invokeMock.mockImplementation((cmd: string) =>
      Promise.resolve(cmd === "read_client_config" ? withoutMtu : undefined),
    );
    setup({ isActiveConfig: false, status: "disconnected" });
    expect(await screen.findByLabelText(i18n.t("connection.editView.mtu"))).toHaveValue("1350");
    expect(screen.getByRole("button", { name: L.save })).toBeDisabled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "save_client_config")).toBe(false);
  });

  it.each([1280, 1350, 1400])("preserves a saved MTU of %i when opening the editor", async (mtu) => {
    const config = configFixture();
    config.listener.tun.mtu_size = mtu;
    invokeMock.mockImplementation((cmd: string) =>
      Promise.resolve(cmd === "read_client_config" ? config : undefined),
    );
    setup({ isActiveConfig: false, status: "disconnected" });
    // The field renders before the saved config arrives; wait for the loaded value, not the default.
    const field = await screen.findByLabelText(i18n.t("connection.editView.mtu"));
    await waitFor(() => expect(field).toHaveValue(String(mtu)));
    expect(screen.getByRole("button", { name: L.save })).toBeDisabled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "save_client_config")).toBe(false);
  });

  // D-29 / T-11-14: the password field shows a MASKED placeholder, NEVER the real value,
  // AND no log/sanitize sink is ever called with the password argument.
  it("D-29: password field is masked and the secret never reaches the DOM or a log sink", async () => {
    // Spy on every plausible log sink so a regression that logs the config (and thus the
    // password) is caught. console.* covers the JS side; the Rust emit_log side cannot read
    // a value the FE never sent — and the FE only ever invokes read/save with the path/config
    // object, never logging the password.
    const logSpy = vi.spyOn(console, "log").mockImplementation(() => {});
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const infoSpy = vi.spyOn(console, "info").mockImplementation(() => {});
    const debugSpy = vi.spyOn(console, "debug").mockImplementation(() => {});

    setup();
    // Wait for the config to load (the form replaces the loading window).
    const pwField = await screen.findByLabelText(L.passwordAria);

    // The rendered password field shows the masked placeholder, not the real secret.
    expect(pwField).toHaveValue(MASKED);
    expect(pwField).not.toHaveValue(REAL_PASSWORD);

    // The real password must not be present ANYWHERE in the document.
    expect(document.body.innerHTML).not.toContain(REAL_PASSWORD);

    // No log sink was ever called with an argument containing the password.
    for (const spy of [logSpy, errSpy, warnSpy, infoSpy, debugSpy]) {
      for (const call of spy.mock.calls) {
        for (const arg of call) {
          expect(JSON.stringify(arg ?? "")).not.toContain(REAL_PASSWORD);
        }
      }
    }
  });

  // 37.2 D-13: the eye reads this profile's password on click and shows it; the next click drops it.
  describe("password reveal (D-13)", () => {
    const revealCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === "reveal_endpoint_password");
    const eye = (name: string) => screen.getByRole("button", { name });

    it("reads the password once on the first click and shows it", async () => {
      setup();
      const field = await screen.findByLabelText(L.passwordAria);
      expect(revealCalls()).toHaveLength(0);
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(field).toHaveValue(REAL_PASSWORD));
      expect(revealCalls()).toEqual([["reveal_endpoint_password", { configPath: "C:/app/configs/germany.toml" }]]);
      expect(field).toHaveAttribute("type", "text");
      expect(eye(L.showPassword)).toHaveAttribute("aria-pressed", "true");
      // The eye changes the value only: the field stays disabled and greyed like the other
      // credentials, so a shown password never looks editable; the eye stays usable (F3).
      expect(field).toBeDisabled();
      expect(field).toHaveAttribute("readonly");
      expect(eye(L.showPassword)).toBeEnabled();
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(field).toHaveValue(MASKED));
      expect(field).toBeDisabled();
      expect(field).toHaveAttribute("readonly");
    });

    it("hides the value and drops it from the DOM on the second click", async () => {
      setup();
      const field = await screen.findByLabelText(L.passwordAria);
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(field).toHaveValue(REAL_PASSWORD));
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(field).toHaveValue(MASKED));
      expect(field).toHaveAttribute("type", "password");
      expect(document.body.innerHTML).not.toContain(REAL_PASSWORD);
      expect(eye(L.showPassword)).toHaveAttribute("aria-pressed", "false");
    });

    it("ignores a click while the read is pending", async () => {
      let resolveRead: (v: string) => void = () => {};
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "reveal_endpoint_password") return new Promise<string>((r) => { resolveRead = r; });
        return Promise.resolve(undefined);
      });
      setup();
      const field = await screen.findByLabelText(L.passwordAria);
      fireEvent.click(eye(L.showPassword));
      fireEvent.click(eye(L.showPassword));
      expect(revealCalls()).toHaveLength(1);
      expect(field).toHaveValue(MASKED);
      await act(async () => { resolveRead(REAL_PASSWORD); });
      await waitFor(() => expect(field).toHaveValue(REAL_PASSWORD));
      expect(revealCalls()).toHaveLength(1);
    });

    it("adds no line under the field while the read runs, so nothing below it jumps", async () => {
      // A line shown only for the milliseconds of the read pushed everything below the field down
      // and back on each click (owner, 2026-11-04). jsdom does no layout, so the empty live region
      // stands in for "no extra line".
      let resolveRead: (v: string) => void = () => {};
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "reveal_endpoint_password") return new Promise<string>((r) => { resolveRead = r; });
        return Promise.resolve(undefined);
      });
      setup();
      const field = await screen.findByLabelText(L.passwordAria);
      // PasswordInput root: wrapper div > positioned div > input; the helper live region is its child.
      const status = field.parentElement!.parentElement!.querySelector('[role="status"]');
      expect(status).not.toBeNull();
      fireEvent.click(eye(L.showPassword));
      expect(status).toBeEmptyDOMElement();
      expect(field).toBeDisabled();
      await act(async () => { resolveRead(REAL_PASSWORD); });
      await waitFor(() => expect(field).toHaveValue(REAL_PASSWORD));
      expect(status).toBeEmptyDOMElement();
      expect(field).toBeDisabled();
    });

    it("D-29: a successful and a failed reveal never put the password in a log, console or the page text", async () => {
      const spies = (["log", "info", "warn", "error", "debug"] as const).map((m) =>
        vi.spyOn(console, m).mockImplementation(() => {}),
      );
      setup();
      const field = await screen.findByLabelText(L.passwordAria);
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(field).toHaveValue(REAL_PASSWORD));
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(field).toHaveValue(MASKED));
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "reveal_endpoint_password") return Promise.reject(`PROFILE_READ_FAILED|${REAL_PASSWORD}`);
        return Promise.resolve(cmd === "read_client_config" ? configFixture() : undefined);
      });
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(revealCalls()).toHaveLength(2));
      await act(async () => {});
      expectNoSecretLogged(REAL_PASSWORD);
      expect(JSON.stringify(activityLogSpy.mock.calls)).not.toContain(REAL_PASSWORD);
      for (const spy of spies) {
        for (const call of spy.mock.calls) {
          for (const arg of call) expect(JSON.stringify(arg ?? "")).not.toContain(REAL_PASSWORD);
        }
      }
      expect(document.body.innerHTML).not.toContain(REAL_PASSWORD);
    });

    // F6: the secret must not outlive the view. Modal keeps its children for 200 ms after close; the
    // password is dropped at once and the shown value is derived from isOpen, so the closing render
    // is already free of it.
    it("F6: closing the view drops the password in the same render, and a fast reopen shows dots", async () => {
      const { rerender } = setup();
      const field = await screen.findByLabelText(L.passwordAria);
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(field).toHaveValue(REAL_PASSWORD));
      rerender({ isOpen: false });
      expect(document.body.innerHTML).not.toContain(REAL_PASSWORD);
      rerender({ isOpen: true });
      expect(await screen.findByLabelText(L.passwordAria)).toHaveValue(MASKED);
      expect(document.body.innerHTML).not.toContain(REAL_PASSWORD);
      expect(eye(L.showPassword)).toHaveAttribute("aria-pressed", "false");
    });

    it("F6: switching to another profile shows dots and the next click reads the new path", async () => {
      const { rerender } = setup();
      const field = await screen.findByLabelText(L.passwordAria);
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(field).toHaveValue(REAL_PASSWORD));
      rerender({ configPath: "C:/app/configs/france.toml" });
      expect(document.body.innerHTML).not.toContain(REAL_PASSWORD);
      expect(await screen.findByLabelText(L.passwordAria)).toHaveValue(MASKED);
      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(revealCalls()).toHaveLength(2));
      expect(revealCalls()[1]).toEqual(["reveal_endpoint_password", { configPath: "C:/app/configs/france.toml" }]);
    });

    it("F6: a read that finishes after the view closed never shows its value", async () => {
      let resolveRead: (v: string) => void = () => {};
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "reveal_endpoint_password") return new Promise<string>((r) => { resolveRead = r; });
        return Promise.resolve(undefined);
      });
      const { rerender } = setup();
      await screen.findByLabelText(L.passwordAria);
      fireEvent.click(eye(L.showPassword));
      rerender({ isOpen: false });
      await act(async () => { resolveRead(REAL_PASSWORD); });
      rerender({ isOpen: true });
      expect(await screen.findByLabelText(L.passwordAria)).toHaveValue(MASKED);
      expect(document.body.innerHTML).not.toContain(REAL_PASSWORD);
    });

    it("F7: no saved password puts the eye back and says so in words", async () => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "reveal_endpoint_password") return Promise.resolve(null);
        return Promise.resolve(cmd === "read_client_config" ? configFixture() : undefined);
      });
      setup();
      const field = await screen.findByLabelText(L.passwordAria);
      fireEvent.click(eye(L.showPassword));
      expect(await screen.findByText(i18n.t("connection.editView.password_not_saved"))).toBeVisible();
      expect(ru.connection.editView.password_not_saved).toBe("Пароль не сохранён");
      expect(en.connection.editView.password_not_saved).toBe("No password saved");
      expect(field).toHaveValue(MASKED);
      expect(eye(L.showPassword)).toHaveAttribute("aria-pressed", "false");
    });

    it("F7: a failed read keeps the field masked, says so in words and shows no code", async () => {
      const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "reveal_endpoint_password") return Promise.reject("PROFILE_READ_FAILED|NotFound");
        return Promise.resolve(cmd === "read_client_config" ? configFixture() : undefined);
      });
      setup();
      const field = await screen.findByLabelText(L.passwordAria);
      fireEvent.click(eye(L.showPassword));
      expect(await screen.findByText(i18n.t("connection.editView.password_read_failed"))).toBeVisible();
      expect(ru.connection.editView.password_read_failed).toBe("Не удалось прочитать пароль");
      expect(en.connection.editView.password_read_failed).toBe("Could not read the password");
      expect(field).toHaveValue(MASKED);
      expect(document.body.innerHTML).not.toContain("PROFILE_READ_FAILED");
      expect(document.body.innerHTML).not.toContain("NotFound");
      expect(JSON.stringify(activityLogSpy.mock.calls)).not.toContain("PROFILE_READ_FAILED");
      expect(JSON.stringify(errSpy.mock.calls)).not.toContain("PROFILE_READ_FAILED");
    });

    // 560 px audit: a second click removed the note the moment the read started, so everything
    // below the field moved up and, once the answer came, down again or stayed up. Once a note has
    // been there the line keeps its height: the note stays while the read runs and turns blank,
    // not away, when the password is shown and hidden. jsdom does no layout, so the live region's
    // text stands in for the line: words, a blank line (a non-breaking space) or nothing.
    it.each([
      ["no saved password", () => Promise.resolve(null), "connection.editView.password_not_saved"],
      ["a failed read", () => Promise.reject("PROFILE_READ_FAILED|NotFound"), "connection.editView.password_read_failed"],
    ])("after %s the line under the field keeps its height through the next read", async (_case, first, noteKey) => {
      const answers: Array<() => Promise<string | null>> = [first];
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "reveal_endpoint_password") return answers.shift()!();
        return Promise.resolve(undefined);
      });
      const { rerender } = setup();
      const field = await screen.findByLabelText(L.passwordAria);
      const status = field.parentElement!.parentElement!.querySelector('[role="status"]')!;
      const note = i18n.t(noteKey);

      fireEvent.click(eye(L.showPassword));
      expect(await screen.findByText(note)).toBeVisible();

      let resolveRead: (v: string) => void = () => {};
      answers.push(() => new Promise<string>((r) => { resolveRead = r; }));
      fireEvent.click(eye(L.showPassword));
      expect(status).toHaveTextContent(note);

      await act(async () => { resolveRead(REAL_PASSWORD); });
      await waitFor(() => expect(field).toHaveValue(REAL_PASSWORD));
      expect(status.textContent).toBe(" ");

      fireEvent.click(eye(L.showPassword));
      await waitFor(() => expect(field).toHaveValue(MASKED));
      expect(status.textContent).toBe(" ");

      // A new view of the profile starts without the line, as before any click.
      rerender({ isOpen: false });
      rerender({ isOpen: true });
      await waitFor(() => expect(screen.getByLabelText(L.passwordAria)).toHaveValue(MASKED));
      const reopened = screen.getByLabelText(L.passwordAria).parentElement!.parentElement!;
      expect(reopened.querySelector('[role="status"]')).toBeEmptyDOMElement();
    });

    it("a note replaced by another answer changes words, never the line's presence", async () => {
      const answers: Array<() => Promise<string | null>> = [
        () => Promise.resolve(null),
        () => Promise.reject("PROFILE_READ_FAILED|NotFound"),
      ];
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "reveal_endpoint_password") return answers.shift()!();
        return Promise.resolve(undefined);
      });
      setup();
      const field = await screen.findByLabelText(L.passwordAria);
      fireEvent.click(eye(L.showPassword));
      expect(await screen.findByText(i18n.t("connection.editView.password_not_saved"))).toBeVisible();
      fireEvent.click(eye(L.showPassword));
      expect(await screen.findByText(i18n.t("connection.editView.password_read_failed"))).toBeVisible();
      expect(screen.queryByText(i18n.t("connection.editView.password_not_saved"))).not.toBeInTheDocument();
      expect(field).toHaveValue(MASKED);
    });
  });

  // D-19 (replaces F26): the reconnect button is offered only after a tunnel change, so a clean
  // editor of the live connection shows just «Сохранить».
  it("a clean editor of the live connection offers only «Сохранить»", async () => {
    setup({ isActiveConfig: true });
    await screen.findByLabelText(L.passwordAria);
    expect(screen.getByRole("button", { name: L.save })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: L.saveReconnect })).not.toBeInTheDocument();
  });

  it("inactive config save label is «Сохранить»", async () => {
    setup({ isActiveConfig: false, status: "disconnected" });
    await screen.findByLabelText(L.passwordAria);
    expect(screen.getByRole("button", { name: L.save })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: L.saveReconnect })).not.toBeInTheDocument();
  });

  // load-error: a corrupt/unreadable .toml renders an ErrorBanner instead of the form, with only
  // «Отмена» in the pinned footer and NO «Повторить» (re-reading a broken file is pointless).
  it("load-error shows ErrorBanner + «Отмена» and NO retry", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "read_client_config") return Promise.reject(new Error("corrupt toml"));
      return Promise.resolve(undefined);
    });
    setup();
    await screen.findByText(L.loadError);
    const footerCancel = within(screen.getByTestId("modal-footer")).getByRole("button", {
      name: i18n.t("connection.editView.cancel"),
    });
    expect(footerCancel).toBeInTheDocument();
    expect(screen.queryByText(L.close, { selector: "button" })).not.toBeInTheDocument();
    // No retry button — re-reading a corrupt file changes nothing. (The dead
    // connection.import.retry_failed i18n key was removed in CA-5; assert the wording
    // directly so the guard survives without leaning on a nonexistent key.)
    expect(screen.queryByRole("button", { name: /Повторить/ })).not.toBeInTheDocument();
    // The form is NOT rendered (no password field in the error branch).
    expect(screen.queryByLabelText(L.passwordAria)).not.toBeInTheDocument();
  });

  // The flat-list rule: NO accordion / «Дополнительно» disclosure element in the modal.
  it("renders a flat field list with NO «Дополнительно» disclosure", async () => {
    setup();
    await screen.findByLabelText(L.passwordAria);
    expect(screen.queryByText(/Дополнительно/i)).not.toBeInTheDocument();
    // No <details>/<summary> accordion machinery.
    expect(document.querySelector("details")).toBeNull();
    expect(document.querySelector("summary")).toBeNull();
  });

  // save: clicking the active-config save invokes save_client_config (the per-config write).
  it("save invokes save_client_config for the per-config path", async () => {
    const { default: userEvent } = await import("@testing-library/user-event");
    const user = userEvent.setup();
    setup({ isActiveConfig: false, status: "disconnected" });
    await screen.findByLabelText(L.passwordAria);

    // Make the form dirty so save is enabled: toggle IPv6.
    const ipv6 = screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") });
    await user.click(ipv6);

    const saveBtn = screen.getByRole("button", { name: L.save });
    await waitFor(() => expect(saveBtn).not.toBeDisabled());
    await user.click(saveBtn);

    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter((c) => c[0] === "save_client_config");
      expect(calls.length).toBeGreaterThan(0);
      expect(calls[0][1]).toMatchObject({ configPath: "C:/app/configs/germany.toml" });
    });
  });

  // TA-5 / B3: the no-auto-save invariant (ConfigEditView autoSave:false). A dirty form must NOT
  // write anything until the user clicks Save — a regression that re-enabled auto-save would leave
  // every other test green (they all save via an explicit click), so lock it directly: make the
  // form dirty two ways (toggle IPv6 + type in the name), let timers/microtasks flush, and assert
  // ZERO save_client_config calls until the Save button is clicked (then exactly the click writes).
  it("B3: no auto-save — a dirty form never writes until Save is clicked", async () => {
    const { default: userEvent } = await import("@testing-library/user-event");
    const user = userEvent.setup();
    setup({ isActiveConfig: false, status: "disconnected" });
    await screen.findByLabelText(L.passwordAria);

    // Dirty the form via a toggle AND a text field (the two dirty paths the audit calls out).
    await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
    await user.type(
      screen.getByLabelText(i18n.t("connection.editView.display_name")),
      "Изменённое имя",
    );

    // Give any hypothetical debounced auto-save every chance to fire: wait PAST the 1200 ms
    // auto-save debounce the hook would use IF autoSave were on (ConfigEditView.tsx:180 sets it
    // false, disabling that debounce + the peer-save flush), then flush microtasks. If a
    // regression re-enabled auto-save the debounced write would have landed inside this window.
    await new Promise((r) => setTimeout(r, 1300));
    await Promise.resolve();

    // The invariant: nothing was saved WITHOUT a click.
    expect(invokeMock.mock.calls.filter((c) => c[0] === "save_client_config")).toHaveLength(0);

    // Now click Save → exactly the explicit action writes (proving the form WAS dirty/saveable).
    const saveBtn = screen.getByRole("button", { name: L.save });
    await waitFor(() => expect(saveBtn).not.toBeDisabled());
    await user.click(saveBtn);
    await waitFor(() => {
      expect(
        invokeMock.mock.calls.filter((c) => c[0] === "save_client_config").length,
      ).toBeGreaterThan(0);
    });
  });

  // 11-UAT IN-09/IN-12: the «Имя конфига» field is where the config TITLE is edited (incl. for
  // the active config — the lead card itself is read-only). The name lives in endpoint.name; the
  // fixture has none, so the field starts empty; editing it makes the form dirty and the saved
  // config carries endpoint.name (which the card then shows over the username).
  it("config-name field edits and persists endpoint.name", async () => {
    const { default: userEvent } = await import("@testing-library/user-event");
    const user = userEvent.setup();
    setup({ isActiveConfig: false, status: "disconnected" });
    await screen.findByLabelText(L.passwordAria);

    const nameField = screen.getByLabelText(i18n.t("connection.editView.display_name"));
    expect(nameField).toHaveValue(""); // fixture has no endpoint.name
    await user.type(nameField, "Тестирование");

    const saveBtn = screen.getByRole("button", { name: L.save });
    await waitFor(() => expect(saveBtn).not.toBeDisabled());
    await user.click(saveBtn);

    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter((c) => c[0] === "save_client_config");
      expect(calls.length).toBeGreaterThan(0);
      const saved = calls[0][1] as { config: { endpoint: { name?: string } } };
      expect(saved.config.endpoint.name).toBe("Тестирование");
    });
  });

  // 11-UAT IN-13: the «Имя конфига» field carries a live N/64 character counter.
  it("config-name field shows a character counter", async () => {
    const { default: userEvent } = await import("@testing-library/user-event");
    const user = userEvent.setup();
    setup({ isActiveConfig: false, status: "disconnected" });
    await screen.findByLabelText(L.passwordAria);
    // Fixture has no endpoint.name → counter starts at 0/64.
    expect(screen.getByText("0/64")).toBeInTheDocument();
    await user.type(screen.getByLabelText(i18n.t("connection.editView.display_name")), "abc");
    expect(screen.getByText("3/64")).toBeInTheDocument();
  });

  // D-01 / E-05: «Открыть папку» asks Rust to open the folder of THIS connection by id. The
  // webview never hands a path to the shell plugin (its open scope is https-only now).
  it("«Открыть папку» asks Rust to open the connection folder by id and never uses the shell plugin", async () => {
    const { default: userEvent } = await import("@testing-library/user-event");
    const user = userEvent.setup();
    setup(); // configId = "cfg-germany"
    await screen.findByLabelText(L.passwordAria);
    await user.click(
      screen.getByRole("button", { name: i18n.t("connection.editView.open_folder") }),
    );
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("open_config_folder", { configId: "cfg-germany" }),
    );
    expect(openPathMock).not.toHaveBeenCalled();
  });

  it("«Открыть папку» shows a readable message when the folder is gone, no code and no path", async () => {
    const { default: userEvent } = await import("@testing-library/user-event");
    const user = userEvent.setup();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "read_client_config") return Promise.resolve(configFixture());
      if (cmd === "open_config_folder") return Promise.reject("CONFIG_FOLDER_MISSING");
      return Promise.resolve(undefined);
    });
    setup();
    await screen.findByLabelText(L.passwordAria);
    await user.click(
      screen.getByRole("button", { name: i18n.t("connection.editView.open_folder") }),
    );
    const message = await screen.findByText(i18n.t("errors.config_folder_missing"));
    // The snackbar fades in: it is rendered at opacity 0 for one frame first.
    await waitFor(() => expect(message).toBeVisible());
    expect(screen.queryByText(/CONFIG_FOLDER_MISSING/)).toBeNull();
    expect(screen.queryByText(/C:\/app/)).toBeNull();
  });

  // 11-UAT IN-13: the modal CLOSES after a successful save (and the SnackBar — fired by the
  // hook — confirms it). A failed save keeps it open (covered by the hook's error path).
  it("closes the modal after a successful save", async () => {
    const { default: userEvent } = await import("@testing-library/user-event");
    const user = userEvent.setup();
    const { onClose } = setup({ isActiveConfig: false, status: "disconnected" });
    await screen.findByLabelText(L.passwordAria);
    // Make the form dirty so save is enabled.
    await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
    const saveBtn = screen.getByRole("button", { name: L.save });
    await waitFor(() => expect(saveBtn).not.toBeDisabled());
    await user.click(saveBtn);
    await waitFor(() => expect(onClose).toHaveBeenCalled());
  });

  // D-12 / UI-04: the ACTIVE config's save carries a reconnect intent. A failed write says the VPN
  // was not reconnected, keeps the modal open and never calls onReconnect; a good write closes the
  // modal and reconnects through onReconnect (the app's coalescing wrapper).
  describe("active-config save and reconnect (D-12)", () => {
    async function dirtyActive(status: VpnStatus = "connected") {
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      const handlers = setup({ isActiveConfig: true, status });
      await screen.findByLabelText(L.passwordAria);
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
      const saveBtn = screen.getByRole("button", { name: L.saveReconnect });
      await waitFor(() => expect(saveBtn).not.toBeDisabled());
      return { user, saveBtn, ...handlers };
    }

    it("a failed save shows the D-12 message, keeps the modal open and does not reconnect", async () => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "save_client_config") return Promise.reject("os error 32: file in use");
        return Promise.resolve(undefined);
      });
      const { user, saveBtn, onClose, onReconnect } = await dirtyActive();

      await user.click(saveBtn);

      expect(
        await screen.findByText(i18n.t("errors.save_failed_not_reconnected")),
      ).toBeInTheDocument();
      expect(screen.queryByText(/file in use/)).not.toBeInTheDocument();
      expect(onReconnect).not.toHaveBeenCalled();
      expect(onClose).not.toHaveBeenCalled();
    });

    it("a good save closes the modal and reconnects exactly once", async () => {
      const { user, saveBtn, onClose, onReconnect } = await dirtyActive();

      await user.click(saveBtn);

      await waitFor(() => expect(onClose).toHaveBeenCalled());
      expect(onReconnect).toHaveBeenCalledTimes(1);
    });

    // D-19 (replaces WR-09): while the tunnel is being re-established the reconnect button is not
    // offered at all; «Сохранить» only writes and says the change applies at the next connection.
    it.each(["reconnecting", "recovering"] as const)(
      "while %s only «Сохранить» is offered and it writes without reconnecting",
      async (status) => {
        const { default: userEvent } = await import("@testing-library/user-event");
        const user = userEvent.setup();
        const { onClose, onReconnect } = setup({ isActiveConfig: true, status });
        await screen.findByLabelText(L.passwordAria);
        await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
        expect(screen.queryByRole("button", { name: L.saveReconnect })).not.toBeInTheDocument();
        const saveBtn = screen.getByRole("button", { name: L.save });
        await waitFor(() => expect(saveBtn).not.toBeDisabled());

        await user.click(saveBtn);

        await waitFor(() => expect(onClose).toHaveBeenCalled());
        expect(onReconnect).not.toHaveBeenCalled();
      },
    );
  });

  // ─── Phase 14 (14-03): lock the ACTIVE-config save while a switch is in flight (D-13) ───
  //
  // RED until 14-03 — the `isSwitching` prop is not yet on ConfigEditView. D-13: re-saving the
  // ACTIVE config mid-switch reruns «Сохранить и переподключить» → a competing reconnect that races
  // the in-flight swap. So while isSwitching the active-config save must be disabled (OR'd into the
  // existing saveDisabled). An INACTIVE-config save does NOT race the tunnel, so it stays enabled.
  describe("Phase 14 — lock active save while switching (RED until 14-03)", () => {
    // D-13: active config + switch in flight → save disabled even when the form is dirty.
    it("disables the active-config save while isSwitching", async () => {
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      // isActiveConfig + connected + isSwitching. Make the form dirty so the ONLY thing that could
      // keep save disabled is the switch lock.
      setup({ isActiveConfig: true, status: "connected", isSwitching: true });
      await screen.findByLabelText(L.passwordAria);
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));

      const saveBtn = screen.getByRole("button", { name: L.saveReconnect });
      await waitFor(() => expect(saveBtn).toBeDisabled());
    });

    // D-13 must-keep: an INACTIVE-config save does not touch the live tunnel, so a switch on the
    // active config must NOT lock an unrelated inactive-config edit's save.
    it("leaves an inactive-config save enabled while isSwitching", async () => {
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      setup({ isActiveConfig: false, status: "disconnected", isSwitching: true });
      await screen.findByLabelText(L.passwordAria);
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));

      const saveBtn = screen.getByRole("button", { name: L.save });
      await waitFor(() => expect(saveBtn).not.toBeDisabled());
    });
  });

  // ─── G-30.1-01 (30.1 UAT, T-14): the edited `.toml` is deleted on disk while the modal is open ───
  //
  // The owner deleted a config from the folder. The app noticed — the card went, the active pointer
  // was cleared — and this modal went on offering «Сохранить и переподключить» for the file that had
  // just stopped existing. The pane must state the deletion and take its actions away, without
  // vanishing on its own.
  describe("G-30.1-01 — the config file is deleted while the modal is open", () => {
    it("replaces the form with the deletion reason and a single «Закрыть»", async () => {
      setup({ fileMissing: true });

      expect(await screen.findByText(i18n.t("connection.editView.file_missing"))).toBeInTheDocument();
      // The whole form is gone with it — the fields as well as the buttons.
      expect(screen.queryByLabelText(L.passwordAria)).not.toBeInTheDocument();
      // The footer «Закрыть» carries VISIBLE text; the Modal's corner × shares the accessible
      // name but has no text content — query by the text node, as the loadError guard above does.
      expect(screen.getByText(L.close, { selector: "button" })).toBeInTheDocument();
    });

    it("takes «Сохранить и переподключить» away entirely — not merely disables it", async () => {
      setup({ fileMissing: true, isActiveConfig: true, status: "connected" });

      await screen.findByText(i18n.t("connection.editView.file_missing"));
      expect(screen.queryByRole("button", { name: L.saveReconnect })).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: L.save })).not.toBeInTheDocument();
    });

    it("«Закрыть» closes the modal", async () => {
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      const { onClose } = setup({ fileMissing: true });

      await screen.findByText(i18n.t("connection.editView.file_missing"));
      await user.click(screen.getByText(L.close, { selector: "button" }));
      expect(onClose).toHaveBeenCalled();
    });

    it("keeps the config's name and status visible, so the user knows WHICH config went", async () => {
      setup({ fileMissing: true });

      await screen.findByText(i18n.t("connection.editView.file_missing"));
      expect(screen.getByText("Германия — Frankfurt")).toBeInTheDocument();
    });

    it("says «удалён», not «повреждён» — a deleted file is not the corrupt-file state", async () => {
      setup({ fileMissing: true });

      await screen.findByText(i18n.t("connection.editView.file_missing"));
      // load_error tells the user to re-import; there is nothing to re-import here, and the two
      // messages must never be substituted for one another.
      expect(screen.queryByText(L.loadError)).not.toBeInTheDocument();
    });

    it("wins over loadError when a corrupt read and a deletion are both reported", async () => {
      // A read that fails AND the file gone: the deletion is the more specific, more recent fact.
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.reject(new Error("parse error"));
        return Promise.resolve(undefined);
      });
      setup({ fileMissing: true });

      expect(await screen.findByText(i18n.t("connection.editView.file_missing"))).toBeInTheDocument();
      expect(screen.queryByText(L.loadError)).not.toBeInTheDocument();
    });

    it("renders the ordinary editable form when the file is still there", async () => {
      setup({ fileMissing: false });

      await screen.findByLabelText(L.passwordAria);
      expect(screen.queryByText(i18n.t("connection.editView.file_missing"))).not.toBeInTheDocument();
    });
  });

  // D-16 / CONN-01 / E-19: the «Доступ к локальной сети» switch edits the five private ranges
  // inside [listener.tun] excluded_routes — no new profile key — and reads ON only when all five
  // are present.
  describe("local network access switch (D-16)", () => {
    const LAN = ["10.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12", "192.168.0.0/16", "224.0.0.0/3"];
    const IPV6_LOCALS = ["::1/128", "fe80::/10", "ff00::/8", "fc00::/7"];
    const lanLabel = () => i18n.t("connection.editView.lan_access");

    // The switch is only usable together with Kill Switch (G-36-4), so these cases start with it on.
    function loadWithExcluded(excluded: string[], killSwitchOn = true) {
      const config = configFixture();
      config.killswitch_enabled = killSwitchOn;
      config.listener.tun.excluded_routes = excluded;
      invokeMock.mockImplementation((cmd: string) =>
        Promise.resolve(cmd === "read_client_config" ? config : undefined),
      );
    }

    async function savedExcludedRoutes() {
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      const saveBtn = screen.getByRole("button", { name: L.save });
      await waitFor(() => expect(saveBtn).not.toBeDisabled());
      await user.click(saveBtn);
      await waitFor(() =>
        expect(invokeMock.mock.calls.some(([cmd]) => cmd === "save_client_config")).toBe(true),
      );
      const call = invokeMock.mock.calls.find(([cmd]) => cmd === "save_client_config")!;
      return (call[1] as { config: { listener: { tun: { excluded_routes: string[] } } } }).config
        .listener.tun.excluded_routes;
    }

    it("renders unchecked for a profile that only excludes IPv6 locals", async () => {
      loadWithExcluded(IPV6_LOCALS);
      setup({ isActiveConfig: false, status: "disconnected" });
      expect(await screen.findByRole("switch", { name: lanLabel() })).not.toBeChecked();
    });

    it("adds the five ranges after the existing entries when switched on and saved", async () => {
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      loadWithExcluded(IPV6_LOCALS);
      setup({ isActiveConfig: false, status: "disconnected" });
      await user.click(await screen.findByRole("switch", { name: lanLabel() }));
      expect(await savedExcludedRoutes()).toEqual([...IPV6_LOCALS, ...LAN]);
    });

    it("renders checked when all five ranges are present and removes only them when switched off", async () => {
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      loadWithExcluded(["::1/128", ...LAN, "203.0.113.7/32"]);
      setup({ isActiveConfig: false, status: "disconnected" });
      const toggle = await screen.findByRole("switch", { name: lanLabel() });
      expect(toggle).toBeChecked();
      await user.click(toggle);
      expect(await savedExcludedRoutes()).toEqual(["::1/128", "203.0.113.7/32"]);
    });

    it("renders unchecked when only two of the five ranges are present (E-19)", async () => {
      loadWithExcluded(["10.0.0.0/8", "192.168.0.0/16"]);
      setup({ isActiveConfig: false, status: "disconnected" });
      expect(await screen.findByRole("switch", { name: lanLabel() })).not.toBeChecked();
    });

    describe("depends on Kill Switch (G-36-4)", () => {
      const hint = () => i18n.t("connection.editView.lan_needs_kill_switch");
      const killLabel = () => i18n.t("connection.editView.kill_switch");

      it("is disabled, keeps its value and explains why while Kill Switch is off", async () => {
        loadWithExcluded(LAN, false);
        setup({ isActiveConfig: false, status: "disconnected" });
        const lan = await screen.findByRole("switch", { name: lanLabel() });
        expect(lan).toBeDisabled();
        expect(lan).toBeChecked();
        expect(screen.getByText(hint())).toBeVisible();
        // The hint is the switch's description for screen readers.
        expect(lan).toHaveAccessibleDescription(hint());
      });

      it("words the hint in both languages as what the code does: the switch waits for Kill Switch and keeps its value", () => {
        for (const lng of ["ru", "en"]) {
          const text = i18n.t("connection.editView.lan_needs_kill_switch", { lng });
          expect(text).toMatch(/Kill Switch/);
          expect(text).toMatch(lng === "ru" ? /сохранённое значение не меняется/ : /saved value is not changed/);
          expect(text).not.toMatch(/Действует только вместе|Works only together/);
        }
      });

      it("ignores a click while disabled, so nothing becomes savable", async () => {
        const { default: userEvent } = await import("@testing-library/user-event");
        const user = userEvent.setup();
        loadWithExcluded(LAN, false);
        setup({ isActiveConfig: false, status: "disconnected" });
        const lan = await screen.findByRole("switch", { name: lanLabel() });
        await user.click(lan);
        expect(lan).toBeChecked();
        expect(screen.getByRole("button", { name: L.save })).toBeDisabled();
      });

      it("follows the Kill Switch switch inside the same edit and keeps its value", async () => {
        const { default: userEvent } = await import("@testing-library/user-event");
        const user = userEvent.setup();
        loadWithExcluded(LAN, false);
        setup({ isActiveConfig: false, status: "disconnected" });
        const lan = await screen.findByRole("switch", { name: lanLabel() });
        const kill = screen.getByRole("switch", { name: killLabel() });
        await user.click(kill);
        expect(lan).toBeEnabled();
        expect(lan).toBeChecked();
        expect(screen.queryByText(hint())).not.toBeInTheDocument();
        await user.click(kill);
        expect(lan).toBeDisabled();
        expect(lan).toBeChecked();
        expect(screen.getByText(hint())).toBeVisible();
      });

      it("keeps the five ranges in the saved profile after Kill Switch is turned off (E-19)", async () => {
        const { default: userEvent } = await import("@testing-library/user-event");
        const user = userEvent.setup();
        loadWithExcluded(LAN, true);
        setup({ isActiveConfig: false, status: "disconnected" });
        await user.click(await screen.findByRole("switch", { name: killLabel() }));
        expect(await savedExcludedRoutes()).toEqual(LAN);
      });

      it("is enabled without the hint while Kill Switch is on", async () => {
        loadWithExcluded(LAN, true);
        setup({ isActiveConfig: false, status: "disconnected" });
        const lan = await screen.findByRole("switch", { name: lanLabel() });
        expect(lan).toBeEnabled();
        expect(screen.queryByText(hint())).not.toBeInTheDocument();
        expect(screen.getByText(i18n.t("connection.editView.lan_access_desc"))).toBeVisible();
        expect(lan).not.toHaveAccessibleDescription(hint());
      });
    });

    it("sits directly after the Kill Switch toggle in DOM order", async () => {
      setup({ isActiveConfig: false, status: "disconnected" });
      const lan = await screen.findByRole("switch", { name: lanLabel() });
      const kill = screen.getByRole("switch", { name: i18n.t("connection.editView.kill_switch") });
      const switches = screen.getAllByRole("switch");
      expect(switches.indexOf(lan)).toBe(switches.indexOf(kill) + 1);
    });
  });

  // DNS-FIRST-01 / D-27: the note under the IPv6 switch stayed only until the live check DNS-1
  // (passed 2026-11-14); the core now refuses IPv6 at once, so the switch has no note of its own.
  describe("IPv6 switch without the old Kill Switch note (D-27)", () => {
    it("shows no IPv6 note with Kill Switch on and IPv6 off", async () => {
      const config = configFixture();
      config.killswitch_enabled = true;
      config.endpoint.has_ipv6 = false;
      invokeMock.mockImplementation((cmd: string) =>
        Promise.resolve(cmd === "read_client_config" ? config : undefined),
      );
      setup({ isActiveConfig: false, status: "disconnected" });
      const ipv6 = await screen.findByRole("switch", { name: i18n.t("connection.editView.ipv6") });
      expect(ipv6).toBeVisible();
      expect(ipv6).not.toHaveAttribute("aria-describedby");
      expect(i18n.exists("connection.editView.ipv6_killswitch_hint")).toBe(false);
    });
  });

  // D-17 (phase 40.1): the browser's secure-DNS hint moved to the routing «Напрямую» card, where it
  // is true with Kill Switch on and off. The editor must not carry a second copy in any state.
  describe("no secure DNS note in the connection editor (D-17)", () => {
    const killLabel = () => i18n.t("connection.editView.kill_switch");

    function load(killSwitchOn: boolean) {
      const config = configFixture();
      config.killswitch_enabled = killSwitchOn;
      invokeMock.mockImplementation((cmd: string) =>
        Promise.resolve(cmd === "read_client_config" ? config : undefined),
      );
    }

    it("shows no secure DNS note with Kill Switch on, and the switch points at no note", async () => {
      load(true);
      setup({ isActiveConfig: false, status: "disconnected" });
      const kill = await screen.findByRole("switch", { name: killLabel() });
      expect(screen.queryByText(/Безопасный DNS/)).not.toBeInTheDocument();
      expect(kill).not.toHaveAttribute("aria-describedby");
    });

    it("shows no secure DNS note with Kill Switch off", async () => {
      load(false);
      setup({ isActiveConfig: false, status: "disconnected" });
      await screen.findByRole("switch", { name: killLabel() });
      expect(screen.queryByText(/Безопасный DNS/)).not.toBeInTheDocument();
    });

    it("swaps the LAN description for the note on a Kill Switch click, leaving no empty slot", async () => {
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      load(false);
      setup({ isActiveConfig: false, status: "disconnected" });
      const kill = await screen.findByRole("switch", { name: killLabel() });
      const lanSwitch = () => screen.getByRole("switch", { name: i18n.t("connection.editView.lan_access") });
      const lanNote = i18n.t("connection.editView.lan_needs_kill_switch");
      const lanDesc = i18n.t("connection.editView.lan_access_desc");
      // Kill Switch off: the note takes the description's place (one line block, same length), so
      // nothing is added below the switch and the rows below do not move on the click (owner rule).
      expect(screen.getByText(lanNote)).toBeVisible();
      expect(screen.queryByText(lanDesc)).not.toBeInTheDocument();
      expect(lanSwitch()).toHaveAccessibleDescription(lanNote);
      await user.click(kill);
      expect(screen.queryByText(lanNote)).not.toBeInTheDocument();
      expect(screen.getByText(lanDesc)).toBeVisible();
      expect(lanSwitch()).not.toHaveAccessibleDescription(lanNote);
      expect(screen.queryByText(/Безопасный DNS/)).not.toBeInTheDocument();
      await user.click(kill);
      expect(screen.getByText(lanNote)).toBeVisible();
      expect(screen.queryByText(lanDesc)).not.toBeInTheDocument();
    });
  });

  // G-36-3 / G-36-4: while the live session runs something the profile does not say, the live
  // server's settings say so under the switch. The switch itself keeps the profile value (D-10).
  describe("session notes (G-36-3)", () => {
    const KILL_NOTE = i18n.t("connection.editView.kill_switch_session_on");
    const LAN_ON_NOTE = i18n.t("connection.editView.lan_session_on");
    const LAN_OFF_NOTE = i18n.t("connection.editView.lan_session_off");

    it("has the agreed ru and en copy for the three notes", () => {
      const editView = (l: typeof ru) => l.connection.editView;
      expect(editView(ru)).toMatchObject({
        kill_switch_session_on: "Сейчас включён на время этого подключения",
        lan_session_on: "Сейчас разрешён на время этого подключения",
        lan_session_off: "Сейчас закрыт на время этого подключения",
      });
      expect(editView(en)).toMatchObject({
        kill_switch_session_on: "On for this connection right now",
        lan_session_on: "Allowed for this connection right now",
        lan_session_off: "Blocked for this connection right now",
      });
    });
    const killLabel = () => i18n.t("connection.editView.kill_switch");
    const lanLabel = () => i18n.t("connection.editView.lan_access");
    const HTTP2_NOTE = () => i18n.t("connection.editView.http2_session_on");

    it("has the agreed ru and en copy for the HTTP/2 note (G-36-7)", () => {
      expect(ru.connection.editView).toMatchObject({
        http2_session_on: "Сейчас HTTP/2 на время этого подключения",
      });
      expect(en.connection.editView).toMatchObject({
        http2_session_on: "HTTP/2 for this connection right now",
      });
    });

    function answerOverrides(view: unknown) {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "get_session_overrides") return Promise.resolve(view);
        return Promise.resolve(undefined);
      });
    }
    const overrideCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === "get_session_overrides");

    it("says Kill Switch is on for this connection and leaves the switch at the profile value", async () => {
      answerOverrides({ killswitchForced: true, lanSession: null });
      setup({ isActiveConfig: true, status: "connected" });
      expect(await screen.findByText(KILL_NOTE)).toBeVisible();
      expect(screen.getByRole("switch", { name: killLabel() })).not.toBeChecked();
      expect(overrideCalls()).toEqual([["get_session_overrides", { id: "cfg-germany" }]]);
    });

    it("says the local network is closed for this connection", async () => {
      answerOverrides({ killswitchForced: false, lanSession: false });
      setup({ isActiveConfig: true, status: "connected" });
      expect(await screen.findByText(LAN_OFF_NOTE)).toBeVisible();
      expect(screen.queryByText(KILL_NOTE)).not.toBeInTheDocument();
    });

    it("says the local network is allowed for this connection", async () => {
      answerOverrides({ killswitchForced: false, lanSession: true });
      setup({ isActiveConfig: true, status: "connected" });
      expect(await screen.findByText(LAN_ON_NOTE)).toBeVisible();
    });

    it("shows the session note together with the Kill-Switch-off hint", async () => {
      answerOverrides({ killswitchForced: true, lanSession: true });
      setup({ isActiveConfig: true, status: "connected" });
      expect(await screen.findByText(LAN_ON_NOTE)).toBeVisible();
      expect(screen.getByText(KILL_NOTE)).toBeVisible();
      expect(screen.getByText(i18n.t("connection.editView.lan_needs_kill_switch"))).toBeVisible();
      expect(screen.getByRole("switch", { name: lanLabel() })).toBeInTheDocument();
    });

    it("does not ask and shows no note for an inactive config", async () => {
      answerOverrides({ killswitchForced: true, lanSession: true });
      setup({ isActiveConfig: false, status: "connected" });
      await screen.findByRole("switch", { name: killLabel() });
      expect(overrideCalls()).toHaveLength(0);
      expect(screen.queryByText(KILL_NOTE)).not.toBeInTheDocument();
    });

    it("does not ask and shows no note while disconnected", async () => {
      answerOverrides({ killswitchForced: true, lanSession: false });
      setup({ isActiveConfig: true, status: "disconnected" });
      await screen.findByRole("switch", { name: killLabel() });
      expect(overrideCalls()).toHaveLength(0);
      expect(screen.queryByText(KILL_NOTE)).not.toBeInTheDocument();
    });

    it("shows no note and no error when the answer fails", async () => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "get_session_overrides") return Promise.reject(new Error("boom"));
        return Promise.resolve(undefined);
      });
      setup({ isActiveConfig: true, status: "connected" });
      await screen.findByRole("switch", { name: killLabel() });
      await waitFor(() => expect(overrideCalls()).toHaveLength(1));
      expect(screen.queryByText(KILL_NOTE)).not.toBeInTheDocument();
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    });

    it("saves the profile's own Kill Switch value, never the session's", async () => {
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      answerOverrides({ killswitchForced: true, lanSession: null });
      setup({ isActiveConfig: true, status: "connected" });
      await screen.findByText(KILL_NOTE);
      // Make the form dirty with an unrelated edit, then save.
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.anti_dpi") }));
      const save = screen.getByRole("button", { name: L.saveReconnect });
      await waitFor(() => expect(save).not.toBeDisabled());
      await user.click(save);
      await waitFor(() =>
        expect(invokeMock.mock.calls.some(([cmd]) => cmd === "save_client_config")).toBe(true),
      );
      const call = invokeMock.mock.calls.find(([cmd]) => cmd === "save_client_config")!;
      expect((call[1] as { config: { killswitch_enabled: boolean } }).config.killswitch_enabled).toBe(false);
    });

    it("shows all three session notes in one emphasized note element (G-36-8)", async () => {
      answerOverrides({ killswitchForced: true, lanSession: true, http2Session: true });
      setup({ isActiveConfig: true, status: "connected" });
      for (const text of [KILL_NOTE, LAN_ON_NOTE, HTTP2_NOTE()]) {
        const note = (await screen.findByText(text)).closest("[role='note']");
        expect(note, text).not.toBeNull();
        expect(note).toHaveAttribute("data-session-note", "true");
      }
      // The 36-19 hint stays ordinary helper text, not a session note.
      expect(
        screen.getByText(i18n.t("connection.editView.lan_needs_kill_switch")).closest("[role='note']"),
      ).toBeNull();
    });

    describe("HTTP/2 kept after the HTTP/3 fallback (G-36-7)", () => {
      function loadHttp3() {
        const config = configFixture();
        config.endpoint.upstream_protocol = "http3";
        invokeMock.mockImplementation((cmd: string) => {
          if (cmd === "read_client_config") return Promise.resolve(config);
          if (cmd === "get_session_overrides")
            return Promise.resolve({ killswitchForced: false, lanSession: null, http2Session: true });
          return Promise.resolve(undefined);
        });
      }

      it("says HTTP/2 is in use while the protocol choice keeps the profile value", async () => {
        loadHttp3();
        setup({ isActiveConfig: true, status: "connected" });
        expect(await screen.findByText(HTTP2_NOTE())).toBeVisible();
        const group = screen.getByRole("group", { name: i18n.t("connection.editView.protocol") });
        expect(within(group).getByRole("button", { name: "HTTP/3" })).toHaveAttribute("aria-pressed", "true");
        expect(within(group).getByRole("button", { name: "HTTP/2" })).toHaveAttribute("aria-pressed", "false");
      });

      it("shows no protocol note when the session is not pinned to HTTP/2", async () => {
        answerOverrides({ killswitchForced: false, lanSession: null, http2Session: false });
        setup({ isActiveConfig: true, status: "connected" });
        await screen.findByRole("switch", { name: killLabel() });
        await waitFor(() => expect(overrideCalls()).toHaveLength(1));
        expect(screen.queryByText(HTTP2_NOTE())).not.toBeInTheDocument();
      });

      it("shows no protocol note for a server that is not the live one, and never asks", async () => {
        loadHttp3();
        setup({ isActiveConfig: false, status: "connected" });
        await screen.findByRole("switch", { name: killLabel() });
        expect(overrideCalls()).toHaveLength(0);
        expect(screen.queryByText(HTTP2_NOTE())).not.toBeInTheDocument();
      });

      it("shows no protocol note and no error when the answer fails", async () => {
        invokeMock.mockImplementation((cmd: string) => {
          if (cmd === "read_client_config") return Promise.resolve(configFixture());
          if (cmd === "get_session_overrides") return Promise.reject(new Error("boom"));
          return Promise.resolve(undefined);
        });
        setup({ isActiveConfig: true, status: "connected" });
        await screen.findByRole("switch", { name: killLabel() });
        await waitFor(() => expect(overrideCalls()).toHaveLength(1));
        expect(screen.queryByText(HTTP2_NOTE())).not.toBeInTheDocument();
        expect(screen.queryByRole("alert")).not.toBeInTheDocument();
      });

      it("T-36-61: saving writes the profile's own protocol, never the session's HTTP/2", async () => {
        const { default: userEvent } = await import("@testing-library/user-event");
        const user = userEvent.setup();
        loadHttp3();
        setup({ isActiveConfig: true, status: "connected" });
        await screen.findByText(HTTP2_NOTE());
        await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.anti_dpi") }));
        const save = screen.getByRole("button", { name: L.saveReconnect });
        await waitFor(() => expect(save).not.toBeDisabled());
        await user.click(save);
        await waitFor(() =>
          expect(invokeMock.mock.calls.some(([cmd]) => cmd === "save_client_config")).toBe(true),
        );
        const call = invokeMock.mock.calls.find(([cmd]) => cmd === "save_client_config")!;
        expect(
          (call[1] as { config: { endpoint: { upstream_protocol: string } } }).config.endpoint
            .upstream_protocol,
        ).toBe("http3");
      });
    });

    // 37.1-13 (D-05): a warning when HTTP/3 is chosen on a network that may slow it. The protocol
    // stays the user's choice (owner UAT 2026-10-28: no remembered HTTP/2, no retry button).
    describe("HTTP/3 hint (37.1-13)", () => {
      const HINT = () => i18n.t("connection.editView.http3_hint");

      function load(protocol: "http2" | "http3", overrides?: Record<string, unknown>) {
        const config = configFixture();
        config.endpoint.upstream_protocol = protocol;
        invokeMock.mockImplementation((cmd: string) => {
          if (cmd === "read_client_config") return Promise.resolve(config);
          if (cmd === "get_session_overrides")
            return Promise.resolve({ killswitchForced: false, lanSession: null, http2Session: false, ...overrides });
          return Promise.resolve(undefined);
        });
      }

      it("shows the hint under the protocol choice and ties it to the group", async () => {
        load("http3");
        setup({ isActiveConfig: false, status: "disconnected" });
        const hint = await screen.findByTestId("http3-hint");
        expect(hint).toBeVisible();
        expect(hint).toHaveTextContent(HINT());
        const group = screen.getByRole("group", { name: i18n.t("connection.editView.protocol") });
        expect(group).toHaveAttribute("aria-describedby", hint.id);
      });

      it("hides the hint when HTTP/2 is chosen and brings it back for HTTP/3", async () => {
        const { default: userEvent } = await import("@testing-library/user-event");
        const user = userEvent.setup();
        load("http3");
        setup({ isActiveConfig: false, status: "disconnected" });
        await screen.findByTestId("http3-hint");
        const group = screen.getByRole("group", { name: i18n.t("connection.editView.protocol") });
        await user.click(within(group).getByRole("button", { name: "HTTP/2" }));
        expect(screen.queryByTestId("http3-hint")).not.toBeInTheDocument();
        expect(group).not.toHaveAttribute("aria-describedby");
        await user.click(within(group).getByRole("button", { name: "HTTP/3" }));
        expect(await screen.findByTestId("http3-hint")).toBeVisible();
      });

      it("shows no hint for a profile on HTTP/2", async () => {
        load("http2");
        setup({ isActiveConfig: false, status: "disconnected" });
        await screen.findByRole("group", { name: i18n.t("connection.editView.protocol") });
        expect(screen.queryByTestId("http3-hint")).not.toBeInTheDocument();
      });

      it.each(["fallback", "core-recovery"])("the %s reason keeps the plain session note", async (reason) => {
        load("http3", { http2Session: true, http2Reason: reason, protocolInUse: "http2" });
        setup({ isActiveConfig: true, status: "connected" });
        expect(await screen.findByText(HTTP2_NOTE())).toBeVisible();
        expect(screen.queryByTestId("retry-http3-button")).not.toBeInTheDocument();
      });

      it("words the hint in both languages as information, with no 7-day memory", async () => {
        const ru = (await import("../../shared/i18n/locales/ru.json")).default;
        const en = (await import("../../shared/i18n/locales/en.json")).default;
        expect(ru.connection.editView.http3_hint).toBe(
          "В России провайдеры часто замедляют HTTP/3 до зарубежных серверов. Если подключение работает медленно, выберите HTTP/2.",
        );
        expect(en.connection.editView.http3_hint).toBe(
          "In Russia, providers often slow HTTP/3 to servers abroad. If the connection is slow, choose HTTP/2.",
        );
      });
    });
  });

  // ─── Phase 37 (37-07): pinned footer, unsaved note, reconnect only when it applies ───
  describe("pinned footer (D-04, D-18, D-19)", () => {
    it("a clean editor pins «Отмена» and a disabled «Сохранить» with no note", async () => {
      const { footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      expect(footer().getByRole("button", { name: L37.cancel })).toBeEnabled();
      expect(footer().getByRole("button", { name: L.save })).toBeDisabled();
      expect(footer().queryByText(L37.note)).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: L.saveReconnect })).not.toBeInTheDocument();
    });

    it("a dirty non-active connection shows the note, secondary cancel, primary save and no reconnect", async () => {
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "connected" });
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));

      expect(await footer().findByText(L37.note)).toBeInTheDocument();
      expect(footer().getByRole("button", { name: L37.cancel })).toHaveAttribute("data-variant", "secondary");
      expect(footer().getByRole("button", { name: L.save })).toHaveAttribute("data-variant", "primary");
      expect(screen.queryByRole("button", { name: L.saveReconnect })).not.toBeInTheDocument();
    });

    it("an MTU change on the live connection offers three buttons with the reconnect one primary", async () => {
      const { user, footer } = await openEditor({ isActiveConfig: true, status: "connected" });
      await changeMtu(user);

      expect(await footer().findByRole("button", { name: L.saveReconnect })).toHaveAttribute("data-variant", "primary");
      expect(footer().getByRole("button", { name: L.save })).toHaveAttribute("data-variant", "secondary");
      expect(footer().getByRole("button", { name: L37.cancel })).toHaveAttribute("data-variant", "ghost");
    });

    it("«Сохранить и переподключить» writes once, closes and reconnects once", async () => {
      const { user, footer, onClose, onReconnect } = await openEditor({ isActiveConfig: true, status: "connected" });
      await changeMtu(user);

      await user.click(await footer().findByRole("button", { name: L.saveReconnect }));

      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
      expect(saveCalls()).toHaveLength(1);
      expect(onReconnect).toHaveBeenCalledTimes(1);
    });

    it("a display-name-only change never offers the reconnect button", async () => {
      const { user, footer } = await openEditor({ isActiveConfig: true, status: "connected" });
      await user.type(screen.getByLabelText(i18n.t("connection.editView.display_name")), "Home");

      expect(await footer().findByText(L37.note)).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: L.saveReconnect })).not.toBeInTheDocument();
      expect(footer().getByRole("button", { name: L.save })).toHaveAttribute("data-variant", "primary");
    });

    it("«Сохранить» on the live connection writes without reconnecting and says it applies next time", async () => {
      const { user, footer, onClose, onReconnect } = await openEditor({ isActiveConfig: true, status: "connected" });
      await changeMtu(user);

      await user.click(await footer().findByRole("button", { name: L.save }));

      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
      expect(saveCalls()).toHaveLength(1);
      expect(onReconnect).not.toHaveBeenCalled();
      expect(await screen.findAllByText(L37.appliesNext)).toHaveLength(1);
      expect(screen.queryByText(L37.settingsSaved)).not.toBeInTheDocument();
    });

    it("«Сохранить» on the active connection while disconnected says the plain saved text", async () => {
      const { user, footer, onClose, onReconnect } = await openEditor({ isActiveConfig: true, status: "disconnected" });
      await changeMtu(user);

      await user.click(await footer().findByRole("button", { name: L.save }));

      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
      expect(onReconnect).not.toHaveBeenCalled();
      expect(await screen.findAllByText(L37.settingsSaved)).toHaveLength(1);
      expect(screen.queryByText(L37.appliesNext)).not.toBeInTheDocument();
    });

    it("a load error leaves only «Отмена» in the footer", async () => {
      invokeMock.mockImplementation((cmd: string) =>
        cmd === "read_client_config" ? Promise.reject(new Error("corrupt toml")) : Promise.resolve(undefined),
      );
      setup();
      await screen.findByText(L.loadError);
      const footer = within(screen.getByTestId("modal-footer"));
      expect(footer.getByRole("button", { name: L37.cancel })).toBeInTheDocument();
      expect(footer.queryByRole("button", { name: L.save })).not.toBeInTheDocument();
      expect(footer.queryByRole("button", { name: L.saveReconnect })).not.toBeInTheDocument();
    });
  });

  // ─── Phase 37 (37-07 Task 2): close guard, invalid-field focus, quit question, silent exit ───
  describe("close guard (D-20)", () => {
    const closeTitle = () => i18n.t("unsaved.close.title");
    // Owner rule 8: the decline is the shared «Отмена» of the confirm dialog (the editor footer has its own
    // «Отмена» too, so the lookup is scoped to the question).
    const declineLabel = () => i18n.t("buttons.cancel");
    const discardLabel = () => i18n.t("unsaved.close.confirm");

    type Path = "close button" | "escape" | "backdrop" | "cancel";
    const paths: Path[] = ["close button", "escape", "backdrop", "cancel"];

    async function trigger(path: Path, user: Awaited<ReturnType<typeof openEditor>>["user"]) {
      if (path === "close button") {
        await user.click(screen.getByRole("button", { name: i18n.t("buttons.close") }));
      } else if (path === "escape") {
        await user.keyboard("{Escape}");
      } else if (path === "backdrop") {
        const backdrop = screen.getByRole("dialog", { name: L.title }).parentElement!;
        fireEvent.mouseDown(backdrop);
        fireEvent.mouseUp(backdrop);
      } else {
        await user.click(within(screen.getByTestId("modal-footer")).getByRole("button", { name: L37.cancel }));
      }
    }

    async function dirtyEditor() {
      const editor = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await editor.user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
      await waitFor(() => expect(editor.footer().getByRole("button", { name: L.save })).toBeEnabled());
      return editor;
    }

    it.each(paths)("with unsaved edits the %s asks before closing", async (path) => {
      const { user, onClose } = await dirtyEditor();

      await trigger(path, user);

      expect(await screen.findByText(closeTitle())).toBeInTheDocument();
      expect(onClose).not.toHaveBeenCalled();
    });

    it("«Отмена» keeps the editor open with its edits, «Закрыть без сохранения» closes once", async () => {
      const { user, footer, onClose } = await dirtyEditor();

      await trigger("close button", user);
      const question = (await screen.findByText(closeTitle())).parentElement!;
      await user.click(within(question).getByRole("button", { name: declineLabel() }));

      await waitFor(() => expect(screen.queryByText(closeTitle())).not.toBeInTheDocument());
      expect(onClose).not.toHaveBeenCalled();
      expect(footer().getByRole("button", { name: L.save })).toBeEnabled();

      await trigger("cancel", user);
      await user.click(await screen.findByRole("button", { name: discardLabel() }));

      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
      expect(saveCalls()).toHaveLength(0);
    });

    it("Escape inside the question closes only the question", async () => {
      const { user, onClose } = await dirtyEditor();
      await trigger("cancel", user);
      await screen.findByText(closeTitle());

      await user.keyboard("{Escape}");

      await waitFor(() => expect(screen.queryByText(closeTitle())).not.toBeInTheDocument());
      expect(onClose).not.toHaveBeenCalled();
      expect(screen.getByRole("dialog", { name: L.title })).toBeInTheDocument();
    });

    it.each(paths)("without edits the %s closes at once", async (path) => {
      const { user, onClose } = await openEditor({ isActiveConfig: false, status: "disconnected" });

      await trigger(path, user);

      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
      expect(screen.queryByText(closeTitle())).not.toBeInTheDocument();
    });

    it.each(paths)("while saving the %s does not close", async (path) => {
      let release: () => void = () => {};
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "save_client_config") return new Promise<void>((resolve) => { release = resolve; });
        return Promise.resolve(undefined);
      });
      const { user, footer, onClose } = await dirtyEditor();
      await user.click(footer().getByRole("button", { name: L.save }));
      await waitFor(() => expect(saveCalls()).toHaveLength(1));

      await trigger(path, user).catch(() => {});

      expect(onClose).not.toHaveBeenCalled();
      expect(screen.queryByText(closeTitle())).not.toBeInTheDocument();
      release();
      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    });
  });

  describe("invalid values (D-05, D-14, UI-17)", () => {
    const invalidText = () => i18n.t("unsaved.invalid");
    const scrollSpy = vi.fn();
    beforeEach(() => {
      scrollSpy.mockReset();
      Element.prototype.scrollIntoView = scrollSpy;
    });

    it("an invalid MTU keeps «Сохранить» pressable; pressing it focuses the field and writes nothing", async () => {
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await changeMtu(user, "100");

      expect(await footer().findByText(invalidText())).toBeInTheDocument();
      const save = footer().getByRole("button", { name: L.save });
      expect(save).toBeEnabled();

      await user.click(save);

      const mtu = screen.getByLabelText(i18n.t("connection.editView.mtu"));
      expect(mtu).toHaveFocus();
      expect(scrollSpy).toHaveBeenCalledWith({ block: "center", behavior: "smooth" });
      expect(saveCalls()).toHaveLength(0);
    });

    it("the reconnect button points at the invalid field too, and nothing reconnects", async () => {
      const { user, footer, onReconnect, onClose } = await openEditor({ isActiveConfig: true, status: "connected" });
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.anti_dpi") }));
      await changeMtu(user, "100");

      await user.click(await footer().findByRole("button", { name: L.saveReconnect }));

      expect(screen.getByLabelText(i18n.t("connection.editView.mtu"))).toHaveFocus();
      expect(saveCalls()).toHaveLength(0);
      expect(onReconnect).not.toHaveBeenCalled();
      expect(onClose).not.toHaveBeenCalled();
    });

    it("focuses the first invalid field in DOM order: the name comes before the MTU", async () => {
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await changeMtu(user, "100");
      const name = screen.getByLabelText(i18n.t("connection.editView.display_name"));
      await user.click(name);
      await user.paste("x".repeat(65));
      await user.tab();

      await user.click(footer().getByRole("button", { name: L.save }));

      expect(name).toHaveFocus();
      expect(saveCalls()).toHaveLength(0);
    });

    it("an invalid DNS entry gets the focus when nothing above it is wrong", async () => {
      const config = configFixture();
      config.endpoint.dns_upstreams = ["999.1.1.1"];
      invokeMock.mockImplementation((cmd: string) =>
        Promise.resolve(cmd === "read_client_config" ? config : undefined),
      );
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
      expect(await footer().findByText(invalidText())).toBeInTheDocument();

      await user.click(footer().getByRole("button", { name: L.save }));

      expect(screen.getByTestId("dns-upstreams-textarea")).toHaveFocus();
      expect(saveCalls()).toHaveLength(0);
    });

    it("on the connecting active connection both save buttons are disabled and the hint is shown", async () => {
      const { user, footer } = await openEditor({ isActiveConfig: true, status: "connecting" });
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));

      const hint = await screen.findByText(i18n.t("unsaved.first_connect_hint"));
      expect(hint).toBeVisible();
      expect(footer().getByRole("button", { name: L.save })).toBeDisabled();
      expect(footer().queryByRole("button", { name: L.saveReconnect })).not.toBeInTheDocument();
      expect(hint.closest("[aria-describedby]")?.getAttribute("aria-describedby")).toBe(hint.id);
    });

    it("a failed save keeps the editor open with its edits and the Phase 35 message", async () => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "save_client_config") return Promise.reject("os error 32: file in use");
        return Promise.resolve(undefined);
      });
      const { user, footer, onClose } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));

      await user.click(await footer().findByRole("button", { name: L.save }));

      expect(await screen.findByText(i18n.t("errors.action.save_settings"))).toBeInTheDocument();
      expect(screen.queryByText(/file in use/)).not.toBeInTheDocument();
      expect(onClose).not.toHaveBeenCalled();
      expect(footer().getByRole("button", { name: L.save })).toBeEnabled();
      expect(footer().getByText(L37.note)).toBeInTheDocument();
    });
  });

  describe("open editor: quit question and silent exit (Scope of D-16 and D-17)", () => {
    const stashCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === "stash_unsaved_connection");
    const lastStash = () => stashCalls().slice(-1)[0]?.[1] as { draft: { configPath: string; config: unknown } | null } | undefined;

    beforeEach(() => {
      resetOpenEditorsForTest();
      publishUnsaved("settings", null);
      Element.prototype.scrollIntoView = vi.fn();
    });
    afterEach(() => {
      resetOpenEditorsForTest();
    });

    it("a valid edit lists the open editor and stashes the payload «Сохранить» then writes", async () => {
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await changeMtu(user, "1400");

      await waitFor(() => expect(lastStash()?.draft).not.toBeNull());
      expect(hasDirtyOpenEditors()).toBe(true);
      expect(getUnsavedSnapshot().dirty).toBe(false);
      const stashed = lastStash()!.draft!;
      expect(stashed.configPath).toBe("C:/app/configs/germany.toml");

      await user.click(await footer().findByRole("button", { name: L.save }));
      await waitFor(() => expect(saveCalls()).toHaveLength(1));
      // The same payload, except that a password key never goes into the stash (38-08 review); this
      // fixture's read carries one, the real read never does.
      const saved = (saveCalls()[0][1] as { config: { endpoint: Record<string, unknown> } }).config;
      const { password: _password, ...savedEndpoint } = saved.endpoint;
      expect(stashed.config).toEqual({ ...saved, endpoint: savedEndpoint });
    });

    it("a later valid edit stashes the newer payload", async () => {
      const { user } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
      await waitFor(() => expect(lastStash()?.draft).not.toBeNull());
      const first = stashCalls().length;

      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.anti_dpi") }));

      await waitFor(() => expect(stashCalls().length).toBeGreaterThan(first));
      const config = lastStash()!.draft!.config as { endpoint: { has_ipv6: boolean; anti_dpi: boolean } };
      expect(config.endpoint.has_ipv6).toBe(true);
      expect(config.endpoint.anti_dpi).toBe(false);
    });

    it("an invalid value stashes null, yet the quit question still sees the draft and its save focuses the field", async () => {
      const { user } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
      await waitFor(() => expect(lastStash()?.draft).not.toBeNull());

      await changeMtu(user, "100");

      await waitFor(() => expect(lastStash()).toEqual({ draft: null }));
      expect(hasDirtyOpenEditors()).toBe(true);
      expect(invokeMock).toHaveBeenCalledWith("set_open_editor_edits_pending", { pending: true });
      let saved = true;
      await act(async () => {
        saved = await saveDirtyOpenEditors();
      });
      expect(saved).toBe(false);
      expect(saveCalls()).toHaveLength(0);
      expect(screen.getByLabelText(i18n.t("connection.editView.mtu"))).toHaveFocus();
    });

    it("the quit save writes a valid draft once, never reconnects, and clears the stash", async () => {
      const { user, onReconnect } = await openEditor({ isActiveConfig: true, status: "connected" });
      await changeMtu(user, "1400");
      await waitFor(() => expect(lastStash()?.draft).not.toBeNull());

      let saved = false;
      await act(async () => {
        saved = await saveDirtyOpenEditors();
      });

      expect(saved).toBe(true);
      expect(saveCalls()).toHaveLength(1);
      expect(onReconnect).not.toHaveBeenCalled();
      await waitFor(() => expect(lastStash()).toEqual({ draft: null }));
      expect(hasDirtyOpenEditors()).toBe(false);
    });

    it("closing the editor drops the draft from the registry and the stash", async () => {
      const { user, rerender } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
      await waitFor(() => expect(lastStash()?.draft).not.toBeNull());

      rerender({ isOpen: false });

      await waitFor(() => expect(lastStash()).toEqual({ draft: null }));
      expect(hasDirtyOpenEditors()).toBe(false);
    });

    it("a clean editor never stashes anything", async () => {
      await openEditor({ isActiveConfig: false, status: "disconnected" });
      expect(stashCalls()).toHaveLength(0);
      expect(hasDirtyOpenEditors()).toBe(false);
    });

    it("a rejected stash shows nothing, throws nothing, logs no payload and keeps the edits", async () => {
      const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(configFixture());
        if (cmd === "stash_unsaved_connection") return Promise.reject(new Error("stash refused"));
        return Promise.resolve(undefined);
      });
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });

      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));

      await waitFor(() => expect(stashCalls().length).toBeGreaterThan(0));
      await waitFor(() => expect(errSpy).toHaveBeenCalled());
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
      expect(footer().getByRole("button", { name: L.save })).toBeEnabled();
      expect(JSON.stringify(errSpy.mock.calls)).not.toContain(REAL_PASSWORD);
    });
  });

  // D-06 (38.08): the password field opens up only while the password is not on this computer.
  describe("missing password (D-06)", () => {
    const TYPED = "n3w-pass";
    const missingCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === "endpoint_password_problem");
    // read_client_config never carries the password (it is absent from the view data).
    const noPasswordConfig = () => {
      const config = configFixture() as { endpoint: Record<string, unknown> };
      delete config.endpoint.password;
      return config;
    };
    // `answers` is consumed one per endpoint_password_problem call; the last one repeats.
    function mockMissing(answers: Array<boolean | "changed" | "reject">) {
      let n = 0;
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(noPasswordConfig());
        if (cmd === "reveal_endpoint_password") return Promise.resolve(REAL_PASSWORD);
        if (cmd === "endpoint_password_problem") {
          const a = answers[Math.min(n++, answers.length - 1)];
          if (a === "reject") return Promise.reject("PROFILE_READ_FAILED|x");
          if (a === "changed") return Promise.resolve("profile-endpoint-changed");
          return Promise.resolve(a ? "profile-password-missing" : null);
        }
        return Promise.resolve(undefined);
      });
    }
    // The two states carry different accessible names: only the locked field says «read-only».
    const editableField = () => screen.getByLabelText(L.passwordEditAria);
    const readOnlyField = () => screen.getByLabelText(L.passwordAria);
    const helper = () => i18n.t("connection.editView.password_missing_help");

    it("asks for the profile's path and, on true, opens an empty editable field with the helper text", async () => {
      mockMissing([true]);
      setup({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      expect(editableField()).not.toHaveAttribute("readonly");
      expect(editableField()).toHaveValue("");
      expect(screen.getByText(helper())).toBeVisible();
      expect(missingCalls()[0]).toEqual(["endpoint_password_problem", { configPath: "C:/app/configs/germany.toml" }]);
    });

    // SEC-BIND-01: typing the password approves the server the profile names now, so the field says
    // first that it was changed outside the app.
    it("a server changed outside the app opens the field with a sentence of its own", async () => {
      mockMissing(["changed"]);
      setup({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      expect(editableField()).toHaveValue("");
      expect(screen.getByText(i18n.t("connection.editView.endpoint_changed_help"))).toBeVisible();
      expect(screen.queryByText(helper())).not.toBeInTheDocument();
    });

    it("the editable field is not announced as read-only", async () => {
      mockMissing([true]);
      setup({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      expect(editableField()).toHaveAccessibleName(L.passwordEditAria);
      expect(screen.queryByLabelText(L.passwordAria)).not.toBeInTheDocument();
    });

    it("has the Russian and English helper texts and an editable-field name without «read-only»", () => {
      expect(ru.connection.editView.password_missing_help).toBe(
        "Пароль не найден на этом компьютере. Введите его и сохраните.",
      );
      expect(en.connection.editView.password_missing_help).toBe(
        "The password is not on this computer. Type it and save.",
      );
      expect(ru.connection.editView.password_aria).toBe("Пароль конфигурации");
      expect(en.connection.editView.password_aria).toBe("Configuration password");
    });

    it("on false the field stays masked, disabled and read-only and the eye still reveals", async () => {
      mockMissing([false]);
      const { default: userEvent } = await import("@testing-library/user-event");
      const user = userEvent.setup();
      setup({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(missingCalls()).toHaveLength(1));
      expect(readOnlyField()).toBeDisabled();
      expect(readOnlyField()).toHaveAttribute("readonly");
      expect(readOnlyField()).toHaveValue(MASKED);
      expect(screen.queryByText(helper())).not.toBeInTheDocument();
      await user.click(screen.getByRole("button", { name: L.showPassword }));
      await waitFor(() => expect(readOnlyField()).toHaveValue(REAL_PASSWORD));
    });

    it("on a failed check the field stays read-only", async () => {
      mockMissing(["reject"]);
      setup({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(missingCalls()).toHaveLength(1));
      await new Promise((r) => setTimeout(r, 20));
      expect(readOnlyField()).toBeDisabled();
      expect(readOnlyField()).toHaveAttribute("readonly");
      expect(screen.queryByText(helper())).not.toBeInTheDocument();
    });

    it("a typed password is saved as endpoint.password, then the field is asked about again and locks", async () => {
      mockMissing([true, false]);
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      await user.type(editableField(), TYPED);
      await user.click(await footer().findByRole("button", { name: L.save }));
      await waitFor(() => expect(saveCalls()).toHaveLength(1));
      const sent = (saveCalls()[0][1] as { config: { endpoint: { password?: string } } }).config;
      expect(sent.endpoint.password).toBe(TYPED);
      await waitFor(() => expect(missingCalls()).toHaveLength(2));
      await waitFor(() => expect(readOnlyField()).toBeDisabled());
      expect(readOnlyField()).toHaveAttribute("readonly");
    });

    // 38-08 review: the stash follows every keystroke and an unanswered exit writes it, so a
    // half-typed password would be saved and then locked read-only.
    it("the exit stash never carries a typed password, only the other edits", async () => {
      mockMissing([true]);
      const stashes = () =>
        invokeMock.mock.calls
          .filter(([cmd]) => cmd === "stash_unsaved_connection")
          .map(([, args]) => (args as { draft: { config: { endpoint: Record<string, unknown> } } | null }).draft);
      const { user } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
      await user.type(editableField(), TYPED.slice(0, 3));

      await waitFor(() => expect(stashes().filter(Boolean).length).toBeGreaterThan(0));
      const last = stashes().slice(-1)[0]!;
      expect(last.config.endpoint.has_ipv6).toBe(true);
      for (const draft of stashes()) {
        if (draft) expect("password" in draft.config.endpoint).toBe(false);
      }
      expect(JSON.stringify(stashes())).not.toContain(TYPED.slice(0, 3));
    });

    it("an empty field sends no password at all", async () => {
      mockMissing([true]);
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      await user.click(screen.getByRole("switch", { name: i18n.t("connection.editView.ipv6") }));
      await user.click(await footer().findByRole("button", { name: L.save }));
      await waitFor(() => expect(saveCalls()).toHaveLength(1));
      const sent = (saveCalls()[0][1] as { config: { endpoint: Record<string, unknown> } }).config;
      expect("password" in sent.endpoint).toBe(false);
    });

    it("clearing a typed password removes the key again and the editor is clean", async () => {
      mockMissing([true]);
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      await user.type(editableField(), "x");
      await user.clear(editableField());
      expect(footer().getByRole("button", { name: L.save })).toBeDisabled();
    });

    it("focuses the password field when opened with initialFocus=password", async () => {
      mockMissing([true]);
      setup({ isActiveConfig: false, status: "disconnected", initialFocus: "password" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      await waitFor(() => expect(editableField()).toHaveFocus());
    });

    // 38-08 review: the parent keeps the view mounted for its exit animation, and a reopen inside
    // that window must not reuse the previous «missing» answer.
    it("a reopen starts read-only and waits for a fresh answer", async () => {
      let answerReopen: (problem: string) => void = () => {};
      let asked = 0;
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "read_client_config") return Promise.resolve(noPasswordConfig());
        if (cmd === "endpoint_password_problem") {
          asked += 1;
          if (asked === 1) return Promise.resolve("profile-password-missing");
          return new Promise<string>((resolve) => {
            answerReopen = resolve;
          });
        }
        return Promise.resolve(undefined);
      });
      const { rerender } = setup({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());

      rerender({ isOpen: false });
      rerender({ isOpen: true });

      await waitFor(() => expect(missingCalls()).toHaveLength(2));
      await waitFor(() => expect(readOnlyField()).toBeDisabled());
      expect(screen.queryByLabelText(L.passwordEditAria)).not.toBeInTheDocument();

      await act(async () => answerReopen("profile-password-missing"));
      await waitFor(() => expect(editableField()).toBeEnabled());
    });

    it("does not take focus without the option", async () => {
      mockMissing([true]);
      setup({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      expect(editableField()).not.toHaveFocus();
    });

    it("D-29: the typed password reaches only the save payload (no log, console or snackbar)", async () => {
      const spies = (["log", "info", "warn", "error", "debug"] as const).map((m) =>
        vi.spyOn(console, m).mockImplementation(() => {}),
      );
      mockMissing([true, false]);
      const { user, footer } = await openEditor({ isActiveConfig: false, status: "disconnected" });
      await waitFor(() => expect(editableField()).toBeEnabled());
      await user.type(editableField(), TYPED);
      await user.click(await footer().findByRole("button", { name: L.save }));
      await waitFor(() => expect(saveCalls()).toHaveLength(1));
      await waitFor(() => expect(missingCalls()).toHaveLength(2));

      expectNoSecretLogged(TYPED);
      for (const spy of spies) {
        for (const call of spy.mock.calls) expect(JSON.stringify(call)).not.toContain(TYPED);
      }
      // Only the explicit save carries the value over IPC; the exit stash never does.
      for (const [cmd, args] of invokeMock.mock.calls) {
        if (cmd === "save_client_config") continue;
        expect(JSON.stringify(args ?? null)).not.toContain(TYPED);
      }
      const snack = screen.queryAllByRole("status").map((n) => n.textContent ?? "").join(" ");
      expect(snack).not.toContain(TYPED);
      expect(document.body.textContent ?? "").not.toContain(TYPED);
    });
  });
});
