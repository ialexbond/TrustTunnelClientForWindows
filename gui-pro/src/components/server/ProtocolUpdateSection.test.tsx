/**
 * The card with the server's version (Phase 19, 43): what the list holds and calls the versions,
 * when the button works, what an update asks the backend for, and that neither the password nor a
 * download address shows up anywhere (D-29).
 */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { act, screen, fireEvent, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import i18n from "../../shared/i18n";
import { renderWithProviders as render } from "../../test/test-utils";
import { activityLogSpy, expectNoSecretLogged } from "../../test/fixtures";
import { ProtocolUpdateSection } from "./ProtocolUpdateSection";
import type { SidecarReleaseInfo, SshParams } from "./useSidecarVersions";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn().mockResolvedValue(() => {}),
}));
// D-29 net (09-VALIDATION.md): route the activity-log channel through the shared
// named spy so a test can prove the GitHub release asset URL never reaches it.
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

const SSH_PARAMS: SshParams = {
  host: "203.0.113.10",
  port: 22,
  user: "root",
  password: "MOCK_PWD_DO_NOT_LEAK",
};

const RELEASES: SidecarReleaseInfo[] = [
  {
    version: "1.0.34",
    tag: "v1.0.34",
    assetDownloadUrl:
      "https://github.com/TrustTunnel/TrustTunnel/releases/download/v1.0.34/trusttunnel-v1.0.34-linux-x86_64.tar.gz",
    assetSizeBytes: 10_700_000,
    publishedAt: "2026-05-22T12:00:00Z",
  },
  {
    version: "1.0.33",
    tag: "v1.0.33",
    assetDownloadUrl:
      "https://github.com/TrustTunnel/TrustTunnel/releases/download/v1.0.33/trusttunnel-v1.0.33-linux-x86_64.tar.gz",
    assetSizeBytes: 10_600_000,
    publishedAt: "2026-05-15T12:00:00Z",
  },
  {
    version: "1.0.31",
    tag: "v1.0.31",
    assetDownloadUrl:
      "https://github.com/TrustTunnel/TrustTunnel/releases/download/v1.0.31/trusttunnel-v1.0.31-linux-x86_64.tar.gz",
    assetSizeBytes: 10_500_000,
    publishedAt: "2026-05-01T12:00:00Z",
  },
];

beforeEach(() => {
  vi.clearAllMocks();
  activityLogSpy.mockReset();
  // Wipe useSidecarVersions localStorage cache so each test starts with an
  // empty initial state — otherwise tests that need a refresh-fired invoke
  // get a cache short-circuit and the mock is never called.
  localStorage.removeItem("tt_sidecar_versions_cache");
  void i18n.changeLanguage("ru");
  // Default: list_sidecar_versions returns RELEASES.
  vi.mocked(invoke).mockImplementation(async (cmd: string) => {
    if (cmd === "list_sidecar_versions") return RELEASES;
    return null;
  });
  // listen mock returns no-op unsubscribe.
  vi.mocked(listen).mockResolvedValue(() => {});
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe("ProtocolUpdateSection", () => {
  // ─── 1: renders title ───
  it("renders_title — shows «Обновление протокола»", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    expect(screen.getByText("Обновление протокола")).toBeVisible();
    expect(screen.getByTestId("protocol-update-card")).toBeInTheDocument();
  });

  // ─── 2: dropdown options merge ───
  it("dropdown_options_merge — current + 3 versions (4 total when current not in list)", async () => {
    const user = userEvent.setup();
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.20"
      />,
    );

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 });
    });

    // Design-system Select renders options in a portal listbox — open it first.
    const wrapper = await screen.findByTestId("protocol-version-select");
    const combobox = within(wrapper).getByRole("combobox");
    await user.click(combobox);

    const listbox = await screen.findByRole("listbox");
    const options = within(listbox).getAllByRole("option");
    // current (1.0.20) + 3 from RELEASES (1.0.34, 1.0.33, 1.0.31) = 4
    expect(options).toHaveLength(4);
    // Select primitive surfaces version via option label text — extract leading semver.
    const versions = options.map((o) => (o.textContent ?? "").trim().split(/\s+/)[0]);
    expect(versions).toEqual(
      expect.arrayContaining(["1.0.20", "1.0.34", "1.0.33", "1.0.31"]),
    );
  });

  // ─── 3: dropdown dedup ───
  it("dropdown_dedup — current matches one of releases → no duplicate", async () => {
    const user = userEvent.setup();
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    // Wait for fetch first
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 });
    });

    const wrapper = await screen.findByTestId("protocol-version-select");
    const combobox = within(wrapper).getByRole("combobox");
    await user.click(combobox);

    const listbox = await screen.findByRole("listbox");
    const options = within(listbox).getAllByRole("option");
    // current (1.0.33) is already in RELEASES → dedup to 3 entries
    const versions = options.map((o) => (o.textContent ?? "").trim().split(/\s+/)[0]);
    expect(versions).toEqual(expect.arrayContaining(["1.0.34", "1.0.33", "1.0.31"]));
    // No duplicate 1.0.33
    const occurrences = versions.filter((v) => v === "1.0.33");
    expect(occurrences).toHaveLength(1);
  });

  // ─── 4: dropdown only current when no versions ───
  it("dropdown_only_current_when_no_versions — list empty → just current", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") return [];
      return null;
    });

    const user = userEvent.setup();
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 });
    });

    // After loading completes, open the listbox and verify 1 option (current).
    const wrapper = await screen.findByTestId("protocol-version-select");
    const combobox = within(wrapper).getByRole("combobox");
    await user.click(combobox);

    const listbox = await screen.findByRole("listbox");
    const options = within(listbox).getAllByRole("option");
    expect(options).toHaveLength(1);
    expect((options[0].textContent ?? "").trim().split(/\s+/)[0]).toBe("1.0.33");
  });

  // ─── 5: install disabled when selected === current ───
  it("install_disabled_when_selected_equals_current", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    const install = await screen.findByTestId("protocol-install-button");
    // Initial selectedVersion === currentVersion → button disabled
    await waitFor(() => {
      expect(install).toBeDisabled();
    });
  });

  // ─── 6: install enabled when selected differs ───
  it("install_enabled_when_selected_differs — change dropdown enables button", async () => {
    const user = userEvent.setup();
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    // Wait for versions fetch
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 });
    });

    // Open Select listbox + click 1.0.34 option
    const wrapper = await screen.findByTestId("protocol-version-select");
    const combobox = within(wrapper).getByRole("combobox");
    await user.click(combobox);

    const listbox = await screen.findByRole("listbox");
    const option = within(listbox)
      .getAllByRole("option")
      .find((o) => (o.textContent ?? "").trim().startsWith("1.0.34"));
    expect(option).toBeDefined();
    await user.click(option!);

    const install = screen.getByTestId("protocol-install-button");
    expect(install).not.toBeDisabled();
  });

  // ─── 7: install click triggers modal ───
  it("install_click_triggers_modal — clicking Install opens UpdateProgressModal", async () => {
    const user = userEvent.setup();
    // Make update_sidecar resolve (controls open modal lifecycle).
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") return RELEASES;
      if (cmd === "update_sidecar") return null;
      return null;
    });

    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    // Wait for versions fetch
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 });
    });

    // Open Select listbox + click 1.0.34 option
    const wrapper = await screen.findByTestId("protocol-version-select");
    const combobox = within(wrapper).getByRole("combobox");
    await user.click(combobox);

    const listbox = await screen.findByRole("listbox");
    const option = within(listbox)
      .getAllByRole("option")
      .find((o) => (o.textContent ?? "").trim().startsWith("1.0.34"));
    expect(option).toBeDefined();
    await user.click(option!);

    const install = screen.getByTestId("protocol-install-button");
    expect(install).not.toBeDisabled();

    // Click triggers update_sidecar invoke (Phase 18 useUpdateProgress.startUpdate)
    await user.click(install);

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith(
        "update_sidecar",
        expect.objectContaining({
          host: SSH_PARAMS.host,
          targetVersion: "1.0.34",
        }),
      );
    });

    // UpdateProgressModal becomes visible (Phase 18 frozen testid)
    await waitFor(() => {
      expect(screen.getByTestId("update-progress-modal")).toBeInTheDocument();
    });
  });

  // ─── 8: refresh button invokes hook ───
  it("refresh_button_invokes_hook — click triggers a second list_sidecar_versions call", async () => {
    const user = userEvent.setup();
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    const initialCalls = vi
      .mocked(invoke)
      .mock.calls.filter((c) => c[0] === "list_sidecar_versions").length;
    expect(initialCalls).toBe(1);

    const refresh = screen.getByTestId("protocol-refresh-button");
    await user.click(refresh);

    await waitFor(() => {
      const refreshCalls = vi
        .mocked(invoke)
        .mock.calls.filter((c) => c[0] === "list_sidecar_versions").length;
      expect(refreshCalls).toBe(2);
    });
  });

  // ─── 9: the badge says that the line of the installed version has a newer one ───
  it("badge_for_an_update — with the text of the locale, and none on the newest version", async () => {
    const card = (currentVersion: string) => (
      <ProtocolUpdateSection sshParams={SSH_PARAMS} currentVersion={currentVersion} />
    );
    const { rerender } = render(card("1.0.33"));
    const badge = await screen.findByTestId("protocol-update-badge");
    expect(badge).toBeVisible();
    expect(badge).toHaveTextContent(i18n.t("server.service.protocol.update_available_badge"));

    // The update is installed: the card is told the new version and the badge goes.
    rerender(card("1.0.34"));
    expect(screen.queryByTestId("protocol-update-badge")).not.toBeInTheDocument();
    rerender(card("1.0.31"));
    expect(screen.getByTestId("protocol-update-badge")).toBeVisible();
  });

  // ─── 11: D-29 — no password in DOM ───
  it("D-29: no password substring anywhere in rendered DOM", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    const card = await screen.findByTestId("protocol-update-card");
    // Wait for full render with all child Modal lifecycles settled
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 });
    });

    // Scan card subtree
    expect(card.textContent ?? "").not.toContain(SSH_PARAMS.password);
    // Also scan the whole document because modal portals attach to body
    expect(document.body.textContent ?? "").not.toContain(SSH_PARAMS.password);
  });

  // ─── 12: D-29 — no GitHub asset URLs in DOM ───
  it("D-29: asset URLs and binary paths never render to DOM", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    const body = document.body.textContent ?? "";
    expect(body).not.toContain("github.com/TrustTunnel/TrustTunnel/releases/download");
    expect(body).not.toContain(".tar.gz");
    expect(body).not.toContain("/opt/trusttunnel");
    expect(body).not.toContain(".bak");
  });

  // ─── 13: D-29 — no GitHub URL substring in console.warn ───
  it("D-29: console.warn never receives raw GitHub asset URL", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    // Force error path
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") throw "UPDATE_CHECK_FAILED";
      return null;
    });

    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() => expect(warnSpy).toHaveBeenCalled());

    const allArgs = warnSpy.mock.calls.flat().map((a) => String(a ?? ""));
    const joined = allArgs.join(" | ");
    expect(joined).not.toContain("github.com/TrustTunnel/TrustTunnel/releases/download");
    expect(joined).not.toContain("trusttunnel-v");
    expect(joined).not.toContain(".tar.gz");
    expect(joined).not.toContain(SSH_PARAMS.password);

    warnSpy.mockRestore();
  });

  // ─── 14: T-03 — Modal mounted unconditionally (no early-return null) ───
  it("T-03: UpdateProgressModal present in JSX even when isOpen=false (no early-return null)", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    // T-03 invariant: Modal primitive owns its lifecycle. The component MUST
    // render UpdateProgressModal as a JSX child regardless of state.phase.
    // We assert this by source-grep — see acceptance criteria — and indirectly
    // here by verifying Modal-related listen() never errors during mount,
    // which only succeeds when useUpdateProgress hook is invoked.
    expect(listen).toHaveBeenCalledWith(
      "update-protocol-step",
      expect.any(Function),
    );
  });

  // ─── 15: State G — the program on the server does not say its version ───
  it("unknown_label_when_unknown — State G shows «Версия не определена»", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="unknown"
      />,
    );

    expect(screen.getByText(/версия не определена/i)).toBeVisible();
  });

  // ─── 16: State A — Loading skeletons when initial fetch ───
  it("loading — placeholders only while there is nothing to show", async () => {
    // The first fetch never ends.
    vi.mocked(invoke).mockImplementation((cmd: string) => {
      if (cmd === "list_sidecar_versions") return new Promise(() => {});
      return Promise.resolve(null);
    });
    const card = (currentVersion: string) => (
      <ProtocolUpdateSection sshParams={SSH_PARAMS} currentVersion={currentVersion} />
    );
    const { rerender } = render(card(""));
    expect(screen.getByTestId("protocol-refresh-button")).toBeDisabled();
    expect(screen.queryByTestId("protocol-version-select")).not.toBeInTheDocument();
    expect(screen.queryByTestId("protocol-install-button")).not.toBeInTheDocument();

    // The server has answered before GitHub: its version is in the list, nothing to install yet.
    rerender(card("1.0.33"));
    expect(within(screen.getByTestId("protocol-version-select")).getByRole("combobox")).toHaveTextContent("1.0.33");
    expect(screen.getByTestId("protocol-install-button")).toBeDisabled();
  });

  // ─── 17: State F — when GitHub fails AND current is unknown → fallback shown ───
  it("error_no_versions_label — State F shows fallback label when current unknown AND fetch fails", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") throw "UPDATE_CHECK_FAILED";
      return null;
    });

    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="unknown"
      />,
    );

    // Fallback shows only when we have absolutely nothing to put in the
    // dropdown — i.e. no GitHub list and no installed current version.
    await waitFor(() => {
      expect(screen.getByText(/версии недоступны/i)).toBeVisible();
    });
  });

  // ─── 17b: when current IS known but GitHub fetch fails, dropdown still
  //         renders with the installed option — no «Версии недоступны» ───
  it("error_with_known_current — dropdown still usable, no fallback label", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") throw "UPDATE_CHECK_FAILED";
      return null;
    });

    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    // Wait for the failed fetch to settle, then assert UX fallback:
    // the dropdown wrapper is rendered (not the «Версии недоступны» label).
    await waitFor(() => {
      expect(screen.getByTestId("protocol-version-select")).toBeInTheDocument();
    });
    expect(screen.queryByText(/версии недоступны/i)).toBeNull();
  });

  // ─── 18: refresh re-entry guard (Pitfall 3) ───
  it("refresh_re_entry_guard — rapid clicks don't pile up invokes", async () => {
    // Mock invoke to resolve slowly so we can test re-entry guard
    const resolveFns: Array<() => void> = [];
    vi.mocked(invoke).mockImplementation((cmd: string) => {
      if (cmd === "list_sidecar_versions") {
        return new Promise<SidecarReleaseInfo[]>((resolve) => {
          resolveFns.push(() => resolve(RELEASES));
        });
      }
      return Promise.resolve(null);
    });

    const user = userEvent.setup();
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    // First fetch is pending (initial mount). Refresh button is disabled.
    const refresh = await screen.findByTestId("protocol-refresh-button");
    expect(refresh).toBeDisabled();

    // Try to click rapidly — disabled state should block all clicks
    fireEvent.click(refresh);
    fireEvent.click(refresh);
    fireEvent.click(refresh);

    // Still only 1 invoke (initial mount fetch)
    const calls = vi
      .mocked(invoke)
      .mock.calls.filter((c) => c[0] === "list_sidecar_versions").length;
    expect(calls).toBe(1);

    // Resolve initial fetch to clean up
    resolveFns.forEach((fn) => fn());
    await waitFor(() => expect(refresh).not.toBeDisabled());
    // Use the variable to avoid lint warning
    void user;
  });

  // ════════════════════════════════════════════════════════════════════════
  // Phase 3 safety-net Stream 5 (Plan 03-06) — KEY cascade gap + remaining gaps
  // ════════════════════════════════════════════════════════════════════════

  // ─── 20: caption shows current version (mono) when known ───
  it("caption_shows_current_version — «Текущая версия: 1.0.33» rendered", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    expect(
      screen.getByText(i18n.t("server.service.protocol.current_label_prefix")),
    ).toBeVisible();
    // Installed version value is shown inline (mono).
    expect(screen.getByText("1.0.33")).toBeVisible();
  });

  // ─── 21: caption skeleton while current version still loading ("") ───
  it("caption_skeleton_when_current_loading — empty currentVersion shows skeleton, not version text", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        // "" = SSH probe in flight (NOT "unknown" = State G). Component shows a
        // Skeleton in the caption row instead of an empty "Текущая версия: ".
        currentVersion=""
      />,
    );

    // The prefix is still rendered (it's not State G) ...
    expect(
      screen.getByText(i18n.t("server.service.protocol.current_label_prefix")),
    ).toBeVisible();
    // ... but the «не определена» State-G label is NOT shown (this is loading,
    // not not-installed).
    expect(
      screen.queryByText(i18n.t("server.service.protocol.unknown_label")),
    ).not.toBeInTheDocument();
  });

  // ─── 22: dropdown option suffixes — installed gets «(установлена)», newer gets «(новая)» ───
  it("dropdown_option_suffixes — installed «(установлена)», newer «(новая)»", async () => {
    const user = userEvent.setup();
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    const wrapper = await screen.findByTestId("protocol-version-select");
    await user.click(within(wrapper).getByRole("combobox"));
    const listbox = await screen.findByRole("listbox");
    const options = within(listbox).getAllByRole("option");
    const labels = options.map((o) => (o.textContent ?? "").trim());

    const installedSuffix = i18n.t("server.service.protocol.current_label_suffix_active");
    const newSuffix = i18n.t("server.service.protocol.current_label_suffix_new");

    // Installed 1.0.33 carries «(установлена)».
    expect(labels.find((l) => l.startsWith("1.0.33"))).toContain(installedSuffix);
    // Newer 1.0.34 carries «(новая)».
    expect(labels.find((l) => l.startsWith("1.0.34"))).toContain(newSuffix);
  });

  // ─── 23: install enabled in State G (current unknown) when a version is selected ───
  it("install_enabled_when_unknown — State G enables Install once a version is selected", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="unknown"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    // Nothing is installed, so the list stands on the newest release.
    const install = await screen.findByTestId("protocol-install-button");
    await waitFor(() => {
      expect(install).not.toBeDisabled();
    });
  });

  // ─── 24: action-row shows Skeleton (no dropdown) while modal open ───
  it("action_row_skeleton_while_modal_open — dropdown + install hidden during in-flight update", async () => {
    const user = userEvent.setup();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") return RELEASES;
      if (cmd === "update_sidecar") return null;
      return null;
    });

    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    // Select a newer version + open the install modal.
    const wrapper = await screen.findByTestId("protocol-version-select");
    await user.click(within(wrapper).getByRole("combobox"));
    const listbox = await screen.findByRole("listbox");
    const option = within(listbox)
      .getAllByRole("option")
      .find((o) => (o.textContent ?? "").trim().startsWith("1.0.34"));
    await user.click(option!);
    await user.click(screen.getByTestId("protocol-install-button"));

    // Modal opens → action row swaps to Skeletons: dropdown + install removed.
    await waitFor(() => {
      expect(screen.queryByTestId("protocol-version-select")).not.toBeInTheDocument();
    });
    expect(screen.queryByTestId("protocol-install-button")).not.toBeInTheDocument();
  });

  // ─── 25: refresh button has an accessible label ───
  it("refresh_button_aria_label — refresh button exposes check_update_aria", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    const refresh = await screen.findByTestId("protocol-refresh-button");
    expect(refresh).toHaveAttribute(
      "aria-label",
      i18n.t("server.service.protocol.check_update_aria"),
    );
  });

  // ─── 26: install button shows disabled-current tooltip when selected === current ───
  it("install_disabled_current_tooltip — title explains why Install is disabled", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    const install = await screen.findByTestId("protocol-install-button");
    // Initial selectedVersion === currentVersion → disabled with explanatory title.
    await waitFor(() => expect(install).toBeDisabled());
    expect(install).toHaveAttribute(
      "title",
      i18n.t("server.service.protocol.install_disabled_current"),
    );
  });

  // Owner, 2026-11-20 (build z3nkip): after a successful run the card still showed the old version
  // and offered the update for about two seconds.
  it("the_window_closes_over_the_new_version — it stays, with the versions of the run, until the re-read", async () => {
    const user = userEvent.setup();
    let read!: () => void;
    const onApplied = vi.fn(() => new Promise<void>((resolve) => { read = resolve; }));
    vi.mocked(invoke).mockImplementation(async (cmd: string) =>
      cmd === "list_sidecar_versions" ? RELEASES : null,
    );
    const card = (currentVersion: string) => (
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion={currentVersion}
        onSidecarUpdateApplied={onApplied}
      />
    );
    const { rerender } = render(card("1.0.33"));

    const wrapper = await screen.findByTestId("protocol-version-select");
    await user.click(within(wrapper).getByRole("combobox"));
    const newer = within(await screen.findByRole("listbox"))
      .getAllByRole("option")
      .find((o) => (o.textContent ?? "").trim().startsWith("1.0.34"));
    await user.click(newer!);
    await user.click(screen.getByTestId("protocol-install-button"));
    await waitFor(() => expect(onApplied).toHaveBeenCalledTimes(1));

    // The server is done, the version is not read yet: the window is still there.
    const transition = i18n.t("app.update.modal.version_transition", { from: "1.0.33", to: "1.0.34" });
    expect(screen.getByTestId("update-progress-modal")).toBeVisible();
    expect(screen.getByText(transition)).toBeVisible();

    // The re-read lands: the card behind has the new version, the window keeps its own two.
    rerender(card("1.0.34"));
    expect(screen.getByText(transition)).toBeVisible();
    expect(screen.queryByTestId("protocol-update-badge")).not.toBeInTheDocument();

    await act(async () => {
      read();
    });
    await waitFor(() =>
      expect(screen.queryByTestId("update-progress-modal")).not.toBeInTheDocument(),
    );
    expect(onApplied).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("protocol-install-button")).toBeDisabled();
  });

  // ─── 27: modal success → onSidecarUpdateApplied fires + GitHub list re-fetched ───
  it("modal_success_triggers_callback_and_refresh — onSidecarUpdateApplied + extra list_sidecar_versions", async () => {
    const user = userEvent.setup();
    const onApplied = vi.fn();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") return RELEASES;
      if (cmd === "update_sidecar") return null;
      return null;
    });

    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
        onSidecarUpdateApplied={onApplied}
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    const listCallsBefore = vi
      .mocked(invoke)
      .mock.calls.filter((c) => c[0] === "list_sidecar_versions").length;

    // Open dropdown, pick newer version, click Install → modal opens.
    const wrapper = await screen.findByTestId("protocol-version-select");
    await user.click(within(wrapper).getByRole("combobox"));
    const listbox = await screen.findByRole("listbox");
    const option = within(listbox)
      .getAllByRole("option")
      .find((o) => (o.textContent ?? "").trim().startsWith("1.0.34"));
    await user.click(option!);
    await user.click(screen.getByTestId("protocol-install-button"));

    // Wait for the update_sidecar invoke (the modal drives the lifecycle), then
    // for the success step that fires onSuccess → handleModalSuccess.
    await waitFor(() => {
      expect(onApplied).toHaveBeenCalled();
    });

    // handleModalSuccess also re-fetches the GitHub list (refresh()) so the
    // dropdown «(установлена)» suffix moves to the newly-installed version.
    await waitFor(() => {
      const after = vi
        .mocked(invoke)
        .mock.calls.filter((c) => c[0] === "list_sidecar_versions").length;
      expect(after).toBeGreaterThan(listCallsBefore);
    });
  });

  // ════════════════════════════════════════════════════════════════════════
  // Phase 9 Plan 09-20 — E-16 / E-7 / E-8 / §K CTA-03 regression net
  // ════════════════════════════════════════════════════════════════════════

  // ─── E-16: the refresh button brings a new list, not a new choice. ───
  it("E-16: refresh preserves the chosen target version (does not snap to installed)", async () => {
    const user = userEvent.setup();
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.31"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    // Pick 1.0.34 (a non-installed target) → Install enabled.
    const wrapper = await screen.findByTestId("protocol-version-select");
    await user.click(within(wrapper).getByRole("combobox"));
    const listbox = await screen.findByRole("listbox");
    const target = within(listbox)
      .getAllByRole("option")
      .find((o) => (o.textContent ?? "").trim().startsWith("1.0.34"));
    await user.click(target!);

    const install = screen.getByTestId("protocol-install-button");
    expect(install).not.toBeDisabled();

    // Click Refresh → list_sidecar_versions re-resolves to an equal-content
    // but NEW array instance (mock returns a fresh array each call).
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") return [...RELEASES];
      return null;
    });
    await user.click(screen.getByTestId("protocol-refresh-button"));

    await waitFor(() => {
      const calls = vi
        .mocked(invoke)
        .mock.calls.filter((c) => c[0] === "list_sidecar_versions").length;
      expect(calls).toBeGreaterThanOrEqual(2);
    });

    // The pick must survive: Install still enabled, and the Select still shows
    // 1.0.34 as its selected option (assert by combobox value text, never CSS).
    await waitFor(() => {
      expect(screen.getByTestId("protocol-install-button")).not.toBeDisabled();
    });
    const wrapper2 = screen.getByTestId("protocol-version-select");
    const combobox = within(wrapper2).getByRole("combobox");
    expect((combobox.textContent ?? "")).toContain("1.0.34");
  });

  // ─── E-16 positive control: when currentVersion legitimately CHANGES (e.g.
  //          after a successful update + re-probe), the selection follows it. ───
  it("E-16 positive control: a real currentVersion change moves the selection", async () => {
    const { rerender } = render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.31"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    // currentVersion changes (parent re-probed after an update) → selection
    // re-syncs to the new installed version, so Install is disabled again.
    rerender(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.34"
      />,
    );

    const install = await screen.findByTestId("protocol-install-button");
    await waitFor(() => {
      expect(install).toBeDisabled();
    });
    const combobox = within(
      screen.getByTestId("protocol-version-select"),
    ).getByRole("combobox");
    expect((combobox.textContent ?? "")).toContain("1.0.34");
  });

  // ─── E-7: Install must be disabled when the resolved selection is "unknown"
  //          or empty — never install a literal "unknown" version. With an empty
  //          GitHub list (but no fetch error) the dropdown renders with no real
  //          options, so the Install button is present yet DISABLED. ───
  it("E-7: Install disabled when no real version can be selected (unknown + empty list)", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") return [];
      return null;
    });

    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="unknown"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    // No real version is selectable (empty list, current="unknown") → the
    // Install button must be disabled so a literal "unknown"/empty value can
    // never reach `update_sidecar`.
    const install = await screen.findByTestId("protocol-install-button");
    await waitFor(() => {
      expect(install).toBeDisabled();
    });
  });

  // ─── E-7 positive control: a real list + concrete pick → Install enabled,
  //          and never with a literal "unknown" value. ───
  it("E-7 positive control: a concrete real pick enables Install (value !== 'unknown')", async () => {
    const user = userEvent.setup();
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="unknown"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    // Nothing is installed, so the list stands on the newest release.
    const install = await screen.findByTestId("protocol-install-button");
    await waitFor(() => expect(install).not.toBeDisabled());

    const combobox = within(
      screen.getByTestId("protocol-version-select"),
    ).getByRole("combobox");
    // The selected option is a real semver, never the literal "unknown".
    expect((combobox.textContent ?? "")).not.toContain("unknown");
    expect((combobox.textContent ?? "")).toMatch(/1\.0\.3\d/);

    // Picking a concrete version keeps Install enabled.
    await user.click(combobox);
    const listbox = await screen.findByRole("listbox");
    const opt = within(listbox)
      .getAllByRole("option")
      .find((o) => (o.textContent ?? "").trim().startsWith("1.0.33"));
    await user.click(opt!);
    expect(screen.getByTestId("protocol-install-button")).not.toBeDisabled();
  });

  // ─── E-8: a FAILED probe ("") must show the loading/retry affordance, NOT the
  //          «Версия не определена» caption. Three distinct states: "" loading,
  //          "unknown" a program that does not say its version, real semver. ───
  it("E-8: failed probe ('') shows loading, NOT the «не определена» caption", async () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion=""
      />,
    );

    // The caption is reserved for a program that does not say its version
    // (currentVersion === "unknown") — never for an in-flight/failed probe ("").
    expect(
      screen.queryByText(i18n.t("server.service.protocol.unknown_label")),
    ).not.toBeInTheDocument();
    // The loading/retry affordance is present: the «Текущая версия:» prefix is
    // shown (this is not State G), and the Refresh control lets the user retry.
    expect(
      screen.getByText(i18n.t("server.service.protocol.current_label_prefix")),
    ).toBeVisible();
    expect(screen.getByTestId("protocol-refresh-button")).toBeInTheDocument();
  });

  it("E-8 positive control: a program that does not say its version shows the caption", () => {
    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        // State G.
        currentVersion="unknown"
      />,
    );

    expect(
      screen.getByText(i18n.t("server.service.protocol.unknown_label")),
    ).toBeVisible();
  });

  // ─── Phase 43: our own build next to the official releases ───
  describe("our build", () => {
    const SHIPPED = ["1.3.1", "1.3.1-mod.2"];
    const release = (version: string): SidecarReleaseInfo => ({
      version,
      tag: `v${version}`,
      assetDownloadUrl: "",
      assetSizeBytes: 0,
      publishedAt: "",
    });
    const note = () => i18n.t("server.service.protocol.own_note");

    async function openList(user: ReturnType<typeof userEvent.setup>) {
      await user.click(within(screen.getByTestId("protocol-version-select")).getByRole("combobox"));
      return within(await screen.findByRole("listbox")).getAllByRole("option");
    }
    const labels = (options: HTMLElement[]) => options.map((o) => (o.textContent ?? "").trim());

    beforeEach(() => {
      vi.mocked(invoke).mockImplementation(async (cmd: string) =>
        cmd === "list_sidecar_versions" ? ["1.3.1", "1.1.0", "1.0.33"].map(release) : null,
      );
    });

    it("stands in the list, named as unofficial, and one line says what it is", async () => {
      const user = userEvent.setup();
      render(<ProtocolUpdateSection sshParams={SSH_PARAMS} currentVersion="1.1.0" shippedVersions={SHIPPED} />);
      await waitFor(() => expect(screen.getByTestId("protocol-refresh-button")).toBeEnabled());

      expect(labels(await openList(user))).toEqual([
        "1.3.1-mod.2 (неофициальный мод)",
        "1.3.1 (новая)",
        "1.1.0 (установлена)",
        "1.0.33",
      ]);
      expect(screen.getByText(note())).toBeVisible();
    });

    it("is installed by the same button, and so is the way back", async () => {
      const user = userEvent.setup();
      const card = (currentVersion: string) => (
        <ProtocolUpdateSection sshParams={SSH_PARAMS} currentVersion={currentVersion} shippedVersions={SHIPPED} />
      );
      const asked = () =>
        vi.mocked(invoke).mock.calls
          .filter(([cmd]) => cmd === "update_sidecar")
          .map(([, args]) => (args as { targetVersion: string }).targetVersion);

      const { rerender } = render(card("1.3.1"));
      // The newest official release: our build is a choice, no update to call for.
      await waitFor(() => expect(screen.getByTestId("protocol-refresh-button")).toBeEnabled());
      expect(screen.queryByTestId("protocol-update-badge")).not.toBeInTheDocument();
      expect(screen.getByTestId("protocol-install-button")).toBeDisabled();
      await user.click((await openList(user))[0]);
      await user.click(screen.getByTestId("protocol-install-button"));
      await waitFor(() => expect(asked()).toEqual(["1.3.1-mod.2"]));
      await waitFor(() => expect(screen.queryByTestId("update-progress-modal")).not.toBeInTheDocument());

      rerender(card("1.3.1-mod.2"));
      expect(screen.queryByTestId("protocol-update-badge")).not.toBeInTheDocument();
      expect(screen.getByTestId("protocol-install-button")).toBeDisabled();
      const options = await openList(user);
      expect(labels(options).slice(0, 2)).toEqual(["1.3.1-mod.2 (неофициальный мод, установлен)", "1.3.1"]);
      await user.click(options[1]);
      await user.click(screen.getByTestId("protocol-install-button"));
      await waitFor(() => expect(asked()).toEqual(["1.3.1-mod.2", "1.3.1"]));
    });

    it("with WEB of the Telegram proxy on, the way back asks first; our own build does not", async () => {
      const user = userEvent.setup();
      const card = (currentVersion: string) => (
        <ProtocolUpdateSection
          sshParams={SSH_PARAMS}
          currentVersion={currentVersion}
          shippedVersions={SHIPPED}
          proxyWeb="on"
        />
      );
      const asked = () =>
        vi.mocked(invoke).mock.calls
          .filter(([cmd]) => cmd === "update_sidecar")
          .map(([, args]) => (args as { targetVersion: string }).targetVersion);
      const title = i18n.t("server.service.mtproto.web.back.title");
      const choose = async (index: number) => {
        await user.click((await openList(user))[index]);
        await user.click(screen.getByTestId("protocol-install-button"));
      };

      const { rerender } = render(card("1.3.1-mod.2"));
      await waitFor(() => expect(screen.getByTestId("protocol-refresh-button")).toBeEnabled());
      await choose(1);
      expect(await screen.findByText(title)).toBeVisible();
      await user.click(screen.getByRole("button", { name: i18n.t("buttons.cancel") }));
      await waitFor(() => expect(screen.queryByText(title)).not.toBeInTheDocument());
      expect(asked()).toEqual([]);

      await user.click(screen.getByTestId("protocol-install-button"));
      const dialog = (await screen.findByText(title)).parentElement!;
      await user.click(within(dialog).getByRole("button", { name: "Установить" }));
      await waitFor(() => expect(asked()).toEqual(["1.3.1"]));
      await waitFor(() => expect(screen.queryByTestId("update-progress-modal")).not.toBeInTheDocument());

      rerender(card("1.3.1"));
      await choose(0);
      await waitFor(() => expect(asked()).toEqual(["1.3.1", "1.3.1-mod.2"]));
      expect(screen.queryByText(title)).not.toBeInTheDocument();
    });

    it.each([
      ["on", "WEB в прокси для Telegram перестанет работать"],
      ["unknown", "Если в прокси для Telegram включён WEB, он перестанет работать"],
    ] as const)("the way back says only what is known about WEB (%s)", async (proxyWeb, said) => {
      const user = userEvent.setup();
      render(
        <ProtocolUpdateSection
          sshParams={SSH_PARAMS}
          currentVersion="1.3.1-mod.2"
          shippedVersions={SHIPPED}
          proxyWeb={proxyWeb}
        />,
      );
      await waitFor(() => expect(screen.getByTestId("protocol-refresh-button")).toBeEnabled());
      await user.click((await openList(user))[1]);
      await user.click(screen.getByTestId("protocol-install-button"));
      expect(await screen.findByText(`${said}: он держится на моде сервера.`)).toBeVisible();
    });

    it("a newer build of ours is an update of the older one", async () => {
      const user = userEvent.setup();
      render(<ProtocolUpdateSection sshParams={SSH_PARAMS} currentVersion="1.3.1-mod.1" shippedVersions={SHIPPED} />);
      await waitFor(() => expect(screen.getByTestId("protocol-refresh-button")).toBeEnabled());
      expect(screen.getByTestId("protocol-update-badge")).toBeVisible();
      expect(labels(await openList(user)).slice(0, 3)).toEqual([
        "1.3.1-mod.2 (неофициальный мод, новый)",
        "1.3.1-mod.1 (неофициальный мод, установлен)",
        "1.3.1",
      ]);
    });

    it("both ways stay open when GitHub does not answer", async () => {
      const user = userEvent.setup();
      vi.mocked(invoke).mockImplementation(async (cmd: string) => {
        if (cmd === "list_sidecar_versions") throw "UPDATE_CHECK_FAILED";
        return null;
      });
      render(<ProtocolUpdateSection sshParams={SSH_PARAMS} currentVersion="1.3.1-mod.2" shippedVersions={SHIPPED} />);
      await waitFor(() => expect(screen.getByTestId("protocol-refresh-button")).toBeEnabled());
      expect(labels(await openList(user))).toEqual(["1.3.1-mod.2 (неофициальный мод, установлен)", "1.3.1"]);
    });

    it("an empty server is offered the official release first", async () => {
      render(<ProtocolUpdateSection sshParams={SSH_PARAMS} currentVersion="unknown" shippedVersions={SHIPPED} />);
      await waitFor(() => expect(screen.getByTestId("protocol-refresh-button")).toBeEnabled());
      expect(within(screen.getByTestId("protocol-version-select")).getByRole("combobox")).toHaveTextContent(/^1\.3\.1$/);
      expect(screen.getByTestId("protocol-install-button")).toBeEnabled();
    });

    it("a server it does not run on hears nothing of it", async () => {
      render(<ProtocolUpdateSection sshParams={SSH_PARAMS} currentVersion="1.3.1" shippedVersions={["1.3.1"]} />);
      await waitFor(() => expect(screen.getByTestId("protocol-refresh-button")).toBeEnabled());
      expect(screen.queryByText(note())).not.toBeInTheDocument();
    });
  });

  // ─── D-29 (09-VALIDATION.md asset-URL surface): drive the install path so the
  //          GitHub release asset/download URL flows through, then prove it
  //          never reaches the activity-log channel. ───
  it("D-29: the GitHub release asset URL never reaches the activity-log channel", async () => {
    const user = userEvent.setup();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "list_sidecar_versions") return RELEASES;
      if (cmd === "update_sidecar") return null;
      return null;
    });

    render(
      <ProtocolUpdateSection
        sshParams={SSH_PARAMS}
        currentVersion="1.0.33"
      />,
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("list_sidecar_versions", { maxCount: 3 }),
    );

    // Pick a newer release (its asset URL is in RELEASES) + kick off the install.
    const wrapper = await screen.findByTestId("protocol-version-select");
    await user.click(within(wrapper).getByRole("combobox"));
    const listbox = await screen.findByRole("listbox");
    const option = within(listbox)
      .getAllByRole("option")
      .find((o) => (o.textContent ?? "").trim().startsWith("1.0.34"));
    await user.click(option!);
    await user.click(screen.getByTestId("protocol-install-button"));

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith(
        "update_sidecar",
        expect.objectContaining({ targetVersion: "1.0.34" }),
      );
    });

    // The asset/download URL must be ABSENT from every activity-log call.
    const assetUrl = RELEASES[0].assetDownloadUrl;
    expectNoSecretLogged(assetUrl);
    expectNoSecretLogged("github.com/TrustTunnel/TrustTunnel/releases/download");
    expectNoSecretLogged(".tar.gz");
    // And the SSH password never leaks into the log channel either.
    expectNoSecretLogged(SSH_PARAMS.password);
  });

  // ─── §K CTA-03 (the install-confirm action-label assertion) was REMOVED in Phase 25.
  //     It asserted `i18n.t("server.version.confirm_install")` against a literal — a
  //     tautology over ru.json, not a rendered behaviour. The confirm dialog it described
  //     no longer exists anywhere: `VersionSection` was deleted earlier in this phase, and
  //     `ProtocolUpdateSection` — the live version-picker — installs straight from
  //     `protocol-install-button` with NO confirm step. Keeping the assertion pinned two
  //     locale leaves alive for a surface that cannot come back unchanged; when a confirm
  //     is ever reintroduced it will need copy written for it, not this one resurrected.
  //     The whole `server.version.*` block went with it (19 leaves in each locale file). ───
});
