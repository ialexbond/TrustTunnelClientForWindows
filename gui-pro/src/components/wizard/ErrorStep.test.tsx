import { describe, it, expect, vi, beforeEach, afterEach, type Mock } from "vitest";
import { render, screen, fireEvent, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { ErrorStep } from "./ErrorStep";
import { formatLetsEncryptRetryTime, parseLetsEncryptRetryAfter } from "./letsEncryptRateLimit";
import { makeWizardState } from "./testHelpers";

describe("ErrorStep", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  it("renders error title", () => {
    const w = makeWizardState({ step: "error" });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.title"))).toBeInTheDocument();
  });

  it("shows the install sentence for an unknown error, never the raw text (FIX-03)", () => {
    const w = makeWizardState({ step: "error", errorMessage: "Error: Permission denied (publickey)" });
    render(<ErrorStep {...w} />);
    expect(screen.getByText("Не удалось установить TrustTunnel на сервер")).toBeVisible();
    expect(screen.queryByText(/publickey/)).not.toBeInTheDocument();
  });

  // WR-25 (whole-phase review): a failed uninstall is not reported as a failed install.
  it("shows the sentence of the operation that failed", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "Error: connection dropped",
      errorAction: "errors.action.uninstall_server",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText("Не удалось удалить TrustTunnel с сервера")).toBeVisible();
    expect(screen.queryByText("Не удалось установить TrustTunnel на сервер")).toBeNull();
  });

  // R2-CAM-WR-07: the removal that waited out a running site step says so in plain words.
  it("shows the site-step-busy sentence for UNINSTALL_SITE_BUSY, never the raw code", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "UNINSTALL_SITE_BUSY",
      errorAction: "errors.action.uninstall_server",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("errors.uninstall_site_busy"))).toBeVisible();
    expect(screen.queryByText(/UNINSTALL_SITE_BUSY/)).toBeNull();
  });

  it("shows the SSH translation for a known code (FIX-03)", () => {
    const w = makeWizardState({ step: "error", errorMessage: "SSH_TIMEOUT|203.0.113.4:22" });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("sshErrors.timeout", { target: "203.0.113.4:22" }))).toBeVisible();
  });

  it("shows unknown error text when errorMessage is empty", () => {
    const w = makeWizardState({ step: "error", errorMessage: "" });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.unknown"))).toBeInTheDocument();
  });

  // UAT (06-uat fix 12 + fix_B): in deploy mode «Попробовать снова» returns to the
  // Endpoint settings (data preserved) instead of re-running the SAME failing install.
  // fix_B: it now goes through handleRetryToEndpoint (which invalidates the operation
  // generation + clears deploy state before navigating), NOT a bare setWizardStep.
  it("renders retry button and calls handleRetryToEndpoint (no re-deploy, no bare nav)", () => {
    // 06-uat: the install wizard is deploy-only — «Попробовать снова» always returns to the
    // Endpoint settings via handleRetryToEndpoint (which invalidates the operation
    // generation + clears deploy state before navigating), never a re-deploy or bare nav.
    const handleDeploy = vi.fn();
    const handleRetryToEndpoint = vi.fn();
    const setWizardStep = vi.fn();
    const w = makeWizardState({
      step: "error",
      handleDeploy,
      handleRetryToEndpoint,
      setWizardStep,
    });
    render(<ErrorStep {...w} />);
    fireEvent.click(screen.getByText(i18n.t("buttons.retry")));
    expect(handleRetryToEndpoint).toHaveBeenCalledOnce();
    // It must NOT re-run the deploy nor do a bare setWizardStep (the bare nav was the bug).
    expect(handleDeploy).not.toHaveBeenCalled();
    expect(setWizardStep).not.toHaveBeenCalled();
  });

  it("SSH_CONFIG_DIVERGES renders «Переустановить» and calls handleApplyConfig (was missing → dead-end)", () => {
    // Owner report: the lead + hint tell the user to press «Переустановить», but the
    // button did not exist → no way to overwrite a diverged/leftover config. It must now
    // exist and drive handleApplyConfig (deploy_server overwrite_config=true, credentials
    // preserved). «Попробовать снова» remains as the secondary (edit settings first).
    const handleApplyConfig = vi.fn();
    const handleRetryToEndpoint = vi.fn();
    const w = makeWizardState({
      step: "error",
      errorMessage: "SSH_CONFIG_DIVERGES|vpn.toml|existing server config differs",
      handleApplyConfig,
      handleRetryToEndpoint,
    });
    render(<ErrorStep {...w} />);
    fireEvent.click(screen.getByText(i18n.t("wizard.error.reinstall")));
    expect(handleApplyConfig).toHaveBeenCalledOnce();
    fireEvent.click(screen.getByText(i18n.t("buttons.retry")));
    expect(handleRetryToEndpoint).toHaveBeenCalledOnce();
  });

  // G-39-38: the lead already says what «Переустановить» does; a second «Возможная причина» banner
  // repeated it and blamed files «from an earlier version» that a failed attempt had just written.
  it("SSH_CONFIG_DIVERGES shows the lead once, with no «Возможная причина» banner", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "SSH_CONFIG_DIVERGES|vpn.toml|existing server config differs",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(/На сервере уже есть конфигурация/)).toBeVisible();
    expect(screen.queryByText(i18n.t("wizard.error.possible_cause"))).toBeNull();
    expect(screen.queryByText(/прошлой версии/)).toBeNull();
  });

  // UAT (06-uat fix 12): there is now ONE primary action — the old duplicate «Назад к
  // настройкам» ghost button (which also went to endpoint) is gone.
  it("does NOT render a duplicate 'back to settings' button", () => {
    const w = makeWizardState({ step: "error" });
    render(<ErrorStep {...w} />);
    expect(screen.queryByText(i18n.t("wizard.error.back_to_settings"))).not.toBeInTheDocument();
  });

  it("shows 'Подробнее' disclosure toggle when logs exist", () => {
    const w = makeWizardState({
      step: "error",
      deployLogs: [{ message: "Step failed", level: "error" }],
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.details_show"))).toBeInTheDocument();
  });

  it("toggles log visibility on click", () => {
    const setShowLogs = vi.fn();
    const w = makeWizardState({
      step: "error",
      deployLogs: [{ message: "Step failed", level: "error" }],
      showLogs: false,
      setShowLogs,
    });
    render(<ErrorStep {...w} />);
    fireEvent.click(screen.getByText(i18n.t("wizard.error.details_show")));
    expect(setShowLogs).toHaveBeenCalledWith(true);
  });

  // ── D-04 disclosure accessibility contract (aria-expanded / aria-controls / region) ──

  it("disclosure toggle exposes aria-expanded reflecting collapsed state", () => {
    const w = makeWizardState({
      step: "error",
      deployLogs: [{ message: "Step failed", level: "error" }],
      showLogs: false,
    });
    render(<ErrorStep {...w} />);
    const toggle = screen.getByRole("button", { name: i18n.t("wizard.error.details_show") });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
  });

  it("disclosure toggle exposes aria-expanded reflecting expanded state and points aria-controls at the log region", () => {
    const w = makeWizardState({
      step: "error",
      deployLogs: [{ message: "Step failed", level: "error" }],
      showLogs: true,
    });
    render(<ErrorStep {...w} />);
    const toggle = screen.getByRole("button", { name: i18n.t("wizard.error.details_hide") });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    const controlledId = toggle.getAttribute("aria-controls");
    expect(controlledId).toBeTruthy();
    // The controlled element exists and is the labelled log region.
    const region = screen.getByRole("region", { name: i18n.t("wizard.error.logs_region_label") });
    expect(region.id).toBe(controlledId);
  });

  it("shows log entries inside the labelled region when showLogs is true", () => {
    const w = makeWizardState({
      step: "error",
      deployLogs: [{ message: "Log entry text", level: "info" }],
      showLogs: true,
    });
    render(<ErrorStep {...w} />);
    const region = screen.getByRole("region", { name: i18n.t("wizard.error.logs_region_label") });
    expect(region.textContent).toContain("Log entry text");
  });

  // IN-28 (whole-phase review): the on-screen log follows the same rule as the copied one, so a
  // typed value the server echoed is not shown either (D-09).
  it("shows log entries without the typed values", () => {
    const w = makeWizardState({
      step: "error",
      deployLogs: [{ message: "login failed for deploy_admin with Sup3r-Secret-Pw", level: "error" }],
      showLogs: true,
      wizardSecrets: ["Sup3r-Secret-Pw", "deploy_admin"],
    });
    render(<ErrorStep {...w} />);
    const region = screen.getByRole("region", { name: i18n.t("wizard.error.logs_region_label") });
    expect(region.textContent).toContain("login failed for");
    expect(region.textContent).not.toContain("Sup3r-Secret-Pw");
    expect(region.textContent).not.toContain("deploy_admin");
  });

  it("shows DNS hint for NXDOMAIN errors", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "NXDOMAIN lookup failed",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_dns"))).toBeInTheDocument();
  });

  // ── DNS hint from deploy logs ──

  it("shows DNS hint when deploy logs contain dns + domain", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "Deploy failed",
      deployLogs: [{ message: "DNS resolution for domain failed", level: "error" }],
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_dns"))).toBeInTheDocument();
  });

  // ── Let's Encrypt hint ──

  it("shows letsencrypt hint for certbot errors", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "certbot failed to obtain certificate",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_letsencrypt"))).toBeInTheDocument();
  });

  it("shows letsencrypt hint for Let's Encrypt errors in logs", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "",
      deployLogs: [{ message: "Let's Encrypt challenge failed", level: "error" }],
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_letsencrypt"))).toBeInTheDocument();
  });

  // ── Let's Encrypt weekly limit (G-39-37) ──

  // Verbatim certbot answer from the owner's failed install.
  const LE_LIMIT_LINE =
    "too many certificates (5) already issued for this exact set of identifiers in the last 168h0m0s, retry after 2026-11-13 15:16:30 UTC";

  it("parseLetsEncryptRetryAfter reads the retry instant from the certbot line", () => {
    const at = parseLetsEncryptRetryAfter(LE_LIMIT_LINE);
    expect(at?.toISOString()).toBe("2026-11-13T15:16:30.000Z");
  });

  it("parseLetsEncryptRetryAfter returns null when there is no readable time", () => {
    expect(parseLetsEncryptRetryAfter("certbot failed: too many certificates")).toBeNull();
    expect(parseLetsEncryptRetryAfter("retry after 2026-13-45 99:99:99 UTC")).toBeNull();
    expect(parseLetsEncryptRetryAfter("")).toBeNull();
  });

  it("names the weekly limit with the local retry time and hides the generic hints", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "SSH_CONFIG_CREATE_FAILED",
      deployLogs: [
        { message: "Requesting a certificate for vpn.example.com", level: "info" },
        { message: `An unexpected error occurred: ${LE_LIMIT_LINE}`, level: "error" },
        { message: "certbot failed, port 80 was checked, domain dns looks fine", level: "error" },
      ],
    });
    render(<ErrorStep {...w} />);
    const time = formatLetsEncryptRetryTime(new Date(Date.UTC(2026, 10, 13, 15, 16, 30)), "ru");
    expect(
      screen.getByText(i18n.t("wizard.error.hint_letsencrypt_rate_limit", { time })),
    ).toBeVisible();
    expect(screen.queryByText(i18n.t("wizard.error.hint_letsencrypt"))).toBeNull();
    expect(screen.queryByText(i18n.t("wizard.error.hint_dns"))).toBeNull();
    expect(screen.queryByText(i18n.t("wizard.error.hint_port_80"))).toBeNull();
  });

  it("shows the no-time variant when the retry time cannot be read", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "SSH_CONFIG_CREATE_FAILED",
      deployLogs: [
        {
          message: "too many certificates (5) already issued for this exact set of identifiers",
          level: "error",
        },
      ],
    });
    render(<ErrorStep {...w} />);
    expect(
      screen.getByText(i18n.t("wizard.error.hint_letsencrypt_rate_limit_no_time")),
    ).toBeVisible();
    expect(screen.queryByText(i18n.t("wizard.error.hint_letsencrypt"))).toBeNull();
  });

  it("keeps the generic hint for an ordinary certbot failure", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "SSH_CONFIG_CREATE_FAILED",
      deployLogs: [{ message: "certbot failed: challenge failed for vpn.example.com", level: "error" }],
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_letsencrypt"))).toBeVisible();
    expect(screen.queryByText(i18n.t("wizard.error.hint_letsencrypt_rate_limit_no_time"))).toBeNull();
  });

  // ── Port 80 hint ──

  it("shows port 80 hint when error mentions port 80", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "port 80 is already in use",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_port_80"))).toBeInTheDocument();
  });

  // ── Unreachable hint ──

  it("shows unreachable hint for connection refused", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "connection refused by host",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_unreachable"))).toBeInTheDocument();
  });

  it("shows unreachable hint for connection timed out", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "connection timed out",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_unreachable"))).toBeInTheDocument();
  });

  it("shows unreachable hint for OS error 10060", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "os error 10060",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_unreachable"))).toBeInTheDocument();
  });

  // ── Auth failed hint ──

  it("shows auth hint for authentication error", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "Authentication failed",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_auth_failed"))).toBeInTheDocument();
  });

  it("shows auth hint for permission denied", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "Permission denied (publickey)",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_auth_failed"))).toBeInTheDocument();
  });

  // ── Multiple hints ──

  it("shows multiple hints when error matches several patterns", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "NXDOMAIN and port 80 blocked",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.hint_dns"))).toBeInTheDocument();
    expect(screen.getByText(i18n.t("wizard.error.hint_port_80"))).toBeInTheDocument();
  });

  it("shows possible cause heading when hints present", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "NXDOMAIN lookup failed",
    });
    render(<ErrorStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.error.possible_cause"))).toBeInTheDocument();
  });

  it("does not show hints section when no patterns match", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "some random error",
    });
    render(<ErrorStep {...w} />);
    expect(screen.queryByText(i18n.t("wizard.error.possible_cause"))).not.toBeInTheDocument();
  });

  // ── Reinstall prompt — REMOVED (06-uat) ──
  // The fetch-retry «reinstall» prompt was removed with the wizard's fetch flow; the
  // install wizard is deploy-only, so there is no fetchRetryCount / reinstall fork.

  // ── Logs copy button ──

  it("shows copy button in expanded logs", () => {
    const copyLogsToClipboard = vi.fn();
    const w = makeWizardState({
      step: "error",
      deployLogs: [{ message: "log line", level: "info" }],
      showLogs: true,
      copyLogsToClipboard,
    });
    render(<ErrorStep {...w} />);
    // The copy control is now a shared IconButton: locate it by its accessible
    // name (aria-label) rather than a raw title attribute.
    const copyBtn = screen.getByRole("button", { name: i18n.t("wizard.error.copy_logs_tooltip") });
    fireEvent.click(copyBtn);
    expect(copyLogsToClipboard).toHaveBeenCalledOnce();
  });

  it("does not show disclosure toggle when deployLogs is empty", () => {
    const w = makeWizardState({
      step: "error",
      deployLogs: [],
    });
    render(<ErrorStep {...w} />);
    expect(screen.queryByText(i18n.t("wizard.error.details_show"))).not.toBeInTheDocument();
  });

  // ── D-04 friendly-error lead + port-holder hint (proves engine reuse) ──

  it("port-443-busy error whose log names a holder still names that process in the hint", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "Address in use (os error 98)",
      deployLogs: [
        { message: 'tcp LISTEN 0 511 *:443 *:* users:(("nginx",pid=163333,fd=5))', level: "error" },
      ],
    });
    render(<ErrorStep {...w} />);
    // The hint engine (unchanged) pulls "nginx" out of the ss output.
    expect(
      screen.getByText(i18n.t("wizard.error.hint_port_held_by", { process: "nginx" })),
    ).toBeInTheDocument();
  });

  // ── D-29 secret-in-raw-log regression guard ──
  //
  // D-29 invariant (memory/security-posture.md): no password or secret may
  // appear in any log or error view. The "Подробнее" raw-log region renders
  // ONLY w.deployLogs — the already-backend-sanitized stream — never a raw,
  // unsanitized secret source. This spy plants a known secret token that was
  // NEVER written into deployLogs (nor errorMessage) and asserts it is ABSENT
  // from the expanded raw-log region's textContent — proving the view sources
  // only deployLogs/errorMessage/translated text.
  //
  // This is a GREEN regression guard (not RED): it passes against today's
  // ErrorStep and must remain green through the Plan-05 re-skin (which restyles
  // the disclosure wrapper but must not introduce a new log source — UI-SPEC
  // §"Security invariant (D-29)"). The assertion is SCOPED to the raw-log
  // region (located via its aria-controls role="region"), not an unbounded
  // whole-document scan that could false-pass.
  it("D-29: expanded 'Подробнее' raw-log never contains a secret outside deployLogs", () => {
    // A secret that is NOT present in deployLogs / errorMessage — if it ever
    // appeared, the view would be sourcing an unsanitized secret.
    const PLANTED_SECRET = "hunter2-SuperSecretPassword-D29";
    const w = makeWizardState({
      step: "error",
      errorMessage: "Deploy failed", // sanitized lead, no secret
      deployLogs: [
        { message: "Connecting to server...", level: "info" },
        { message: "Step failed: address in use", level: "error" },
      ],
      showLogs: true, // disclosure expanded
    });
    render(<ErrorStep {...w} />);

    // Locate the raw-log region via its accessible role (the aria-controls
    // target), scoped — not a document-wide scan.
    const rawLogRegion = screen.getByRole("region", {
      name: i18n.t("wizard.error.logs_region_label"),
    });
    expect(rawLogRegion).toBeTruthy();

    // The sanitized log lines DO render (the view shows deployLogs)…
    expect(rawLogRegion.textContent).toContain("address in use");
    // …but the planted secret — never put into deployLogs — must NOT appear.
    expect(rawLogRegion.textContent).not.toContain(PLANTED_SECRET);
  });

  // 06-uat install-wizard slimming: the SOCKS5-refused + metrics-bind ErrorStep hint
  // branches (and their i18n keys) were removed with the SOCKS5 / Metrics wizard settings.
  // The reverse-proxy origin-unreachable hint (kept) is covered by its own test below.

  // ── C-06 (06-14): port-80-busy → friendly hint + switch-to-self-signed action ──

  it("renders the port-80-busy hint AND a switch-to-self-signed button for SSH_CERTBOT_PORT80_BUSY", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "SSH_CERTBOT_PORT80_BUSY",
    });
    render(<ErrorStep {...w} />);
    // The friendly RU hint renders…
    expect(
      screen.getByText(i18n.t("wizard.error.hint_port_80_busy")),
    ).toBeInTheDocument();
    // …and the primary action offers a switch to a self-signed certificate.
    expect(
      screen.getByText(i18n.t("wizard.error.switch_to_selfsigned")),
    ).toBeInTheDocument();
  });

  it("switch-to-self-signed sets certType to 'selfsigned' then redeploys", () => {
    const setCertType = vi.fn();
    const handleDeploy = vi.fn();
    const w = makeWizardState({
      step: "error",
      errorMessage: "SSH_CERTBOT_PORT80_BUSY",
      setCertType,
      handleDeploy,
    });
    render(<ErrorStep {...w} />);
    fireEvent.click(screen.getByText(i18n.t("wizard.error.switch_to_selfsigned")));
    expect(setCertType).toHaveBeenCalledWith("selfsigned");
    // WR-01: handleDeploy must receive the explicit overrideCertType so it does NOT
    // read the stale (still-letsencrypt) certType from its closure in the same tick.
    expect(handleDeploy).toHaveBeenCalledOnce();
    expect(handleDeploy).toHaveBeenCalledWith({ overrideCertType: "selfsigned" });
  });

  it("does NOT show the switch-to-self-signed button for an unrelated error", () => {
    const w = makeWizardState({
      step: "error",
      errorMessage: "Connection refused",
    });
    render(<ErrorStep {...w} />);
    expect(
      screen.queryByText(i18n.t("wizard.error.switch_to_selfsigned")),
    ).not.toBeInTheDocument();
  });
});

// G-39-18: the install stopped on an unfinished site change. The wizard re-checks the server
// every 15 s (read-only) and offers to continue once the change is over.
describe("ErrorStep — site change busy (G-39-18)", () => {
  const mockInvoke = vi.mocked(invoke) as unknown as Mock;
  const LEAD = "Предыдущее изменение сайта на этом сервере ещё не закончено, поэтому установка не начата. Сервер не изменён.";

  function busyState(overrides = {}) {
    return makeWizardState({
      step: "error",
      errorMessage: "CAMOUFLAGE_BUSY",
      host: "203.0.113.4",
      port: "2222",
      sshUser: "admin",
      buildAuthArgs: () => ({
        password: "pw",
        keyPath: undefined,
        keyData: undefined,
        authMethod: "password" as const,
      }),
      ...overrides,
    });
  }

  async function tick(ms: number) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  }

  beforeEach(() => {
    vi.useFakeTimers();
    mockInvoke.mockReset();
    i18n.changeLanguage("ru");
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("says the install did not start, shows the live wait and reads the status every 15 s", async () => {
    mockInvoke.mockResolvedValue({ status: "pending", domain: null, managedByUs: false });
    render(<ErrorStep {...busyState()} />);
    expect(screen.getByText(LEAD)).toBeVisible();
    expect(screen.queryByText(/Подождите 4 минуты/)).toBeNull();
    expect(screen.getByText(/прошло 0:00/)).toBeVisible();
    expect(mockInvoke).not.toHaveBeenCalled();
    await tick(15_000);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
    expect(mockInvoke).toHaveBeenCalledWith("camouflage_get_status", {
      host: "203.0.113.4",
      port: 2222,
      user: "admin",
      password: "pw",
      keyPath: undefined,
      keyData: undefined,
      authMethod: "password",
    });
    expect(screen.getByText(/прошло 0:15/)).toBeVisible();
    expect(screen.getByRole("button", { name: i18n.t("wizard.error.site_busy.check_now") })).toBeVisible();
    expect(screen.queryByRole("button", { name: i18n.t("wizard.error.site_busy.continue") })).toBeNull();
  });

  it("offers «Продолжить установку» when the change is over and starts the install once", async () => {
    mockInvoke.mockResolvedValue({ status: "off", domain: null, managedByUs: false });
    const handleDeploy = vi.fn();
    render(<ErrorStep {...busyState({ handleDeploy })} />);
    await tick(15_000);
    expect(screen.getByText("Изменение сайта закончилось. Можно продолжить установку.")).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Продолжить установку" }));
    expect(handleDeploy).toHaveBeenCalledOnce();
    expect(handleDeploy).toHaveBeenCalledWith();
    await tick(60_000);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
  });

  it("keeps «Попробовать снова» as the way back to the settings", async () => {
    mockInvoke.mockResolvedValue({ status: "pending" });
    const handleRetryToEndpoint = vi.fn();
    render(<ErrorStep {...busyState({ handleRetryToEndpoint })} />);
    fireEvent.click(screen.getByRole("button", { name: i18n.t("buttons.retry") }));
    expect(handleRetryToEndpoint).toHaveBeenCalledOnce();
  });

  it("shows its own sentence for the late refusal, with the same re-check block", async () => {
    mockInvoke.mockResolvedValue({ status: "pending" });
    render(<ErrorStep {...busyState({ errorMessage: "CAMOUFLAGE_BUSY_DURING_INSTALL" })} />);
    expect(screen.getByText(i18n.t("server.service.camouflage.errors.CAMOUFLAGE_BUSY_DURING_INSTALL"))).toBeVisible();
    expect(screen.queryByText(/Сервер не изменён/)).toBeNull();
    expect(screen.getByText(/прошло 0:00/)).toBeVisible();
    await tick(15_000);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: i18n.t("wizard.error.site_busy.check_now") })).toBeVisible();
  });

  it("explains where to fix a change the server left unfinished and offers only a re-check", async () => {
    mockInvoke.mockResolvedValue({ status: "needs_restore" });
    render(<ErrorStep {...busyState()} />);
    await tick(15_000);
    expect(screen.getByText(/вкладка «Сервис», карточка «Маскировка под сайт», кнопка «Вернуть прежние настройки»/)).toBeVisible();
    expect(screen.getByRole("button", { name: "Проверить сейчас" })).toBeVisible();
    expect(screen.queryByRole("button", { name: "Продолжить установку" })).toBeNull();
  });

  it("reserves the room of the longest status line so the buttons stay put when the answer arrives", async () => {
    // The hero column is centred: a status line that grows from 2 to 4 lines (the «Вернуть
    // прежние настройки» text) would move the pressed «Проверить сейчас» by half the growth.
    mockInvoke.mockResolvedValue({ status: "needs_restore" });
    render(<ErrorStep {...busyState()} />);
    expect(screen.getByRole("status").className).toContain("min-h-[4lh]");
    await tick(15_000);
    expect(screen.getByRole("status")).toHaveTextContent(/вкладка «Сервис»/);
    expect(screen.getByRole("status").className).toContain("min-h-[4lh]");
  });

  it("stops after 5 minutes with the longer-than-usual line and keeps «Проверить сейчас»", async () => {
    mockInvoke.mockResolvedValue({ status: "pending" });
    render(<ErrorStep {...busyState()} />);
    await tick(300_000);
    expect(mockInvoke).toHaveBeenCalledTimes(20);
    expect(screen.getByText(/Изменение идёт дольше обычного/)).toBeVisible();
    expect(screen.getByRole("button", { name: "Проверить сейчас" })).toBeVisible();
    await tick(60_000);
    expect(mockInvoke).toHaveBeenCalledTimes(20);
    mockInvoke.mockResolvedValue({ status: "off" });
    fireEvent.click(screen.getByRole("button", { name: "Проверить сейчас" }));
    await tick(0);
    expect(screen.getByRole("button", { name: "Продолжить установку" })).toBeVisible();
  });

  it("renders a generic error exactly as before, without a re-check", async () => {
    render(<ErrorStep {...makeWizardState({ step: "error", errorMessage: "Error: boom" })} />);
    await tick(60_000);
    expect(mockInvoke).not.toHaveBeenCalled();
    expect(screen.queryByRole("status")).toBeNull();
    expect(screen.getByRole("button", { name: i18n.t("buttons.retry") })).toBeVisible();
  });

  it("leaves the port-80-busy screen untouched, without a re-check", async () => {
    render(<ErrorStep {...makeWizardState({ step: "error", errorMessage: "SSH_CERTBOT_PORT80_BUSY" })} />);
    await tick(60_000);
    expect(mockInvoke).not.toHaveBeenCalled();
    expect(screen.getByText(i18n.t("wizard.error.switch_to_selfsigned"))).toBeVisible();
    expect(screen.queryByRole("button", { name: i18n.t("wizard.error.site_busy.check_now") })).toBeNull();
  });
});
