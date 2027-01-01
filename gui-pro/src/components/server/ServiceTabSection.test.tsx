/**
 * ServiceTabSection.test.tsx — Phase 17 Plan 06 + Phase 3 safety-net Stream 5 (Plan 03-06).
 *
 * Original Phase-17 cases (block order, anti-presence, accordion-closed, bbr toggle present):
 *   1. renders_6_blocks_in_canonical_order — BBR → MTProto → Benchmark → ProtocolUpdate → Logs → DangerZone
 *   2. restart_button_not_in_service (W5 anti-presence) — data-testid must NOT appear here
 *   3. danger_zone_accordion_closed_by_default — aria-expanded=false
 *   4. bbr_toggle_renders_and_callable — Toggle present (role=switch)
 *   5. no_danger_start_stop_button_at_orchestrator_level — FIXED false green (was :160
 *      `no_handleStopService_local`, whose name promised a danger start/stop absence
 *      assertion it never made; now asserts no start/stop control at the orchestrator level).
 *
 * Phase 3 safety-net Stream 5 ADDED characterization (RESEARCH §3 stream 5):
 *   - danger-zone accordion OPENS on click → aria-expanded flips true, content mounts
 *   - BBR loading state → spinner, NO Toggle (re-mock useBbrState loading=true)
 *   - BBR enabled state → switch aria-checked=true
 *   - BBR toggle invoked → clicking the switch calls bbr.toggle()
 *   - handleAppliedWithRefresh → after a successful update the orchestrator calls
 *     state.loadServerInfo(true) TWICE (0ms + 2500ms) — the post-update re-probe window.
 *
 * `ProtocolUpdateSection` is a light stub here: it keeps the window's portal, the list and its
 * Tauri calls out of these tests, and hands out its props. It still carries the real
 * `protocol-update-card` testid, so the order of the blocks stays checked.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { fireEvent, screen, waitFor, act, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import i18n from "../../shared/i18n";
import { renderWithProviders as render } from "../../test/test-utils";
import { makeState } from "../../test/fixtures";
import { ServiceTabSection } from "./ServiceTabSection";
import { useBbrState } from "./useBbrState";
import { useMtProtoState } from "./useMtProtoState";
import { useCamouflageState } from "./useCamouflageState";
import { useIpv6State } from "./useIpv6State";
import type { ProtocolUpdateSectionProps } from "./ProtocolUpdateSection";

// ── Mock hooks that make SSH calls on mount ──────────────────────────────────

vi.mock("./useBbrState", () => ({
  useBbrState: vi.fn(() => ({
    enabled: false,
    loading: false,
    toggle: vi.fn(async () => {}),
  })),
}));

vi.mock("./useMtProtoState", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./useMtProtoState")>()),
  useMtProtoState: vi.fn(() => ({
    status: null,
    loading: false,
    error: null,
    load: vi.fn(async () => {}),
    install: vi.fn(),
    uninstall: vi.fn(),
    installSteps: [],
    currentStep: 0,
    stepStatus: "pending" as const,
  })),
}));

// Phase 39 (CAM-02): the camouflage hook reads the server on mount; the card itself stays real.
vi.mock("./useCamouflageState", () => ({
  useCamouflageState: vi.fn(() => ({
    status: { status: "off", domain: "vpn.example.org", managedByUs: true },
    loading: false,
    busy: false,
    step: null,
    progress: 0,
    failure: null,
    refresh: vi.fn(async () => {}),
    reload: vi.fn(async () => true),
    enable: vi.fn(async () => {}),
    disable: vi.fn(async () => {}),
    replaceManual: vi.fn(async () => {}),
  })),
}));

// Phase 40 (D-23a): the IPv6 hook reads the server on mount; the card itself stays real.
vi.mock("./useIpv6State", () => ({
  useIpv6State: vi.fn(() => ({
    state: "offer" as const,
    requestEnable: vi.fn(async () => {}),
  })),
}));

// Mock leaf section components to keep their effects/portals out of these
// orchestrator tests.
vi.mock("./BenchmarkSection", () => ({
  BenchmarkSection: () => <div data-testid="benchmark-section-card">BenchmarkSection</div>,
}));

vi.mock("./LogsSection", () => ({
  LogsSection: () => <div data-testid="logs-section-card">LogsSection</div>,
}));

vi.mock("./MtProtoSection", () => ({
  MtProtoSection: () => <div data-testid="mtproto-section-card">MtProtoSection</div>,
}));

vi.mock("./DangerZoneSection", () => ({
  DangerZoneSection: () => <div data-testid="danger-zone-section">DangerZoneSection</div>,
}));

let versionCard: ProtocolUpdateSectionProps;

vi.mock("./ProtocolUpdateSection", () => ({
  ProtocolUpdateSection: (props: ProtocolUpdateSectionProps) => {
    versionCard = props;
    return <div data-testid="protocol-update-card">ProtocolUpdateSection(stub)</div>;
  },
}));

// ── Helpers ──────────────────────────────────────────────────────────────────

const mockedUseBbrState = vi.mocked(useBbrState);

function bbr(
  overrides: Partial<{
    enabled: boolean;
    unread: boolean;
    loading: boolean;
    detect: () => Promise<void>;
    toggle: () => Promise<void>;
  }> = {},
) {
  return {
    enabled: false,
    unread: false,
    loading: false,
    detect: vi.fn(async () => {}),
    toggle: vi.fn(async () => {}),
    ...overrides,
  } as unknown as ReturnType<typeof useBbrState>;
}

// ── Tests ────────────────────────────────────────────────────────────────────

describe("ServiceTabSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    void i18n.changeLanguage("ru");
    // Restore sane defaults after clearAllMocks wiped the implementations.
    mockedUseBbrState.mockImplementation(() => bbr());
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("renders_6_blocks_in_canonical_order — BBR → MTProto → Benchmark → ProtocolUpdate → Logs → DangerZone (Phase 19 Plan 19-04)", () => {
    render(<ServiceTabSection state={makeState()} />);

    const bbrCard = document.querySelector('[data-testid="bbr-card"]');
    const mtprotoCard = document.querySelector('[data-testid="mtproto-section-card"]');
    const benchmarkCard = document.querySelector('[data-testid="benchmark-section-card"]');
    const protocolUpdateCard = document.querySelector('[data-testid="protocol-update-card"]');
    const logsCard = document.querySelector('[data-testid="logs-section-card"]');

    expect(bbrCard).not.toBeNull();
    expect(mtprotoCard).not.toBeNull();
    expect(benchmarkCard).not.toBeNull();
    expect(protocolUpdateCard).not.toBeNull();
    expect(logsCard).not.toBeNull();

    // Verify document order: BBR → MTProto → Benchmark → ProtocolUpdate → Logs
    const FOLLOWING = Node.DOCUMENT_POSITION_FOLLOWING;
    expect(bbrCard!.compareDocumentPosition(mtprotoCard!) & FOLLOWING).toBeTruthy();
    expect(mtprotoCard!.compareDocumentPosition(benchmarkCard!) & FOLLOWING).toBeTruthy();
    expect(benchmarkCard!.compareDocumentPosition(protocolUpdateCard!) & FOLLOWING).toBeTruthy();
    expect(protocolUpdateCard!.compareDocumentPosition(logsCard!) & FOLLOWING).toBeTruthy();

    // Danger Zone Accordion present (title text)
    expect(screen.getByText(i18n.t("server.danger.title"))).toBeInTheDocument();
  });

  it("ipv6_card_sits_after_bbr_and_before_mtproto and the hook gets the SSH parameters and snackbar", () => {
    const state = makeState();
    render(<ServiceTabSection state={state} />);

    const bbrCard = screen.getByTestId("bbr-card");
    const ipv6Card = screen.getByTestId("ipv6-card");
    const mtprotoCard = screen.getByTestId("mtproto-section-card");
    const FOLLOWING = Node.DOCUMENT_POSITION_FOLLOWING;
    expect(bbrCard.compareDocumentPosition(ipv6Card) & FOLLOWING).toBeTruthy();
    expect(ipv6Card.compareDocumentPosition(mtprotoCard) & FOLLOWING).toBeTruthy();
    expect(vi.mocked(useIpv6State)).toHaveBeenCalledWith(state.sshParams, state.pushSuccess);
  });

  it("ipv6_card_absent_for_a_server_without_usable_ipv6 (D-23a)", () => {
    vi.mocked(useIpv6State).mockImplementation(() => ({
      state: "hidden",
      requestEnable: vi.fn(async () => {}),
    }));
    render(<ServiceTabSection state={makeState()} />);
    expect(screen.queryByTestId("ipv6-card")).toBeNull();
    expect(screen.queryByText(i18n.t("server.service.ipv6.title"))).toBeNull();
  });

  it("restart_button_not_in_service (W5 explicit anti-presence) — overview-restart-service-button MUST NOT be in Utilities", () => {
    render(<ServiceTabSection state={makeState()} />);
    expect(document.querySelector('[data-testid="overview-restart-service-button"]')).toBeNull();
    expect(document.querySelector('[data-testid="service-restart-service-button"]')).toBeNull();
  });

  it("danger_zone_accordion_closed_by_default — DangerZone content not expanded", () => {
    render(<ServiceTabSection state={makeState()} />);
    const accordionButtons = document.querySelectorAll("[aria-expanded]");
    const dangerAccordion = Array.from(accordionButtons).find((btn) =>
      btn.textContent?.includes(i18n.t("server.danger.title")),
    );
    expect(dangerAccordion).not.toBeUndefined();
    expect(dangerAccordion?.getAttribute("aria-expanded")).toBe("false");
    // Closed → the region is always mounted (Accordion keeps content for the
    // open/close transition) but marked aria-hidden so AT skips it.
    const region = document.getElementById(
      dangerAccordion!.getAttribute("aria-controls") ?? "",
    );
    expect(region).not.toBeNull();
    expect(region?.getAttribute("aria-hidden")).toBe("true");
  });

  it("danger_zone_accordion_opens_on_click — aria-expanded flips true and content mounts", async () => {
    const user = userEvent.setup();
    render(<ServiceTabSection state={makeState()} />);

    const dangerAccordion = Array.from(
      document.querySelectorAll<HTMLElement>("[aria-expanded]"),
    ).find((btn) => btn.textContent?.includes(i18n.t("server.danger.title")));
    expect(dangerAccordion).not.toBeUndefined();
    expect(dangerAccordion!.getAttribute("aria-expanded")).toBe("false");

    const region = document.getElementById(
      dangerAccordion!.getAttribute("aria-controls") ?? "",
    );
    expect(region?.getAttribute("aria-hidden")).toBe("true");

    await user.click(dangerAccordion!);

    await waitFor(() => {
      expect(dangerAccordion!.getAttribute("aria-expanded")).toBe("true");
    });
    // Opened → region revealed to assistive tech (aria-hidden cleared) and the
    // DangerZoneSection content is present inside it.
    expect(region?.getAttribute("aria-hidden")).toBe("false");
    expect(screen.getByTestId("danger-zone-section")).toBeInTheDocument();
  });

  it("bbr_toggle_renders_and_callable — BBR card shows Toggle, not loading spinner initially", () => {
    render(<ServiceTabSection state={makeState()} />);
    const bbrCard = document.querySelector('[data-testid="bbr-card"]');
    expect(bbrCard).not.toBeNull();
    const bbrToggle = bbrCard?.querySelector('[role="switch"]');
    expect(bbrToggle).not.toBeNull();
  });

  it("a BBR state that was not read is said so, cannot be switched, and is read again on return to the tab", () => {
    const detect = vi.fn(async () => {});
    mockedUseBbrState.mockImplementation(() => bbr({ unread: true, detect }));
    const { rerender } = render(<ServiceTabSection state={makeState()} active={false} />);
    const card = screen.getByTestId("bbr-card");
    expect(within(card).getByText("Не удалось проверить состояние")).toBeVisible();
    expect(within(card).queryByRole("switch")).not.toBeInTheDocument();
    expect(detect).not.toHaveBeenCalled();

    rerender(<ServiceTabSection state={makeState()} active />);
    expect(detect).toHaveBeenCalledTimes(1);

    fireEvent.click(within(card).getByRole("button", { name: "Повторить" }));
    expect(detect).toHaveBeenCalledTimes(2);

    // Asked again: the button keeps its place, so nothing jumps when no answer comes once more.
    mockedUseBbrState.mockImplementation(() => bbr({ unread: true, loading: true, detect }));
    rerender(<ServiceTabSection state={makeState()} active />);
    expect(within(card).getByRole("button", { name: "Повторить" })).toBeDisabled();
    expect(within(card).getByText(i18n.t("server.service.bbr.detecting"))).toBeVisible();
  });

  it("an MTProto state that was not read is read again on return to the tab", () => {
    const load = vi.fn(async () => {});
    const usual = vi.mocked(useMtProtoState).getMockImplementation()!;
    const mtproto = (status: unknown) =>
      vi.mocked(useMtProtoState).mockImplementation((...args) => ({
        ...usual(...args),
        status: status as ReturnType<typeof useMtProtoState>["status"],
        statusSettled: true,
        load,
      }));
    mtproto(null);
    const { rerender } = render(<ServiceTabSection state={makeState()} active={false} />);
    expect(load).not.toHaveBeenCalled();
    rerender(<ServiceTabSection state={makeState()} active />);
    expect(load).toHaveBeenCalledTimes(1);

    mtproto({ installed: false, active: false, web: { on: false } });
    rerender(<ServiceTabSection state={makeState()} active={false} />);
    rerender(<ServiceTabSection state={makeState()} active />);
    expect(load).toHaveBeenCalledTimes(1);
    vi.mocked(useMtProtoState).mockImplementation(usual);
  });

  it("bbr_loading_keeps_switch_mounted_with_aria_busy — no Loader2/Toggle swap, no flicker (B-2.5/A-1)", () => {
    // B-2.5/A-1: the loading transition must NOT unmount the switch. The shared
    // Toggle now renders the spinner INSIDE the thumb (loading prop), so the
    // role="switch" stays in the DOM across loading=false→true (kills the
    // position jump the old Loader2/Toggle swap produced). aria-busy=true marks
    // the in-flight apply for assistive tech.
    const name = i18n.t("server.service.bbr.label");

    const view = render(
      <ServiceTabSection state={makeState()} />,
    );
    // Resting state: the switch is mounted and not busy.
    const restingSwitch = screen.getByRole("switch", { name });
    expect(restingSwitch).not.toBeNull();
    expect(restingSwitch.getAttribute("aria-busy")).toBeNull();

    // Flip to loading and re-render the SAME tree — the switch must persist
    // (same role queryable before/after), now reporting aria-busy.
    mockedUseBbrState.mockImplementation(() => bbr({ loading: true }));
    view.rerender(<ServiceTabSection state={makeState()} />);

    const loadingSwitch = screen.getByRole("switch", { name });
    expect(loadingSwitch).not.toBeNull();
    expect(loadingSwitch.getAttribute("aria-busy")).toBe("true");
    // Detecting caption is shown instead of the static description.
    expect(screen.getByText(i18n.t("server.service.bbr.detecting"))).toBeInTheDocument();
  });

  it("bbr_enabled_reflected_in_switch — checked state mirrors hook.enabled=true", () => {
    mockedUseBbrState.mockImplementation(() => bbr({ enabled: true }));
    render(<ServiceTabSection state={makeState()} />);

    const bbrCard = document.querySelector('[data-testid="bbr-card"]');
    const toggle = bbrCard?.querySelector('[role="switch"]');
    expect(toggle).not.toBeNull();
    expect(toggle?.getAttribute("aria-checked")).toBe("true");
  });

  it("bbr_toggle_click_invokes_hook_toggle — clicking the switch calls bbr.toggle()", async () => {
    const toggleSpy = vi.fn(async () => {});
    mockedUseBbrState.mockImplementation(() => bbr({ toggle: toggleSpy }));

    const user = userEvent.setup();
    render(<ServiceTabSection state={makeState()} />);

    const bbrCard = document.querySelector('[data-testid="bbr-card"]');
    const toggle = bbrCard?.querySelector('[role="switch"]') as HTMLElement;
    expect(toggle).not.toBeNull();

    await user.click(toggle);
    expect(toggleSpy).toHaveBeenCalledTimes(1);
  });

  it("the version card gets what the panel's probe says about the server", () => {
    const shippedVersions = ["1.3.1", "1.3.1-mod.2"];
    const { rerender } = render(
      <ServiceTabSection
        state={makeState({ serverInfo: { version: "1.1.0", shippedVersions } as never })}
      />,
    );
    expect(versionCard.currentVersion).toBe("1.1.0");
    expect(versionCard.shippedVersions).toEqual(shippedVersions);

    // No version means no program on the server, not a version called "".
    rerender(<ServiceTabSection state={makeState({ serverInfo: { version: "" } as never })} />);
    expect(versionCard.currentVersion).toBe("unknown");
    expect(versionCard.shippedVersions).toBeUndefined();
  });

  it("handleAppliedWithRefresh_double_loadServerInfo — update applied re-probes loadServerInfo(true) at 0ms and 2500ms", () => {
    vi.useFakeTimers();
    const loadServerInfo = vi.fn().mockResolvedValue(undefined);
    render(<ServiceTabSection state={makeState({ loadServerInfo })} />);

    act(() => {
      void versionCard.onSidecarUpdateApplied!();
    });

    expect(loadServerInfo).toHaveBeenCalledTimes(1);
    expect(loadServerInfo).toHaveBeenLastCalledWith(true);

    // Second loadServerInfo only after the 2500ms post-update window.
    act(() => {
      vi.advanceTimersByTime(2499);
    });
    expect(loadServerInfo).toHaveBeenCalledTimes(1);

    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(loadServerInfo).toHaveBeenCalledTimes(2);
    expect(loadServerInfo).toHaveBeenLastCalledWith(true);
  });

  it("handleAppliedWithRefresh_settles_with_the_read — the progress window waits for the new version", async () => {
    let read!: () => void;
    const loadServerInfo = vi.fn(() => new Promise<void>((resolve) => { read = resolve; }));
    render(<ServiceTabSection state={makeState({ loadServerInfo })} />);

    const settled = vi.fn();
    const applied = versionCard.onSidecarUpdateApplied!() as Promise<void>;
    void applied.then(settled);
    await act(async () => {});
    expect(settled).not.toHaveBeenCalled();

    await act(async () => {
      read();
    });
    expect(settled).toHaveBeenCalledTimes(1);
  });

  it("no_danger_start_stop_button_at_orchestrator_level — FIXED false green (was :160 name-vs-assertion mismatch)", () => {
    // The orchestrator renders only child blocks — it must NOT directly host a
    // danger start/stop/restart control. Start/Stop live inside DangerZoneSection;
    // Restart lives in OverviewSection (SSOT, SPEC §4.1). The old test name
    // `no_handleStopService_local` promised this absence assertion but never made
    // one (it only re-checked the restart testid + structural presence). Now the
    // name matches the assertion.
    render(<ServiceTabSection state={makeState()} />);

    expect(document.querySelector('[data-testid="overview-restart-service-button"]')).toBeNull();
    expect(document.querySelector('[data-testid="service-restart-service-button"]')).toBeNull();
    expect(document.querySelector('[data-testid="service-stop-button"]')).toBeNull();
    expect(document.querySelector('[data-testid="service-start-button"]')).toBeNull();
    // The DangerZone (where Start/Stop live) is collapsed by default — its region
    // is aria-hidden, so no danger control is exposed at the orchestrator level.
    const dangerAccordion = Array.from(
      document.querySelectorAll<HTMLElement>("[aria-expanded]"),
    ).find((btn) => btn.textContent?.includes(i18n.t("server.danger.title")));
    const region = document.getElementById(
      dangerAccordion?.getAttribute("aria-controls") ?? "",
    );
    expect(region?.getAttribute("aria-hidden")).toBe("true");
  });

  it("D-07: the MTProto hook gets a callback that reloads the server info silently after an upgrade", () => {
    const loadServerInfo = vi.fn().mockResolvedValue(undefined);
    render(<ServiceTabSection state={makeState({ loadServerInfo })} />);

    const onServerChanged = vi.mocked(useMtProtoState).mock.calls[0]?.[2];
    expect(onServerChanged).toBeTypeOf("function");
    expect(loadServerInfo).not.toHaveBeenCalled();
    onServerChanged?.();
    expect(loadServerInfo).toHaveBeenCalledTimes(1);
    expect(loadServerInfo).toHaveBeenCalledWith(true);
  });

  // Phase 47: WEB of the proxy stands on the website and on the server program.
  describe("the cards WEB depends on", () => {
    const usualProxy = vi.mocked(useMtProtoState).getMockImplementation()!;
    const usualSite = vi.mocked(useCamouflageState).getMockImplementation()!;
    afterEach(() => {
      vi.mocked(useMtProtoState).mockImplementation(usualProxy);
      vi.mocked(useCamouflageState).mockImplementation(usualSite);
    });

    function show(proxy: Partial<ReturnType<typeof useMtProtoState>>, version = "1.3.1-mod.4") {
      const load = vi.fn(async () => {});
      const reload = vi.fn(async () => true);
      vi.mocked(useMtProtoState).mockImplementation((...args) => ({
        ...usualProxy(...args),
        statusSettled: true,
        load,
        ...proxy,
      }));
      vi.mocked(useCamouflageState).mockImplementation((...args) => ({ ...usualSite(...args), reload }));
      render(<ServiceTabSection state={makeState({ serverInfo: { version } as never })} />);
      return { load, reload };
    }

    const withWeb = (web: object, managedByUs = true) =>
      ({ installed: true, managedByUs, web }) as ReturnType<typeof useMtProtoState>["status"];
    const WEB_OFF = withWeb({ on: false, block: null });

    it.each([
      ["on", { status: withWeb({ on: true, block: null }) }],
      ["off", { status: WEB_OFF }],
      // The proxy was read, its WEB was not.
      ["unknown", { status: withWeb({ on: false, block: "unread" }) }],
      // Nothing was read at all, and then not yet.
      ["unknown", { status: null }],
      ["off", { status: null, statusSettled: false }],
      // WEB of somebody else's proxy is never read.
      ["off", { status: withWeb({ on: false, block: "unread" }, false) }],
      // Without a proxy there is none, whatever could not be read.
      ["off", { status: { ...withWeb({ on: false, block: "unread" }), installed: false } as typeof WEB_OFF }],
    ] as const)("hear what is known about WEB (%s)", (known, proxy) => {
      show(proxy);
      expect(vi.mocked(useCamouflageState).mock.lastCall?.[3]).toMatchObject({ proxyWeb: known });
      expect(versionCard.proxyWeb).toBe(known);
    });

    it.each([
      ["1.3.1", "off"],
      ["1.3.1-mod.4", "unknown"],
      // A program that does not say its version may be ours.
      ["", "unknown"],
    ])("a WEB nobody read is asked about only where it could be on (%s)", (version, known) => {
      show({ status: null }, version);
      expect(versionCard.proxyWeb).toBe(known);
    });

    it("the website is read again only when a change of the proxy touched it", () => {
      const { reload } = show({ status: WEB_OFF });
      const onServerChanged = vi.mocked(useMtProtoState).mock.lastCall?.[2];
      onServerChanged?.({ site: false });
      expect(reload).not.toHaveBeenCalled();
      onServerChanged?.({ site: true });
      expect(reload).toHaveBeenCalledTimes(1);
    });

    it("the proxy is read again, silently, after a change of the website and of the program", () => {
      vi.useFakeTimers();
      const { load } = show({ status: withWeb({ on: true, block: null }) });
      vi.mocked(useCamouflageState).mock.lastCall?.[3]?.onChanged?.();
      expect(load).toHaveBeenCalledExactlyOnceWith({ silent: true });
      act(() => {
        void versionCard.onSidecarUpdateApplied!();
        vi.advanceTimersByTime(2500);
      });
      expect(load).toHaveBeenCalledTimes(2);
      vi.useRealTimers();
    });
  });

  it("D-14: the camouflage card sits directly after the MTProto card and before Benchmark", () => {
    render(<ServiceTabSection state={makeState()} />);

    const mtprotoCard = document.querySelector('[data-testid="mtproto-section-card"]');
    const camouflageCard = document.querySelector('[data-testid="camouflage-section-card"]');
    const benchmarkCard = document.querySelector('[data-testid="benchmark-section-card"]');
    expect(camouflageCard).not.toBeNull();

    const FOLLOWING = Node.DOCUMENT_POSITION_FOLLOWING;
    expect(mtprotoCard!.compareDocumentPosition(camouflageCard!) & FOLLOWING).toBeTruthy();
    expect(camouflageCard!.compareDocumentPosition(benchmarkCard!) & FOLLOWING).toBeTruthy();
    // The card is a status line with one «Настроить» (39-57): no switch of its own.
    expect(within(camouflageCard as HTMLElement).getByRole("button", { name: "Настроить" })).toBeVisible();
    expect(screen.queryByRole("switch", { name: "Маскировка под сайт" })).not.toBeInTheDocument();
  });

  it("CAM-02: the camouflage hook gets the SSH parameters and the tab's visibility", () => {
    const state = makeState();
    const { rerender } = render(<ServiceTabSection state={state} active={false} />);
    expect(vi.mocked(useCamouflageState).mock.calls[0]?.[0]).toBe(state.sshParams);
    expect(vi.mocked(useCamouflageState).mock.calls[0]?.[2]).toBe(false);

    rerender(<ServiceTabSection state={state} active />);
    const calls = vi.mocked(useCamouflageState).mock.calls;
    expect(calls[calls.length - 1]?.[2]).toBe(true);
  });
});
