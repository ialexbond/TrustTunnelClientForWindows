import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { DoneStep } from "./DoneStep";
import { makeWizardState } from "./testHelpers";

describe("DoneStep", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  it("renders success title", () => {
    const w = makeWizardState({ step: "done" });
    render(<DoneStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.done.title"))).toBeInTheDocument();
  });

  // 06-uat: deploy-only wizard — the Done screen always shows the deploy description
  // (the fetch-completion copy was removed with the fetch flow).
  it("always shows the deploy description", () => {
    const w = makeWizardState({ step: "done" });
    render(<DoneStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.done.deploy_description"))).toBeInTheDocument();
  });

  it("shows config path when configPath is set", () => {
    const w = makeWizardState({ step: "done", configPath: "/home/user/config.toml" });
    render(<DoneStep {...w} />);
    expect(screen.getByText("/home/user/config.toml")).toBeInTheDocument();
  });

  it("renders go-to-panel button and calls onSetupComplete (closes overlay)", () => {
    // D-01 / A3: onSetupComplete already closes the overlay in App — the dead
    // setWizardStep("welcome") preamble is dropped.
    const setWizardStep = vi.fn();
    const onSetupComplete = vi.fn();
    const w = makeWizardState({ step: "done", configPath: "/tmp/c.toml", setWizardStep, onSetupComplete });
    render(<DoneStep {...w} />);
    fireEvent.click(screen.getByText(i18n.t("wizard.done.go_to_panel")));
    // BACKLOG auto-add-config fix: leaving to the control panel must NOT register a card, so
    // onSetupComplete is called with the path ONLY (no register=true). The exact-match arg check
    // enforces the single-arg call — a stray register flag here would fail this test.
    expect(onSetupComplete).toHaveBeenCalledWith("/tmp/c.toml");
    expect(setWizardStep).not.toHaveBeenCalledWith("welcome");
  });

  it("renders the «Добавить конфиг» button when configPath exists (R-7)", () => {
    const w = makeWizardState({ step: "done", configPath: "/tmp/c.toml" });
    render(<DoneStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.done.add_config"))).toBeInTheDocument();
  });

  it("renders save-as button when configPath exists and calls handleSaveAs", () => {
    const handleSaveAs = vi.fn();
    const w = makeWizardState({ step: "done", configPath: "/tmp/c.toml", handleSaveAs });
    render(<DoneStep {...w} />);
    fireEvent.click(screen.getByText(i18n.t("buttons.save_as")));
    expect(handleSaveAs).toHaveBeenCalledOnce();
  });

  it("does not show save-as or connection buttons when configPath is empty", () => {
    const w = makeWizardState({ step: "done", configPath: "" });
    render(<DoneStep {...w} />);
    expect(screen.queryByText(i18n.t("buttons.save_as"))).not.toBeInTheDocument();
    expect(screen.queryByText(i18n.t("wizard.done.add_config"))).not.toBeInTheDocument();
  });

  // ── Save-As failure is VISIBLE on this screen (Phase 25 round 2) ──
  // The failure used to be state-only: the handler wrote into `errorMessage`, which only
  // ErrorStep and RecoveryStep render, so a user standing on Done saw nothing at all.
  it("renders the Save-As failure in Russian, as an alert", () => {
    const ru = i18n.t("pathErrors.sourceOutsideRoots");
    const w = makeWizardState({
      step: "done",
      configPath: "/tmp/c.toml",
      saveAsError: ru,
    });
    render(<DoneStep {...w} />);
    const alert = screen.getByRole("alert");
    expect(alert).toHaveTextContent(ru);
    // The copy is real Russian, not a rendered i18n key or a bare backend code.
    expect(alert.textContent).not.toContain("pathErrors.");
    expect(alert.textContent).not.toContain("COPY_SOURCE");
  });

  it("FIX-03: offers a copy-details button next to the Save-As sentence when a detail exists", () => {
    const w = makeWizardState({
      step: "done",
      configPath: "/tmp/c.toml",
      saveAsError: "Не удалось сохранить файл подключения",
      saveAsDetail: "denied",
    });
    render(<DoneStep {...w} />);
    expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
    expect(screen.queryByText("denied")).not.toBeInTheDocument();
  });

  it("shows no alert when the Save-As has not failed", () => {
    const w = makeWizardState({ step: "done", configPath: "/tmp/c.toml", saveAsError: "" });
    render(<DoneStep {...w} />);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  // The report must not disable the action it reports on — the user's next move is to
  // press the same button again (e.g. after picking a different folder).
  it("keeps the Save-As button usable after a failure", () => {
    const handleSaveAs = vi.fn();
    const w = makeWizardState({
      step: "done",
      configPath: "/tmp/c.toml",
      saveAsError: i18n.t("pathErrors.copyFailed", { detail: "disk full" }),
      handleSaveAs,
    });
    render(<DoneStep {...w} />);
    fireEvent.click(screen.getByText(i18n.t("buttons.save_as")));
    expect(handleSaveAs).toHaveBeenCalledOnce();
  });

  // ── Save-as button flow ──

  it("save-as button is present only when configPath exists", () => {
    const w = makeWizardState({ step: "done", configPath: "/tmp/vpn.toml" });
    render(<DoneStep {...w} />);
    expect(screen.getByText(i18n.t("buttons.save_as"))).toBeInTheDocument();
  });

  // ── Go to connection button ──

  it("«Добавить конфиг» sets localStorage and calls callbacks (R-7)", () => {
    const setWizardStep = vi.fn();
    const onSetupComplete = vi.fn();
    const w = makeWizardState({
      step: "done",
      configPath: "/tmp/c.toml",
      setWizardStep,
      onSetupComplete,
    });
    render(<DoneStep {...w} />);
    fireEvent.click(screen.getByText(i18n.t("wizard.done.add_config")));
    // Phase 17 fix-marathon (commit ~e5af18ea..9a11bb0a) bug-fixed
    // DoneStep "Go to connection" to actually route to the `connection`
    // tab instead of `settings` (the old value silently broke navigation
    // because App.tsx validated the target against the AppTab union and
    // rejected anything not in the union).
    expect(localStorage.getItem("tt_navigate_after_setup")).toBe("connection");
    // D-01 / A3: onSetupComplete closes the overlay; no dead welcome navigation.
    // BACKLOG auto-add-config fix: «Добавить конфиг» is the EXPLICIT add → register=true, so the
    // config is carded in «Подключение» (contrast «Перейти к панели управления», which omits it).
    expect(onSetupComplete).toHaveBeenCalledWith("/tmp/c.toml", true);
    expect(setWizardStep).not.toHaveBeenCalledWith("welcome");
  });

  // ── Config file label ──

  it("shows config file label when configPath present", () => {
    const w = makeWizardState({ step: "done", configPath: "/home/user/vpn.toml" });
    render(<DoneStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.done.config_file_label"))).toBeInTheDocument();
  });

  it("does not show config file label when configPath empty", () => {
    const w = makeWizardState({ step: "done", configPath: "" });
    render(<DoneStep {...w} />);
    expect(screen.queryByText(i18n.t("wizard.done.config_file_label"))).not.toBeInTheDocument();
  });

  // ── Go-to-panel button always present ──

  it("go-to-panel button is always present even without configPath", () => {
    const w = makeWizardState({ step: "done", configPath: "" });
    render(<DoneStep {...w} />);
    expect(screen.getByText(i18n.t("wizard.done.go_to_panel"))).toBeInTheDocument();
  });

  // UAT #20 (06-uat): the «Адрес сервера» card and the one-time password-reveal card
  // were REMOVED from the Done screen (the generated password lives in the saved .toml;
  // the address + CN note were noise on the success screen). Assert neither is rendered.

  it("does NOT render the one-time password-reveal card (removed UAT #20)", () => {
    const w = makeWizardState({
      step: "done",
      configPath: "/tmp/c.toml",
      vpnPassword: "Gen3ratedPass!",
    });
    render(<DoneStep {...w} />);
    expect(screen.queryByText(i18n.t("wizard.done.password_reveal_label"))).not.toBeInTheDocument();
    // The generated value is never put in the DOM here.
    expect(screen.queryByText("Gen3ratedPass!")).not.toBeInTheDocument();
  });

  it("does NOT render the resolved endpoint address card (removed UAT #20)", () => {
    const w = makeWizardState({
      step: "done",
      configPath: "/tmp/c.toml",
      resolvedEndpointAddress: "203.0.113.5:8443",
      selfSignedNoDomain: true,
    });
    render(<DoneStep {...w} />);
    expect(screen.queryByText(i18n.t("wizard.done.endpoint_address_label"))).not.toBeInTheDocument();
    expect(screen.queryByText("203.0.113.5:8443")).not.toBeInTheDocument();
    expect(screen.queryByText(i18n.t("wizard.done.cert_cn_note"))).not.toBeInTheDocument();
  });

  // ── C-09 / D-16 (06-15): soft, dismissable reachability warning ──

  it("shows the soft reachability warning ONLY when reachabilityWarning=true", () => {
    const off = makeWizardState({ step: "done", configPath: "/tmp/c.toml", reachabilityWarning: false });
    const { unmount } = render(<DoneStep {...off} />);
    expect(screen.queryByText(i18n.t("wizard.done.reachability_warning"))).not.toBeInTheDocument();
    unmount();

    const on = makeWizardState({ step: "done", configPath: "/tmp/c.toml", reachabilityWarning: true });
    render(<DoneStep {...on} />);
    expect(screen.getByText(i18n.t("wizard.done.reachability_warning"))).toBeInTheDocument();
  });

  // fix_18 (06-uat): the «Понятно» dismiss button was REMOVED — the warning is now an
  // info-only banner that stays. There must be NO dismiss button inside the warning panel.
  it("does NOT render a dismiss button — the warning is info-only (fix_18)", () => {
    const w = makeWizardState({
      step: "done",
      configPath: "/tmp/c.toml",
      reachabilityWarning: true,
    });
    render(<DoneStep {...w} />);
    // The warning text is present…
    expect(screen.getByText(i18n.t("wizard.done.reachability_warning"))).toBeInTheDocument();
    // …but there is no «Понятно»/"Got it" dismiss control anymore. The key is gone from
    // i18n; assert no button carries the old dismiss copy in either language fallback.
    expect(screen.queryByRole("button", { name: "Понятно" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Got it" })).not.toBeInTheDocument();
  });

  it("«Перейти к панели управления» stays present + enabled WHILE the warning shows (soft / non-blocking)", () => {
    const w = makeWizardState({
      step: "done",
      configPath: "/tmp/c.toml",
      reachabilityWarning: true,
    });
    render(<DoneStep {...w} />);
    const cta = screen.getByText(i18n.t("wizard.done.go_to_panel"));
    expect(cta).toBeInTheDocument();
    // The CTA's button is not disabled by the warning.
    expect(cta.closest("button")).not.toBeDisabled();
  });

  it("renders «Добавить конфиг» (primary, R-7) + «Перейти к панели» + «Сохранить как» — 3 buttons", () => {
    const w = makeWizardState({
      step: "done",
      configPath: "/tmp/c.toml",
      vpnUsername: "swift-fox",
      vpnPassword: "Gen3ratedPass!",
    });
    const { container } = render(<DoneStep {...w} />);
    // R-7: «Добавить конфиг» is now THE primary next step (was «Перейти к панели»); the
    // panel nav is demoted to secondary. Each label renders exactly once.
    expect(screen.getAllByText(i18n.t("wizard.done.add_config"))).toHaveLength(1);
    expect(screen.getAllByText(i18n.t("wizard.done.go_to_panel"))).toHaveLength(1);
    // Three buttons: add_config (primary) + go_to_panel + save_as (both secondary).
    expect(container.querySelectorAll("button").length).toBe(3);
  });
  // ── 39-19 (D-14, E9): a site problem never fails the install ──

  describe("site step warning", () => {
    const WARNING = "VPN установлен. Маскировку включить не удалось, её можно включить позже на вкладке «Сервис».";
    let writeText: ReturnType<typeof vi.fn>;

    beforeEach(() => {
      writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    });

    it("shows the warning with copyable details when the site step ended in warn", () => {
      const w = makeWizardState({
        step: "done",
        configPath: "/tmp/c.toml",
        deploySteps: { site: { step: "site", status: "warn", message: "CAMOUFLAGE_WEB_SERVER_FAILED" } },
      });
      render(<DoneStep {...w} />);
      expect(screen.getByText(WARNING)).toBeVisible();
      fireEvent.click(screen.getByRole("button", { name: "Скопировать подробности" }));
      expect(writeText).toHaveBeenCalledWith("CAMOUFLAGE_WEB_SERVER_FAILED");
    });

    it("keeps the success title and the next-step buttons next to the warning", () => {
      const w = makeWizardState({
        step: "done",
        configPath: "/tmp/c.toml",
        deploySteps: { site: { step: "site", status: "warn", message: "CAMOUFLAGE_UNAVAILABLE" } },
      });
      render(<DoneStep {...w} />);
      expect(screen.getByText(i18n.t("wizard.done.title"))).toBeVisible();
      expect(screen.getByText(i18n.t("wizard.done.add_config"))).toBeVisible();
      expect(screen.getByText(i18n.t("wizard.done.go_to_panel"))).toBeVisible();
    });

    it("never prints the step message itself", () => {
      const w = makeWizardState({
        step: "done",
        configPath: "/tmp/c.toml",
        deploySteps: { site: { step: "site", status: "warn", message: "CAMOUFLAGE_UNAVAILABLE" } },
      });
      render(<DoneStep {...w} />);
      expect(screen.queryByText("CAMOUFLAGE_UNAVAILABLE")).not.toBeInTheDocument();
    });

    it("offers no copy button when the step message is not a bare code (T-39-71)", () => {
      const w = makeWizardState({
        step: "done",
        configPath: "/tmp/c.toml",
        deploySteps: { site: { step: "site", status: "warn", message: "could not reach vpn.example.com" } },
      });
      render(<DoneStep {...w} />);
      expect(screen.getByText(WARNING)).toBeVisible();
      expect(screen.queryByRole("button", { name: "Скопировать подробности" })).not.toBeInTheDocument();
      expect(screen.queryByText(/vpn\.example\.com/)).not.toBeInTheDocument();
    });

    it("shows no warning when the site step went fine", () => {
      const w = makeWizardState({
        step: "done",
        configPath: "/tmp/c.toml",
        deploySteps: { site: { step: "site", status: "ok", message: "ok" } },
      });
      render(<DoneStep {...w} />);
      expect(screen.queryByText(WARNING)).not.toBeInTheDocument();
    });

    it("shows no warning when the site was not chosen", () => {
      const w = makeWizardState({ step: "done", configPath: "/tmp/c.toml", deploySteps: {} });
      render(<DoneStep {...w} />);
      expect(screen.queryByText(WARNING)).not.toBeInTheDocument();
    });

    it("says the same in English", async () => {
      await i18n.changeLanguage("en");
      const w = makeWizardState({
        step: "done",
        configPath: "/tmp/c.toml",
        deploySteps: { site: { step: "site", status: "warn", message: "CAMOUFLAGE_UNAVAILABLE" } },
      });
      render(<DoneStep {...w} />);
      expect(
        screen.getByText("The VPN is installed. Camouflage could not be enabled; you can enable it later on the Service tab."),
      ).toBeVisible();
    });
  });
  // G-39-50: the Rust side keeps the wizard's file out of «Подключение» behind a pending marker
  // until add_config runs, so the only register call may come from «Добавить конфиг».
  describe("G-39-50: only «Добавить конфиг» registers the config", () => {
    beforeEach(() => {
      localStorage.removeItem("tt_navigate_after_setup");
    });

    it("«Перейти к панели управления» finishes without a register flag", () => {
      const onSetupComplete = vi.fn();
      const w = makeWizardState({ step: "done", configPath: "/tmp/c.toml", onSetupComplete });
      render(<DoneStep {...w} />);
      fireEvent.click(screen.getByText(i18n.t("wizard.done.go_to_panel")));
      expect(onSetupComplete).toHaveBeenCalledTimes(1);
      expect(onSetupComplete.mock.calls[0]).toEqual(["/tmp/c.toml"]);
      expect(onSetupComplete.mock.calls[0]).toHaveLength(1);
    });

    it("«Добавить конфиг» registers exactly once and opens «Подключение»", () => {
      const onSetupComplete = vi.fn();
      const w = makeWizardState({ step: "done", configPath: "/tmp/c.toml", onSetupComplete });
      render(<DoneStep {...w} />);
      fireEvent.click(screen.getByText(i18n.t("wizard.done.add_config")));
      expect(onSetupComplete).toHaveBeenCalledTimes(1);
      expect(onSetupComplete.mock.calls[0]).toEqual(["/tmp/c.toml", true]);
      expect(localStorage.getItem("tt_navigate_after_setup")).toBe("connection");
    });

    it("«Сохранить как» saves the file and does not finish the wizard", () => {
      const onSetupComplete = vi.fn();
      const handleSaveAs = vi.fn();
      const w = makeWizardState({
        step: "done",
        configPath: "/tmp/c.toml",
        onSetupComplete,
        handleSaveAs,
      });
      render(<DoneStep {...w} />);
      fireEvent.click(screen.getByText(i18n.t("buttons.save_as")));
      expect(handleSaveAs).toHaveBeenCalledTimes(1);
      expect(onSetupComplete).not.toHaveBeenCalled();
    });
  });
});
