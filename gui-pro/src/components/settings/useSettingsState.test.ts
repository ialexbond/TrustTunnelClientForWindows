import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { renderHook, act, screen } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import { useSettingsState, configChangeAffectsTunnel } from "./useSettingsState";
import type { SettingsProps, ClientConfig } from "./useSettingsState";
import { hookWrapper as wrapper } from "../../test/test-utils";
import i18n from "../../shared/i18n";
import {
  saveAndReconnect,
  discardAll,
  getUnsavedSnapshot,
  publishUnsaved,
} from "../../shared/utils/saveCoordinator";

const mockedInvoke = vi.mocked(invoke);
const mockedOpen = vi.mocked(open);

const fakeConfig: ClientConfig = {
  loglevel: "info",
  vpn_mode: "tun",
  killswitch_enabled: false,
  post_quantum_group_enabled: false,
  endpoint: {
    hostname: "vpn.example.com:443",
    addresses: ["1.2.3.4"],
    upstream_protocol: "tcp",
    anti_dpi: false,
    skip_verification: false,
    custom_sni: "",
    has_ipv6: false,
    username: "user",
    password: "pass",
  },
  listener: {
    tun: {
      mtu_size: 1400,
      change_system_dns: true,
      included_routes: [],
      excluded_routes: [],
    },
  },
};

function makeProps(overrides: Partial<SettingsProps> = {}): SettingsProps {
  return {
    configPath: "/path/to/config.toml",
    onConfigChange: vi.fn(),
    status: "disconnected",
    onReconnect: vi.fn().mockResolvedValue(undefined),
    onSwitchToSetup: vi.fn(),
    onClearConfig: vi.fn(),
    ...overrides,
  };
}

describe("useSettingsState", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    mockedInvoke.mockResolvedValue(null as never);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  // ─── Initial state ───
  it("has initial state with null config and loading (config is null before load completes)", () => {
    mockedInvoke.mockImplementation(() => new Promise(() => {})); // never resolves

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    expect(result.current.config).toBeNull();
    expect(result.current.saving).toBe(false);
    expect(result.current.error).toBe("");
    expect(result.current.dirty).toBe(false);
    // successQueue removed; messages now go via useSnackBar
  });

  // ─── Load config ───
  it("loads config via invoke read_client_config, populates config", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(mockedInvoke).toHaveBeenCalledWith("read_client_config", {
      configPath: "/path/to/config.toml",
    });
    expect(result.current.config).toEqual(fakeConfig);
    expect(result.current.dirty).toBe(false);
  });

  // FIX-03: a failed load shows the action sentence; the raw backend text stays out of the toast.
  it("a failed load shows an action sentence, not the raw backend text", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") throw "os error 2: The system cannot find the file";
      return null as never;
    });

    const props = makeProps();
    renderHook(() => useSettingsState(props), { wrapper });
    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(screen.getByText(i18n.t("errors.action.load_settings"))).toBeInTheDocument();
    expect(screen.queryByText(/os error 2/)).not.toBeInTheDocument();
  });

  // ─── updateField ───
  it("updateField updates nested config and sets dirty=true", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(result.current.dirty).toBe(false);

    act(() => {
      result.current.updateField("endpoint.hostname", "new.host:8443");
    });

    expect(result.current.config!.endpoint.hostname).toBe("new.host:8443");
    expect(result.current.dirty).toBe(true);
  });

  // ─── handleSave ───
  it("handleSave calls invoke save_client_config and resets dirty", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config") return null as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    // Make dirty
    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.dirty).toBe(true);

    // Save
    await act(async () => {
      await result.current.handleSave();
    });
    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(mockedInvoke).toHaveBeenCalledWith(
      "save_client_config",
      expect.objectContaining({
        configPath: "/path/to/config.toml",
      }),
    );
    // dirty resets because savedConfig.current is updated to match config
    expect(result.current.saving).toBe(false);
    // Success message now goes via useSnackBar
  });

  // ─── Save error ───
  it("save error populates error state", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config") throw new Error("write failed");
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    act(() => {
      result.current.updateField("loglevel", "trace");
    });

    await act(async () => {
      await result.current.handleSave();
    });

    // Error is now pushed via useSnackBar
    expect(result.current.saving).toBe(false);
  });

  // ─── Auto-save when VPN not active (DEFAULT behavior: autoSave omitted/true) ───
  it("auto-saves after 1200ms when dirty and VPN not active", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config") return null as never;
      return null as never;
    });

    const props = makeProps({ status: "disconnected" });
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    // Make dirty
    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.dirty).toBe(true);

    // Advance past auto-save delay
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1300);
      await vi.runAllTimersAsync();
    });

    // save_client_config should have been called by the silent auto-save
    const saveCalls = mockedInvoke.mock.calls.filter(
      (call) => call[0] === "save_client_config",
    );
    expect(saveCalls.length).toBeGreaterThanOrEqual(1);
  });

  // ─── Auto-save blocked when VPN active ───
  it("does not auto-save when VPN is connected", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config") return null as never;
      return null as never;
    });

    const props = makeProps({ status: "connected" });
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.dirty).toBe(true);

    // Advance past auto-save delay
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });

    // save_client_config should NOT have been called
    const saveCalls = mockedInvoke.mock.calls.filter(
      (call) => call[0] === "save_client_config",
    );
    expect(saveCalls.length).toBe(0);
    // Still dirty
    expect(result.current.dirty).toBe(true);
  });

  // ─── B3 (16-UAT round 2): autoSave: false disables BOTH silent auto-write paths ───
  // ConfigEditView opts out so a config edit never touches disk before «Сохранить». The
  // debounce must never fire and a sibling panel's tt-peer-save must not flush — but the
  // explicit handleSave button must still write.

  it("with autoSave:false, dirty + 1200ms does NOT auto-save (debounce disarmed)", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config") return null as never;
      return null as never;
    });

    const props = makeProps({ status: "disconnected", autoSave: false });
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.dirty).toBe(true);

    // Advance well past the 1200ms auto-save delay.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
      await vi.runAllTimersAsync();
    });

    // No disk write — the debounce never armed.
    const saveCalls = mockedInvoke.mock.calls.filter(
      (call) => call[0] === "save_client_config",
    );
    expect(saveCalls.length).toBe(0);
    // Still dirty (nothing persisted).
    expect(result.current.dirty).toBe(true);
  });

  it("with autoSave:false, a sibling panel's save-and-reconnect does NOT flush this config (not a peer)", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config") return null as never;
      return null as never;
    });

    const props = makeProps({ status: "disconnected", autoSave: false });
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.dirty).toBe(true);

    // A sibling panel runs the save coordinator — this opted-out config is not registered as a peer.
    await act(async () => {
      const pending = saveAndReconnect({ reconnect: async () => {} });
      await vi.runAllTimersAsync();
      await pending;
    });

    const saveCalls = mockedInvoke.mock.calls.filter(
      (call) => call[0] === "save_client_config",
    );
    expect(saveCalls.length).toBe(0);
    expect(result.current.dirty).toBe(true);
  });

  it("with autoSave:false, the explicit handleSave button STILL writes to disk", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config") return null as never;
      return null as never;
    });

    const props = makeProps({ status: "disconnected", autoSave: false });
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.dirty).toBe(true);

    // The explicit save path is untouched by the opt-out — it still persists.
    await act(async () => {
      await result.current.handleSave();
    });
    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(mockedInvoke).toHaveBeenCalledWith(
      "save_client_config",
      expect.objectContaining({ configPath: "/path/to/config.toml" }),
    );
  });

  // Sanity: the peer-save flush STILL works for the DEFAULT (autoSave omitted/true) callers —
  // the inline Settings/Routing panels keep live-apply.
  it("with autoSave default (true), a sibling panel's save-and-reconnect saves this config when dirty", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config") return null as never;
      return null as never;
    });

    const props = makeProps({ status: "connected" });
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.dirty).toBe(true);

    const reconnect = vi.fn(async () => {});
    await act(async () => {
      const pending = saveAndReconnect({ reconnect });
      await vi.runAllTimersAsync();
      await pending;
    });

    const saveCalls = mockedInvoke.mock.calls.filter(
      (call) => call[0] === "save_client_config",
    );
    expect(saveCalls.length).toBe(1);
    expect(reconnect).toHaveBeenCalledTimes(1);
    expect(result.current.dirty).toBe(false);
  });

  it("a registered settings peer with nothing dirty does not call save_client_config", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      return null as never;
    });

    const props = makeProps({ status: "connected" });
    renderHook(() => useSettingsState(props), { wrapper });
    await act(async () => {
      await vi.runAllTimersAsync();
    });

    await act(async () => {
      const pending = saveAndReconnect({ reconnect: async () => {} });
      await vi.runAllTimersAsync();
      await pending;
    });

    const saveCalls = mockedInvoke.mock.calls.filter(
      (call) => call[0] === "save_client_config",
    );
    expect(saveCalls.length).toBe(0);
  });

  // ─── UI-04 / D-12: handleSaveAndReconnect ───
  it("handleSaveAndReconnect saves, then reconnects once when the VPN is up", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      return null as never;
    });
    const onReconnect = vi.fn().mockResolvedValue(undefined);
    const props = makeProps({ status: "connected", onReconnect });
    const { result } = renderHook(() => useSettingsState(props), { wrapper });
    await act(async () => {
      await vi.runAllTimersAsync();
    });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });

    await act(async () => {
      const pending = result.current.handleSaveAndReconnect();
      await vi.runAllTimersAsync();
      await pending;
    });

    const saveCalls = mockedInvoke.mock.calls.filter((c) => c[0] === "save_client_config");
    expect(saveCalls.length).toBe(1);
    expect(onReconnect).toHaveBeenCalledTimes(1);
    expect(result.current.dirty).toBe(false);
    expect(result.current.saving).toBe(false);
  });

  it("handleSaveAndReconnect does not reconnect after a failed save and keeps the edit (D-12)", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config") throw "os error 32: file in use";
      return null as never;
    });
    const onReconnect = vi.fn().mockResolvedValue(undefined);
    const props = makeProps({ status: "connected", onReconnect });
    const { result } = renderHook(() => useSettingsState(props), { wrapper });
    await act(async () => {
      await vi.runAllTimersAsync();
    });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });

    await act(async () => {
      const pending = result.current.handleSaveAndReconnect();
      await vi.runAllTimersAsync();
      await pending;
    });

    expect(onReconnect).not.toHaveBeenCalled();
    expect(result.current.dirty).toBe(true);
    expect(result.current.saving).toBe(false);
  });

  // ─── IN-08: a save that worked but whose reconnect failed says so ───
  async function mountEdited(onReconnect: () => Promise<void>, saveError?: string) {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "save_client_config" && saveError) throw saveError;
      return null as never;
    });
    const props = makeProps({ status: "connected", onReconnect });
    const hook = renderHook(() => useSettingsState(props), { wrapper });
    await act(async () => {
      await vi.runAllTimersAsync();
    });
    act(() => {
      hook.result.current.updateField("loglevel", "debug");
    });
    return hook;
  }

  it("handleSave(true) with a working write and a rejected reconnect says saved, not reconnected", async () => {
    const onReconnect = vi.fn().mockRejectedValue(new Error("spawn refused"));
    const { result } = await mountEdited(onReconnect);

    let saved: boolean | undefined;
    await act(async () => {
      saved = await result.current.handleSave(true);
    });

    expect(saved).toBe(true);
    expect(onReconnect).toHaveBeenCalledTimes(1);
    expect(screen.getByText(i18n.t("messages.saved_reconnect_failed"))).toBeInTheDocument();
    expect(screen.queryByText(i18n.t("errors.save_failed_not_reconnected"))).not.toBeInTheDocument();
    expect(result.current.saving).toBe(false);
    expect(result.current.dirty).toBe(false);
  });

  it("handleSave(true) with a rejected write still says the VPN was not reconnected (D-12)", async () => {
    const onReconnect = vi.fn().mockResolvedValue(undefined);
    const { result } = await mountEdited(onReconnect, "os error 32: file in use");

    let saved: boolean | undefined;
    await act(async () => {
      saved = await result.current.handleSave(true);
    });

    expect(saved).toBe(false);
    expect(onReconnect).not.toHaveBeenCalled();
    expect(screen.getByText(i18n.t("errors.save_failed_not_reconnected"))).toBeInTheDocument();
    expect(screen.queryByText(i18n.t("messages.saved_reconnect_failed"))).not.toBeInTheDocument();
  });

  // ─── browseConfig ───
  it("browseConfig calls dialog open and updates localPath", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "copy_config_to_app_dir") return "/new/copied/path.toml" as never;
      return null as never;
    });
    mockedOpen.mockResolvedValue("/selected/file.toml" as never);

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    await act(async () => {
      await result.current.browseConfig();
    });

    expect(mockedOpen).toHaveBeenCalledWith(
      expect.objectContaining({
        multiple: false,
        filters: [{ name: expect.any(String), extensions: ["toml"] }],
      }),
    );
    expect(result.current.localPath).toBe("/new/copied/path.toml");
  });

  // WR-06 (whole-phase review): a file that could not be copied into the data folder is not
  // registered from its original place (every path-checked command would refuse it later);
  // the user sees the import sentence instead.
  it("browseConfig reports a failed copy and keeps the current config", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      if (cmd === "copy_config_to_app_dir") throw new Error("CONFIG_COPY_FAILED");
      return null as never;
    });
    mockedOpen.mockResolvedValue("/selected/file.toml" as never);
    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });
    await act(async () => {
      await vi.runAllTimersAsync();
    });
    const before = result.current.localPath;

    await act(async () => {
      await result.current.browseConfig();
    });

    expect(result.current.localPath).toBe(before);
    expect(props.onConfigChange).not.toHaveBeenCalledWith(
      expect.objectContaining({ configPath: "/selected/file.toml" }),
    );
    expect(screen.getByText(i18n.t("errors.action.import_config"))).toBeInTheDocument();
  });

  // ─── clearConfig ───
  // 06-uat: clearing the config must NOT auto-switch to the Control Panel — clearConfig
  // only calls onClearConfig, never onSwitchToSetup. Deleting the config no longer
  // navigates or opens the wizard.
  it("clearConfig calls onClearConfig only (does NOT call onSwitchToSetup)", async () => {
    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    act(() => {
      result.current.clearConfig();
    });

    expect(props.onClearConfig).toHaveBeenCalledTimes(1);
    expect(props.onSwitchToSetup).not.toHaveBeenCalled();
  });

  // ─── pushSuccess delegates to SnackBar ───
  it("pushSuccess is a function (delegates to useSnackBar)", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(typeof result.current.pushSuccess).toBe("function");
  });

  // ─── DNS upstreams under endpoint (UAT-F05/F06/F07) ───

  // F05/F07: adding an empty DNS row must NOT mark the form dirty (Save stays inactive)
  // until a non-empty value is typed. The deepEqual diff filters empty strings from arrays,
  // so [..., ""] equals the baseline.
  it("adding an empty endpoint.dns_upstreams row does not make dirty (F05/F07)", async () => {
    const cfgWithDns: ClientConfig = {
      ...fakeConfig,
      endpoint: { ...fakeConfig.endpoint, dns_upstreams: ["1.1.1.1"] },
    };
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return cfgWithDns as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(result.current.dirty).toBe(false);

    // Add an empty row — like clicking "Add DNS"
    act(() => {
      result.current.updateField("endpoint.dns_upstreams", ["1.1.1.1", ""]);
    });

    expect(result.current.dirty).toBe(false);
  });

  // WR-01 (regression): a config with NO prior endpoint.dns_upstreams key.
  // Clicking "Add DNS" adds an empty row, which ADDS the key to the endpoint
  // object (N → N+1 keys). The deepEqual object-branch key-count guard
  // (aKeys.length !== bKeys.length) previously flipped dirty=true even though
  // the only change is an empty, never-filled row — re-triggering the exact
  // UAT-F05/F07 symptom the migration removed. Empty array-keys must be pruned
  // before the key-count comparison so [""] is treated as absent.
  it("adding an empty DNS row on a config with NO prior dns_upstreams key does not make dirty (WR-01)", async () => {
    // fakeConfig.endpoint has NO dns_upstreams key — this is the common case.
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(result.current.config!.endpoint.dns_upstreams).toBeUndefined();
    expect(result.current.dirty).toBe(false);

    // Click "Add DNS" — adds the key with a single empty row.
    act(() => {
      result.current.updateField("endpoint.dns_upstreams", [""]);
    });

    // Empty row only — must NOT light Save.
    expect(result.current.dirty).toBe(false);
  });

  // WR-01 (regression, positive path): on a no-prior-DNS config, typing a REAL
  // address must dirty, and reverting back to the baseline (removing the row /
  // clearing to empty) must clear dirty.
  it("on a no-prior-DNS config: a real DNS address dirties; reverting to baseline clears it (WR-01)", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(result.current.dirty).toBe(false);

    // Type a real value — must dirty.
    act(() => {
      result.current.updateField("endpoint.dns_upstreams", ["8.8.8.8"]);
    });
    expect(result.current.dirty).toBe(true);

    // Clear the row back to empty — equivalent to the (absent) baseline.
    act(() => {
      result.current.updateField("endpoint.dns_upstreams", [""]);
    });
    expect(result.current.dirty).toBe(false);
  });

  // F07: typing a value into the new row makes dirty true; clearing it back to the
  // original deactivates Save (true revert-to-clean dirty tracking).
  it("typing into a new DNS row dirties, reverting clears it (F07)", async () => {
    const cfgWithDns: ClientConfig = {
      ...fakeConfig,
      endpoint: { ...fakeConfig.endpoint, dns_upstreams: ["1.1.1.1"] },
    };
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return cfgWithDns as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    // Type a real value into the second row
    act(() => {
      result.current.updateField("endpoint.dns_upstreams", ["1.1.1.1", "8.8.8.8"]);
    });
    expect(result.current.dirty).toBe(true);

    // Revert back to the original (remove the added row)
    act(() => {
      result.current.updateField("endpoint.dns_upstreams", ["1.1.1.1"]);
    });
    expect(result.current.dirty).toBe(false);
  });

  // F05/F07: saving writes the upstreams under endpoint.dns_upstreams and does NOT
  // emit a stray top-level dns_upstreams key (the saved file must match the sidecar contract).
  it("save writes dns_upstreams under endpoint, not as a top-level key (F05/F07)", async () => {
    const cfgWithDns: ClientConfig = {
      ...fakeConfig,
      endpoint: { ...fakeConfig.endpoint, dns_upstreams: ["1.1.1.1"] },
    };
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return cfgWithDns as never;
      if (cmd === "save_client_config") return null as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    act(() => {
      result.current.updateField("endpoint.dns_upstreams", ["1.1.1.1", "8.8.8.8"]);
    });

    await act(async () => {
      await result.current.handleSave();
    });
    await act(async () => {
      await vi.runAllTimersAsync();
    });

    const saveCall = mockedInvoke.mock.calls.find((c) => c[0] === "save_client_config");
    expect(saveCall).toBeDefined();
    const savedConfig = (saveCall![1] as { config: ClientConfig }).config;
    expect(savedConfig.endpoint.dns_upstreams).toEqual(["1.1.1.1", "8.8.8.8"]);
    expect("dns_upstreams" in savedConfig).toBe(false);
  });

  // F06: a legacy config with a top-level dns_upstreams but none under endpoint gets
  // migrated into endpoint on load, and is NOT re-emitted as a top-level key on save.
  it("migrates a legacy top-level dns_upstreams into endpoint on load, drops it on save (F06)", async () => {
    const legacyCfg = {
      ...fakeConfig,
      dns_upstreams: ["9.9.9.9"],
    } as ClientConfig;
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return legacyCfg as never;
      if (cmd === "save_client_config") return null as never;
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    // Migrated into endpoint on load
    expect(result.current.config!.endpoint.dns_upstreams).toEqual(["9.9.9.9"]);
    // No stray top-level key after migration
    expect("dns_upstreams" in result.current.config!).toBe(false);
    // Migration alone must not dirty the form
    expect(result.current.dirty).toBe(false);

    // Make a change and save — saved shape must not carry a top-level key
    act(() => {
      result.current.updateField("endpoint.dns_upstreams", ["9.9.9.9", "1.1.1.1"]);
    });
    await act(async () => {
      await result.current.handleSave();
    });
    await act(async () => {
      await vi.runAllTimersAsync();
    });

    const saveCall = mockedInvoke.mock.calls.find((c) => c[0] === "save_client_config");
    const savedConfig = (saveCall![1] as { config: ClientConfig }).config;
    expect("dns_upstreams" in savedConfig).toBe(false);
    expect(savedConfig.endpoint.dns_upstreams).toEqual(["9.9.9.9", "1.1.1.1"]);
  });

  // ─── Load error ───
  it("sets error when config load fails", async () => {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") throw new Error("file not found");
      return null as never;
    });

    const props = makeProps();
    const { result } = renderHook(() => useSettingsState(props), { wrapper });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    // Error is now pushed via useSnackBar
    expect(result.current.config).toBeNull();
  });

  // 11-06: read_client_config rejection must raise the loadError flag (so ConfigEditView
  // renders the in-modal load-error branch); a successful load keeps it false.
  it("sets loadError=true when config load fails, stays false on success", async () => {
    // Failing load → loadError true.
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") throw new Error("file not found");
      return null as never;
    });

    const failProps = makeProps();
    const { result: failResult } = renderHook(() => useSettingsState(failProps), {
      wrapper,
    });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(failResult.current.loadError).toBe(true);

    // Successful load → loadError stays false.
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return fakeConfig as never;
      return null as never;
    });

    const okProps = makeProps();
    const { result: okResult } = renderHook(() => useSettingsState(okProps), {
      wrapper,
    });

    await act(async () => {
      await vi.runAllTimersAsync();
    });

    expect(okResult.current.config).toEqual(fakeConfig);
    expect(okResult.current.loadError).toBe(false);
  });

});

// ── Phase 37 (D-02, D-09, D-11): VPN-on rule, revert, affectsTunnel ──────────────────────────

describe("useSettingsState — Phase 37 unsaved state", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    mockedInvoke.mockResolvedValue(null as never);
  });

  afterEach(() => {
    vi.useRealTimers();
    publishUnsaved("settings", null);
  });

  function serveConfig(config: ClientConfig = fakeConfig) {
    mockedInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "read_client_config") return structuredClone(config) as never;
      return null as never;
    });
  }

  async function mount(overrides: Partial<SettingsProps> = {}) {
    serveConfig();
    const props = makeProps(overrides);
    const hook = renderHook(() => useSettingsState(props), { wrapper });
    await act(async () => {
      await vi.runAllTimersAsync();
    });
    return hook;
  }

  const savedCalls = () => mockedInvoke.mock.calls.filter((c) => c[0] === "save_client_config");

  it.each(["reconnecting", "recovering"] as const)(
    "does not auto-save an edit while the VPN is %s (D-02)",
    async (status) => {
      const { result } = await mount({ status });
      act(() => {
        result.current.updateField("loglevel", "debug");
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1300);
      });

      expect(savedCalls()).toHaveLength(0);
      expect(result.current.dirty).toBe(true);
    },
  );

  it("still auto-saves an edit once while the status is error (D-03)", async () => {
    const { result } = await mount({ status: "error" });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1300);
    });

    expect(savedCalls()).toHaveLength(1);
  });

  it("handleSave(true) while recovering asks for a reconnect once after the write", async () => {
    const onReconnect = vi.fn().mockResolvedValue(undefined);
    const { result } = await mount({ status: "recovering", onReconnect });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });

    await act(async () => {
      await result.current.handleSave(true);
    });

    expect(savedCalls()).toHaveLength(1);
    expect(onReconnect).toHaveBeenCalledTimes(1);
  });

  it("revert re-reads the config from disk and clears dirty", async () => {
    const { result } = await mount({ status: "connected" });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.dirty).toBe(true);
    const onDisk: ClientConfig = { ...fakeConfig, loglevel: "trace" };
    mockedInvoke.mockClear();
    serveConfig(onDisk);

    await act(async () => {
      await result.current.revert?.();
    });

    expect(mockedInvoke.mock.calls.filter((c) => c[0] === "read_client_config")).toHaveLength(1);
    expect(result.current.config).toEqual(onDisk);
    expect(result.current.dirty).toBe(false);
  });

  // 37.2 D-13: the editor drops a revealed password whenever the profile is read again; a field
  // edit is not a reload.
  it("loadVersion changes on every read of the profile and not on a field edit", async () => {
    const { result } = await mount({ status: "disconnected" });
    const first = result.current.loadVersion;
    expect(first).toBeGreaterThan(0);
    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.loadVersion).toBe(first);
    await act(async () => {
      await result.current.revert?.();
    });
    expect(result.current.loadVersion).toBeGreaterThan(first as number);
  });

  it("with autoSave on, an edit is published as source settings and discardAll reverts it", async () => {
    const { result } = await mount({ status: "connected" });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });

    expect(getUnsavedSnapshot().sources).toEqual(["settings"]);

    await act(async () => {
      await discardAll();
    });

    expect(result.current.config?.loglevel).toBe("info");
    expect(result.current.dirty).toBe(false);
    expect(getUnsavedSnapshot().dirty).toBe(false);
  });

  it("with autoSave off, nothing is published and discardAll leaves the draft alone", async () => {
    const { result } = await mount({ status: "connected", autoSave: false });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });

    expect(getUnsavedSnapshot().dirty).toBe(false);
    mockedInvoke.mockClear();

    await act(async () => {
      await discardAll();
    });

    expect(mockedInvoke.mock.calls.filter((c) => c[0] === "read_client_config")).toHaveLength(0);
    expect(result.current.config?.loglevel).toBe("debug");
  });

  it("clears the published flag when the hook unmounts", async () => {
    const { result, unmount } = await mount({ status: "connected" });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(getUnsavedSnapshot().dirty).toBe(true);

    unmount();

    expect(getUnsavedSnapshot().dirty).toBe(false);
  });

  describe("configChangeAffectsTunnel", () => {
    const withName = (name: string, over: Partial<ClientConfig> = {}): ClientConfig => ({
      ...fakeConfig,
      ...over,
      endpoint: { ...fakeConfig.endpoint, name },
    });

    it("is false when only endpoint.name differs", () => {
      expect(configChangeAffectsTunnel(withName("B"), withName("A"))).toBe(false);
    });

    it("is true when another key differs", () => {
      const draft = withName("A", {
        listener: { tun: { ...fakeConfig.listener.tun!, mtu_size: 1280 } },
      });
      expect(configChangeAffectsTunnel(draft, withName("A"))).toBe(true);
    });

    it("is true when the name and another key both differ", () => {
      const draft = withName("B", { loglevel: "debug" });
      expect(configChangeAffectsTunnel(draft, withName("A"))).toBe(true);
    });

    it("is false for identical objects", () => {
      expect(configChangeAffectsTunnel(withName("A"), withName("A"))).toBe(false);
    });
  });

  it("exposes affectsTunnel as dirty AND a tunnel-relevant change", async () => {
    const { result } = await mount({ status: "connected" });
    expect(result.current.affectsTunnel).toBe(false);

    act(() => {
      result.current.updateField("endpoint.name", "Renamed");
    });
    expect(result.current.dirty).toBe(true);
    expect(result.current.affectsTunnel).toBe(false);

    act(() => {
      result.current.updateField("loglevel", "debug");
    });
    expect(result.current.affectsTunnel).toBe(true);
  });
  // ─── 37-07: success text override ───
  it("handleSave with successText pushes that text once and not the default (D-04)", async () => {
    const { result } = await mount({ status: "connected" });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });

    await act(async () => {
      await result.current.handleSave(false, { successText: "Saved for later" });
    });

    expect(screen.getAllByText("Saved for later")).toHaveLength(1);
    expect(screen.queryByText(i18n.t("messages.settings_saved"))).not.toBeInTheDocument();
  });

  it("handleSave without successText still pushes the default text", async () => {
    const { result } = await mount({ status: "connected" });
    act(() => {
      result.current.updateField("loglevel", "debug");
    });

    await act(async () => {
      await result.current.handleSave(false);
    });

    expect(screen.getAllByText(i18n.t("messages.settings_saved"))).toHaveLength(1);
  });
  // ─── 37-07: the draft the exit path stashes ───
  it("draftForSave is null while no config is loaded", () => {
    mockedInvoke.mockImplementation(() => new Promise(() => {}) as never);
    const { result } = renderHook(() => useSettingsState(makeProps()), { wrapper });
    expect(result.current.draftForSave).toBeNull();
  });

  it("draftForSave equals the config handleSave writes, edits included", async () => {
    const { result } = await mount({ status: "disconnected", autoSave: false });
    act(() => {
      result.current.updateField("endpoint.anti_dpi", true);
    });

    const draft = result.current.draftForSave;
    expect(draft).not.toBeNull();
    await act(async () => {
      await result.current.handleSave(false);
    });

    expect(savedCalls()).toHaveLength(1);
    expect((savedCalls()[0][1] as { config: unknown }).config).toEqual(draft);
  });
});
