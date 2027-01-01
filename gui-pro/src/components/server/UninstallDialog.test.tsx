import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, waitFor, within } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { UninstallDialog } from "./UninstallDialog";
import { renderWithProviders as render } from "../../test/test-utils";

const SSH = { host: "10.0.0.1", port: 22, user: "root", password: "pass" };

// Labels (ru) — queried by accessible name, never by CSS. NOTE: there is no user-accounts
// row — users are part of the protocol and are always removed with it (18-UAT). The protocol
// row (fixed, disabled) is the stable "detection settled" anchor.
const L = {
  protocol: () => i18n.t("server.uninstall.components.protocol"),
  ufw: () => i18n.t("server.uninstall.components.ufw"),
  fail2ban: () => i18n.t("server.uninstall.components.fail2ban"),
  bbr: () => i18n.t("server.uninstall.components.bbr"),
  mtproto: () => i18n.t("server.uninstall.components.mtproto"),
  // Phase 39 (D-21): literal on purpose, so the test also pins the copy.
  site: () => "Сайт-маскировка",
};

interface MockOpts {
  ufw?: boolean;
  fail2ban?: boolean;
  mtproto?: boolean;
  /** 18-09: MTProto ownership marker (`managedByUs`) reported by mtproto_get_status. */
  mtprotoManagedByUs?: boolean;
  /** Phase 47: what the proxy has. */
  mtprotoOn?: boolean;
  web?: { on: boolean; lost: string | null; block?: string };
  bbr?: boolean;
  snapshot?: null | Record<string, unknown>;
  // 18-10: read_server_ownership_markers response (install/enable markers). Defaults to all
  // false → marker-gated affordances stay closed unless a test opts in.
  ufwInstalledMarker?: boolean;
  fail2banInstalledMarker?: boolean;
  bbrPriorMarker?: boolean;
  bbrSnapshotRevertable?: boolean;
  onUninstall?: (args: Record<string, unknown> | undefined) => void;
  /** Phase 39: what camouflage_get_status answers; "reject" = the probe fails, "pending" = never answers. */
  camouflage?: { status: string; managedByUs: boolean } | "reject" | "pending";
}

function mockInvoke(opts: MockOpts = {}) {
  vi.mocked(invoke).mockImplementation((cmd: string, args?: unknown) => {
    switch (cmd) {
      case "security_get_status":
        return Promise.resolve({
          firewall: { installed: opts.ufw ?? false },
          fail2ban: { installed: opts.fail2ban ?? false },
        });
      case "mtproto_get_status":
        return Promise.resolve({
          installed: opts.mtproto ?? false,
          managedByUs: opts.mtprotoManagedByUs ?? false,
          mtprotoOn: opts.mtprotoOn ?? opts.mtproto ?? false,
          web: opts.web ?? { on: false, lost: null },
        });
      case "detect_bbr_status":
        return Promise.resolve(opts.bbr ?? false);
      case "read_server_snapshot":
        return Promise.resolve(opts.snapshot ?? null);
      case "read_server_ownership_markers":
        return Promise.resolve({
          ufwInstalledMarker: opts.ufwInstalledMarker ?? false,
          fail2banInstalledMarker: opts.fail2banInstalledMarker ?? false,
          bbrPriorMarker: opts.bbrPriorMarker ?? false,
          bbrSnapshotRevertable: opts.bbrSnapshotRevertable ?? false,
        });
      case "camouflage_get_status":
        if (opts.camouflage === "reject") return Promise.reject(new Error("SSH_FAILED"));
        if (opts.camouflage === "pending") return new Promise(() => {});
        return Promise.resolve(opts.camouflage);
      case "uninstall_server":
        opts.onUninstall?.(args as Record<string, unknown> | undefined);
        return Promise.resolve(undefined);
      default:
        return Promise.resolve(undefined);
    }
  });
}

function renderDialog(overrides: Partial<React.ComponentProps<typeof UninstallDialog>> = {}) {
  const props = {
    open: true,
    sshParams: SSH,
    onClose: vi.fn(),
    onSuccess: vi.fn(),
    onError: vi.fn(),
    ...overrides,
  };
  render(<UninstallDialog {...props} />);
  return props;
}

describe("UninstallDialog", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  it("(a) renders ONLY detected components + the fixed protocol row (D-01)", async () => {
    // ufw present, fail2ban absent, mtproto absent, bbr absent, no snapshot.
    mockInvoke({ ufw: true, fail2ban: false, mtproto: false, bbr: false, snapshot: null });
    renderDialog();

    // ufw + the always-present protocol row are shown. There is NO user-accounts checkbox
    // (users go with the protocol — 18-UAT).
    expect(await screen.findByRole("checkbox", { name: L.ufw() })).toBeInTheDocument();
    expect(screen.getByRole("checkbox", { name: L.protocol() })).toBeInTheDocument();
    // Undetected components are NOT rendered.
    expect(screen.queryByRole("checkbox", { name: L.fail2ban() })).not.toBeInTheDocument();
    expect(screen.queryByRole("checkbox", { name: L.bbr() })).not.toBeInTheDocument();
    expect(screen.queryByRole("checkbox", { name: L.mtproto() })).not.toBeInTheDocument();
  });

  it("says to remove the relay first, only when the server has one", async () => {
    mockInvoke({ snapshot: null });
    renderDialog({ hasRelay: true });
    expect(await screen.findByText(/У сервера есть релей\. Сначала уберите его/)).toBeVisible();
    // A hint, not a lock: the relay's server may be gone.
    await waitFor(() => expect(screen.getByRole("button", { name: i18n.t("server.uninstall.confirm") })).toBeEnabled());
  });

  it("says that the list may lack a row, only when a part of the server could not be checked", async () => {
    mockInvoke({ ufw: true, camouflage: "reject" });
    renderDialog();
    expect(await screen.findByText(i18n.t("server.uninstall.check_incomplete"))).toBeVisible();
    // What was found is still offered, and the removal is still possible.
    expect(screen.getByRole("checkbox", { name: L.ufw() })).toBeChecked();
    expect(screen.getByRole("button", { name: i18n.t("server.uninstall.confirm") })).toBeEnabled();
  });

  it("does not doubt a list whose every check answered", async () => {
    mockInvoke({ ufw: true });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByText(i18n.t("server.uninstall.check_incomplete"))).not.toBeInTheDocument();
  });

  it("(a2) the protocol row is fixed/disabled (always removed — cannot be unchecked)", async () => {
    mockInvoke({ ufw: true, snapshot: null });
    renderDialog();
    const proto = await screen.findByRole("checkbox", { name: L.protocol() });
    expect(proto).toHaveAttribute("aria-checked", "true");
    expect(proto).toHaveAttribute("aria-disabled", "true");
  });

  it("(d) MTProto checkbox HIDDEN when snapshot shows telemt pre-existed (D-05)", async () => {
    // mtproto detected, but snapshot proves it pre-existed → NOT ours → no checkbox.
    mockInvoke({ mtproto: true, snapshot: { mtprotoPresent: true } });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByRole("checkbox", { name: L.mtproto() })).not.toBeInTheDocument();
  });

  it("(d2) MTProto checkbox HIDDEN when there is no snapshot (D-05)", async () => {
    mockInvoke({ mtproto: true, snapshot: null });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByRole("checkbox", { name: L.mtproto() })).not.toBeInTheDocument();
  });

  it("(d3) MTProto checkbox HIDDEN when only the snapshot proves telemt absent — no marker (WR-8)", async () => {
    // WR-8: snapshot-absence alone is NOT ownership. Without the .tt-installed-mtproto marker the
    // backend folds nothing, so the row must stay hidden (offering it would be a silent no-op).
    mockInvoke({ mtproto: true, snapshot: { mtprotoPresent: false } });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByRole("checkbox", { name: L.mtproto() })).not.toBeInTheDocument();
  });

  it("(d4) 18-09: MTProto checkbox SHOWN on a LEGACY server (no snapshot) when managedByUs=true", async () => {
    // The LEGACY hole: MTProto installed THROUGH THE APP on a server with no pre-install
    // snapshot. The ownership marker (managedByUs) proves it is ours → the row is offered.
    mockInvoke({ mtproto: true, mtprotoManagedByUs: true, snapshot: null });
    renderDialog();
    expect(await screen.findByRole("checkbox", { name: L.mtproto() })).toBeInTheDocument();
  });

  // Phase 47: WEB stands on the protocol and its website, so it ends with them.
  it.each([
    ["on", { on: true, lost: null }],
    ["switched on, but not working", { on: false, lost: "site" }],
    ["not read", { on: false, lost: null, block: "unread" }],
  ])("a proxy with WEB alone goes with the protocol (%s)", async (_name, web) => {
    mockInvoke({ mtproto: true, mtprotoManagedByUs: true, mtprotoOn: false, web });
    renderDialog();
    const row = await screen.findByRole("checkbox", { name: L.mtproto() });
    expect(row).toBeChecked();
    expect(row).toHaveAttribute("aria-disabled", "true");
  });

  it("a proxy with both may stay, and its row says that WEB does not", async () => {
    mockInvoke({ mtproto: true, mtprotoManagedByUs: true, web: { on: true, lost: null } });
    renderDialog();
    const row = await screen.findByRole("checkbox", { name: /WEB перестанет работать/ });
    const before = row.getAttribute("aria-checked");
    fireEvent.click(row);
    expect(row).toHaveAttribute("aria-checked", before === "true" ? "false" : "true");
  });

  it("a proxy with MTProto whose WEB was not read says what happens to it if it is on", async () => {
    const web = { on: false, lost: null, block: "unread" };
    mockInvoke({ mtproto: true, mtprotoManagedByUs: true, web });
    renderDialog();
    const row = await screen.findByRole("checkbox", { name: /WEB, если включён, перестанет работать/ });
    expect(row).not.toHaveAttribute("aria-disabled", "true");
  });

  it("(d5) 18-09: MTProto checkbox HIDDEN on a legacy server when managedByUs is false/undefined (D-05)", async () => {
    // Admin's own pre-existing telemt on a legacy server: detected, but no marker and no
    // snapshot → NOT ours → never offered.
    mockInvoke({ mtproto: true, mtprotoManagedByUs: false, snapshot: null });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByRole("checkbox", { name: L.mtproto() })).not.toBeInTheDocument();
  });

  it("(d6) 18-09: managedByUs=true also SHOWS the row even if the snapshot recorded telemt present (marker wins the OR)", async () => {
    // The marker is only ever written by OUR install → it authoritatively means «ours»,
    // so it wins the OR regardless of what the snapshot recorded.
    mockInvoke({ mtproto: true, mtprotoManagedByUs: true, snapshot: { mtprotoPresent: true } });
    renderDialog();
    expect(await screen.findByRole("checkbox", { name: L.mtproto() })).toBeInTheDocument();
  });

  it("(f) 18-10: BBR row SHOWN on a LEGACY server (no snapshot) when the .tt-bbr-prior marker is present", async () => {
    // BBR enabled THROUGH the app on a server with no snapshot → the marker proves it is ours.
    mockInvoke({ bbr: true, snapshot: null, bbrPriorMarker: true });
    renderDialog();
    expect(await screen.findByRole("checkbox", { name: L.bbr() })).toBeInTheDocument();
  });

  it("(f2) BBR row HIDDEN when only the snapshot proves a non-bbr algo — no marker (WR-8)", async () => {
    // WR-8: the snapshot no longer authorizes the revert; only the .tt-bbr-prior marker does.
    mockInvoke({ bbr: true, snapshot: { }, bbrSnapshotRevertable: true });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByRole("checkbox", { name: L.bbr() })).not.toBeInTheDocument();
  });

  it("(f3) 18-10: BBR row HIDDEN when detected but NOT ours (admin's own BBR — no marker, no snapshot proof)", async () => {
    // An admin's pre-existing BBR on a legacy server: on now, but neither marker nor snapshot
    // proof → the row is hidden so the user can never be led to revert a BBR that is not ours.
    mockInvoke({ bbr: true, snapshot: null });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByRole("checkbox", { name: L.bbr() })).not.toBeInTheDocument();
  });

  it("(e) confirm invokes uninstall_server with the assembled selection payload (no userConfigs field)", async () => {
    let captured: Record<string, unknown> | undefined;
    mockInvoke({
      ufw: true,
      fail2ban: true,
      bbr: true,
      mtproto: true,
      // WR-8: ownership is marker-only — the app-written markers make the mtproto + bbr rows ours
      // (shown + checked). The snapshot is no longer part of the ownership decision.
      mtprotoManagedByUs: true,
      bbrPriorMarker: true,
      onUninstall: (args) => { captured = args; },
    });
    renderDialog();

    // Wait for detection to settle (mtproto row appears only when ours).
    await screen.findByRole("checkbox", { name: L.mtproto() });

    fireEvent.click(screen.getByRole("button", { name: i18n.t("server.uninstall.confirm") }));

    await waitFor(() => {
      expect(vi.mocked(invoke)).toHaveBeenCalledWith("uninstall_server", expect.objectContaining({
        host: SSH.host,
        selection: { ufw: true, fail2ban: true, bbr: true, mtproto: true },
      }));
    });
    // 18-UAT: the payload has NO userConfigs key — users are removed with the protocol backend-side.
    expect(captured?.selection).toEqual({ ufw: true, fail2ban: true, bbr: true, mtproto: true });
  });

  // ─── FIX-03 (D-09): a failed removal reports a PresentedError, never raw text ───

  async function confirmUninstallFailing(error: string, overrides: Parameters<typeof renderDialog>[0] = {}) {
    mockInvoke();
    const base = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "uninstall_server") return Promise.reject(error);
      return base(cmd, args as never) as Promise<unknown>;
    });
    const props = renderDialog(overrides);
    fireEvent.click(await screen.findByRole("button", { name: i18n.t("server.uninstall.confirm") }));
    return props;
  }

  it("FIX-03: unknown failure text calls onError with the removal sentence and the raw text as detail", async () => {
    const props = await confirmUninstallFailing("rm: cannot remove '/opt/trusttunnel': Device busy");

    await waitFor(() => {
      expect(props.onError).toHaveBeenCalledWith({
        text: "Не удалось удалить TrustTunnel с сервера",
        detail: expect.stringContaining("Device busy"),
      });
    });
    expect(screen.queryByText(/Device busy/)).not.toBeInTheDocument();
  });

  it("FIX-03: a known SSH code calls onError with the SSH translation", async () => {
    const props = await confirmUninstallFailing("SSH_AUTH_FAILED");

    await waitFor(() => {
      expect(props.onError).toHaveBeenCalledWith({ text: i18n.t("sshErrors.authFailed") });
    });
  });

  it("D-29: the typed SSH password never reaches the activity log from a failed removal", async () => {
    const typed = "Sup3r-Secret-Pw";
    const props = await confirmUninstallFailing(`sudo said no to ${typed}`, {
      sshParams: { ...SSH, password: typed },
    });

    await waitFor(() => {
      expect(props.onError).toHaveBeenCalled();
    });
    const logged = vi
      .mocked(invoke)
      .mock.calls.filter((c) => c[0] === "write_activity_log")
      .map((c) => JSON.stringify(c[1]));
    expect(logged.length).toBeGreaterThan(0);
    expect(logged.join(" ")).not.toContain(typed);
    expect(JSON.stringify(vi.mocked(props.onError).mock.calls)).not.toContain(typed);
  });

  it("D-29: the typed host and SSH user are removed from the copied detail of a failed removal", async () => {
    const typed = { host: "vpn-host.example.net", user: "deploy_user", password: "Sup3r-Secret-Pw" };
    const props = await confirmUninstallFailing(
      `sudo: ${typed.user}@${typed.host} refused ${typed.password}: Device busy`,
      { sshParams: { ...SSH, ...typed } },
    );

    await waitFor(() => {
      expect(props.onError).toHaveBeenCalled();
    });
    const reported = vi.mocked(props.onError).mock.calls[0][0];
    // The detail must still carry the unmatched remainder, otherwise the absence checks are vacuous.
    expect(reported.detail).toContain("Device busy");
    for (const value of Object.values(typed)) {
      expect(JSON.stringify(reported)).not.toContain(value);
    }
  });
});

// Phase 37 (D-18): Cancel and the danger confirm sit in Modal's pinned footer, so the confirm
// stays in view below a long checklist. Same buttons, same lock rules.
describe("UninstallDialog: site row (Phase 39, D-21, E10)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  it("lists a fixed, disabled, checked «Сайт-маскировка» row right after the protocol row when the app manages the site", async () => {
    mockInvoke({ ufw: true, camouflage: { status: "on_builtin", managedByUs: true } });
    renderDialog();

    const site = await screen.findByRole("checkbox", { name: L.site() });
    expect(site).toHaveAttribute("aria-checked", "true");
    expect(site).toHaveAttribute("aria-disabled", "true");
    const protocol = screen.getByRole("checkbox", { name: L.protocol() });
    const ufw = screen.getByRole("checkbox", { name: L.ufw() });
    expect(protocol.compareDocumentPosition(site) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(site.compareDocumentPosition(ufw) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("never lists a hand-made site", async () => {
    mockInvoke({ camouflage: { status: "manual", managedByUs: false } });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByRole("checkbox", { name: L.site() })).not.toBeInTheDocument();
  });

  it("hides the row when there is no site", async () => {
    mockInvoke({ camouflage: { status: "off", managedByUs: false } });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByRole("checkbox", { name: L.site() })).not.toBeInTheDocument();
  });

  it("hides the row when the ownership probe fails", async () => {
    mockInvoke({ camouflage: "reject" });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.protocol() });
    expect(screen.queryByRole("checkbox", { name: L.site() })).not.toBeInTheDocument();
  });

  it("shows no placeholder row while the ownership probe is pending", async () => {
    mockInvoke({ camouflage: "pending" });
    renderDialog();
    expect(await screen.findByText("Проверяем сервер…")).toBeInTheDocument();
    expect(screen.queryByRole("checkbox", { name: L.site() })).not.toBeInTheDocument();
  });

  it("sends the same selection payload as before: the site has no checkbox of its own", async () => {
    let payload: Record<string, unknown> | undefined;
    mockInvoke({
      ufw: true,
      camouflage: { status: "on_builtin", managedByUs: true },
      onUninstall: (args) => {
        payload = args;
      },
    });
    renderDialog();
    await screen.findByRole("checkbox", { name: L.site() });
    fireEvent.click(screen.getByRole("button", { name: "Удалить" }));
    await waitFor(() => expect(payload).toBeDefined());
    expect(JSON.stringify(payload)).not.toMatch(/site|camouflage/i);
  });
});

describe("UninstallDialog pinned footer", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  it("keeps Cancel (ghost) and the danger confirm in the footer, the checklist in the body", async () => {
    mockInvoke({ ufw: true, snapshot: null });
    const props = renderDialog();

    const footer = await screen.findByTestId("modal-footer");
    const cancel = within(footer).getByRole("button", { name: i18n.t("buttons.cancel") });
    const confirm = within(footer).getByRole("button", { name: i18n.t("server.uninstall.confirm") });
    expect(cancel).toHaveAttribute("data-variant", "ghost");
    expect(confirm).toHaveAttribute("data-variant", "danger");
    expect(within(screen.getByTestId("modal-body")).getByRole("checkbox", { name: L.protocol() })).toBeInTheDocument();
    expect(within(screen.getByTestId("modal-body")).queryByRole("button", { name: i18n.t("server.uninstall.confirm") }))
      .not.toBeInTheDocument();
    fireEvent.click(cancel);
    expect(props.onClose).toHaveBeenCalledTimes(1);
  });

  it("disables Cancel and shows loading on the confirm while the removal runs", async () => {
    mockInvoke({ ufw: true, snapshot: null });
    const base = vi.mocked(invoke).getMockImplementation()!;
    vi.mocked(invoke).mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "uninstall_server") return new Promise(() => {});
      return base(cmd, args as never) as Promise<unknown>;
    });
    renderDialog();

    const footer = await screen.findByTestId("modal-footer");
    fireEvent.click(await within(footer).findByRole("button", { name: i18n.t("server.uninstall.confirm") }));

    await waitFor(() => {
      expect(within(footer).getByRole("button", { name: i18n.t("buttons.cancel") })).toBeDisabled();
    });
    expect(within(footer).getByRole("button", { name: i18n.t("server.uninstall.confirm") })).toBeDisabled();
  });

  it("disables the confirm in the footer while detection runs", async () => {
    mockInvoke({ ufw: true, snapshot: null });
    const base = vi.mocked(invoke).getMockImplementation()!;
    let release: () => void = () => {};
    const held = new Promise<void>((resolve) => { release = resolve; });
    vi.mocked(invoke).mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "security_get_status") return held.then(() => base(cmd, args as never));
      return base(cmd, args as never) as Promise<unknown>;
    });
    renderDialog();

    const footer = await screen.findByTestId("modal-footer");
    expect(within(footer).getByRole("button", { name: i18n.t("server.uninstall.confirm") })).toBeDisabled();
    release();
    await screen.findByRole("checkbox", { name: L.ufw() });
    await waitFor(() => {
      expect(within(footer).getByRole("button", { name: i18n.t("server.uninstall.confirm") })).toBeEnabled();
    });
  });
});
