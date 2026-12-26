import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { act, screen, fireEvent, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import i18n from "../../shared/i18n";
import { SshConnectForm } from "./SshConnectForm";
import { renderWithProviders as render } from "../../test/test-utils";

// The host field's placeholder is an example address; match its shape so the test does not repeat the literal.
const HOST_PLACEHOLDER = /^\d+\.\d+\.\d+\.\d+$/;

/** The next command of the form fails. The line a press writes to the activity log is not one. */
function rejectNextCommand(error: string) {
  const mock = vi.mocked(invoke);
  const before = mock.getMockImplementation() ?? (async () => undefined);
  mock.mockImplementation(async (cmd) => {
    if (cmd === "write_activity_log") return undefined;
    mock.mockImplementation(before);
    throw error;
  });
}

describe("SshConnectForm", () => {
  const onConnect = vi.fn();

  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  function renderForm() {
    return render(<SshConnectForm onConnect={onConnect} />);
  }

  it("renders without crashing", () => {
    renderForm();
    expect(screen.getByText(i18n.t("control.ssh_title"))).toBeInTheDocument();
  });

  it("displays host, port, username, and password fields", () => {
    renderForm();
    expect(screen.getByPlaceholderText(HOST_PLACEHOLDER)).toBeInTheDocument();
    expect(screen.getByPlaceholderText("22")).toBeInTheDocument();
    expect(screen.getByDisplayValue("root")).toBeInTheDocument();
    expect(screen.getByPlaceholderText(/Введите пароль/)).toBeInTheDocument();
  });

  it("marks the address field, where the welcome tour puts the cursor", () => {
    renderForm();
    expect(document.querySelectorAll("[data-server-address]")).toHaveLength(1);
    expect(screen.getByPlaceholderText(HOST_PLACEHOLDER)).toHaveAttribute("data-server-address");
  });

  // WR-06: the eye of the SSH password field is named in the UI language, never in English.
  it("names the password eye in Russian and reports the shown state with aria-pressed", () => {
    renderForm();
    const show = screen.getByRole("button", { name: i18n.t("common.show_password") });
    expect(show).toHaveAccessibleName("Показать пароль");
    fireEvent.click(show);
    expect(screen.getByRole("button", { name: "Показать пароль" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.queryByRole("button", { name: /password/i })).not.toBeInTheDocument();
  });

  it("shows connect button disabled when host is empty", () => {
    renderForm();
    const connectBtn = screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) });
    expect(connectBtn).toBeDisabled();
  });

  it("enables connect button when host and password are filled", () => {
    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: "secret" } });
    const connectBtn = screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) });
    expect(connectBtn).not.toBeDisabled();
  });

  // WR-15 (whole-phase review): the port is range-checked, and the check and the saved record
  // use the same value.
  it.each(["0", "70000"])("blocks the connect for port %s and says why", (value) => {
    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: "secret" } });
    fireEvent.change(screen.getByPlaceholderText("22"), { target: { value } });
    expect(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) })).toBeDisabled();
    expect(screen.getByText(i18n.t("server.config.error_port_range"))).toBeVisible();
  });

  it("checks and saves the same port", async () => {
    vi.mocked(invoke).mockResolvedValue({ installed: true });
    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: "secret" } });
    fireEvent.change(screen.getByPlaceholderText("22"), { target: { value: "02222" } });
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
    await waitFor(() => expect(onConnect).toHaveBeenCalled());
    expect(invoke).toHaveBeenCalledWith("check_server_installation", expect.objectContaining({ port: 2222 }));
    expect(invoke).toHaveBeenCalledWith("save_ssh_credentials", expect.objectContaining({ port: "2222" }));
    expect(onConnect).toHaveBeenCalledWith(expect.objectContaining({ port: "2222" }));
    // The press leaves a line of fixed words: nothing of what was typed.
    expect(vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "write_activity_log").map(([, line]) => line)).toEqual([
      { tag: "USER", message: "server.connect.start", details: "SshConnectForm" },
    ]);
  });

  it("calls invoke and onConnect on successful connect", async () => {
    vi.mocked(invoke).mockResolvedValue({ installed: true });

    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: "secret" } });
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("check_server_installation", expect.objectContaining({ host: "10.0.0.1" }));
    });
    await waitFor(() => {
      expect(onConnect).toHaveBeenCalledWith(
        expect.objectContaining({ host: "10.0.0.1", password: "secret" }),
      );
    });
  });

  it("shows error message when invoke rejects", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_TIMEOUT|10.0.0.1");

    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: "secret" } });
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));

    await waitFor(() => {
      // The snackbar announces errors as role="alert" (it positions itself inline).
      expect(screen.getByRole("alert")).toBeInTheDocument();
    });
    expect(onConnect).not.toHaveBeenCalled();
  });

  it("shows auth segmented control with 2 options", () => {
    renderForm();
    expect(screen.getByRole("button", { name: new RegExp(i18n.t("control.auth_password")) })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /SSH-ключ/ })).toBeInTheDocument();
  });

  it("key mode takes a pasted key or a file", () => {
    renderForm();
    fireEvent.click(screen.getByRole("button", { name: /SSH-ключ/ }));
    expect(screen.getByPlaceholderText("Вставьте ключ (Ctrl+V)")).toBeVisible();
    expect(screen.getByRole("button", { name: new RegExp(i18n.t("control.browse")) })).toBeInTheDocument();
  });

  it("shows security note text", () => {
    renderForm();
    expect(screen.getByText(i18n.t("control.remember"))).toBeInTheDocument();
  });

  it("connect button is disabled in key-file mode with no key selected", () => {
    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.click(screen.getByRole("button", { name: /SSH-ключ/ }));
    const connectBtn = screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) });
    expect(connectBtn).toBeDisabled();
  });

  it("password not required in key mode", () => {
    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    const connectBtn = screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) });
    expect(connectBtn).toBeDisabled();
  });

  it("renders browse button in key mode", () => {
    renderForm();
    fireEvent.click(screen.getByRole("button", { name: /SSH-ключ/ }));
    expect(screen.getByRole("button", { name: new RegExp(i18n.t("control.browse")) })).toBeInTheDocument();
  });

  it("key mode takes a file, shows its name and adds no line under it", async () => {
    vi.mocked(open).mockResolvedValueOnce("D:\\keys\\server_key");
    vi.mocked(invoke).mockImplementation(async (cmd, args) =>
      cmd === "save_ssh_credentials" ? (args as { keyPath: string }).keyPath : { installed: true },
    );
    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.click(screen.getByRole("button", { name: /SSH-ключ/ }));
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.browse")) }));
    expect(await screen.findByDisplayValue("server_key")).toBeVisible();
    // The whole path as a line of its own made the form grow and moved the button under it.
    expect(screen.queryByText("D:\\keys\\server_key")).toBeNull();
    expect(screen.getByTitle("D:\\keys\\server_key")).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
    await waitFor(() => expect(onConnect).toHaveBeenCalled());
    expect(invoke).toHaveBeenCalledWith(
      "check_server_installation",
      expect.objectContaining({ keyPath: "D:\\keys\\server_key", password: "" }),
    );
    expect(onConnect).toHaveBeenCalledWith(expect.objectContaining({ keyPath: "D:\\keys\\server_key" }));
  });

  const PASTED_KEY = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjE\n-----END OPENSSH PRIVATE KEY-----\n";

  /** The form in key mode with an address and a key pasted into the field. */
  function pasteKey(text = PASTED_KEY) {
    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.click(screen.getByRole("button", { name: /SSH-ключ/ }));
    const field = screen.getByLabelText("Приватный ключ");
    fireEvent.paste(field, { clipboardData: { getData: () => text } });
    return field;
  }
  const connectButton = () => screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) });

  it("a pasted key is checked, stored, and only its marker goes to the panel", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd) =>
      cmd === "save_ssh_credentials" ? "stored-key:0123" : { installed: true },
    );
    const field = pasteKey();
    // The field says that the key is there and shows nothing of it.
    expect(field).toHaveValue("Ключ вставлен");
    expect(document.body.innerHTML).not.toContain("b3BlbnNzaC1rZXktdjE");
    fireEvent.click(connectButton());
    await waitFor(() => expect(onConnect).toHaveBeenCalled());
    expect(invoke).toHaveBeenCalledWith(
      "check_server_installation",
      expect.objectContaining({ keyData: PASTED_KEY, password: "" }),
    );
    expect(invoke).toHaveBeenCalledWith(
      "save_ssh_credentials",
      expect.objectContaining({ keyData: PASTED_KEY, keyPath: null, password: "" }),
    );
    expect(onConnect).toHaveBeenCalledWith({
      host: "10.0.0.1",
      port: "22",
      user: "root",
      password: "",
      keyPath: "stored-key:0123",
    });
    // D-29: the key goes to the two commands above and nowhere else.
    const others = vi
      .mocked(invoke)
      .mock.calls.filter(([cmd]) => cmd !== "check_server_installation" && cmd !== "save_ssh_credentials");
    expect(JSON.stringify(others)).not.toContain("b3BlbnNzaC1rZXktdjE");
  });

  it("a pasted key can be taken out, and typing puts nothing in its place", () => {
    const field = pasteKey();
    expect(connectButton()).toBeEnabled();
    fireEvent.change(field, { target: { value: "Ключ вставле" } });
    expect(field).toHaveValue("");
    expect(connectButton()).toBeDisabled();
    fireEvent.change(field, { target: { value: "x" } });
    expect(field).toHaveValue("");
    fireEvent.paste(field, { clipboardData: { getData: () => " \n" } });
    expect(field).toHaveValue("");
  });

  it("the last given key counts: a file replaces a pasted key and the other way round", async () => {
    vi.mocked(open).mockResolvedValueOnce("D:\\keys\\server_key");
    vi.mocked(invoke).mockResolvedValue(null);
    const field = pasteKey();
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.browse")) }));
    await waitFor(() => expect(field).toHaveValue("server_key"));
    fireEvent.click(connectButton());
    await waitFor(() => expect(onConnect).toHaveBeenCalled());
    const checked = vi.mocked(invoke).mock.calls.find(([cmd]) => cmd === "check_server_installation");
    expect(checked?.[1]).toEqual({
      host: "10.0.0.1",
      port: 22,
      user: "root",
      password: "",
      keyPath: "D:\\keys\\server_key",
    });
    fireEvent.paste(field, { clipboardData: { getData: () => PASTED_KEY } });
    expect(field).toHaveValue("Ключ вставлен");
    expect(field).not.toHaveAttribute("title");
  });

  it("a key that could not be stored opens no panel", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd) => {
      if (cmd === "save_ssh_credentials") throw "SSH_SECRET_SAVE_FAILED";
      return { installed: true };
    });
    pasteKey();
    fireEvent.click(connectButton());
    expect(await screen.findByRole("alert")).toBeInTheDocument();
    expect(onConnect).not.toHaveBeenCalled();
  });

  it("displays translated error message on connection failure", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_AUTH_FAILED|root@10.0.0.1");

    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: "wrong" } });
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));

    await waitFor(() => {
      // The snackbar announces errors as role="alert" (it positions itself inline).
      expect(screen.getByRole("alert")).toBeInTheDocument();
    });
  });

  it("clears error when connecting again", async () => {
    rejectNextCommand("SSH_TIMEOUT|10.0.0.1");

    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: "pass" } });

    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
    await waitFor(() => {
      // The snackbar announces errors as role="alert" (it positions itself inline).
      expect(screen.getByRole("alert")).toBeInTheDocument();
    });

    vi.mocked(invoke).mockResolvedValue({ installed: true });
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
    await waitFor(() => {
      expect(onConnect).toHaveBeenCalled();
    });
  });

  it("port input accepts only digits", () => {
    renderForm();
    const portInput = screen.getByPlaceholderText("22");
    fireEvent.change(portInput, { target: { value: "22abc" } });
    // Verify non-digits were stripped by the onChange handler
    expect(portInput).toHaveValue("22");
  });

  it("switches back to password mode from key mode", () => {
    renderForm();
    fireEvent.click(screen.getByRole("button", { name: /SSH-ключ/ }));
    expect(screen.queryByPlaceholderText(/Введите пароль/)).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.auth_password")) }));
    expect(screen.getByPlaceholderText(/Введите пароль/)).toBeInTheDocument();
  });

  it("renders ssh description text", () => {
    renderForm();
    expect(screen.getByText(i18n.t("control.ssh_description"))).toBeInTheDocument();
  });

  it("has default port 22 and user root", () => {
    renderForm();
    expect(screen.getByPlaceholderText("22")).toHaveValue("22");
    expect(screen.getByDisplayValue("root")).toHaveValue("root");
  });

  it("renders server IP and port labels", () => {
    renderForm();
    expect(screen.getByText(i18n.t("labels.server_address"))).toBeInTheDocument();
    expect(screen.getByText(i18n.t("labels.port"))).toBeInTheDocument();
  });

  it("renders username label", () => {
    renderForm();
    expect(screen.getByText(i18n.t("labels.username"))).toBeInTheDocument();
  });
  // ─── FIX-03 (D-09): the login failure never shows raw backend text ───

  function fillAndConnect(password = "secret") {
    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: password } });
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
  }

  it("FIX-03: unknown English failure shows the connect sentence and a copy button, not the raw text", async () => {
    vi.mocked(invoke).mockRejectedValue("kex: algorithm negotiation failed");

    fillAndConnect();

    expect(await screen.findByText("Не удалось подключиться к серверу")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeInTheDocument();
    expect(screen.queryByText(/algorithm negotiation/)).not.toBeInTheDocument();
    expect(onConnect).not.toHaveBeenCalled();
  });

  it("FIX-03: a known SSH code shows its translation", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_AUTH_FAILED|root@10.0.0.1");

    fillAndConnect("wrong");

    expect(await screen.findByText(i18n.t("sshErrors.authFailed"))).toBeInTheDocument();
    expect(screen.queryByText(/root@10\.0\.0\.1/)).not.toBeInTheDocument();
  });

  it("D-29: the typed SSH password never reaches the activity log or the screen", async () => {
    const typed = "Sup3r-Secret-Pw";
    vi.mocked(invoke).mockRejectedValue(`login rejected for ${typed} by the server`);

    fillAndConnect(typed);

    await screen.findByText("Не удалось подключиться к серверу");
    const logged = vi
      .mocked(invoke)
      .mock.calls.filter((c) => c[0] === "write_activity_log")
      .map((c) => JSON.stringify(c[1]));
    expect(logged.length).toBeGreaterThan(0);
    expect(logged.join(" ")).not.toContain(typed);
    expect(document.body.textContent).not.toContain(typed);
  });

  it("D-29: the typed host and SSH user are removed from the copied detail", async () => {
    const typed = { host: "vpn-host.example.net", user: "deploy_user", password: "Sup3r-Secret-Pw" };
    vi.mocked(invoke).mockRejectedValue(
      `kex: ${typed.user}@${typed.host} rejected ${typed.password}: algorithm negotiation failed`,
    );
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });

    renderForm();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: typed.host } });
    fireEvent.change(screen.getByDisplayValue("root"), { target: { value: typed.user } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: typed.password } });
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
    fireEvent.click(await screen.findByRole("button", { name: i18n.t("errors.copy_details") }));

    await waitFor(() => {
      expect(writeText).toHaveBeenCalled();
    });
    const copied = String(writeText.mock.calls[0][0]);
    // The unmatched remainder proves the detail was kept and only the typed values were removed.
    expect(copied).toContain("algorithm negotiation failed");
    for (const value of Object.values(typed)) {
      expect(copied).not.toContain(value);
    }
  });

  // ─── D-12 / H4: a changed server key is explained, never forgotten silently ───

  const FORGET_NAME = () => new RegExp(i18n.t("server.forgetHostKey.button"));
  const forgetCalls = () => vi.mocked(invoke).mock.calls.filter((c) => c[0] === "forget_ssh_host_key");

  // The inline changed-key warning; null when it is not shown.
  const hostKeyWarning = () =>
    screen.queryByText(i18n.t("control.host_key_changed"))?.closest<HTMLElement>('[role="alert"]') ?? null;

  it.each([
    ["SSH_HOST_KEY_CHANGED|10.0.0.1"],
    ["SSH_CONNECT_FAILED|Unknown server key"],
  ])("D-12: %s shows the changed-key warning with a copy button and never forgets the key", async (rejection) => {
    vi.mocked(invoke).mockRejectedValue(rejection);

    fillAndConnect();

    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });
    expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
    expect(forgetCalls()).toHaveLength(0);
    expect(onConnect).not.toHaveBeenCalled();
  });

  // 560 px audit: the error snackbar repeated the inline warning, clamped to three lines, and in a
  // short window it covered the forget button. The inline warning is now the only report.
  it.each([
    ["SSH_HOST_KEY_CHANGED"],
    ["SSH_HOST_KEY_CHANGED|10.0.0.1"],
    ["SSH_CONNECT_FAILED|Unknown server key"],
  ])("D-12: %s raises no snackbar; the inline warning is the one alert", async (rejection) => {
    vi.mocked(invoke).mockRejectedValue(rejection);
    fillAndConnect();

    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });
    expect(screen.getAllByRole("alert")).toEqual([hostKeyWarning()]);
    expect(screen.queryByText(i18n.t("sshErrors.hostKeyChanged"))).not.toBeInTheDocument();
    expect(hostKeyWarning()).toHaveAttribute("aria-live", "assertive");
  });

  it("a declined or unanswered new key says so once, without the changed-key warning", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_NOT_ACCEPTED");
    fillAndConnect();

    await waitFor(() => {
      expect(screen.getByText(i18n.t("sshErrors.hostKeyNotAccepted"))).toBeVisible();
    });
    // Inline, where it stays: whoever went to look the fingerprint up has to find it afterwards.
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(screen.getByRole("alert")).toHaveTextContent(i18n.t("sshErrors.hostKeyNotAccepted"));
    expect(screen.queryByRole("button", { name: FORGET_NAME() })).toBeNull();
    expect(hostKeyWarning()).toBeNull();
    const checks = vi.mocked(invoke).mock.calls.filter((c) => c[0] === "check_server_installation");
    expect(checks).toHaveLength(1);
    expect(forgetCalls()).toHaveLength(0);
    expect(onConnect).not.toHaveBeenCalled();
  });

  it("a file of server keys that cannot be read is explained inline, with the forget button as the way out", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_KNOWN_HOSTS_UNREADABLE");
    fillAndConnect();

    await waitFor(() => {
      expect(screen.getByRole("alert")).toHaveTextContent(i18n.t("control.host_keys_unreadable"));
    });
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(screen.getByRole("button", { name: FORGET_NAME() })).toBeVisible();
    expect(forgetCalls()).toHaveLength(0);
    expect(onConnect).not.toHaveBeenCalled();
  });

  // Post-verification fix: the snackbar clamps an error to three lines, which hid where the
  // forget button is and «do not connect». The full text is shown inline, above the button.
  it.each([
    ["SSH_HOST_KEY_CHANGED|10.0.0.1"],
    ["SSH_CONNECT_FAILED|unknown server key"],
  ])("D-12: %s shows the whole changed-key text unclamped right above the forget button", async (rejection) => {
    vi.mocked(invoke).mockRejectedValue(rejection);
    fillAndConnect();

    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });
    const warning = hostKeyWarning()!;
    expect(warning).toHaveTextContent("Если нет, не подключайтесь.");
    expect(warning.outerHTML).not.toContain("line-clamp");
    const forget = screen.getByRole("button", { name: FORGET_NAME() });
    expect(warning.compareDocumentPosition(forget) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  // The backend returns the bare code with nothing after it (ssh/mod.rs), so the real path has no
  // detail to copy: the inline warning alone must explain the changed key.
  it("D-12: the bare SSH_HOST_KEY_CHANGED code shows the warning without a copy button", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED");
    fillAndConnect();

    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });
    expect(screen.queryByRole("button", { name: i18n.t("errors.copy_details") })).not.toBeInTheDocument();
    expect(forgetCalls()).toHaveLength(0);
    expect(onConnect).not.toHaveBeenCalled();
  });

  it("D-12: a repeated changed-key failure puts a new alert in place so it is announced again", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED");
    fillAndConnect();
    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });
    const first = hostKeyWarning();

    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
    await waitFor(() => {
      expect(hostKeyWarning()).not.toBe(first);
    });
    expect(hostKeyWarning()).toBeVisible();
    expect(screen.getAllByRole("alert")).toHaveLength(1);
  });

  it("D-12: an ordinary connect failure shows the snackbar and no changed-key warning", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_AUTH_FAILED|root@10.0.0.1");
    fillAndConnect();

    expect(await screen.findByRole("alert")).toHaveTextContent(i18n.t("sshErrors.authFailed"));
    expect(hostKeyWarning()).toBeNull();
  });

  // Re-check: kept through every edit, the warning went on saying the key changed for a server the
  // user had since typed, and the forget button beside it forgot that other server's key. It is
  // shown only while the fields name the server that failed; the form is top-anchored, so hiding
  // it moves nothing above it.
  it("D-12: the warning is shown only while the address and port name the server that failed", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED|10.0.0.1");
    fillAndConnect();
    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });
    const hostField = screen.getByPlaceholderText(HOST_PLACEHOLDER);
    const portField = screen.getByPlaceholderText("22");

    fireEvent.change(hostField, { target: { value: "10.0.0.2" } });
    expect(hostKeyWarning()).toBeNull();
    fireEvent.change(hostField, { target: { value: " 10.0.0.1 " } });
    expect(hostKeyWarning()).toBeVisible();
    fireEvent.change(portField, { target: { value: "2222" } });
    expect(hostKeyWarning()).toBeNull();
    // An empty port field means 22, the port that failed.
    fireEvent.change(portField, { target: { value: "" } });
    expect(hostKeyWarning()).toBeVisible();
    expect(forgetCalls()).toHaveLength(0);
  });

  // G-38-15 (owner, 2026-11-10): the forget button belongs to the changed-key warning.
  it("G-38-15: the plain form has no forget button", () => {
    renderForm();
    expect(screen.queryByRole("button", { name: FORGET_NAME() })).toBeNull();
    fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
    fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: "secret" } });
    expect(screen.queryByRole("button", { name: FORGET_NAME() })).toBeNull();
  });

  it("G-38-15: an ordinary connect failure leaves the form without a forget button", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_AUTH_FAILED");
    fillAndConnect();
    await waitFor(() => {
      expect(vi.mocked(invoke)).toHaveBeenCalledWith("check_server_installation", expect.anything());
    });
    expect(screen.queryByRole("button", { name: FORGET_NAME() })).toBeNull();
  });

  it("G-38-15: the forget button appears with the changed-key warning and goes with it", async () => {
    vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED|10.0.0.1");
    fillAndConnect();
    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });
    expect(screen.getByRole("button", { name: FORGET_NAME() })).toBeVisible();

    // Typed to another server the warning is not about: the button goes with it, so it can never
    // forget another server's key.
    const hostField = screen.getByPlaceholderText(HOST_PLACEHOLDER);
    fireEvent.change(hostField, { target: { value: "other-server.example.net" } });
    expect(hostKeyWarning()).toBeNull();
    expect(screen.queryByRole("button", { name: FORGET_NAME() })).toBeNull();

    fireEvent.change(hostField, { target: { value: "10.0.0.1" } });
    expect(screen.getByRole("button", { name: FORGET_NAME() })).toBeVisible();
    expect(forgetCalls()).toHaveLength(0);
  });

  it("D-12: the warning stays while the next attempt runs and goes when it succeeds", async () => {
    rejectNextCommand("SSH_HOST_KEY_CHANGED");
    fillAndConnect();
    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });
    const shown = hostKeyWarning();

    let finishCheck: () => void = () => {};
    vi.mocked(invoke).mockImplementation((cmd: string) =>
      cmd === "check_server_installation"
        ? new Promise<undefined>((resolve) => {
            finishCheck = () => resolve(undefined);
          })
        : Promise.resolve(undefined),
    );
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: new RegExp(i18n.t("control.connecting")) })).toBeDisabled();
    });
    expect(hostKeyWarning()).toBe(shown);

    finishCheck();
    await waitFor(() => {
      expect(onConnect).toHaveBeenCalledOnce();
    });
    expect(hostKeyWarning()).toBeNull();
  });

  // Review: the address or port edited while an attempt ran left a changed-key failure stored for
  // a server no longer in the fields, so nothing was shown. They stay as they are while it runs.
  it("D-12: keeps the address and port as they are while an attempt runs, so its warning shows", async () => {
    let failCheck: (reason: string) => void = () => {};
    vi.mocked(invoke).mockImplementation((cmd: string) =>
      cmd === "check_server_installation"
        ? new Promise<undefined>((_resolve, reject) => {
            failCheck = reject;
          })
        : Promise.resolve(undefined),
    );
    fillAndConnect();
    await waitFor(() => {
      expect(screen.getByRole("button", { name: new RegExp(i18n.t("control.connecting")) })).toBeDisabled();
    });
    const hostField = screen.getByPlaceholderText(HOST_PLACEHOLDER);
    const portField = screen.getByPlaceholderText("22");
    for (const field of [hostField, portField]) {
      expect(field).toBeVisible();
      expect(field).toHaveAttribute("readonly");
      expect(field).toHaveAttribute("aria-disabled", "true");
      // Readable and focusable, unlike a disabled field.
      expect(field).toBeEnabled();
    }
    fireEvent.change(hostField, { target: { value: "10.0.0.2" } });
    fireEvent.change(portField, { target: { value: "2222" } });
    expect(hostField).toHaveValue("10.0.0.1");
    expect(portField).toHaveValue("22");

    failCheck("SSH_HOST_KEY_CHANGED|10.0.0.1");
    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });
    for (const field of [hostField, portField]) {
      expect(field).not.toHaveAttribute("readonly");
      expect(field).not.toHaveAttribute("aria-disabled");
    }
    fireEvent.change(portField, { target: { value: "2222" } });
    expect(portField).toHaveValue("2222");
  });

  it("D-12: a different failure on the next attempt replaces the warning with its snackbar", async () => {
    rejectNextCommand("SSH_HOST_KEY_CHANGED");
    fillAndConnect();
    await waitFor(() => {
      expect(hostKeyWarning()).toBeVisible();
    });

    vi.mocked(invoke).mockRejectedValue("SSH_AUTH_FAILED|root@10.0.0.1");
    fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
    expect(await screen.findByText(i18n.t("sshErrors.authFailed"))).toBeInTheDocument();
    expect(hostKeyWarning()).toBeNull();
  });

  // 444 px column re-check: the reveal parked the forget button where «Подключиться» was, so the
  // second click of a double click forgot the pinned key. Besides the reveal keeping it off that
  // spot, the button ignores clicks for a moment after each new warning.
  describe("the forget button's click guard after a new warning", () => {
    // Plain fake timers: the clock moves only when a test moves it, so a stall on a loaded machine
    // can never arm the button before a check that it is still held off. RTL's waitFor waits on a
    // timer these timers never fire, so each result is flushed by hand instead (settle).
    beforeEach(() => {
      vi.useFakeTimers();
    });

    afterEach(() => {
      vi.useRealTimers();
    });

    const forgetButton = () => screen.getByRole("button", { name: FORGET_NAME() });
    const connectButton = () => screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) });
    // Lets a pending invoke settle and React apply the result, without moving the clock.
    const settle = () => act(() => vi.advanceTimersByTimeAsync(0));
    const passArmDelay = () => act(() => vi.advanceTimersByTimeAsync(1000));

    it("D-12: a click right after the warning appears does nothing; one after the delay forgets the key", async () => {
      rejectNextCommand("SSH_HOST_KEY_CHANGED|10.0.0.1");
      fillAndConnect();
      await settle();
      expect(hostKeyWarning()).toBeVisible();
      vi.mocked(invoke).mockResolvedValue(undefined);

      // The second click of a double click on «Подключиться», landing on the moved button.
      expect(forgetButton()).toHaveAttribute("aria-disabled", "true");
      expect(forgetButton()).toBeEnabled();
      fireEvent.click(forgetButton());
      // Still held off in the last millisecond of the delay.
      await act(() => vi.advanceTimersByTimeAsync(999));
      expect(forgetButton()).toHaveAttribute("aria-disabled", "true");
      fireEvent.click(forgetButton());
      await settle();
      expect(forgetCalls()).toHaveLength(0);
      expect(hostKeyWarning()).toBeVisible();

      await act(() => vi.advanceTimersByTimeAsync(1));
      expect(forgetButton()).not.toHaveAttribute("aria-disabled");
      fireEvent.click(forgetButton());
      await settle();
      expect(hostKeyWarning()).toBeNull();
      expect(forgetCalls()).toEqual([["forget_ssh_host_key", { host: "10.0.0.1", port: 22 }]]);
    });

    it("G-38-15: forgetting the key removes the warning and the button together", async () => {
      rejectNextCommand("SSH_HOST_KEY_CHANGED|10.0.0.1");
      fillAndConnect();
      await settle();
      vi.mocked(invoke).mockResolvedValue(undefined);
      await passArmDelay();
      fireEvent.click(forgetButton());
      await settle();
      expect(forgetCalls()).toEqual([["forget_ssh_host_key", { host: "10.0.0.1", port: 22 }]]);
      expect(hostKeyWarning()).toBeNull();
      expect(screen.queryByRole("button", { name: FORGET_NAME() })).toBeNull();
    });

    it("D-12: the guard keeps the focus on the forget button", async () => {
      vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED|10.0.0.1");
      fillAndConnect();
      await settle();
      expect(hostKeyWarning()).toBeVisible();
      forgetButton().focus();
      expect(forgetButton()).toHaveFocus();
      await passArmDelay();
      expect(forgetButton()).toHaveFocus();
    });

    it("D-12: every new changed-key failure holds the button off again; typing the address back does not", async () => {
      vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED|10.0.0.1");
      fillAndConnect();
      await settle();
      expect(hostKeyWarning()).toBeVisible();
      await passArmDelay();
      expect(forgetButton()).not.toHaveAttribute("aria-disabled");

      // Another server typed and the failed one typed back: the same warning, no new hold.
      const hostField = screen.getByPlaceholderText(HOST_PLACEHOLDER);
      fireEvent.change(hostField, { target: { value: "10.0.0.2" } });
      expect(screen.queryByRole("button", { name: FORGET_NAME() })).toBeNull();
      fireEvent.change(hostField, { target: { value: "10.0.0.1" } });
      expect(hostKeyWarning()).toBeVisible();
      expect(forgetButton()).not.toHaveAttribute("aria-disabled");

      const first = hostKeyWarning();
      fireEvent.click(connectButton());
      await settle();
      expect(hostKeyWarning()).not.toBe(first);
      expect(hostKeyWarning()).toBeVisible();
      expect(forgetButton()).toHaveAttribute("aria-disabled", "true");
      await passArmDelay();
      expect(forgetButton()).not.toHaveAttribute("aria-disabled");
    });

    it("D-12: a warning that comes back after another result is held off too", async () => {
      rejectNextCommand("SSH_HOST_KEY_CHANGED|10.0.0.1");
      fillAndConnect();
      await settle();
      expect(hostKeyWarning()).toBeVisible();
      await passArmDelay();

      rejectNextCommand("SSH_AUTH_FAILED|root@10.0.0.1");
      fireEvent.click(connectButton());
      await settle();
      expect(hostKeyWarning()).toBeNull();

      rejectNextCommand("SSH_HOST_KEY_CHANGED|10.0.0.1");
      fireEvent.click(connectButton());
      await settle();
      expect(hostKeyWarning()).toBeVisible();
      expect(forgetButton()).toHaveAttribute("aria-disabled", "true");
      fireEvent.click(forgetButton());
      await settle();
      expect(forgetCalls()).toHaveLength(0);
    });
  });

  // 560 px audit: inside the panel's overflow-hidden column the form root grew to the form's
  // height, so at the 540 px minimum window the bottom (forget button included) was cut off with
  // no scroll. jsdom does no layout, so the classes that make the inner block scroll stand in.
  it("the form root can shrink to the panel and its inner block scrolls", () => {
    renderForm();
    const scroller = screen.getByRole("heading", { name: i18n.t("control.ssh_title") }).closest(".overflow-y-auto");
    expect(scroller).not.toBeNull();
    expect(scroller!.parentElement!.className).toMatch(/(^|\s)flex-1(\s|$)/);
    expect(scroller!.parentElement!.className).toMatch(/(^|\s)min-h-0(\s|$)/);
    expect(screen.queryByRole("button", { name: FORGET_NAME() })).toBeNull();
  });

  // Re-check at the 800x540 minimum: the warning opened below the visible part of the ~444 px
  // column and nothing scrolled it into view, so the click seemed to do nothing. jsdom does no
  // layout: the boxes below are the ones measured in that column (top 96, 443 px tall, the connect
  // button at 493-529, the warning and the forget button at 545-779 with the forget button at
  // 747-779), and the test reads where the form's own scroller is sent.
  describe("revealing the changed-key warning", () => {
    const box = (top: number, bottom: number) =>
      ({ top, bottom, left: 0, right: 360, x: 0, y: top, width: 360, height: bottom - top, toJSON: () => ({}) }) as DOMRect;
    let scrollTo: ReturnType<typeof vi.fn>;
    let ownScrollTo: PropertyDescriptor | undefined;
    let rects: { view: DOMRect; connect: DOMRect; group: DOMRect; forget: DOMRect; forgetBox: DOMRect };

    beforeEach(() => {
      rects = {
        view: box(96, 539),
        connect: box(493, 529),
        group: box(545, 779),
        forget: box(747, 779),
        forgetBox: box(747, 779),
      };
      vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
        if (this.classList.contains("overflow-y-auto")) return rects.view;
        const text = this.textContent ?? "";
        const isForget = (e: Element | null | undefined) =>
          e?.tagName === "BUTTON" && e.textContent === i18n.t("server.forgetHostKey.button");
        if (this.tagName === "BUTTON" && text === i18n.t("control.connect")) return rects.connect;
        if (isForget(this)) return rects.forget;
        // The forget button's own box: the button and, after a failed forget, the line under it.
        if (isForget(this.firstElementChild)) return rects.forgetBox;
        // The box that holds the warning and, last, the forget button's box.
        if (this.firstElementChild?.getAttribute("role") === "alert" && isForget(this.lastElementChild?.firstElementChild)) {
          return rects.group;
        }
        return box(0, 0);
      });
      scrollTo = vi.fn();
      ownScrollTo = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollTo");
      Object.defineProperty(HTMLElement.prototype, "scrollTo", { value: scrollTo, configurable: true, writable: true });
    });

    afterEach(() => {
      vi.restoreAllMocks();
      if (ownScrollTo) Object.defineProperty(HTMLElement.prototype, "scrollTo", ownScrollTo);
      else delete (HTMLElement.prototype as { scrollTo?: unknown }).scrollTo;
    });

    const scrollerOf = () =>
      screen.getByRole("heading", { name: i18n.t("control.ssh_title") }).closest<HTMLElement>(".overflow-y-auto")!;

    // The scroller's view and the content height the browser would report for the boxes above.
    function sizeScroller(clientHeight: number, scrollHeight: number) {
      const scroller = scrollerOf();
      Object.defineProperty(scroller, "clientHeight", { configurable: true, get: () => clientHeight });
      Object.defineProperty(scroller, "scrollHeight", { configurable: true, get: () => scrollHeight });
    }

    function failOnChangedKey(clientHeight = 443, scrollHeight = 741) {
      vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED");
      fillAndConnect();
      sizeScroller(clientHeight, scrollHeight);
    }

    const overlaps = (a: DOMRect, top: number, bottom: number) => a.top < bottom && a.bottom > top;

    it("scrolls only the form's own scroller by the least distance when the forget button lands clear of connect", async () => {
      // A taller view: the least distance leaves the forget button below the connect button.
      rects.view = box(96, 640);
      failOnChangedKey(544);
      await waitFor(() => {
        expect(scrollTo).toHaveBeenCalledOnce();
      });
      // 779 (forget button bottom) + 16 (margin) - 640 (scroller bottom).
      expect(scrollTo).toHaveBeenCalledWith({ top: 155, behavior: "smooth" });
      expect(scrollTo.mock.contexts[0]).toBe(scrollerOf());
      expect(hostKeyWarning()).toBeVisible();
      expect(hostKeyWarning()).toHaveAttribute("role", "alert");
    });

    // 444 px column re-check: the least distance (256) parked «Забыть ключ сервера» at 491-523, on
    // the spot «Подключиться» had (493-529), so a double click on connect forgot the pinned key.
    it.each([
      // view bottom, content height, expected scroll: above the spot with the whole warning in view,
      // or below it where the form has no room to put it above.
      [539, 741, 294],
      [576, 741, 210],
      // 800x588 measurement: the least distance (215, 211) already misses the spot but leaves the
      // button only 3 or 7 px under it, inside the clearance, so it goes the full 8 px below.
      [580, 741, 210],
      [584, 741, 210],
    ])("keeps the forget button off the connect button's spot (view to %i, content %i): scrolls to %i", async (viewBottom, scrollHeight, expectedTop) => {
      rects.view = box(96, viewBottom);
      failOnChangedKey(viewBottom - 96, scrollHeight);
      await waitFor(() => {
        expect(scrollTo).toHaveBeenCalledOnce();
      });
      expect(scrollTo).toHaveBeenCalledWith({ top: expectedTop, behavior: "smooth" });
      const { connect, forget, view } = rects;
      // Off the spot by at least the clearance (8 px) on either side.
      expect(overlaps(connect, forget.top - expectedTop - 8, forget.bottom - expectedTop + 8)).toBe(false);
      expect(forget.top - expectedTop).toBeGreaterThanOrEqual(view.top);
      expect(forget.bottom - expectedTop).toBeLessThanOrEqual(view.bottom);
    });

    it("gives the content the room it lacks to put the forget button above the spot", async () => {
      // 700 px of content: the forget button cannot go above the spot (294) without 37 px more,
      // and below the spot (210) it would end under the view.
      failOnChangedKey(443, 700);
      await waitFor(() => {
        expect(scrollTo).toHaveBeenCalledOnce();
      });
      expect(scrollTo).toHaveBeenCalledWith({ top: 294, behavior: "smooth" });
      // 294 + 443: the scroller can reach the target.
      expect(scrollerOf().firstElementChild).toHaveStyle({ minHeight: "737px" });
    });

    it("jumps instead of gliding when the system asks for reduced motion", async () => {
      vi.spyOn(window, "matchMedia").mockImplementation(
        (query: string) => ({ matches: query.includes("prefers-reduced-motion"), media: query }) as MediaQueryList,
      );
      failOnChangedKey();
      await waitFor(() => {
        expect(scrollTo).toHaveBeenCalledWith({ top: 294, behavior: "auto" });
      });
    });

    // With the clearance in the spot test, the empty boxes of a form with no layout (all at 0) read
    // as the forget button on the spot and sent a hidden scroller 8 px down.
    it("does not scroll a form that has no layout", async () => {
      const none = box(0, 0);
      rects = { view: none, connect: none, group: none, forget: none, forgetBox: none };
      failOnChangedKey(0, 0);
      await waitFor(() => {
        expect(hostKeyWarning()).toBeVisible();
      });
      expect(scrollTo).not.toHaveBeenCalled();
      expect(scrollerOf().firstElementChild).not.toHaveStyle({ minHeight: "8px" });
    });

    it("does not scroll when the warning already fits", async () => {
      rects = {
        view: box(96, 896),
        connect: box(293, 329),
        group: box(345, 579),
        forget: box(547, 579),
        forgetBox: box(547, 579),
      };
      failOnChangedKey(800, 800);
      await waitFor(() => {
        expect(hostKeyWarning()).toBeVisible();
      });
      expect(scrollTo).not.toHaveBeenCalled();
    });

    // 800x600 measurement: the reveal leaves the forget button just above the scroller's bottom
    // edge, so the line that explains a failed forget opened out of view under it.
    it("brings the line that explains a failed forget into view under the button", async () => {
      vi.useFakeTimers();
      try {
        failOnChangedKey();
        await act(() => vi.advanceTimersByTimeAsync(0));
        expect(scrollTo).toHaveBeenCalledExactlyOnceWith({ top: 294, behavior: "smooth" });
        // Where that reveal put the form: the forget button at 453-485 in a 96-539 view.
        Object.defineProperty(scrollerOf(), "scrollTop", { configurable: true, get: () => 294, set: () => {} });
        await act(() => vi.advanceTimersByTimeAsync(1000));

        vi.mocked(invoke).mockRejectedValue("IO");
        // With the line under it the button's box ends at 571, 32 px under the view.
        rects.forgetBox = box(453, 571);
        fireEvent.click(screen.getByRole("button", { name: FORGET_NAME() }));
        await act(() => vi.advanceTimersByTimeAsync(0));

        expect(screen.getByText(i18n.t("errors.action.forget_host_key"))).toBeVisible();
        // 571 + 16 (margin) - 539 (view bottom) = 48 more.
        expect(scrollTo).toHaveBeenCalledTimes(2);
        expect(scrollTo).toHaveBeenLastCalledWith({ top: 342, behavior: "smooth" });
        expect(scrollTo.mock.contexts[1]).toBe(scrollerOf());
      } finally {
        vi.useRealTimers();
      }
    });

    it("scrolls again on a repeated failure, never while the failed address is typed back", async () => {
      failOnChangedKey();
      await waitFor(() => {
        expect(scrollTo).toHaveBeenCalledOnce();
      });

      const hostField = screen.getByPlaceholderText(HOST_PLACEHOLDER);
      fireEvent.change(hostField, { target: { value: "10.0.0.2" } });
      fireEvent.change(hostField, { target: { value: "10.0.0.1" } });
      expect(hostKeyWarning()).toBeVisible();
      expect(scrollTo).toHaveBeenCalledOnce();

      fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
      await waitFor(() => {
        expect(scrollTo).toHaveBeenCalledTimes(2);
      });
    });
  });

  // G-38-11: the form stood pinned to the top, while 3.2.0 had it in the vertical centre. CSS
  // centring is no answer (the 91 px and 71 px moves above), so the top gap is measured: when the
  // form is first laid out and when its panel changes height, never when a block opens or goes.
  // jsdom does no layout: every box starts at 0, the form's last line (the note) ends at the form's
  // height, and the scroller reports the panel's height.
  describe("centring the form", () => {
    let view: number;
    let resized: (() => void) | undefined;
    const keyMode = () => document.querySelector('[aria-pressed="true"]')?.textContent?.includes("SSH-ключ") ?? false;
    const box = (bottom: number) =>
      ({ top: 0, bottom, left: 0, right: 0, x: 0, y: 0, width: 0, height: bottom, toJSON: () => ({}) }) as DOMRect;

    beforeEach(() => {
      // 487 px tall as it stands, 709 with the changed-key warning. Both login methods are equally
      // tall today; the 629 stands for a method that is not.
      vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
        if (this.textContent !== i18n.t("control.remember")) return box(0);
        if (document.querySelector('[role="alert"]')) return box(709);
        return box(keyMode() ? 629 : 487);
      });
      Object.defineProperty(HTMLElement.prototype, "clientHeight", {
        configurable: true,
        get(this: HTMLElement) {
          return this.classList.contains("overflow-y-auto") ? view : 0;
        },
      });
      resized = undefined;
      vi.stubGlobal(
        "ResizeObserver",
        class {
          constructor(callback: () => void) {
            resized = callback;
          }
          observe() {}
          unobserve() {}
          disconnect() {}
        },
      );
    });

    afterEach(() => {
      vi.restoreAllMocks();
      vi.unstubAllGlobals();
      delete (HTMLElement.prototype as { clientHeight?: unknown }).clientHeight;
    });

    const contentBox = () =>
      screen.getByRole("heading", { name: i18n.t("control.ssh_title") }).closest<HTMLElement>(".overflow-y-auto")!
        .firstElementChild as HTMLElement;

    it("centres the form in a panel it fits", () => {
      view = 804;
      renderForm();
      expect(contentBox().style.paddingTop).toBe("158px");
    });

    it("keeps the 32 px top gap when the form does not fit", () => {
      view = 443;
      renderForm();
      expect(contentBox().style.paddingTop).toBe("");
      expect(contentBox().className).toMatch(/(^|\s)pt-8(\s|$)/);
    });

    it.each([
      [553, "33px"],
      [551, ""],
    ])("leaves the floor unless half the free height is more than 32 px (view %i)", (height, padding) => {
      view = height;
      renderForm();
      expect(contentBox().style.paddingTop).toBe(padding);
    });

    it("centres it again when the panel changes height", () => {
      view = 804;
      renderForm();
      expect(contentBox().style.paddingTop).toBe("158px");
      view = 1004;
      act(() => resized?.());
      expect(contentBox().style.paddingTop).toBe("258px");
      view = 443;
      act(() => resized?.());
      expect(contentBox().style.paddingTop).toBe("");
    });

    // The owner's no-jump rule: a block that opens or goes must not change the gap above it.
    it("keeps the gap when the changed-key warning comes and goes", async () => {
      view = 804;
      vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED");
      fillAndConnect();
      expect(contentBox().style.paddingTop).toBe("158px");
      await waitFor(() => {
        expect(hostKeyWarning()).toBeVisible();
      });
      expect(contentBox().style.paddingTop).toBe("158px");
      fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.2" } });
      expect(hostKeyWarning()).toBeNull();
      expect(contentBox().style.paddingTop).toBe("158px");
    });

    it("keeps the gap when the auth switch changes the form", () => {
      view = 804;
      renderForm();
      expect(contentBox().style.paddingTop).toBe("158px");
      fireEvent.click(screen.getByRole("button", { name: /SSH-ключ/ }));
      expect(keyMode()).toBe(true);
      expect(contentBox().style.paddingTop).toBe("158px");
      fireEvent.click(screen.getByRole("button", { name: /^Пароль$/ }));
      expect(keyMode()).toBe(false);
      expect(contentBox().style.paddingTop).toBe("158px");
    });

    it("centres what is shown when the panel changes height with the warning shown", async () => {
      view = 804;
      vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED");
      fillAndConnect();
      await waitFor(() => {
        expect(hostKeyWarning()).toBeVisible();
      });
      view = 1004;
      act(() => resized?.());
      // floor((1004 - 709) / 2): the form with its warning, as it stands.
      expect(contentBox().style.paddingTop).toBe("147px");
    });

    // Flex alignment and auto margins re-centre on every content change, which is the very move
    // the measured gap avoids; the absence of their classes stands in for the missing layout.
    it("never centres with flex alignment on the scroller", () => {
      view = 804;
      renderForm();
      const scroller = contentBox().parentElement!;
      for (const el of [scroller, scroller.parentElement!]) {
        expect(el.className).not.toMatch(/(^|\s)(justify-center|items-center|my-auto)(\s|$)/);
      }
    });
  });

  // 444 px column measurement: after the reveal the form is scrolled to its end, so when the
  // warning went (forget, another host typed, another failure) the scroller clamped its offset and
  // the fields and «Подключиться» jumped down 123 px. The content keeps the height that holds the
  // offset and gives the room back as the user scrolls up. jsdom does no layout: the form's last
  // line ends at 741 px with the warning and at 519 px without it, and the scroller's offset is
  // clamped the way a browser clamps it, to the content's height (its min-height, if larger) less
  // the view.
  describe("holding the scroll offset", () => {
    let scrollTop: number;
    let clientHeight: number;
    let resized: (() => void) | undefined;

    beforeEach(() => {
      vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
        const formEnd = document.querySelector('[role="alert"]') ? 741 : 519;
        const bottom = this.textContent === i18n.t("control.remember") ? formEnd : 0;
        return { top: 0, bottom, left: 0, right: 0, x: 0, y: 0, width: 0, height: bottom, toJSON: () => ({}) } as DOMRect;
      });
      resized = undefined;
      vi.stubGlobal(
        "ResizeObserver",
        class {
          constructor(callback: () => void) {
            resized = callback;
          }
          observe() {}
          unobserve() {}
          disconnect() {}
        },
      );
    });

    afterEach(() => {
      vi.restoreAllMocks();
      vi.unstubAllGlobals();
    });

    // Renders the form, shows the warning and gives the scroller a view of `height` px scrolled to `top`.
    async function warnedForm(height: number, top: number) {
      scrollTop = top;
      clientHeight = height;
      vi.mocked(invoke).mockRejectedValue("SSH_HOST_KEY_CHANGED");
      fillAndConnect();
      const scroller = screen
        .getByRole("heading", { name: i18n.t("control.ssh_title") })
        .closest<HTMLElement>(".overflow-y-auto")!;
      const content = scroller.firstElementChild as HTMLElement;
      const contentHeight = () =>
        Math.max(document.querySelector('[role="alert"]') ? 741 : 519, parseFloat(content.style.minHeight) || 0);
      Object.defineProperty(scroller, "scrollTop", {
        configurable: true,
        get: () => (scrollTop = Math.max(0, Math.min(scrollTop, contentHeight() - clientHeight))),
        set: (value: number) => {
          scrollTop = value;
        },
      });
      Object.defineProperty(scroller, "clientHeight", { configurable: true, get: () => clientHeight });
      await waitFor(() => {
        expect(hostKeyWarning()).toBeVisible();
      });
      // The observer's first report, with the view's height (jsdom gave the scroller none at mount).
      act(() => resized?.());
      return { scroller, content };
    }

    it("keeps the content tall enough to hold the scroll offset when the warning goes", async () => {
      const { scroller, content } = await warnedForm(443, 219);
      // Scrolled: the content's own height is held for the next render.
      expect(content.style.minHeight).toBe("741px");

      fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.2" } });
      expect(hostKeyWarning()).toBeNull();
      // 219 + 443: the offset stays valid, so nothing on screen moves.
      expect(scroller.scrollTop).toBe(219);
      expect(content.style.minHeight).toBe("662px");

      scrollTop = 0;
      fireEvent.scroll(scroller);
      // Back at the top there is nothing to hold: the content is its own height again.
      expect(content.style.minHeight).toBe("");
    });

    // Review: the hold set max(natural, offset + view) even at the top, so in a window where the
    // form fits the content was stretched to the view and kept that height after the window shrank.
    it("holds nothing at the top, where a form that fits always is", async () => {
      const { scroller, content } = await warnedForm(804, 0);
      expect(content.style.minHeight).toBe("");

      fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.2" } });
      expect(content.style.minHeight).toBe("");

      // Scrolled within a content that fills the view: it holds its own height, no extra room.
      clientHeight = 443;
      scrollTop = 40;
      fireEvent.scroll(scroller);
      expect(content.style.minHeight).toBe("519px");
    });

    it("lets the hold go when the scroller changes height, so the browser clamps the offset", async () => {
      const { scroller, content } = await warnedForm(443, 219);
      fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.2" } });
      expect(content.style.minHeight).toBe("662px");

      // A size report without a height change (a scrollbar coming or going) keeps the hold.
      act(() => resized?.());
      expect(content.style.minHeight).toBe("662px");

      // The window got shorter: the hold made for the 443 px view would leave 63 px of fake scroll
      // range. Let go, the offset is clamped to the content's own end (519 - 380) and held there.
      clientHeight = 380;
      act(() => resized?.());
      expect(scroller.scrollTop).toBe(139);
      expect(content.style.minHeight).toBe("519px");

      // Taller than the content: back at the top, nothing held.
      clientHeight = 600;
      act(() => resized?.());
      expect(scroller.scrollTop).toBe(0);
      expect(content.style.minHeight).toBe("");
    });
  });

  // Re-check: the texts asked to check the new fingerprint without saying where it is shown. It is
  // shown by the first-use dialog (App.tsx, «Новый SSH-сервер»), which the first connect after a
  // forget opens in this form, on the server panel's «Повторить» and in the wizard alike, so every
  // text that asks for the check names that window.
  it.each(["ru", "en"])("D-12: every changed-key text (%s) names the window that shows the new fingerprint", async (lng) => {
    await i18n.changeLanguage(lng);
    const dialogTitle = i18n.t("hostKey.title");
    for (const key of [
      "control.host_key_changed",
      "sshErrors.hostKeyChanged",
      "server.unavailable.hostKeyChanged.body",
      "sshErrors.hostKeyNotAccepted",
      "server.unavailable.hostKeyNotAccepted.body",
      "control.host_keys_unreadable",
      "server.unavailable.hostKeysUnreadable.body",
      "server.forgetHostKey.done",
    ]) {
      expect(i18n.t(key)).toContain(dialogTitle);
    }
    expect(i18n.t("hostKey.message", { host: "vpn.example.com", fingerprint: "SHA256:new-key" })).toContain(
      "SHA256:new-key",
    );
  });

  it("D-12: the changed-key text names the button the user has to press", () => {
    expect(i18n.t("sshErrors.hostKeyChanged")).toContain(`«${i18n.t("server.forgetHostKey.button")}»`);
  });

  // The shared SSH sentence sends the user to «the server connection screen»; on that very screen
  // the warning names the two buttons around it in order, in both languages.
  it.each(["ru", "en"])("D-12: the form's warning (%s) names forget, then connect, and no other screen", async (lng) => {
    await i18n.changeLanguage(lng);
    for (const key of ["control.host_key_changed", "control.host_keys_unreadable"]) {
      const text = i18n.t(key);
      const forget = text.indexOf(i18n.t("server.forgetHostKey.button"));
      const connect = text.indexOf(i18n.t("control.connect"), forget);
      expect(forget).toBeGreaterThan(0);
      expect(connect).toBeGreaterThan(forget);
      expect(text).not.toMatch(/экране подключения|connection screen/);
    }
  });

  // G-38-15: the forget button exists only inside the changed-key warning, so these flows start
  // from a warning. Plain fake timers, as in the click guard tests above.
  describe("forgetting the key from the warning", () => {
    beforeEach(() => {
      vi.useFakeTimers();
    });

    afterEach(() => {
      vi.useRealTimers();
    });

    const settle = () => act(() => vi.advanceTimersByTimeAsync(0));
    // A changed-key warning for 10.0.0.1:22 with the forget button already past its click guard.
    const showWarningAndArm = async () => {
      rejectNextCommand("SSH_HOST_KEY_CHANGED|10.0.0.1");
      fillAndConnect();
      await settle();
      await act(() => vi.advanceTimersByTimeAsync(1000));
    };

    it("D-12: the forget button sits under the warning and is enabled for the server it names", async () => {
      await showWarningAndArm();
      const forget = screen.getByRole("button", { name: FORGET_NAME() });
      expect(forget).toBeVisible();
      expect(forget).toBeEnabled();
      const warning = hostKeyWarning()!;
      expect(warning.compareDocumentPosition(forget) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
      expect(forgetCalls()).toHaveLength(0);
    });

    it("D-12: a click forgets the key of the failed host and port once and says so", async () => {
      rejectNextCommand("SSH_HOST_KEY_CHANGED|10.0.0.1:2222");
      renderForm();
      fireEvent.change(screen.getByPlaceholderText(HOST_PLACEHOLDER), { target: { value: "10.0.0.1" } });
      fireEvent.change(screen.getByPlaceholderText("22"), { target: { value: "2222" } });
      fireEvent.change(screen.getByPlaceholderText(/Введите пароль/), { target: { value: "secret" } });
      fireEvent.click(screen.getByRole("button", { name: new RegExp(i18n.t("control.connect")) }));
      await settle();
      await act(() => vi.advanceTimersByTimeAsync(1000));
      vi.mocked(invoke).mockResolvedValue(undefined);
      fireEvent.click(screen.getByRole("button", { name: FORGET_NAME() }));
      await settle();

      expect(screen.getByText(i18n.t("server.forgetHostKey.done"))).toBeInTheDocument();
      expect(forgetCalls()).toEqual([["forget_ssh_host_key", { host: "10.0.0.1", port: 2222 }]]);
    });

    // 800x600 measurement: the error snackbar stayed until closed and covered the forget button the
    // reveal had left just above the tab bar. The failure is explained on a line under the button.
    it("D-12 / D-29: a rejected forget says why under the button, with no snackbar, and keeps the host out of the detail", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
      await showWarningAndArm();
      vi.mocked(invoke).mockRejectedValue("IO|10.0.0.1");
      const forget = screen.getByRole("button", { name: FORGET_NAME() });
      fireEvent.click(forget);
      await settle();

      const line = screen.getByText(i18n.t("errors.action.forget_host_key")).closest<HTMLElement>('[role="alert"]')!;
      expect(line).toBeVisible();
      expect(forget.parentElement).toContainElement(line);
      // The warning's own alert and this line are the only two; no error snackbar was added.
      expect(screen.getAllByRole("alert")).toHaveLength(2);
      const copyButtons = screen.getAllByRole("button", { name: i18n.t("errors.copy_details") });
      fireEvent.click(copyButtons[copyButtons.length - 1]);
      await settle();
      expect(writeText).toHaveBeenCalled();
      expect(String(writeText.mock.calls[writeText.mock.calls.length - 1][0])).not.toContain("10.0.0.1");
      const logged = vi
        .mocked(invoke)
        .mock.calls.filter((c) => c[0] === "write_activity_log")
        .map((c) => JSON.stringify(c[1]))
        .join(" ");
      expect(logged).not.toContain("10.0.0.1");
    });
  });
});
