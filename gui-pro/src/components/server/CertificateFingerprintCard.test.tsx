import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { CertificateFingerprintCard } from "./CertificateFingerprintCard";
import { renderWithProviders as render } from "../../test/test-utils";
import {
  activityLogSpy,
  installActivityLogSpy,
  expectNoSecretLogged,
} from "../../test/fixtures";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
// Wire the SHARED named D-29 spy (instead of an anonymous vi.fn()) so the
// full-fingerprint-absent assertion can inspect what reached the activity log.
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

const mockSshParams = {
  host: "192.168.1.1",
  port: 22,
  user: "root",
  password: "secret",
};

const defaultProps = {
  sshParams: mockSshParams,
  onFingerprintLoaded: vi.fn(),
  onClear: vi.fn(),
};

/**
 * Command-aware invoke mock. FIX-O added a mount-time `server_get_config` call
 * for auto-detecting the TLS port — if tests used `mockResolvedValueOnce` it
 * would be consumed by the unrelated auto-detect roundtrip instead of the
 * `server_fetch_endpoint_cert` call under test. This helper lets a test wire
 * per-command responses without worrying about call ordering.
 */
function mockInvokeByCommand(
  overrides: Record<string, unknown | Error> = {},
): void {
  vi.mocked(invoke).mockImplementation(async (cmd: string) => {
    if (cmd in overrides) {
      const v = overrides[cmd];
      if (v instanceof Error) throw v;
      return v;
    }
    if (cmd === "server_get_config") return "";
    return undefined;
  });
}

describe("CertificateFingerprintCard", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.clearAllMocks();
    installActivityLogSpy(); // reset shared D-29 spy call history
    // Default: auto-detect returns empty so port stays at 443.
    mockInvokeByCommand();
  });

  it("renders fetch button in idle state", () => {
    render(<CertificateFingerprintCard {...defaultProps} />);
    expect(screen.getByTestId("cert-fetch-btn")).toBeInTheDocument();
  });

  it("renders loading state via _forceLoading prop", () => {
    render(<CertificateFingerprintCard {...defaultProps} _forceLoading />);
    expect(screen.getByText(/загрузка сертификата/i)).toBeInTheDocument();
    expect(screen.queryByTestId("cert-fetch-btn")).toBeNull();
  });

  it("renders error state via _forceError prop with copyable details", () => {
    render(
      <CertificateFingerprintCard
        {...defaultProps}
        _forceError={{ text: "Connection refused", detail: "tcp connect timed out" }}
      />,
    );
    expect(screen.getByText("Connection refused")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
    expect(screen.queryByText("tcp connect timed out")).toBeNull();
    // Retry button should appear
    expect(screen.getByRole("button", { name: /попробовать снова/i })).toBeInTheDocument();
  });

  it("renders fingerprint state via _forceFingerprint prop", () => {
    const fp = "AA:BB:CC:DD:EE:FF:00:11";
    render(<CertificateFingerprintCard {...defaultProps} _forceFingerprint={fp} />);
    expect(screen.getByTestId("cert-fingerprint-value")).toHaveTextContent(fp);
  });

  it("CRIT-2: hydrates success state from initialFingerprint without re-probing", () => {
    // This is what the Edit modal does on reopen — it already has the saved
    // pin from users-advanced.toml, the card should skip the idle state and
    // surface SHA-256 + Отвязать/Обновить straight away.
    const fp = "11:22:33:44:55:66:77:88";
    render(
      <CertificateFingerprintCard
        {...defaultProps}
        initialFingerprint={fp}
        initialDerB64="MAMBAgM="
      />,
    );
    expect(screen.getByTestId("cert-fingerprint-value")).toHaveTextContent(fp);
    // Idle «Загрузить» gone, success-state actions visible.
    // UX-cert-refresh-removed: только «Отвязать» осталась.
    expect(screen.queryByTestId("cert-fetch-btn")).toBeNull();
    expect(screen.getByTestId("cert-unpin-btn")).toBeInTheDocument();
    expect(screen.queryByTestId("cert-refresh-btn")).toBeNull();
  });

  it("calls server_fetch_endpoint_cert with correct params on fetch click", async () => {
    mockInvokeByCommand({
      server_fetch_endpoint_cert: {
        leaf_der_b64: "dGVzdA==",
        fingerprint_hex: "DE:AD:BE:EF",
        chain_len: 2,
      },
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("server_fetch_endpoint_cert", expect.objectContaining({
        host: "192.168.1.1",
        port: 22,
      }));
    });
  });

  it("calls onFingerprintLoaded after successful fetch", async () => {
    const onFingerprintLoaded = vi.fn();
    mockInvokeByCommand({
      server_fetch_endpoint_cert: {
        leaf_der_b64: "dGVzdA==",
        fingerprint_hex: "DE:AD:BE:EF",
        chain_len: 1,
        // FIX-OO-7: probe now returns is_system_verifiable; default false
        // means self-signed / untrusted — callback gets `false`.
        is_system_verifiable: false,
      },
    });
    render(<CertificateFingerprintCard {...defaultProps} onFingerprintLoaded={onFingerprintLoaded} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(onFingerprintLoaded).toHaveBeenCalledWith("dGVzdA==", "DE:AD:BE:EF", false);
    });
  });

  it("propagates is_system_verifiable=true flag when chain trusted by OS", async () => {
    const onFingerprintLoaded = vi.fn();
    mockInvokeByCommand({
      server_fetch_endpoint_cert: {
        leaf_der_b64: "dGVzdA==",
        fingerprint_hex: "DE:AD:BE:EF",
        chain_len: 2,
        is_system_verifiable: true,
      },
    });
    render(<CertificateFingerprintCard {...defaultProps} onFingerprintLoaded={onFingerprintLoaded} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(onFingerprintLoaded).toHaveBeenCalledWith("dGVzdA==", "DE:AD:BE:EF", true);
    });
  });

  it("shows localized timeout error when fetch fails with timeout", async () => {
    mockInvokeByCommand({ server_fetch_endpoint_cert: new Error("timeout") });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(screen.getByText("Сервер не ответил за 10 секунд")).toBeInTheDocument();
    });
  });

  // FIX-03 / D-09: an unmatched failure shows the generic sentence only; the raw text
  // is reachable through the copy button, redacted.
  it("unmatched failure shows the generic sentence without the raw text and offers copyable details", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.assign(navigator, { clipboard: { writeText } });
    mockInvokeByCommand({
      server_fetch_endpoint_cert: new Error("unexpected failure at 10.1.2.3"),
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    expect(await screen.findByText(i18n.t("server.users.cert_fetch_error_generic"))).toBeVisible();
    expect(screen.queryByText(/unexpected failure/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
    expect(writeText).toHaveBeenCalledTimes(1);
    const copied = String(writeText.mock.calls[0][0]);
    expect(copied).toContain("unexpected failure");
    expect(copied).not.toContain("10.1.2.3");
  });

  it("known SSH code shows its translation, never the raw suffix", async () => {
    mockInvokeByCommand({
      server_fetch_endpoint_cert: new Error("SSH_INVALID_HOST|SSH host contains invalid characters"),
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    expect(await screen.findByText(i18n.t("sshErrors.invalidHost"))).toBeVisible();
    expect(screen.queryByText(/contains invalid characters/)).toBeNull();
    expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
  });

  it("a mapped failure keeps its sentence and carries the redacted raw text as detail", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.assign(navigator, { clipboard: { writeText } });
    mockInvokeByCommand({
      server_fetch_endpoint_cert: new Error("tcp connect: connection refused (os error 10061)"),
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    expect(
      await screen.findByText(i18n.t("server.users.cert_fetch_error_connection_refused")),
    ).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
    expect(String(writeText.mock.calls[0][0])).toContain("os error 10061");
  });

  // IN-10 (whole-phase review): the sentence is chosen from the text with the typed values
  // removed, so a host name that happens to contain "timeout" cannot pick the timeout sentence.
  it("classifies the failure without the typed host", async () => {
    mockInvokeByCommand({
      server_fetch_endpoint_cert: new Error(
        "tcp connect: connection refused (timeout-node.example.net)",
      ),
    });
    render(
      <CertificateFingerprintCard
        {...defaultProps}
        sshParams={{ ...mockSshParams, host: "timeout-node.example.net" }}
      />,
    );
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    expect(
      await screen.findByText(i18n.t("server.users.cert_fetch_error_connection_refused")),
    ).toBeVisible();
    expect(screen.queryByText(i18n.t("server.users.cert_fetch_error_timeout"))).toBeNull();
  });

  it("D-29: a failed fetch writes no path or raw server text into the activity log", async () => {
    mockInvokeByCommand({
      server_fetch_endpoint_cert: new Error("unexpected failure reading C:\\Users\\Alice\\pin.pem"),
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await screen.findByText(i18n.t("server.users.cert_fetch_error_generic"));
    const logged = activityLogSpy.mock.calls
      .flat()
      .filter((a): a is string => typeof a === "string");
    expect(logged.some((s) => s.includes("user.cert.fetch_failed"))).toBe(true);
    expect(logged.some((s) => s.includes("Alice"))).toBe(false);
  });

  // FIX-03 / D-29 / T-35-55: typed values (SSH password shaped like an IPv4 address, host,
  // user, SNI) never reach the log, and the copied detail is scrubbed by value first.
  describe("typed values on the certificate fetch path", () => {
    const typed = {
      sshParams: { host: "vpn.example.com", port: 22, user: "admin", password: "Sx7pw-10.0.0.5" },
      customSni: "cdn.example.net",
    };
    const loggedStrings = () =>
      activityLogSpy.mock.calls.flat().filter((a): a is string => typeof a === "string");

    it("the fetch-initiated line keeps the port and carries no host or SNI", async () => {
      mockInvokeByCommand({ server_fetch_endpoint_cert: new Error("timeout") });
      render(<CertificateFingerprintCard {...defaultProps} {...typed} endpointPort={8443} />);
      fireEvent.click(screen.getByTestId("cert-fetch-btn"));
      await screen.findByText(i18n.t("server.users.cert_fetch_error_timeout"));
      const initiated = loggedStrings().filter((s) => s.includes("user.cert.fetch_initiated"));
      expect(initiated).toHaveLength(1);
      expect(initiated[0]).toContain("port=8443");
      expect(initiated[0]).not.toContain("vpn.example.com");
      expect(initiated[0]).not.toContain("cdn.example.net");
    });

    it("a failed fetch logs only a code and the copied detail holds no typed value", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.assign(navigator, { clipboard: { writeText } });
      mockInvokeByCommand({
        server_fetch_endpoint_cert: new Error(
          "TLS handshake failed for vpn.example.com via cdn.example.net auth Sx7pw-10.0.0.5 as admin",
        ),
      });
      render(<CertificateFingerprintCard {...defaultProps} {...typed} />);
      fireEvent.click(screen.getByTestId("cert-fetch-btn"));
      // The mapped TLS sentence still appears.
      expect(
        await screen.findByText(i18n.t("server.users.cert_fetch_error_tls_handshake")),
      ).toBeVisible();
      const failed = loggedStrings().filter((s) => s.includes("user.cert.fetch_failed"));
      expect(failed).toEqual(["user.cert.fetch_failed code=UNMAPPED"]);
      for (const needle of ["Sx7pw", "vpn.example.com", "cdn.example.net", "admin", "handshake"]) {
        expect(loggedStrings().some((s) => s.includes(needle))).toBe(false);
      }
      fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
      const copied = String(writeText.mock.calls[0][0]);
      expect(copied).toContain("TLS handshake failed");
      for (const needle of ["Sx7pw", "10.0.0.5", "vpn.example.com", "cdn.example.net", "admin"]) {
        expect(copied).not.toContain(needle);
      }
    });

    it("the generic sentence's copied detail holds no typed value either", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.assign(navigator, { clipboard: { writeText } });
      mockInvokeByCommand({
        server_fetch_endpoint_cert: new Error("odd failure on vpn.example.com sni cdn.example.net pw Sx7pw-10.0.0.5"),
      });
      render(<CertificateFingerprintCard {...defaultProps} {...typed} />);
      fireEvent.click(screen.getByTestId("cert-fetch-btn"));
      await screen.findByText(i18n.t("server.users.cert_fetch_error_generic"));
      fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
      const copied = String(writeText.mock.calls[0][0]);
      expect(copied).toContain("odd failure");
      for (const needle of ["Sx7pw", "10.0.0.5", "vpn.example.com", "cdn.example.net"]) {
        expect(copied).not.toContain(needle);
      }
    });

    it("a drive-shaped password leaves no fragment in the copied detail", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.assign(navigator, { clipboard: { writeText } });
      mockInvokeByCommand({
        server_fetch_endpoint_cert: new Error("odd failure auth D:\\keys\\Qz9pw rejected"),
      });
      render(
        <CertificateFingerprintCard
          {...defaultProps}
          sshParams={{ ...typed.sshParams, password: "D:\\keys\\Qz9pw" }}
        />,
      );
      fireEvent.click(screen.getByTestId("cert-fetch-btn"));
      await screen.findByText(i18n.t("server.users.cert_fetch_error_generic"));
      fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
      const copied = String(writeText.mock.calls[0][0]);
      expect(copied).toContain("odd failure");
      expect(copied).not.toContain("Qz9pw");
      expect(copied).not.toContain("keys");
    });

    it("a clipboard failure on fingerprint copy logs a code and no error text", async () => {
      const writeText = vi.fn().mockRejectedValue(new Error("clipboard denied for vpn.example.com"));
      Object.assign(navigator, { clipboard: { writeText } });
      render(<CertificateFingerprintCard {...defaultProps} {...typed} _forceFingerprint="AA:BB:CC:DD" />);
      fireEvent.click(screen.getByTestId("cert-fp-copy-btn"));
      await waitFor(() =>
        expect(loggedStrings().some((s) => s.includes("fingerprint_copy_failed"))).toBe(true),
      );
      const line = loggedStrings().find((s) => s.includes("fingerprint_copy_failed"));
      expect(line).toBe("user.cert.fingerprint_copy_failed code=CLIPBOARD_WRITE_FAILED");
    });
  });

  it("shows fingerprint after successful fetch", async () => {
    mockInvokeByCommand({
      server_fetch_endpoint_cert: {
        leaf_der_b64: "dGVzdA==",
        fingerprint_hex: "AA:BB:CC",
        chain_len: 3,
      },
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(screen.getByTestId("cert-fingerprint-value")).toHaveTextContent("AA:BB:CC");
    });
  });

  // FIX-P: success state now shows two distinct buttons: [Unpin] (ghost,
  // calls onClear) and [Refresh] (secondary, re-fetches the cert). The old
  // single misleading "Fetch" button that actually cleared is gone.
  it("calls onClear when Unpin button clicked after fingerprint loaded", async () => {
    const onClear = vi.fn();
    const fp = "AA:BB";
    render(
      <CertificateFingerprintCard
        {...defaultProps}
        _forceFingerprint={fp}
        onClear={onClear}
      />
    );
    fireEvent.click(screen.getByTestId("cert-unpin-btn"));
    expect(onClear).toHaveBeenCalled();
  });

  // UX-cert-refresh-removed: «Обновить» убрана — её re-probe дублировал
  // toggle Pin OFF → ON flow без Save, что вносило confusion'ы с одним и
  // тем же SHA-256 после нажатия.

  it("disables fetch button when disabled=true", () => {
    render(<CertificateFingerprintCard {...defaultProps} disabled />);
    const btn = screen.getByTestId("cert-fetch-btn");
    expect(btn).toBeDisabled();
  });

  // ── System-verifiable hint ─────────────────────────────────────────────────

  it("shows the system-verifiable hint when the chain is OS-trusted", async () => {
    mockInvokeByCommand({
      server_fetch_endpoint_cert: {
        leaf_der_b64: "dGVzdA==",
        fingerprint_hex: "DE:AD:BE:EF",
        chain_len: 2,
        is_system_verifiable: true,
      },
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(screen.getByTestId("cert-system-verifiable-hint")).toBeInTheDocument();
    });
  });

  it("hides the system-verifiable hint for an untrusted (self-signed) chain", async () => {
    mockInvokeByCommand({
      server_fetch_endpoint_cert: {
        leaf_der_b64: "dGVzdA==",
        fingerprint_hex: "DE:AD:BE:EF",
        chain_len: 1,
        is_system_verifiable: false,
      },
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(screen.getByTestId("cert-fingerprint-value")).toBeInTheDocument();
    });
    expect(screen.queryByTestId("cert-system-verifiable-hint")).toBeNull();
  });

  // ── Copy to clipboard + label toggle ───────────────────────────────────────

  it("copies the fingerprint to clipboard and toggles the copy aria-label", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.assign(navigator, { clipboard: { writeText } });
    const fp = "AA:BB:CC:DD";
    render(<CertificateFingerprintCard {...defaultProps} _forceFingerprint={fp} />);
    // Before copy: the button advertises the «copy» aria-label.
    const copyBtn = screen.getByTestId("cert-fp-copy-btn");
    expect(copyBtn).toHaveAccessibleName(i18n.t("server.users.cert_fp_copy_aria"));
    fireEvent.click(copyBtn);
    await waitFor(() => {
      expect(writeText).toHaveBeenCalled();
      // After copy: label flips to «Скопировано».
      expect(screen.getByTestId("cert-fp-copy-btn")).toHaveAccessibleName(
        i18n.t("server.users.cert_fp_copied"),
      );
    });
  });

  // ── Auto port detection (FIX-O) ────────────────────────────────────────────

  it("auto-detects the TLS port from vpn.toml listen_address on mount", async () => {
    mockInvokeByCommand({
      server_get_config: 'listen_address = "0.0.0.0:8443"\n',
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    // The detected port (8443) prefills the editable port NumberInput.
    await waitFor(() => {
      const portInput = screen.getByLabelText(i18n.t("server.users.cert_port_label"));
      expect(portInput).toHaveValue("8443");
    });
  });

  it("keeps the default port when vpn.toml has no listen_address", async () => {
    mockInvokeByCommand({ server_get_config: "# no listen here\n" });
    render(<CertificateFingerprintCard {...defaultProps} />);
    await waitFor(() => {
      const portInput = screen.getByLabelText(i18n.t("server.users.cert_port_label"));
      expect(portInput).toHaveValue("443");
    });
  });

  // ── Invalid port ───────────────────────────────────────────────────────────

  it("blocks fetch and shows the invalid-port error for an out-of-range port", async () => {
    render(<CertificateFingerprintCard {...defaultProps} />);
    const portInput = screen.getByLabelText(i18n.t("server.users.cert_port_label"));
    fireEvent.change(portInput, { target: { value: "0" } });
    // Fetch button is disabled while the port is invalid (portValid=false).
    await waitFor(() => {
      expect(screen.getByTestId("cert-fetch-btn")).toBeDisabled();
    });
  });

  // ── Null backend response ──────────────────────────────────────────────────

  it("shows the invalid-response error when the backend returns null", async () => {
    mockInvokeByCommand({ server_fetch_endpoint_cert: null });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(
        screen.getByText(i18n.t("server.users.cert_fetch_error_invalid_response")),
      ).toBeInTheDocument();
    });
  });

  // ── Connection refused ─────────────────────────────────────────────────────

  it("maps a connection-refused failure to the localized hint", async () => {
    mockInvokeByCommand({
      server_fetch_endpoint_cert: new Error("tcp connect: connection refused"),
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(
        screen.getByText(i18n.t("server.users.cert_fetch_error_connection_refused")),
      ).toBeInTheDocument();
    });
  });

  // ── No refresh button in success state (explicit absence) ──────────────────

  it("does NOT render a cert-refresh-btn in the success state (UX-cert-refresh-removed)", async () => {
    mockInvokeByCommand({
      server_fetch_endpoint_cert: {
        leaf_der_b64: "dGVzdA==",
        fingerprint_hex: "AA:BB:CC",
        chain_len: 1,
      },
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(screen.getByTestId("cert-unpin-btn")).toBeInTheDocument();
    });
    // Only «Отвязать» remains — the misleading «Обновить» re-probe was removed.
    expect(screen.queryByTestId("cert-refresh-btn")).toBeNull();
  });

  // ── D-29 security invariant (NEW spy) ──────────────────────────────────────

  it("D-29: full SHA-256 fingerprint is NEVER written to the activity log (only fp_prefix)", async () => {
    // T-03-04-01 (threat register): the card logs only the 8-char fp_prefix —
    // the full SHA-256 must never reach the activity-log channel. Build a
    // distinctive full hash whose tail cannot be confused with the 8-char
    // prefix, then assert the full string is ABSENT from every log call.
    const fullFingerprint =
      "AABBCCDD11223344556677889900AABBCCDDEEFF00112233445566778899AABB";
    const fpPrefix = fullFingerprint.slice(0, 8); // "AABBCCDD"
    mockInvokeByCommand({
      server_fetch_endpoint_cert: {
        leaf_der_b64: "dGVzdA==",
        fingerprint_hex: fullFingerprint,
        chain_len: 2,
        is_system_verifiable: false,
      },
    });
    render(<CertificateFingerprintCard {...defaultProps} />);
    fireEvent.click(screen.getByTestId("cert-fetch-btn"));
    await waitFor(() => {
      expect(screen.getByTestId("cert-fingerprint-value")).toBeInTheDocument();
    });

    // Full hash must be ABSENT from the activity log (never assert its value
    // beyond absence — printing a secret would itself violate D-29).
    expectNoSecretLogged(fullFingerprint);

    // Positive control: the fetch DID log, and it logged the short prefix —
    // proving the absence above is meaningful (the log channel was exercised).
    const loggedStrings = activityLogSpy.mock.calls
      .flat()
      .filter((a): a is string => typeof a === "string");
    expect(loggedStrings.some((s) => s.includes(`fp_prefix=${fpPrefix}`))).toBe(true);
  });

  it("D-29: copy-to-clipboard logs only the fp_prefix, never the full fingerprint", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.assign(navigator, { clipboard: { writeText } });
    const fullFingerprint =
      "FFEEDDCCBBAA0099887766554433221100FFEEDDCCBBAA00998877665544332211";
    render(<CertificateFingerprintCard {...defaultProps} _forceFingerprint={fullFingerprint} />);
    fireEvent.click(screen.getByTestId("cert-fp-copy-btn"));
    await waitFor(() => expect(writeText).toHaveBeenCalled());
    // Clipboard receives the full (formatted) fingerprint — that's the user's
    // intent — but the activity log must NOT carry the full hash.
    expectNoSecretLogged(fullFingerprint);
  });
});
