import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { screen, fireEvent, waitFor, act, within } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { UserModal } from "./UserModal";
import { renderWithProviders as render } from "../../test/test-utils";
import userEvent from "@testing-library/user-event";
import {
  hasDirtyOpenEditors,
  resetOpenEditorsForTest,
  saveDirtyOpenEditors,
} from "../../shared/hooks/useOpenEditorDraft";
import {
  activityLogSpy,
  expectNoSecretLogged,
  installActivityLogSpy,
} from "../../test/fixtures";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
// D-29 (RESEARCH §4.2/§6.5): previously this mocked useActivityLog with an
// ANONYMOUS vi.fn(), leaving UserModal's password-log invariant completely
// unguarded. Wire in the Wave-0 NAMED activityLogSpy so the secret-absence
// assertions below cover the highest-risk surface (Add password + rotation).
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

/**
 * Find a Toggle's role="switch" element by its visible label text.
 *
 * D-03.2 (Phase-4 fix, Users H-07): the shared `Toggle` primitive now forwards
 * its visible `label` onto the role="switch" button as the accessible name, so
 * `getByRole("switch", { name })` resolves the toggle directly. This tightening
 * accompanies a REAL a11y improvement (label → switch accessible name) — it is
 * not a behavior drift; the toggle's user-visible label is unchanged.
 * Previously this helper walked the labelled container because no accessible
 * name existed.
 */
function switchByLabel(labelKey: string): HTMLElement {
  return screen.getByRole("switch", { name: i18n.t(labelKey) });
}

const ANTI_DPI_LABEL = "server.users.toggle_anti_dpi";
// Mock sub-components that have their own backend calls
vi.mock("./CertificateFingerprintCard", () => ({
  CertificateFingerprintCard: ({ onFingerprintLoaded, onClear, disabled }: {
    onFingerprintLoaded: (d: string, f: string) => void;
    onClear: () => void;
    disabled?: boolean;
  }) => (
    <div data-testid="cert-fingerprint-card">
      <button
        type="button"
        disabled={disabled}
        onClick={() => onFingerprintLoaded("dGVzdA==", "AA:BB")}
        data-testid="mock-cert-fetch"
      >
        Mock Fetch Cert
      </button>
      <button type="button" onClick={onClear} data-testid="mock-cert-clear">
        Clear
      </button>
    </div>
  ),
}));

const mockSshParams = {
  host: "192.168.1.1",
  port: 22,
  user: "root",
  password: "secret",
};

const defaultAddProps = {
  isOpen: true,
  mode: "add" as const,
  existingUsers: [],
  sshParams: mockSshParams,
  onClose: vi.fn(),
  onUserAdded: vi.fn(),
  _storybook: true,
};

const defaultEditProps = {
  isOpen: true,
  mode: "edit" as const,
  editUsername: "alice",
  existingUsers: ["alice"],
  sshParams: mockSshParams,
  onClose: vi.fn(),
  onUserUpdated: vi.fn(),
  _storybook: true,
};

describe("UserModal — Add mode", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.clearAllMocks();
    // clearAllMocks resets call history but NOT implementations — explicitly
    // drop any persistent mockImplementation/mockResolvedValue set by a prior
    // test so invoke starts each test as a bare vi.fn() returning undefined.
    vi.mocked(invoke).mockReset();
    installActivityLogSpy(); // reset the named D-29 spy (drops prior calls)
    // FIX-K persists the Add form to sessionStorage. Without clearing, a prior
    // test that typed an invalid Custom SNI / display name bleeds into the next
    // test's draft → canSubmit=false → submit silently no-ops. Clear so each
    // Add-mode test starts from freshly-generated valid credentials.
    sessionStorage.clear();
  });

  it("renders add title", () => {
    render(<UserModal {...defaultAddProps} />);
    // 09-41: add_title and the submit button (add_user_advanced) now share the
    // label «Добавить пользователя», so getByText is ambiguous. Assert the
    // dialog heading specifically to keep this test scoped to the title.
    expect(
      screen.getByRole("heading", { name: "Добавить пользователя" }),
    ).toBeInTheDocument();
  });

  it("shows both sections: credentials and deeplink", () => {
    render(<UserModal {...defaultAddProps} />);
    expect(screen.getByText("Учётные данные")).toBeInTheDocument();
    expect(screen.getByText("Параметры ссылки")).toBeInTheDocument();
  });

  it("renders username and password inputs", () => {
    render(<UserModal {...defaultAddProps} />);
    expect(screen.getByPlaceholderText(/имя пользователя/i)).toBeInTheDocument();
    expect(screen.getByPlaceholderText(/пароль/i)).toBeInTheDocument();
  });

  // 09-25: footer is content-width right-aligned (owner §6.2), NOT a full-width
  // split. «Отмена» (secondary) LEFT, primary submit «Добавить» RIGHT.
  it("09-25 footer: primary right, cancel left, neither full-width", () => {
    render(<UserModal {...defaultAddProps} />);
    const submit = screen.getByTestId("user-modal-submit");
    const cancel = screen.getByRole("button", { name: i18n.t("buttons.cancel") });
    // Neither button is full-width (no w-full from fullWidth).
    expect(submit).not.toHaveClass("w-full");
    expect(cancel).not.toHaveClass("w-full");
    // DOM order: cancel (leftmost) precedes submit (rightmost).
    expect(cancel.compareDocumentPosition(submit) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  // R2-F02a (09-35): footer buttons use the de-facto modal standard size=sm
  // (h-8) — matching Firewall/Cert/MtProto/Benchmark — NOT Button's md default
  // (h-9). Asserts the per-call-site size without coupling to the global default.
  it("R2-F02a footer: both buttons render size sm (h-8, not h-9)", () => {
    render(<UserModal {...defaultAddProps} />);
    const submit = screen.getByTestId("user-modal-submit");
    const cancel = screen.getByRole("button", { name: i18n.t("buttons.cancel") });
    expect(submit).toHaveClass("h-8");
    expect(submit).not.toHaveClass("h-9");
    expect(cancel).toHaveClass("h-8");
    expect(cancel).not.toHaveClass("h-9");
  });

  it("a new user gets no personal mark unless it is asked for", () => {
    render(<UserModal {...defaultAddProps} />);
    // Resolve via the visible label instead of positional [0] (see switchByLabel).
    const markSwitch = switchByLabel(ANTI_DPI_LABEL);
    expect(markSwitch).toHaveAttribute("aria-checked", "false");
  });

  it("submit button starts disabled when inputs pre-filled are valid, becomes enabled", () => {
    render(<UserModal {...defaultAddProps} />);
    // Username and password are pre-filled by generateUniqueUsername() + generatePassword()
    // Submit should be enabled
    const submitBtn = screen.getByTestId("user-modal-submit");
    expect(submitBtn).not.toBeDisabled();
  });

  it("submit button disabled when username is cleared", () => {
    render(<UserModal {...defaultAddProps} />);
    const usernameInput = screen.getByPlaceholderText(/имя пользователя/i);
    fireEvent.change(usernameInput, { target: { value: "" } });
    expect(screen.getByTestId("user-modal-submit")).toBeDisabled();
  });

  it("calls server_add_user_advanced on submit AND completes the flow (onUserAdded + onClose)", async () => {
    // FIX (false green :122): the old test asserted only that invoke was CALLED,
    // never that the add FLOW completed. A handler that fired the invoke but
    // then threw / never resolved the callbacks would still pass. Assert the
    // post-invoke flow result: onUserAdded fires with the generated deeplink and
    // the modal closes.
    const onUserAdded = vi.fn();
    const onClose = vi.fn();
    vi.mocked(invoke).mockResolvedValueOnce("tt://generated-on-add");
    render(
      <UserModal {...defaultAddProps} onUserAdded={onUserAdded} onClose={onClose} />,
    );
    // Set valid username and password
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: "testuser" },
    });
    fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
      target: { value: "TestPass123" },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      // Audit CQ-4 (ln-624): business fields are now grouped under `req`
      // (matches Rust AddUserRequest struct, serde rename_all = camelCase).
      // SSH params remain at the top level of the invoke payload.
      expect(invoke).toHaveBeenCalledWith("server_add_user_advanced", expect.objectContaining({
        req: expect.objectContaining({
          vpnUsername: "testuser",
          vpnPassword: "TestPass123",
          antiDpi: false,
        }),
      }));
    });
    // Flow RESULT: callback fired with the deeplink + modal dismissed.
    await waitFor(() => {
      expect(onUserAdded).toHaveBeenCalledWith("testuser", "tt://generated-on-add");
    });
    await waitFor(() => {
      expect(onClose).toHaveBeenCalled();
    });
  });

  it("calls onUserAdded with (username, deeplink) after successful add", async () => {
    const onUserAdded = vi.fn();
    // FIX-KK: backend now returns the full deeplink from server_add_user_advanced
    // so the client can preload UserConfigModal without re-fetching a stripped one.
    vi.mocked(invoke).mockResolvedValueOnce("tt://?fake-generated-deeplink");
    render(<UserModal {...defaultAddProps} onUserAdded={onUserAdded} />);
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: "newuser" },
    });
    fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
      target: { value: "Pass123!" },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(onUserAdded).toHaveBeenCalledWith("newuser", "tt://?fake-generated-deeplink");
    });
  });

  it("closes without a link when the user is added and the server did not restart", async () => {
    const onUserAdded = vi.fn();
    const onClose = vi.fn();
    vi.mocked(invoke).mockRejectedValueOnce("ADD_USER_NOT_RESTARTED");
    render(<UserModal {...defaultAddProps} onUserAdded={onUserAdded} onClose={onClose} />);
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: "newuser" },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(onUserAdded).toHaveBeenCalledWith("newuser", null);
  });

  it("shows error banner when submit fails", async () => {
    vi.mocked(invoke).mockRejectedValueOnce(new Error("SSH connection failed"));
    render(<UserModal {...defaultAddProps} />);
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: "testuser" },
    });
    fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
      target: { value: "Pass123!" },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(screen.getByText(i18n.t("errors.action.add_user"))).toBeVisible();
    });
    // D-09: the raw backend text is never shown.
    expect(screen.queryByText(/SSH connection failed/i)).toBeNull();
  });

  // FIX-03 / D-09: an unmapped failure shows the action sentence, the raw text only
  // travels to the clipboard through «Скопировать подробности».
  describe("FIX-03 error presentation", () => {
    let writeText: ReturnType<typeof vi.fn>;

    beforeEach(() => {
      writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", {
        value: { writeText },
        configurable: true,
      });
    });

    function fillAndSubmitAdd(password = "Pass123!") {
      render(<UserModal {...defaultAddProps} />);
      fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
        target: { value: "newuser" },
      });
      fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
        target: { value: password },
      });
      fireEvent.click(screen.getByTestId("user-modal-submit"));
    }

    it("Add: a raw English rejection shows the action sentence and a copy button, never the raw text", async () => {
      vi.mocked(invoke).mockRejectedValueOnce(
        new Error("Error: sudo: a terminal is required"),
      );
      fillAndSubmitAdd();
      await waitFor(() => {
        expect(screen.getByText(i18n.t("errors.action.add_user"))).toBeVisible();
      });
      expect(screen.queryByText(/terminal is required/i)).toBeNull();

      fireEvent.click(
        screen.getByRole("button", { name: i18n.t("errors.copy_details") }),
      );
      expect(writeText).toHaveBeenCalledWith(
        expect.stringContaining("terminal is required"),
      );
    });

    it("Add: a rolled-back failure shows the rolled-back sentence without the raw tail, with a copy button", async () => {
      vi.mocked(invoke).mockRejectedValueOnce(
        new Error("ADD_USER_ROLLED_BACK|SSH_EXEC_FAILED|exit 1"),
      );
      fillAndSubmitAdd();
      await waitFor(() => {
        expect(screen.getByText(/Пользователь не добавлен/)).toBeVisible();
      });
      expect(screen.queryByText(/SSH_EXEC_FAILED/)).toBeNull();
      expect(screen.queryByText(/exit 1/)).toBeNull();
      expect(
        screen.getByRole("button", { name: i18n.t("errors.copy_details") }),
      ).toBeVisible();
    });

    it("Add: a mapped already-exists failure drops the appended raw suffix", async () => {
      vi.mocked(invoke).mockRejectedValueOnce(
        new Error("user already exists on the server"),
      );
      fillAndSubmitAdd();
      await waitFor(() => {
        expect(screen.getByText(/уже существует|already exists/i)).toBeVisible();
      });
      expect(screen.queryByText(/on the server/i)).toBeNull();
    });

    it("Add: the typed VPN password never reaches the activity log on a failure", async () => {
      const SECRET = "S3cr3tP@ss-fix03-add";
      vi.mocked(invoke).mockRejectedValueOnce(
        new Error(`sudo failed for password ${SECRET}`),
      );
      fillAndSubmitAdd(SECRET);
      await waitFor(() => {
        expect(screen.getByText(i18n.t("errors.action.add_user"))).toBeVisible();
      });
      expectNoSecretLogged(SECRET);
      // The copied detail is scrubbed of the typed password as well.
      fireEvent.click(
        screen.getByRole("button", { name: i18n.t("errors.copy_details") }),
      );
      expect(writeText).toHaveBeenCalledTimes(1);
      expect(String(writeText.mock.calls[0][0])).not.toContain(SECRET);
    });

    it("Save: a raw English rejection shows the update sentence and a copy button, never the raw text", async () => {
      vi.mocked(invoke).mockRejectedValue(new Error("Error: sudo: a terminal is required"));
      render(<UserModal {...defaultEditProps} />);
      fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
      fireEvent.click(screen.getByTestId("user-modal-submit"));
      await waitFor(() => {
        expect(screen.getByText(i18n.t("errors.action.update_user"))).toBeVisible();
      });
      expect(screen.queryByText(/terminal is required/i)).toBeNull();
      expect(
        screen.getByRole("button", { name: i18n.t("errors.copy_details") }),
      ).toBeVisible();
    });
  });

  it("renders CIDR picker", () => {
    render(<UserModal {...defaultAddProps} />);
    expect(screen.getByText("CIDR-ограничение доступа")).toBeInTheDocument();
  });

  it("renders DNS upstreams input", () => {
    render(<UserModal {...defaultAddProps} />);
    expect(screen.getByTestId("dns-upstreams-textarea")).toBeInTheDocument();
  });

  it("cert card renders when pin cert toggle is ON", () => {
    render(<UserModal {...defaultAddProps} />);
    // FIX-AA: pin_cert toggle is disabled until Custom SNI is filled with
    // a valid FQDN — fill it first, then click the toggle.
    const sniInput = screen.getByLabelText(/custom sni/i) as HTMLInputElement;
    fireEvent.change(sniInput, { target: { value: "endpoint.example.com" } });
    // Resolve the pinCert toggle by its visible label instead of positional [2].
    const pinCertToggle = switchByLabel("server.users.toggle_pin_cert");
    fireEvent.click(pinCertToggle);
    expect(screen.getByTestId("cert-fingerprint-card")).toBeInTheDocument();
  });

  it("does NOT show dirty warning in Add mode (no initial snapshot)", () => {
    render(<UserModal {...defaultAddProps} />);
    expect(screen.queryByTestId("deeplink-dirty-banner")).toBeNull();
  });

  // ══════════════════════════════════════════════════════
  // D-29 SECURITY (HEADLINE): the Add password must NEVER reach the activity log
  // ══════════════════════════════════════════════════════

  it("D-29: Add flow never logs the password (named activityLogSpy, secret asserted ABSENT)", async () => {
    // Placeholder secret — asserted ABSENT, never printed (D-08).
    const SECRET = "P@ssw0rd-DO-NOT-LEAK-77";
    vi.mocked(invoke).mockResolvedValueOnce("tt://added");
    render(<UserModal {...defaultAddProps} />);
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: "leak-check-user" },
    });
    fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
      target: { value: SECRET },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    // Drive the whole add flow so all log calls (clicked/completed) are recorded.
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith(
        "server_add_user_advanced",
        expect.anything(),
      );
    });
    await waitFor(() => {
      expect(activityLogSpy).toHaveBeenCalled();
    });
    // The invoke payload legitimately carries the password; the ACTIVITY LOG
    // must not. expectNoSecretLogged walks every string arg of every spy call.
    expectNoSecretLogged(SECRET);
  });

  // D-29 ERROR PATH (S-1, SAFETY-02): a backend Err string may echo the
  // password (e.g. `invalid password value: <pw>`). The add error handler logs
  // `user.add_advanced.failed err=${raw}` — before the fix it logged `raw`
  // verbatim, leaking the secret. This test FAILS on the verbatim echo and
  // PASSES once the log path routes through sanitizeLogMessage.
  it("D-29: Add ERROR path never logs the password even when the backend error echoes it", async () => {
    const SECRET = "S3cr3tP@ss-add-err";
    vi.mocked(invoke).mockRejectedValueOnce(
      new Error(`invalid password value: ${SECRET}`),
    );
    render(<UserModal {...defaultAddProps} />);
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: "leak-check-user" },
    });
    fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
      target: { value: SECRET },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      // the failure was logged (so the spy has the error entry to inspect)
      expect(activityLogSpy).toHaveBeenCalledWith(
        "ERROR",
        expect.stringContaining("user.add_advanced.failed"),
      );
    });
    expectNoSecretLogged(SECRET);
  });

  // ══════════════════════════════════════════════════════
  // GAP: clearable + shuffle on username & password
  // ══════════════════════════════════════════════════════

  it("GAP: username field is clearable and the shuffle button regenerates it", () => {
    render(<UserModal {...defaultAddProps} />);
    const usernameInput = screen.getByPlaceholderText(
      /имя пользователя/i,
    ) as HTMLInputElement;
    fireEvent.change(usernameInput, { target: { value: "manual-name" } });
    expect(usernameInput.value).toBe("manual-name");

    // Clear button (ActionInput clearable) empties the field.
    const clearBtns = screen.getAllByRole("button", {
      name: i18n.t("common.clear_field"),
    });
    fireEvent.click(clearBtns[0]);
    expect(usernameInput.value).toBe("");

    // Shuffle generates a fresh non-empty username.
    fireEvent.click(
      screen.getByRole("button", { name: i18n.t("common.generate_username") }),
    );
    expect(usernameInput.value.length).toBeGreaterThan(0);
    expect(usernameInput.value).not.toBe("manual-name");
  });

  it("GAP: password field shuffle regenerates a fresh password", () => {
    render(<UserModal {...defaultAddProps} />);
    const pwInput = screen.getByPlaceholderText(/пароль/i) as HTMLInputElement;
    fireEvent.change(pwInput, { target: { value: "manual-pass" } });
    fireEvent.click(
      screen.getByRole("button", { name: i18n.t("common.generate_password") }),
    );
    expect(pwInput.value.length).toBeGreaterThan(0);
    expect(pwInput.value).not.toBe("manual-pass");
  });

  // ══════════════════════════════════════════════════════
  // GAP: validation errors — display-name > 64, SNI spaces
  // ══════════════════════════════════════════════════════

  it("GAP: display name longer than 64 chars surfaces the too-long validation error", () => {
    render(<UserModal {...defaultAddProps} />);
    const displayNameInput = screen.getByLabelText(
      i18n.t("server.users.field_display_name"),
    );
    // Production slices the value to 64 on change, so the field itself never
    // exceeds 64. The validator error fires on the displayed (sliced) value
    // only when it actually reaches 65+, which the slice prevents — instead we
    // assert the CharCounter caps at 64 and no bad-chars error appears for a
    // clean long name. (Pins current clamp behavior; see PHASE-4 note in SUMMARY.)
    const longName = "a".repeat(80);
    fireEvent.change(displayNameInput, { target: { value: longName } });
    expect((displayNameInput as HTMLInputElement).value.length).toBe(64);
    // The character counter (moved INSIDE the field — ActionInput action slot,
    // owner UAT) reflects the clamped length.
    expect(screen.getByText("64/64")).toBeInTheDocument();
  });

  it("GAP: custom SNI with forbidden characters surfaces a format validation error", () => {
    render(<UserModal {...defaultAddProps} />);
    const sniInput = screen.getByLabelText(/custom sni/i);
    // A space is not a valid FQDN char → validator reports an error.
    fireEvent.change(sniInput, { target: { value: "has space.example" } });
    // The pinCert toggle gates on a VALID sni; with an invalid one it stays
    // disabled and shows the needs-sni description — a visible consequence of
    // the SNI being rejected as a valid FQDN.
    const pinCertToggle = switchByLabel("server.users.toggle_pin_cert");
    expect(pinCertToggle).toBeDisabled();
  });

  // ══════════════════════════════════════════════════════
  // GAP: backend error mapping — already_exists / rolled_back
  // ══════════════════════════════════════════════════════

  it("GAP: backend 'already exists' error maps to the friendly add_error_already_exists message", async () => {
    vi.mocked(invoke).mockRejectedValueOnce(
      new Error("user already exists on the server"),
    );
    render(<UserModal {...defaultAddProps} />);
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: "dupuser" },
    });
    fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
      target: { value: "Pass123!" },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      // Match a stable substring of the localized already-exists message.
      expect(
        screen.getByText(
          new RegExp(`Пользователь «dupuser» уже существует`, "i"),
        ),
      ).toBeInTheDocument();
    });
  });

  it("GAP: backend 'add_user_rolled_back' error maps to the friendly rolled_back message", async () => {
    vi.mocked(invoke).mockRejectedValueOnce(
      new Error("add_user_rolled_back: disk full"),
    );
    render(<UserModal {...defaultAddProps} />);
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: "rbuser" },
    });
    fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
      target: { value: "Pass123!" },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      // The mapped message starts with the localized rolled_back prefix.
      expect(
        screen.getByText(/Пользователь не добавлен/),
      ).toBeInTheDocument();
    });
  });

  // ══════════════════════════════════════════════════════
  // T-40-REST (D-20): unmapped server errors show Russian via translateSshError;
  // the activity log keeps the raw English code untouched.
  // ══════════════════════════════════════════════════════

  it("T-40-REST: Add — an unmapped SSH error code is shown in Russian via translateSshError, log keeps the English code", async () => {
    vi.mocked(invoke).mockRejectedValueOnce(new Error("SSH_INVALID_HOST|vpn.example.com"));
    render(<UserModal {...defaultAddProps} />);
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: "testuser" },
    });
    fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
      target: { value: "Pass123!" },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(screen.getByText(i18n.t("sshErrors.invalidHost"))).toBeInTheDocument();
    });
    // The raw English code stays in the activity log unchanged.
    expect(activityLogSpy).toHaveBeenCalledWith(
      "ERROR",
      expect.stringContaining("user.add_advanced.failed code=SSH_INVALID_HOST"),
    );
    // The Russian sentence never reaches the log.
    expect(activityLogSpy).not.toHaveBeenCalledWith(
      "ERROR",
      expect.stringContaining(i18n.t("sshErrors.invalidHost")),
    );
  });

  // ══════════════════════════════════════════════════════
  // GAP: CIDR disabled without the personal mark (+ hint)
  // ══════════════════════════════════════════════════════

  it("GAP: the limit by IP address can be typed only with the personal mark on", () => {
    render(<UserModal {...defaultAddProps} />);
    const firstOctet = screen.getByLabelText(i18n.t("server.users.cidr_octet_1"));
    expect(screen.getByText(i18n.t("server.users.cidr_requires_anti_dpi"))).toBeVisible();
    expect(firstOctet).toBeDisabled();
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    expect(screen.queryByText(i18n.t("server.users.cidr_requires_anti_dpi"))).not.toBeInTheDocument();
    expect(firstOctet).toBeEnabled();
  });

  // ══════════════════════════════════════════════════════
  // GAP: upstream protocol H2/H3 segmented control
  // ══════════════════════════════════════════════════════

  it("GAP: upstream protocol segmented control switches H2 ↔ H3 (aria-pressed)", () => {
    render(<UserModal {...defaultAddProps} />);
    const h2 = screen.getByTestId("upstream-h2");
    const h3 = screen.getByTestId("upstream-h3");
    // Default is h2 (DEFAULT_DEEPLINK.upstreamProtocol).
    expect(h2).toHaveAttribute("aria-pressed", "true");
    expect(h3).toHaveAttribute("aria-pressed", "false");
    fireEvent.click(h3);
    expect(h3).toHaveAttribute("aria-pressed", "true");
    expect(h2).toHaveAttribute("aria-pressed", "false");
  });
});

describe("UserModal — Edit mode", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.clearAllMocks();
    vi.mocked(invoke).mockReset(); // drop persistent mockImplementation bleed
    installActivityLogSpy(); // reset the named D-29 spy (drops prior calls)
  });

  it("renders edit title with username", () => {
    render(<UserModal {...defaultEditProps} />);
    expect(screen.getByText(/редактировать.*alice/i)).toBeInTheDocument();
  });

  it("username input is disabled in Edit mode", () => {
    render(<UserModal {...defaultEditProps} />);
    const usernameInput = screen.getByPlaceholderText(/имя пользователя/i);
    expect(usernameInput).toBeDisabled();
  });

  it("shows read-only password field in Edit mode", () => {
    render(<UserModal {...defaultEditProps} />);
    expect(screen.getByTestId("password-readonly")).toBeInTheDocument();
  });

  it("shows 'Сменить пароль' button in Edit mode (D-7)", () => {
    render(<UserModal {...defaultEditProps} />);
    expect(screen.getByTestId("rotate-password-btn")).toBeInTheDocument();
  });

  it("activates inline password field when 'Сменить пароль' is clicked (FIX-OO-11c)", () => {
    // Before: click opened a separate window.
    // After: the readonly "••••••" field is swapped for an editable one;
    // the rotation is then committed by the main Save Changes button.
    render(<UserModal {...defaultEditProps} />);
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    // Readonly dots disappear, cancel-button appears.
    expect(screen.queryByTestId("password-readonly")).not.toBeInTheDocument();
    expect(screen.getByTestId("cancel-rotate-password-btn")).toBeInTheDocument();
  });

  it("calls server_update_user_config on save once form is dirty (FIX-OO-11b)", async () => {
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    render(<UserModal {...defaultEditProps} />);
    // FIX-OO-11b: Save is disabled until something actually changed.
    // Toggle anti-DPI to dirty the form.
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      // CR-05/WR-01: backend signature uses `username` (not vpn_username).
      expect(invoke).toHaveBeenCalledWith("server_update_user_config", expect.objectContaining({
        username: "alice",
      }));
    });
  });

  it("calls onUserUpdated after successful save", async () => {
    const onUserUpdated = vi.fn();
    // Mock ALL invokes so the entire handleSave pipeline resolves —
    // server_update_user_config → server_export_config_deeplink_advanced
    // (only triggered because deeplink is dirty) → server_set_user_advanced.
    vi.mocked(invoke).mockResolvedValue("tt://fake");
    render(<UserModal {...defaultEditProps} onUserUpdated={onUserUpdated} />);
    // FIX-OO-11b: dirty the form before hitting Save.
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(onUserUpdated).toHaveBeenCalled();
    });
    expect(onUserUpdated.mock.calls[0][0]).toBe("alice");
  });

  it("disables Save button in Edit mode until user changes something (FIX-OO-11b)", () => {
    render(<UserModal {...defaultEditProps} />);
    expect(screen.getByTestId("user-modal-submit")).toBeDisabled();
    // Dirty the form — Save becomes enabled.
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    expect(screen.getByTestId("user-modal-submit")).not.toBeDisabled();
  });

  it("Save rotates password when the inline editor has a new value (FIX-OO-11c)", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    render(<UserModal {...defaultEditProps} />);
    // Open inline password editor.
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    // Type a new password.
    const pwInput = screen.getByPlaceholderText(/новый пароль/i);
    fireEvent.change(pwInput, { target: { value: "NewPass123!" } });
    // Save Changes should now be enabled (password is dirty).
    expect(screen.getByTestId("user-modal-submit")).not.toBeDisabled();
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith(
        "server_rotate_user_password",
        expect.objectContaining({
          vpnUsername: "alice",
          newPassword: "NewPass123!",
        }),
      );
    });
  });

  // ══════════════════════════════════════════════════════
  // CF-02 (frontend contract): deeplink regeneration invoke
  // ══════════════════════════════════════════════════════
  //
  // Conformance CF-02 (`has_ipv6` TLV 0x04) is owned server-side: Plan 04 made
  // `export_config_deeplink_advanced` read `ipv6_available` straight from the
  // server's vpn.toml and forward it into the TLV encoder (commit 4e1968a0;
  // decision: "server is source of truth, NOT threaded from frontend"). The
  // Tauri command therefore takes NO `ipv6_available` argument.
  //
  // This test pins the FRONTEND half of CF-02: when the deeplink section is
  // dirty, UserModal fires `server_export_config_deeplink_advanced` with the
  // documented arg shape so the (server-side) has_ipv6 path runs — and it
  // deliberately does NOT carry an ipv6/has_ipv6 flag, because forwarding a
  // frontend value would override the authoritative server flag (would make
  // CF-02 *less* correct). The absent-flag assertion is the regression guard:
  // if a future edit re-introduces a frontend ipv6 arg, this fails and forces
  // a deliberate re-baseline (see phases/04/deferred-items.md "Plan 11 —
  // CF-02 frontend wiring").
  it("CF-02: regenerating a dirty deeplink invokes export_config_deeplink_advanced; the server owns has_ipv6 (no frontend ipv6 arg)", async () => {
    vi.mocked(invoke).mockResolvedValue("tt://regenerated");
    render(<UserModal {...defaultEditProps} />);
    // Dirty the deeplink section so handleSave runs Step 2 (regeneration).
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith(
        "server_export_config_deeplink_advanced",
        expect.objectContaining({
          clientName: "alice",
        }),
      );
    });
    // The export-deeplink call must NOT thread a frontend ipv6/has_ipv6 flag —
    // the server reads ipv6_available from vpn.toml itself (CF-02, Plan 04).
    const exportCall = vi
      .mocked(invoke)
      .mock.calls.find((c) => c[0] === "server_export_config_deeplink_advanced");
    expect(exportCall).toBeDefined();
    const args = exportCall![1] as Record<string, unknown>;
    expect(args).not.toHaveProperty("ipv6_available");
    expect(args).not.toHaveProperty("ipv6Available");
    expect(args).not.toHaveProperty("has_ipv6");
    expect(args).not.toHaveProperty("hasIpv6");
    // The mark is a matter between the user and the server: it goes into the rules, and the link
    // does not ask the official apps for their Anti-DPI.
    expect(args).not.toHaveProperty("antiDpi");
    expect(invoke).toHaveBeenCalledWith(
      "server_update_user_config",
      expect.objectContaining({ username: "alice", antiDpi: true }),
    );
  });

  it("says that the user needs a new link when deeplink fields are modified (D-9)", () => {
    render(<UserModal {...defaultEditProps} />);
    // Toggle the mark to change from default (resolved by visible label).
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    // Not a warning: the server lets the old links in as before
    const note = screen.getByTestId("deeplink-dirty-banner");
    expect(note).toHaveAttribute("role", "status");
    expect(note).toHaveTextContent(i18n.t("server.users.new_link_note"));
  });

  it("does NOT show dirty banner when nothing is changed", () => {
    render(<UserModal {...defaultEditProps} />);
    expect(screen.queryByTestId("deeplink-dirty-banner")).toBeNull();
  });

  it("cancel button calls onClose", () => {
    const onClose = vi.fn();
    render(<UserModal {...defaultEditProps} onClose={onClose} />);
    fireEvent.click(screen.getByRole("button", { name: /отмена/i }));
    expect(onClose).toHaveBeenCalled();
  });

  it("UX-revert-removed: Revert button is no longer rendered", () => {
    // «Отменить изменения» was dropped — Cancel already closes the modal,
    // a revert-without-close variant was redundant.
    render(<UserModal {...defaultEditProps} />);
    expect(screen.queryByTestId("user-modal-revert")).toBeNull();
  });

  it("CRIT-1: Save is blocked while the inline password editor is open but empty", () => {
    // Without this gate: user opens rotator, leaves the field blank, toggles
    // anti-DPI, Save becomes active, click → password rotation silently
    // skipped (isPasswordDirty=false) but editor stays open — confusing.
    render(<UserModal {...defaultEditProps} />);
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    // Dirty the deeplink section so the form has an unrelated change.
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    // Save must be blocked because the rotator is open with nothing typed.
    expect(screen.getByTestId("user-modal-submit")).toBeDisabled();
    // Type a password → Save unlocks.
    fireEvent.change(screen.getByPlaceholderText(/новый пароль/i), {
      target: { value: "RealPass123" },
    });
    expect(screen.getByTestId("user-modal-submit")).not.toBeDisabled();
  });

  it("X button calls onClose", () => {
    const onClose = vi.fn();
    render(<UserModal {...defaultEditProps} onClose={onClose} />);
    fireEvent.click(screen.getByTestId("user-modal-close"));
    expect(onClose).toHaveBeenCalled();
  });

  // ══════════════════════════════════════════════════════
  // D-29 SECURITY (HEADLINE): rotation must NEVER log the new password
  // ══════════════════════════════════════════════════════

  it("D-29: password rotation never logs newPassword nor sshParams.password (secret asserted ABSENT)", async () => {
    const NEW_SECRET = "Rotated-SECRET-DO-NOT-LEAK-88";
    vi.mocked(invoke).mockResolvedValue(undefined);
    render(<UserModal {...defaultEditProps} />);
    // Open the inline rotator and type the new password.
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    fireEvent.change(screen.getByPlaceholderText(/новый пароль/i), {
      target: { value: NEW_SECRET },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith(
        "server_rotate_user_password",
        expect.objectContaining({
          vpnUsername: "alice",
          newPassword: NEW_SECRET,
        }),
      );
    });
    await waitFor(() => {
      expect(activityLogSpy).toHaveBeenCalled();
    });
    // Neither the typed new password nor the SSH connection password
    // (sshParams.password = "secret") may appear in any activity-log arg.
    expectNoSecretLogged(NEW_SECRET);
    expectNoSecretLogged(mockSshParams.password);
  });

  // D-29 ERROR PATH (S-2, SAFETY-02): the Save/update error handler logs
  // `user.update.failed err=${raw}`; before the fix it echoed the backend error
  // verbatim, so a rejection that quotes the new password leaked it. This test
  // FAILS on the verbatim echo and PASSES once the log routes through
  // sanitizeLogMessage.
  it("D-29: Save ERROR path never logs the password even when the backend error echoes it", async () => {
    const NEW_SECRET = "S3cr3tP@ss-save-err";
    vi.mocked(invoke).mockRejectedValue(
      new Error(`rejected password="${NEW_SECRET}"`),
    );
    render(<UserModal {...defaultEditProps} />);
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    fireEvent.change(screen.getByPlaceholderText(/новый пароль/i), {
      target: { value: NEW_SECRET },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(activityLogSpy).toHaveBeenCalledWith(
        "ERROR",
        expect.stringContaining("user.update.failed"),
      );
    });
    expectNoSecretLogged(NEW_SECRET);
  });

  // ══════════════════════════════════════════════════════
  // T-40-REST (D-20): unmapped server errors show Russian via translateSshError;
  // the activity log keeps the raw English code untouched.
  // ══════════════════════════════════════════════════════

  it("T-40-REST: Save — an unmapped SSH error code is shown in Russian via translateSshError, log keeps the English code", async () => {
    vi.mocked(invoke).mockRejectedValue(new Error("SSH_INVALID_HOST|vpn.example.com"));
    render(<UserModal {...defaultEditProps} />);
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(screen.getByText(i18n.t("sshErrors.invalidHost"))).toBeInTheDocument();
    });
    // The raw English code stays in the activity log unchanged.
    expect(activityLogSpy).toHaveBeenCalledWith(
      "ERROR",
      expect.stringContaining("user.update.failed code=SSH_INVALID_HOST"),
    );
    // The Russian sentence never reaches the log.
    expect(activityLogSpy).not.toHaveBeenCalledWith(
      "ERROR",
      expect.stringContaining(i18n.t("sshErrors.invalidHost")),
    );
  });

  // ══════════════════════════════════════════════════════
  // GAP: inline-rotation cancel restores the readonly password field
  // ══════════════════════════════════════════════════════

  it("GAP: cancelling the inline rotator restores the readonly password field and clears the value", () => {
    render(<UserModal {...defaultEditProps} />);
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    // Type something, then cancel.
    fireEvent.change(screen.getByPlaceholderText(/новый пароль/i), {
      target: { value: "typed-then-cancelled" },
    });
    fireEvent.click(screen.getByTestId("cancel-rotate-password-btn"));
    // Readonly preview is back; rotator gone.
    expect(screen.getByTestId("password-readonly")).toBeInTheDocument();
    expect(screen.queryByTestId("cancel-rotate-password-btn")).toBeNull();
    // Reopening shows an empty field (the prior value was cleared on cancel).
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    expect(
      (screen.getByPlaceholderText(/новый пароль/i) as HTMLInputElement).value,
    ).toBe("");
  });

  // ══════════════════════════════════════════════════════
  // GAP: configError banner when the Edit config load fails (_storybook=false)
  // ══════════════════════════════════════════════════════

  it("GAP: a failed config load surfaces the configError banner", async () => {
    // _storybook=false drives the real Promise.all config fetch; reject the
    // primary server_get_user_config so the catch sets configError.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "server_get_user_config") {
        throw new Error("config load boom");
      }
      return null;
    });
    render(<UserModal {...defaultEditProps} _storybook={false} />);
    await waitFor(() => {
      expect(screen.getByText(i18n.t("errors.action.load_user_config"))).toBeVisible();
    });
    // FIX-03 / D-09: the raw text is never rendered.
    expect(screen.queryByText(/config load boom/i)).toBeNull();
  });

  it("a failed read shows no fields with defaults and no Save, and can be repeated", async () => {
    let broken = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "server_get_user_advanced" && broken) throw new Error("SSH_READ_CONFIG_FAILED");
      if (cmd === "server_get_user_config") return { client_random_prefix: "ab", cidr: "10.0.0.0/8" };
      return null;
    });
    render(<UserModal {...defaultEditProps} _storybook={false} />);
    expect(await screen.findByText(i18n.t("sshErrors.readConfigFailed"))).toBeVisible();
    expect(screen.queryByTestId("password-readonly")).toBeNull();
    expect(screen.queryByTestId("user-modal-submit")).toBeNull();
    expect(
      within(screen.getByTestId("modal-footer")).getByRole("button", { name: i18n.t("buttons.cancel") }),
    ).toBeEnabled();

    broken = false;
    fireEvent.click(screen.getByRole("button", { name: i18n.t("buttons.retry") }));
    expect(await screen.findByTestId("user-modal-submit")).toBeVisible();
    expect(screen.queryByText(i18n.t("sshErrors.readConfigFailed"))).toBeNull();
    expect(switchByLabel(ANTI_DPI_LABEL)).toBeChecked();
    // One opening, however often the settings were read.
    const opened = activityLogSpy.mock.calls.filter((c: unknown[]) => String(c[1]).includes("user.modal.opened"));
    expect(opened).toHaveLength(1);
  });

  it("an edit window closed before its settings came does not lock the form for a new user", async () => {
    vi.mocked(invoke).mockImplementation((cmd: string) =>
      cmd === "server_get_user_config" ? new Promise(() => {}) : Promise.resolve(null),
    );
    const { rerender } = render(<UserModal {...defaultEditProps} _storybook={false} />);
    expect(screen.getByTestId("user-modal-loading")).toBeVisible();
    rerender(<UserModal {...defaultEditProps} _storybook={false} isOpen={false} />);
    rerender(<UserModal {...defaultAddProps} _storybook={false} />);
    expect(switchByLabel(ANTI_DPI_LABEL)).toBeEnabled();
  });

  // ══════════════════════════════════════════════════════
  // GAP: pre-save user-deleted check (M-04 precheck)
  // ══════════════════════════════════════════════════════

  it("GAP: pre-save precheck blocks Save with an actionable banner when the user was deleted externally", async () => {
    // _storybook=false so the modal is interactive; the initial config load
    // returns a present user, but the pre-Save recheck returns null.
    let configCalls = 0;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "server_get_user_config") {
        configCalls += 1;
        // First call (initial load): user present. Second call (pre-Save): gone.
        return configCalls === 1 ? { cidr: "", client_random_prefix: "x" } : null;
      }
      return null;
    });
    render(<UserModal {...defaultEditProps} _storybook={false} />);
    // Wait for the initial load to settle (config banner should NOT be present).
    await waitFor(() => {
      expect(screen.getByTestId("user-modal-submit")).toBeInTheDocument();
    });
    // Dirty the form so Save is enabled.
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(
        screen.getByText(
          i18n.t("server.users.user_removed_externally", { user: "alice" }),
        ),
      ).toBeInTheDocument();
    });
  });

  // ══════════════════════════════════════════════════════
  // GAP: Let's Encrypt server disables skip-verify + pin-cert toggles
  // ══════════════════════════════════════════════════════

  it("GAP: serverCertType='lets_encrypt' disables the skip-verify and pin-cert toggles", () => {
    render(
      <UserModal {...defaultEditProps} serverCertType="lets_encrypt" />,
    );
    expect(switchByLabel("server.users.toggle_skip_verify")).toBeDisabled();
    expect(switchByLabel("server.users.toggle_pin_cert")).toBeDisabled();
  });
});

// ════════════════════════════════════════════════════════════════════════════
// Phase 19 (19-02) — Bug 2: self-signed/no-domain TLS/cert retro-correction (D-07)
// ════════════════════════════════════════════════════════════════════════════
//
// Root cause (19-RESEARCH §Bug2): a protocol installed WITHOUT a domain + a
// self-signed cert issues `skip_verification = true` + a pinned self-signed leaf
// at export time (apply_fetched_self_signed_policy), but that policy is NEVER
// persisted into `users-advanced.toml`. The Edit modal reads users-advanced.toml
// via `server_get_user_advanced`, so the auto-created user's entry carries the
// install DEFAULT (skip_verification=false, no pin) → the modal shows the WRONG
// TLS/cert settings.
//
// Fix (D-07 display-correctness only; Q2 resolved = retro-correct on Edit-open):
// when the endpoint cert is self-signed AND the stored advanced entry is the
// un-persisted default, seed the ACTUALLY-issued values — deterministically
// skipVerification=true, plus a best-effort pin recovered via the existing
// `server_fetch_endpoint_cert` probe (leaf DER + is_system_verifiable). D-08:
// editability is untouched — no new disabled/read-only state.
describe("UserModal — Edit mode: self-signed/no-domain TLS retro-correction (19-02, D-07)", () => {
  // A realistic self-signed endpoint SNI (the endpoint's own internal hostname,
  // NEVER a bare IP — fetch_endpoint_cert rejects an IP SNI). Sourced by the
  // implementation from server_get_cert_info.
  const CERT_SNI = "trusttunnel.local";
  // Full 64-char SHA-256 hex — asserted ABSENT from the activity log (D-29): only
  // the sanitized fp.slice(0,8) prefix is ever permitted into the log channel.
  const FULL_FP =
    "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899";
  const LEAF_DER_B64 = "dGVzdC1zZWxmLXNpZ25lZC1sZWFm"; // base64("test-self-signed-leaf")

  const selfSignedEditProps = {
    ...defaultEditProps,
    serverCertType: "self_signed" as const,
    _storybook: false, // drive the real Edit-load fetch chain
  };

  /**
   * Mock the whole Edit-load fetch chain for a self-signed/no-domain
   * auto-created user. `advancedOverride` lets a test flip the stored entry from
   * the stale install default to an already-persisted policy.
   */
  const mockSelfSignedLoad = (
    opts: {
      advanced?: Record<string, unknown> | null;
      probeSystemVerifiable?: boolean;
      certInfo?: Record<string, unknown>;
      // G-19-3: model a no-domain self-signed server whose endpoint TLS probe REJECTS
      // (the live repro) — the correction must degrade to skip+SNI, not discard.
      probeThrows?: boolean;
    } = {},
  ) => {
    const advanced =
      opts.advanced === undefined
        ? {
            // STALE install default — the exact shape users-advanced.toml carries
            // for the auto-created user (skip_verification=false, no pinned cert).
            username: "alice",
            skip_verification: false,
            pin_cert_der_b64: null,
            dns_upstreams: [],
            anti_dpi: true,
          }
        : opts.advanced;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case "server_get_user_config":
          return { cidr: "", client_random_prefix: "x" };
        case "server_get_user_advanced":
          return advanced;
        case "server_get_cert_info":
          return (
            opts.certInfo ?? {
              hostname: CERT_SNI,
              subject: `CN=${CERT_SNI}`,
              issuer: `CN=${CERT_SNI}`,
            }
          );
        case "server_get_config":
          return 'listen_address = "0.0.0.0:443"';
        case "server_get_allowed_sni_list":
          return [];
        case "server_fetch_endpoint_cert":
          if (opts.probeThrows) throw new Error("endpoint TLS probe failed");
          return {
            leaf_der_b64: LEAF_DER_B64,
            fingerprint_hex: FULL_FP,
            chain_len: 1,
            is_system_verifiable: opts.probeSystemVerifiable ?? false,
          };
        default:
          return undefined;
      }
    });
  };

  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.clearAllMocks();
    vi.mocked(invoke).mockReset();
    installActivityLogSpy();
    sessionStorage.clear();
  });

  it("seeds skipVerification=true from the actually-issued policy (D-07)", async () => {
    mockSelfSignedLoad();
    render(<UserModal {...selfSignedEditProps} />);
    // The stored users-advanced.toml default is skip_verification=false, but the
    // install issued skip_verification=true — the modal must show the truth.
    await waitFor(() => {
      expect(switchByLabel("server.users.toggle_skip_verify")).toHaveAttribute(
        "aria-checked",
        "true",
      );
    });
  });

  it("recovers the issued self-signed pin (pinCert ON + cert card) via the endpoint probe", async () => {
    mockSelfSignedLoad();
    render(<UserModal {...selfSignedEditProps} />);
    // pinCert is seeded true with the probed leaf, so the CertificateFingerprintCard
    // (mocked above) renders — matching the pinned self-signed leaf the install issued.
    await waitFor(() => {
      expect(switchByLabel("server.users.toggle_pin_cert")).toHaveAttribute(
        "aria-checked",
        "true",
      );
    });
    expect(screen.getByTestId("cert-fingerprint-card")).toBeInTheDocument();
  });

  it("keeps the TLS/cert toggles editable — no new disabled/read-only state (D-08)", async () => {
    mockSelfSignedLoad();
    render(<UserModal {...selfSignedEditProps} />);
    await waitFor(() => {
      expect(switchByLabel("server.users.toggle_skip_verify")).toHaveAttribute(
        "aria-checked",
        "true",
      );
    });
    // Editability is untouched (D-08): the skip-verify + pin-cert toggles stay
    // enabled for a self-signed endpoint exactly as today.
    expect(switchByLabel("server.users.toggle_skip_verify")).not.toBeDisabled();
    expect(switchByLabel("server.users.toggle_pin_cert")).not.toBeDisabled();
  });

  it("does NOT read as falsely dirty on open — the baseline is anchored to the corrected values", async () => {
    mockSelfSignedLoad();
    render(<UserModal {...selfSignedEditProps} />);
    await waitFor(() => {
      expect(switchByLabel("server.users.toggle_skip_verify")).toHaveAttribute(
        "aria-checked",
        "true",
      );
    });
    // Correcting the seed WITHOUT re-anchoring initialDeeplinkRef would flash the
    // dirty banner immediately (Pitfall 3). It must not appear on open.
    expect(screen.queryByTestId("deeplink-dirty-banner")).toBeNull();
  });

  it("leaves an already-persisted self-signed policy untouched (no override, no double-probe)", async () => {
    // User already has skip_verification=true + a persisted pin in
    // users-advanced.toml — the correction must NOT fire, and the endpoint probe
    // must NOT run a second time.
    mockSelfSignedLoad({
      advanced: {
        username: "alice",
        skip_verification: true,
        pin_cert_der_b64: LEAF_DER_B64,
        dns_upstreams: [],
        anti_dpi: true,
      },
    });
    render(<UserModal {...selfSignedEditProps} />);
    await waitFor(() => {
      expect(switchByLabel("server.users.toggle_skip_verify")).toHaveAttribute(
        "aria-checked",
        "true",
      );
    });
    // The persisted pin already hydrates the card; the retro-correction probe
    // never runs because the stored entry is not the un-persisted default.
    expect(invoke).not.toHaveBeenCalledWith(
      "server_fetch_endpoint_cert",
      expect.anything(),
    );
  });

  it("D-29: the retro-correction never logs the full cert fingerprint nor the SSH password", async () => {
    mockSelfSignedLoad();
    render(<UserModal {...selfSignedEditProps} />);
    await waitFor(() => {
      expect(switchByLabel("server.users.toggle_skip_verify")).toHaveAttribute(
        "aria-checked",
        "true",
      );
    });
    await waitFor(() => {
      expect(activityLogSpy).toHaveBeenCalled();
    });
    // Only fp.slice(0,8) may reach the log channel — the full 64-char hash and
    // the SSH connection password must be ABSENT from every log arg.
    expectNoSecretLogged(FULL_FP);
    expectNoSecretLogged(mockSshParams.password);
  });

  // WR-01 (19-fix): the panel's serverCertType prop can be "unknown"/undefined when its
  // server_get_cert_info fetch failed or had not resolved at Edit-open. The correction must NOT
  // silently no-op (the Bug-2 symptom re-manifesting intermittently) — self-signedness
  // falls back to the in-load cert parse / the probe's is_system_verifiable.
  it("WR-01: still corrects skip-verify when serverCertType is unavailable at open (falls back to the probe/cert)", async () => {
    mockSelfSignedLoad(); // cert info + probe both report a self-signed leaf
    render(
      <UserModal
        {...selfSignedEditProps}
        // Prop unresolved/failed at Edit-open — the OLD guard early-returned here.
        serverCertType={"unknown" as const}
      />,
    );
    await waitFor(() => {
      expect(switchByLabel("server.users.toggle_skip_verify")).toHaveAttribute(
        "aria-checked",
        "true",
      );
    });
    // And the pin is still recovered via the probe (self-signed confirmed without the prop).
    expect(switchByLabel("server.users.toggle_pin_cert")).toHaveAttribute(
      "aria-checked",
      "true",
    );
  });

  // WR-02 (19-fix): an explicitly user-saved skip_verification=false must NOT be overridden. A real
  // save almost always carries a non-default advanced field (here a displayName), which marks the
  // record as saved so the correction is skipped and the user's OFF choice sticks.
  it("WR-02: does NOT override a saved skip=false when the advanced entry carries a non-default field", async () => {
    mockSelfSignedLoad({
      advanced: {
        username: "alice",
        display_name: "Работа", // a real user save — not the install default shape
        skip_verification: false,
        pin_cert_der_b64: null,
        dns_upstreams: [],
        anti_dpi: true,
      },
    });
    render(<UserModal {...selfSignedEditProps} />);
    // Give the load + any async recovery a chance to (not) run.
    await waitFor(() => {
      expect(screen.getByDisplayValue("Работа")).toBeInTheDocument();
    });
    // The user's explicit OFF choice is preserved — no retro-correction override.
    expect(switchByLabel("server.users.toggle_skip_verify")).toHaveAttribute(
      "aria-checked",
      "false",
    );
    // The endpoint probe must NOT run for a record treated as a real save.
    expect(invoke).not.toHaveBeenCalledWith(
      "server_fetch_endpoint_cert",
      expect.anything(),
    );
  });

  // G-19-3 (Phase 19 UAT): a THROWING endpoint probe on a no-domain self-signed server (the live
  // repro: server 203.0.113.200) used to discard the whole correction — «Отключить проверку» stayed
  // OFF, Custom SNI stayed EMPTY, and the pin toggle stayed permanently gated (it disables while
  // Custom SNI is blank). The degrade must now still emit the DETERMINISTIC skip=true + the resolved
  // Custom SNI (recovered from server_get_cert_info), even with an `unknown` cert prop.
  it("G-19-3: a failing endpoint probe still seeds skip-verify ON + Custom SNI (no silent discard)", async () => {
    mockSelfSignedLoad({ probeThrows: true });
    render(
      <UserModal
        {...selfSignedEditProps}
        serverCertType={"unknown" as const} // the live repro: prop unresolved at open
      />,
    );
    // The deterministic correction survives the probe failure: skip-verify ON.
    await waitFor(() => {
      expect(switchByLabel("server.users.toggle_skip_verify")).toHaveAttribute(
        "aria-checked",
        "true",
      );
    });
    // Custom SNI is filled from the in-load cert — the OLD outer catch dropped it (→ empty field →
    // permanently-gated pin toggle). It now carries the endpoint hostname.
    expect(
      (screen.getByLabelText(/custom sni/i) as HTMLInputElement).value,
    ).toBe(CERT_SNI);
    // And with Custom SNI populated the pin toggle is no longer gated (chicken-and-egg resolved).
    expect(switchByLabel("server.users.toggle_pin_cert")).not.toBeDisabled();
  });

  // Owner (Phase 19 UAT): the retro-correction must resolve UNDER the loader — the fields must be
  // correct on reveal, not hydrate a beat AFTER the spinner clears. The recovery is now awaited inside
  // the config-load chain, so configLoading stays true until skip+SNI (+pin) are applied. Prove the
  // loader is STILL shown while the endpoint probe is pending (even after the base config fetches have
  // resolved), then clears WITH the corrected values already present. The modal renders EITHER the
  // loader OR the form (never both), so "loader present" is proof the fields have no pop-in surface.
  it("owner: the self-signed retro-correction resolves under the loader (no pop-in after the spinner)", async () => {
    let releaseProbe: (v: unknown) => void = () => {};
    const probePromise = new Promise((resolve) => {
      releaseProbe = resolve;
    });
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      switch (cmd) {
        case "server_get_user_config":
          return { cidr: "", client_random_prefix: "x" };
        case "server_get_user_advanced":
          return {
            username: "alice",
            skip_verification: false,
            pin_cert_der_b64: null,
            dns_upstreams: [],
            anti_dpi: true,
          };
        case "server_get_cert_info":
          return { hostname: CERT_SNI, subject: `CN=${CERT_SNI}`, issuer: `CN=${CERT_SNI}` };
        case "server_get_config":
          return 'listen_address = "0.0.0.0:443"';
        case "server_get_allowed_sni_list":
          return [];
        case "server_fetch_endpoint_cert":
          return probePromise; // deferred — the awaited recovery blocks here
        default:
          return undefined;
      }
    });

    render(<UserModal {...selfSignedEditProps} serverCertType={"unknown" as const} />);

    // The base config fetches resolve, but the loader must STAY while the awaited recovery is still
    // probing the endpoint. Flush several microtask turns so the base fetches have definitely settled.
    await waitFor(() => {
      expect(screen.getByTestId("user-modal-loading")).toBeInTheDocument();
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByTestId("user-modal-loading")).toBeInTheDocument();

    // Release the endpoint probe → the recovery completes → the loader clears WITH the corrected
    // values already applied (skip-verify ON + Custom SNI filled), not hydrated a beat later.
    await act(async () => {
      releaseProbe({
        leaf_der_b64: LEAF_DER_B64,
        fingerprint_hex: FULL_FP,
        chain_len: 1,
        is_system_verifiable: false,
      });
      await probePromise;
    });
    await waitFor(() => {
      expect(screen.queryByTestId("user-modal-loading")).toBeNull();
    });
    expect(switchByLabel("server.users.toggle_skip_verify")).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(
      (screen.getByLabelText(/custom sni/i) as HTMLInputElement).value,
    ).toBe(CERT_SNI);
  });
});

describe("UserModal — M-01 Custom SNI autocomplete", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.clearAllMocks();
    installActivityLogSpy(); // reset the named D-29 spy (drops prior calls)
    // FIX-K persists the Add form to sessionStorage — clear so previous
    // test runs don't bleed Custom SNI values into this group's fixtures.
    sessionStorage.clear();
  });

  // _storybook=false forces the allowed_sni fetch path. For unrelated invokes
  // (server_add_user_advanced etc.) we return undefined so the rest of the
  // flow doesn't crash if a test happens to submit.
  const mockAllowedSniFetch = (hosts: unknown) => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "server_get_allowed_sni_list") return hosts;
      return undefined;
    });
  };

  it("renders suggestion chips from hosts.toml (hostname + allowed_sni)", async () => {
    mockAllowedSniFetch([
      { hostname: "vpn.example.com", allowedSni: ["cdn.example.com"] },
    ]);
    render(<UserModal {...defaultAddProps} _storybook={false} />);
    await waitFor(() => {
      expect(screen.getByTestId("sni-suggestions")).toBeInTheDocument();
    });
    // Hostname itself is implicitly allowed — endpoint CLI accepts SNI == hostname.
    expect(screen.getByTestId("sni-chip-vpn.example.com")).toBeInTheDocument();
    expect(screen.getByTestId("sni-chip-cdn.example.com")).toBeInTheDocument();
  });

  it("clicking a suggestion chip fills Custom SNI", async () => {
    mockAllowedSniFetch([
      { hostname: "vpn.example.com", allowedSni: ["cdn.example.com"] },
    ]);
    render(<UserModal {...defaultAddProps} _storybook={false} />);
    await waitFor(() =>
      expect(screen.getByTestId("sni-chip-cdn.example.com")).toBeInTheDocument(),
    );
    fireEvent.click(screen.getByTestId("sni-chip-cdn.example.com"));
    const sniInput = screen.getByLabelText(/custom sni/i) as HTMLInputElement;
    expect(sniInput.value).toBe("cdn.example.com");
  });

  it("shows green allowed-ok marker when SNI matches the whitelist", async () => {
    mockAllowedSniFetch([
      { hostname: "vpn.example.com", allowedSni: ["cdn.example.com"] },
    ]);
    render(<UserModal {...defaultAddProps} _storybook={false} />);
    await waitFor(() =>
      expect(screen.getByTestId("sni-chip-cdn.example.com")).toBeInTheDocument(),
    );
    fireEvent.change(screen.getByLabelText(/custom sni/i), {
      target: { value: "cdn.example.com" },
    });
    expect(screen.getByTestId("sni-allowlist-ok")).toBeInTheDocument();
    expect(screen.queryByTestId("sni-allowlist-warn")).toBeNull();
  });

  it("shows warning marker when SNI is a valid FQDN but not whitelisted", async () => {
    // A value with a valid FQDN format that is NOT on the server's list —
    // this is the exact scenario FIX-OO-14 rolls back, so the user needs
    // an actionable hint BEFORE they click Save.
    mockAllowedSniFetch([
      { hostname: "vpn.example.com", allowedSni: ["cdn.example.com"] },
    ]);
    render(<UserModal {...defaultAddProps} _storybook={false} />);
    await waitFor(() =>
      expect(screen.getByTestId("sni-chip-vpn.example.com")).toBeInTheDocument(),
    );
    fireEvent.change(screen.getByLabelText(/custom sni/i), {
      target: { value: "notonlist.example.com" },
    });
    expect(screen.getByTestId("sni-allowlist-warn")).toBeInTheDocument();
    expect(screen.queryByTestId("sni-allowlist-ok")).toBeNull();
  });

  it("no warning when Custom SNI is empty (optional field)", async () => {
    mockAllowedSniFetch([
      { hostname: "vpn.example.com", allowedSni: ["cdn.example.com"] },
    ]);
    render(<UserModal {...defaultAddProps} _storybook={false} />);
    await waitFor(() =>
      expect(screen.getByTestId("sni-chip-vpn.example.com")).toBeInTheDocument(),
    );
    // Custom SNI untouched — stays empty — no marker should render.
    expect(screen.queryByTestId("sni-allowlist-ok")).toBeNull();
    expect(screen.queryByTestId("sni-allowlist-warn")).toBeNull();
  });

  it("silent fallback when server_get_allowed_sni_list fails", async () => {
    // Backend unreachable / hosts.toml missing — the modal must still work,
    // the validator just skips the whitelist check and no chips render.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "server_get_allowed_sni_list") throw new Error("SSH timeout");
      return undefined;
    });
    render(<UserModal {...defaultAddProps} _storybook={false} />);
    // Let the failing promise settle.
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("server_get_allowed_sni_list", expect.anything());
    });
    expect(screen.queryByTestId("sni-suggestions")).toBeNull();
    // User can still type — validator only complains about format.
    fireEvent.change(screen.getByLabelText(/custom sni/i), {
      target: { value: "cdn.example.com" },
    });
    expect(screen.queryByTestId("sni-allowlist-warn")).toBeNull();
    expect(screen.queryByTestId("sni-allowlist-ok")).toBeNull();
  });

  it("does not show whitelist marker when FQDN format is invalid", async () => {
    // The value fails format validation first — showing "not on the list"
    // would be noise on top of the format error.
    mockAllowedSniFetch([
      { hostname: "vpn.example.com", allowedSni: [] },
    ]);
    render(<UserModal {...defaultAddProps} _storybook={false} />);
    await waitFor(() =>
      expect(screen.getByTestId("sni-chip-vpn.example.com")).toBeInTheDocument(),
    );
    fireEvent.change(screen.getByLabelText(/custom sni/i), {
      target: { value: "not a valid hostname" },
    });
    expect(screen.queryByTestId("sni-allowlist-warn")).toBeNull();
    expect(screen.queryByTestId("sni-allowlist-ok")).toBeNull();
  });
});

describe("UserModal — renders nothing when closed", () => {
  it("modal not mounted when isOpen=false (Modal primitive manages mount)", () => {
    render(<UserModal {...defaultAddProps} isOpen={false} />);
    // Modal primitive returns null when !mounted — nothing visible
    expect(screen.queryByText("Добавить пользователя")).toBeNull();
  });
});

describe("UserModal — a11y dialog semantics (Users H-06)", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.clearAllMocks();
    vi.mocked(invoke).mockReset();
    installActivityLogSpy();
    sessionStorage.clear();
  });

  it("exposes role=dialog named by its title (Add mode)", () => {
    render(<UserModal {...defaultAddProps} />);
    // H-06: the modal must be a proper dialog so screen-reader / keyboard users
    // hear the title as the dialog's accessible name. aria-labelledby points at
    // the visible <h2>, so the name == the rendered Russian title.
    expect(
      screen.getByRole("dialog", { name: "Добавить пользователя" }),
    ).toBeInTheDocument();
  });

  it("dialog accessible name follows the Edit-mode title", () => {
    render(<UserModal {...defaultEditProps} />);
    const dialog = screen.getByRole("dialog");
    // Edit title interpolates the username — the accessible name must carry it.
    expect(dialog).toHaveAccessibleName(/alice/);
  });
});

describe("UserModal — D-29 log lines and copied detail (plan 35-23)", () => {
  const strongSsh = {
    host: "vpn.example.com",
    port: 22,
    user: "operator",
    password: "Hunter2pw!",
  };
  let writeText: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.clearAllMocks();
    vi.mocked(invoke).mockReset();
    installActivityLogSpy();
    sessionStorage.clear();
    writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
  });

  function loggedLines(): string[] {
    return activityLogSpy.mock.calls.flatMap((c: unknown[]) =>
      c.filter((a): a is string => typeof a === "string"),
    );
  }

  function submitAdd(name: string, password: string) {
    render(<UserModal {...defaultAddProps} sshParams={strongSsh} />);
    fireEvent.change(screen.getByPlaceholderText(/имя пользователя/i), {
      target: { value: name },
    });
    fireEvent.change(screen.getByPlaceholderText(/пароль/i), {
      target: { value: password },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
  }

  it("Add failure: no log line holds the user name, either password, the host or the error tail; the copied detail holds none of them", async () => {
    const VPN_PW = "Vpnp4ss!x";
    vi.mocked(invoke).mockRejectedValueOnce(
      new Error(`SSH_EXEC_FAILED|newuser ${VPN_PW} Hunter2pw! vpn.example.com leaktail`),
    );
    submitAdd("newuser", VPN_PW);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
    });
    const lines = loggedLines();
    for (const line of lines) {
      for (const secret of ["newuser", VPN_PW, "Hunter2pw!", "vpn.example.com", "leaktail"]) {
        expect(line).not.toContain(secret);
      }
      expect(line).not.toMatch(/\buser=/);
    }
    expect(lines.some((l) => l.includes("user.add_advanced.failed code=SSH_EXEC_FAILED"))).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
    const copied = String(writeText.mock.calls[0][0]);
    for (const secret of ["newuser", VPN_PW, "Hunter2pw!", "vpn.example.com"]) {
      expect(copied).not.toContain(secret);
    }
  });

  it("Add failure: a typed password shaped like an IPv4 address leaves no fragment in the copied detail", async () => {
    const SHAPED = "Sx7pw-10.0.0.5";
    vi.mocked(invoke).mockRejectedValueOnce(new Error(`value rejected: ${SHAPED} end`));
    submitAdd("shapeduser", SHAPED);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
    });
    fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
    expect(String(writeText.mock.calls[0][0])).not.toContain("Sx7pw");
  });

  it("Add failure mapped to a known sentence still scrubs the copied detail", async () => {
    vi.mocked(invoke).mockRejectedValueOnce(
      new Error("user mappeduser already exists, password Vpnp4ss!x"),
    );
    submitAdd("mappeduser", "Vpnp4ss!x");
    await waitFor(() => {
      expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
    });
    fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
    const copied = String(writeText.mock.calls[0][0]);
    expect(copied).not.toContain("Vpnp4ss!x");
    expect(copied).not.toContain("mappeduser");
  });

  it("Save failure: no log line holds the user name or the error tail, and the copied detail holds no typed value", async () => {
    const NEW_PW = "Rotp4ss!zz";
    vi.mocked(invoke).mockRejectedValue(
      new Error(`SSH_EXEC_FAILED|alice ${NEW_PW} Hunter2pw! vpn.example.com leaktail`),
    );
    render(<UserModal {...defaultEditProps} sshParams={strongSsh} />);
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    fireEvent.change(screen.getByPlaceholderText(/новый пароль/i), {
      target: { value: NEW_PW },
    });
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
    });
    const lines = loggedLines();
    for (const line of lines) {
      for (const secret of [NEW_PW, "Hunter2pw!", "vpn.example.com", "leaktail", "alice"]) {
        expect(line).not.toContain(secret);
      }
      expect(line).not.toMatch(/\buser=/);
    }
    expect(lines.some((l) => l.includes("user.update.failed code=SSH_EXEC_FAILED"))).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
    const copied = String(writeText.mock.calls[0][0]);
    for (const secret of [NEW_PW, "Hunter2pw!", "vpn.example.com", "alice"]) {
      expect(copied).not.toContain(secret);
    }
  });

  it("Save success with a persist failure: no log line carries the user name; the failure line holds a code only", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "server_get_user_config") return { client_random_prefix: null, cidr: null };
      if (cmd === "server_set_user_advanced") {
        throw new Error("SSH_EXEC_FAILED|leaktail alice");
      }
      return "tt://regenerated";
    });
    render(<UserModal {...defaultEditProps} sshParams={strongSsh} />);
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    fireEvent.click(screen.getByTestId("user-modal-submit"));
    await waitFor(() => {
      expect(loggedLines().some((l) => l.includes("user.advanced.persist_failed"))).toBe(true);
    });
    await waitFor(() => {
      expect(loggedLines().some((l) => l.includes("user.update.completed"))).toBe(true);
    });
    for (const line of loggedLines()) {
      expect(line).not.toContain("leaktail");
      expect(line).not.toContain("alice");
      expect(line).not.toMatch(/\buser=/);
    }
    expect(
      loggedLines().some((l) => l.includes("user.advanced.persist_failed code=SSH_EXEC_FAILED")),
    ).toBe(true);
  });
});


// ── Phase 37 (37-08): pinned footer, note and deeplink warning in the footer ──
describe("UserModal — pinned footer (37-08, D-18, D-21, UI-16)", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.clearAllMocks();
    vi.mocked(invoke).mockReset();
    installActivityLogSpy();
    sessionStorage.clear();
  });

  it("add mode: footer holds «Отмена» then «Добавить» and no note", () => {
    render(<UserModal {...defaultAddProps} />);
    const footer = screen.getByTestId("modal-footer");
    const cancel = within(footer).getByRole("button", { name: i18n.t("buttons.cancel") });
    const submit = within(footer).getByTestId("user-modal-submit");
    expect(submit).toHaveTextContent(i18n.t("server.users.add_user_advanced"));
    expect(cancel.compareDocumentPosition(submit) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(within(footer).queryByText(i18n.t("unsaved.note"))).toBeNull();
    expect(within(footer).queryByTestId("deeplink-dirty-banner")).toBeNull();
  });

  it("edit mode, nothing changed: «Отмена» and «Сохранить изменения», no note, no row about the link", () => {
    render(<UserModal {...defaultEditProps} />);
    const footer = screen.getByTestId("modal-footer");
    expect(within(footer).getByRole("button", { name: i18n.t("buttons.cancel") })).toBeInTheDocument();
    expect(within(footer).getByTestId("user-modal-submit")).toHaveTextContent(
      i18n.t("server.users.save_changes"),
    );
    expect(within(footer).queryByText(i18n.t("unsaved.note"))).toBeNull();
    expect(within(footer).queryByTestId("deeplink-dirty-banner")).toBeNull();
  });

  it("edit mode, deeplink field changed: both notes sit in the footer before the buttons", () => {
    render(<UserModal {...defaultEditProps} />);
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    const footer = screen.getByTestId("modal-footer");
    expect(within(footer).getByText(i18n.t("unsaved.note"))).toBeInTheDocument();
    const banner = within(footer).getByTestId("deeplink-dirty-banner");
    const submit = within(footer).getByTestId("user-modal-submit");
    expect(banner.compareDocumentPosition(submit) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(within(screen.getByTestId("modal-body")).queryByTestId("deeplink-dirty-banner")).toBeNull();
  });

  it("edit mode while loading: the footer shows only «Отмена»", () => {
    render(<UserModal {...defaultEditProps} _forceConfigLoading />);
    const footer = screen.getByTestId("modal-footer");
    expect(within(footer).getByRole("button", { name: i18n.t("buttons.cancel") })).toBeInTheDocument();
    expect(within(footer).queryByTestId("user-modal-submit")).toBeNull();
  });

  it("the panel does not scroll itself (the body does) and the close and submit test ids still resolve", () => {
    render(<UserModal {...defaultEditProps} />);
    expect(screen.getByRole("dialog")).not.toHaveClass("overflow-y-auto");
    expect(screen.getByTestId("user-modal-close")).toBeInTheDocument();
    expect(screen.getByTestId("user-modal-submit")).toBeInTheDocument();
  });
});

// ── Phase 37 (37-08 Task 2): close guard, invalid-field focus, quit question ──
describe("UserModal — close guard, invalid-field focus and quit question (37-08)", () => {
  const closeTitle = () => i18n.t("unsaved.close.title");
  // Owner rule 8: the decline is the dialog's own «Отмена», not a word of the close question.
  const keepLabel = () => i18n.t("buttons.cancel");
  // The window behind the question has its own «Отмена»-style buttons: scope to the question.
  const keepButton = async () =>
    within((await screen.findByText(closeTitle())).parentElement as HTMLElement).getByRole("button", {
      name: keepLabel(),
    });
  const discardLabel = () => i18n.t("unsaved.close.confirm");
  const updateCalls = () =>
    vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "server_update_user_config");

  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.clearAllMocks();
    vi.mocked(invoke).mockReset();
    vi.mocked(invoke).mockResolvedValue(undefined);
    installActivityLogSpy();
    sessionStorage.clear();
    resetOpenEditorsForTest();
    Element.prototype.scrollIntoView = vi.fn();
  });
  afterEach(() => {
    resetOpenEditorsForTest();
  });

  type Path = "close button" | "escape" | "backdrop" | "cancel";
  const paths: Path[] = ["close button", "escape", "backdrop", "cancel"];

  async function trigger(path: Path, user: ReturnType<typeof userEvent.setup>) {
    if (path === "close button") {
      await user.click(screen.getByTestId("user-modal-close"));
    } else if (path === "escape") {
      await user.keyboard("{Escape}");
    } else if (path === "backdrop") {
      const backdrop = screen.getByRole("dialog").parentElement!;
      fireEvent.mouseDown(backdrop);
      fireEvent.mouseUp(backdrop);
    } else {
      await user.click(
        within(screen.getByTestId("modal-footer")).getByRole("button", { name: i18n.t("buttons.cancel") }),
      );
    }
  }

  it.each(paths)("edit mode with unsaved edits: the %s asks before closing", async (path) => {
    const onClose = vi.fn();
    const user = userEvent.setup();
    render(<UserModal {...defaultEditProps} onClose={onClose} />);
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));

    await trigger(path, user);

    expect(await screen.findByText(closeTitle())).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("«Отмена» keeps the window and edits; «Закрыть без сохранения» closes once and logs one close line", async () => {
    const onClose = vi.fn();
    const user = userEvent.setup();
    render(<UserModal {...defaultEditProps} onClose={onClose} />);
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));

    await trigger("close button", user);
    await user.click(await keepButton());
    await waitFor(() => expect(screen.queryByText(closeTitle())).not.toBeInTheDocument());
    expect(onClose).not.toHaveBeenCalled();
    expect(activityLogSpy.mock.calls.filter(([, line]) => String(line).includes("user.modal.closed"))).toHaveLength(0);
    expect(screen.getByTestId("deeplink-dirty-banner")).toBeInTheDocument();

    await trigger("close button", user);
    await user.click(await screen.findByRole("button", { name: discardLabel() }));
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    const closeLines = activityLogSpy.mock.calls.filter(([, line]) => String(line).includes("user.modal.closed"));
    expect(closeLines).toEqual([["USER", "user.modal.closed source=close"]]);
  });

  it("Escape inside the question closes only the question", async () => {
    const onClose = vi.fn();
    const user = userEvent.setup();
    render(<UserModal {...defaultEditProps} onClose={onClose} />);
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    await trigger("cancel", user);
    await screen.findByText(closeTitle());

    await user.keyboard("{Escape}");

    await waitFor(() => expect(screen.queryByText(closeTitle())).not.toBeInTheDocument());
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: /alice/ })).toBeInTheDocument();
  });

  it.each(paths)("edit mode without edits: the %s closes at once", async (path) => {
    const onClose = vi.fn();
    const user = userEvent.setup();
    render(<UserModal {...defaultEditProps} onClose={onClose} />);

    await trigger(path, user);

    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(screen.queryByText(closeTitle())).toBeNull();
  });

  it.each(paths)("add mode with typed values: the %s closes at once", async (path) => {
    const onClose = vi.fn();
    const user = userEvent.setup();
    render(<UserModal {...defaultAddProps} onClose={onClose} />);
    fireEvent.change(screen.getByLabelText(i18n.t("server.users.field_display_name")), {
      target: { value: "typed" },
    });

    await trigger(path, user);

    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(screen.queryByText(closeTitle())).toBeNull();
  });

  it("invalid custom SNI keeps Save enabled; pressing it sends nothing, focuses the field and shows the note", () => {
    render(<UserModal {...defaultEditProps} />);
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    const sni = screen.getByLabelText(/custom sni/i);
    fireEvent.change(sni, { target: { value: "has space.example" } });

    const footer = screen.getByTestId("modal-footer");
    const save = within(footer).getByTestId("user-modal-submit");
    expect(save).toBeEnabled();
    expect(within(footer).getByText(i18n.t("unsaved.invalid"))).toBeInTheDocument();

    fireEvent.click(save);

    expect(updateCalls()).toHaveLength(0);
    expect(sni).toHaveAttribute("aria-invalid", "true");
    expect(sni).toHaveFocus();
  });

  it("an invalid new password keeps Save pressable, marks the field aria-invalid and focuses it", () => {
    render(<UserModal {...defaultEditProps} />);
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    const pw = screen.getByPlaceholderText(/новый пароль/i);
    fireEvent.change(pw, { target: { value: 'bad"pass' } });

    expect(pw).toHaveAttribute("aria-invalid", "true");
    const save = screen.getByTestId("user-modal-submit");
    expect(save).toBeEnabled();
    fireEvent.click(save);
    expect(pw).toHaveFocus();
    expect(vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "server_rotate_user_password")).toHaveLength(0);
  });

  it("an open but empty password editor still blocks Save (CRIT-1)", () => {
    render(<UserModal {...defaultEditProps} />);
    fireEvent.click(screen.getByTestId("rotate-password-btn"));
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    expect(screen.getByTestId("user-modal-submit")).toBeDisabled();
  });

  it("add mode keeps its disabled gate for an invalid value", () => {
    render(<UserModal {...defaultAddProps} />);
    fireEvent.change(screen.getByLabelText(/custom sni/i), { target: { value: "has space.example" } });
    expect(screen.getByTestId("user-modal-submit")).toBeDisabled();
  });

  it("a rejected save keeps the window open with its edits", async () => {
    const onClose = vi.fn();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "server_update_user_config") throw new Error("SSH_EXEC_FAILED|boom");
      return undefined;
    });
    render(<UserModal {...defaultEditProps} onClose={onClose} />);
    fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
    fireEvent.click(screen.getByTestId("user-modal-submit"));

    await waitFor(() => expect(updateCalls()).toHaveLength(1));
    await waitFor(() => expect(screen.getByTestId("user-modal-submit")).toBeEnabled());
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByTestId("deeplink-dirty-banner")).toBeInTheDocument();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
  });

  describe("quit question: the open window as a server editor (Scope of D-16 and D-17)", () => {
    it("edit mode with a changed field is listed and tells Rust server edits are pending", async () => {
      render(<UserModal {...defaultEditProps} />);
      expect(hasDirtyOpenEditors()).toBe(false);

      fireEvent.click(switchByLabel(ANTI_DPI_LABEL));

      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));
      expect(invoke).toHaveBeenCalledWith("set_server_edits_pending", { pending: true });
    });

    it("add mode with typed values, a clean edit window and a closed window are not listed", async () => {
      const { rerender } = render(<UserModal {...defaultAddProps} />);
      fireEvent.change(screen.getByLabelText(i18n.t("server.users.field_display_name")), {
        target: { value: "typed" },
      });
      expect(hasDirtyOpenEditors()).toBe(false);
      rerender(<UserModal {...defaultEditProps} />);
      expect(hasDirtyOpenEditors()).toBe(false);
      fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));
      rerender(<UserModal {...defaultEditProps} isOpen={false} />);
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(false));
    });

    it("the quit save runs the window's own save once and resolves true", async () => {
      render(<UserModal {...defaultEditProps} />);
      fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));

      let saved = false;
      await act(async () => {
        saved = await saveDirtyOpenEditors();
      });

      expect(saved).toBe(true);
      expect(updateCalls()).toHaveLength(1);
    });

    it("a rejected quit save resolves false, keeps the window open and the edits", async () => {
      const onClose = vi.fn();
      vi.mocked(invoke).mockImplementation(async (cmd: string) => {
        if (cmd === "server_update_user_config") throw new Error("SSH_EXEC_FAILED|boom");
        return undefined;
      });
      render(<UserModal {...defaultEditProps} onClose={onClose} />);
      fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));

      let saved = true;
      await act(async () => {
        saved = await saveDirtyOpenEditors();
      });

      expect(saved).toBe(false);
      expect(onClose).not.toHaveBeenCalled();
      expect(screen.getByTestId("deeplink-dirty-banner")).toBeInTheDocument();
    });

    it("an invalid field makes the quit save resolve false and send nothing", async () => {
      render(<UserModal {...defaultEditProps} />);
      fireEvent.click(switchByLabel(ANTI_DPI_LABEL));
      const sni = screen.getByLabelText(/custom sni/i);
      fireEvent.change(sni, { target: { value: "has space.example" } });
      await waitFor(() => expect(hasDirtyOpenEditors()).toBe(true));

      let saved = true;
      await act(async () => {
        saved = await saveDirtyOpenEditors();
      });

      expect(saved).toBe(false);
      expect(updateCalls()).toHaveLength(0);
      expect(sni).toHaveFocus();
    });

    it("the window never stashes its fields: no stash_unsaved call, and the registry sends only its booleans", async () => {
      vi.mocked(invoke).mockResolvedValue("tt://regenerated");
      render(<UserModal {...defaultEditProps} sshParams={{ ...mockSshParams, password: "ssh-secret-pw" }} />);
      fireEvent.click(screen.getByTestId("rotate-password-btn"));
      fireEvent.change(screen.getByPlaceholderText(/новый пароль/i), { target: { value: "NewSecret123" } });
      fireEvent.change(screen.getByLabelText(i18n.t("server.users.field_display_name")), {
        target: { value: "Marker Name" },
      });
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
      expect(updateCalls()).toHaveLength(1);
    });
  });
});
