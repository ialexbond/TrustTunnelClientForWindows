import { describe, it, expect, beforeEach, vi, type Mock } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { lookupSshError } from "../../shared/utils/translateSshError";
import {
  useSecurityState,
  validatePort,
  validateSource,
  validateComment,
  validateIp,
  type SecurityStatus,
  type SshParams,
} from "./useSecurityState";

// Mock useConfirm: always resolve `true` so confirm-gated actions proceed.
// Individual tests can override via mockConfirm.mockResolvedValueOnce(false).
const mockConfirm = vi.fn().mockResolvedValue(true);
vi.mock("../../shared/ui/useConfirm", () => ({
  useConfirm: () => mockConfirm,
}));

// ─── Helpers ─────────────────────────────────────────

const mockInvoke = vi.mocked(invoke) as unknown as Mock;

const mockSshParams: SshParams = {
  host: "1.2.3.4",
  port: 22,
  user: "root",
  password: "pass",
  keyPath: "",
};

const mockPushSuccess = vi.fn();

function makeSecurityStatus(overrides?: Partial<SecurityStatus>): SecurityStatus {
  return {
    fail2ban: {
      installed: true,
      active: true,
      jails: [
        {
          name: "sshd",
          enabled: true,
          currently_failed: 2,
          total_failed: 10,
          currently_banned: 1,
          total_banned: 5,
          banned_ips: ["10.0.0.1"],
          maxretry: 5,
          bantime: "600",
          findtime: "600",
        },
      ],
    },
    firewall: {
      installed: true,
      active: true,
      default_in: "deny",
      default_out: "allow",
      default_routed: "disabled",
      logging: "on",
      rules: [
        { number: 1, to: "22/tcp", from: "Anywhere", action: "ALLOW IN", proto: "tcp", comment: "SSH", keeps_ssh: true },
        { number: 2, to: "443/tcp", from: "Anywhere", action: "ALLOW IN", proto: "tcp", comment: "VPN", keeps_ssh: false },
      ],
      current_ssh_port: 22,
      vpn_port: 443,
    },
    ...overrides,
  };
}

function setupInvokeForLoad(status?: SecurityStatus) {
  const data = status ?? makeSecurityStatus();
  mockInvoke.mockImplementation(async (cmd: string) => {
    if (cmd === "security_get_status") return data;
    return null;
  });
}

// ─── Pure validator tests ───────────────────────────

describe("validatePort", () => {
  it("accepts valid single port", () => {
    expect(validatePort("80")).toBeNull();
    expect(validatePort("443")).toBeNull();
    expect(validatePort("65535")).toBeNull();
  });

  it("accepts valid port range", () => {
    expect(validatePort("80:90")).toBeNull();
    expect(validatePort("1024:2048")).toBeNull();
  });

  it("rejects empty port", () => {
    expect(validatePort("")).toBe("server.security.errors.port_empty");
    expect(validatePort("  ")).toBe("server.security.errors.port_empty");
  });

  it("rejects shell injection", () => {
    expect(validatePort("80; rm -rf /")).toBe("server.security.errors.port_invalid");
    expect(validatePort("$(whoami)")).toBe("server.security.errors.port_invalid");
    expect(validatePort("80`id`")).toBe("server.security.errors.port_invalid");
  });

  it("rejects out of range port", () => {
    expect(validatePort("0")).toBe("server.security.errors.port_out_of_range");
    expect(validatePort("70000")).toBe("server.security.errors.port_out_of_range");
  });

  it("rejects invalid range (start >= end)", () => {
    expect(validatePort("90:80")).toBe("server.security.errors.port_range_invalid");
    expect(validatePort("80:80")).toBe("server.security.errors.port_range_invalid");
  });
});

describe("validateSource", () => {
  it("accepts empty and 'any'", () => {
    expect(validateSource("")).toBeNull();
    expect(validateSource("any")).toBeNull();
  });

  it("accepts valid IPv4 and CIDR", () => {
    expect(validateSource("10.0.0.1")).toBeNull();
    expect(validateSource("192.168.0.0/24")).toBeNull();
  });

  it("accepts valid IPv6", () => {
    expect(validateSource("::1")).toBeNull();
    expect(validateSource("fe80::1")).toBeNull();
  });

  it("rejects non-IP characters", () => {
    expect(validateSource("abc; rm -rf /")).toBe("server.security.errors.source_invalid");
    expect(validateSource("$(whoami)")).toBe("server.security.errors.source_invalid");
  });

  it("rejects strings without dot or colon", () => {
    expect(validateSource("12345")).toBe("server.security.errors.source_invalid");
  });
});

describe("validateComment", () => {
  it("accepts normal comments", () => {
    expect(validateComment("SSH access")).toBeNull();
    expect(validateComment("")).toBeNull();
  });

  it("rejects backticks and dollar signs", () => {
    expect(validateComment("`whoami`")).toBe("server.security.errors.comment_bad_chars");
    expect(validateComment("$HOME")).toBe("server.security.errors.comment_bad_chars");
  });

  it("rejects too long comments", () => {
    expect(validateComment("a".repeat(81))).toBe("server.security.errors.comment_too_long");
  });
});

describe("validateIp", () => {
  it("accepts valid IPv4", () => {
    expect(validateIp("192.168.1.1")).toBeNull();
  });

  it("accepts valid IPv6", () => {
    expect(validateIp("::1")).toBeNull();
    expect(validateIp("fe80::1")).toBeNull();
  });

  it("rejects empty", () => {
    expect(validateIp("")).toBe("server.security.errors.ip_invalid");
  });

  it("rejects non-IP characters", () => {
    expect(validateIp("abc; rm -rf /")).toBe("server.security.errors.ip_invalid");
    expect(validateIp("10.0.0.1; drop")).toBe("server.security.errors.ip_invalid");
  });

  it("rejects strings without dot or colon", () => {
    expect(validateIp("12345")).toBe("server.security.errors.ip_invalid");
  });
});

// ─── Hook tests ─────────────────────────────────────

describe("useSecurityState", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockInvoke.mockResolvedValue(null);
  });

  it("starts with status=null and loading (until resolved)", () => {
    mockInvoke.mockImplementation(() => new Promise(() => {})); // never resolves
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));
    expect(result.current.status).toBeNull();
    expect(result.current.loading).toBe(true);
  });

  it("loads security status on mount via invoke('security_get_status')", async () => {
    setupInvokeForLoad();
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    expect(result.current.status).not.toBeNull();
    expect(result.current.status!.fail2ban.installed).toBe(true);
    expect(result.current.status!.firewall.rules).toHaveLength(2);
    expect(mockInvoke).toHaveBeenCalledWith("security_get_status", expect.objectContaining({
      host: "1.2.3.4",
      port: 22,
      user: "root",
    }));
  });

  it("load() re-fetches status and updates state", async () => {
    setupInvokeForLoad();
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    // Change mock data and reload
    const updated = makeSecurityStatus({
      fail2ban: { installed: false, active: false, jails: [] },
    });
    setupInvokeForLoad(updated);

    await act(async () => {
      await result.current.load();
    });

    expect(result.current.status!.fail2ban.installed).toBe(false);
  });

  it("install fail2ban invokes 'security_install_fail2ban' (no hook confirm — UI layer owns it)", async () => {
    // P UAT 2026-05-04: hook-internal confirms removed (mirror Brandmauer
    // overhaul). installFail2ban now pure invoke; Fail2banModal owns confirm UX.
    setupInvokeForLoad();
    mockConfirm.mockClear();
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    await act(async () => {
      await result.current.installFail2ban();
    });

    expect(mockConfirm).not.toHaveBeenCalled();
    await vi.waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("security_install_fail2ban", expect.objectContaining({
        host: "1.2.3.4",
      }));
    });
  });

  it.each([
    [false, "server.security.snack.fail2ban_installed"],
    [true, "server.security.snack.fail2ban_installed_settings_kept"],
  ])("an install says whether the settings of the server stayed (%s)", async (settingsKept, message) => {
    setupInvokeForLoad();
    const loadAnswers = mockInvoke.getMockImplementation();
    mockInvoke.mockImplementation((command: string, args?: unknown) =>
      command === "security_install_fail2ban"
        ? Promise.resolve({ settingsKept })
        : loadAnswers?.(command, args),
    );
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));
    await vi.waitFor(() => expect(result.current.loading).toBe(false));

    await act(async () => {
      await result.current.installFail2ban();
    });

    expect(mockPushSuccess).toHaveBeenCalledWith(i18n.t(message));
  });

  it("install firewall passes sshParams + keepHttpOpen=false (no hook confirm)", async () => {
    // P UAT 2026-05-03: hook-internal confirms removed (Brandmauer overhaul).
    // installFirewall теперь pure invoke — UI layer (FirewallModal) owns confirm UX.
    setupInvokeForLoad();
    mockConfirm.mockClear();
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    await act(async () => {
      await result.current.installFirewall();
    });

    // mockConfirm should NOT have been called from the hook anymore.
    expect(mockConfirm).not.toHaveBeenCalled();
    await vi.waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("security_install_firewall", expect.objectContaining({
        host: "1.2.3.4",
        keepHttpOpen: false,
      }));
    });
  });

  it("addRule validates port/source/comment before invoke", async () => {
    setupInvokeForLoad();
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    // Set valid rule
    act(() => {
      result.current.setNewRule({ port: "443", proto: "tcp", action: "allow", from: "", comment: "VPN" });
    });

    await act(async () => {
      await result.current.addRule();
    });

    await vi.waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("security_firewall_add_rule", expect.objectContaining({
        rule: expect.objectContaining({ port: "443" }),
      }));
    });
  });

  it("addRule rejects invalid port (shows error, does NOT invoke add_rule)", async () => {
    setupInvokeForLoad();
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    act(() => {
      result.current.setNewRule({ port: "abc", proto: "tcp", action: "allow", from: "", comment: "" });
    });

    await act(async () => {
      await result.current.addRule();
    });

    expect(mockPushSuccess).toHaveBeenCalledWith(expect.any(String), "error");
    expect(mockInvoke).not.toHaveBeenCalledWith("security_firewall_add_rule", expect.anything());
  });

  it("banIp validates IP format before invoke", async () => {
    setupInvokeForLoad();
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    // Set invalid IP
    act(() => {
      result.current.setManualBanIp("not-an-ip");
    });

    act(() => {
      result.current.banIp("sshd");
    });

    expect(mockPushSuccess).toHaveBeenCalledWith(expect.any(String), "error");
    expect(mockInvoke).not.toHaveBeenCalledWith("security_fail2ban_ban", expect.anything());
  });

  it("isBusy tracks concurrent operations via busySet", async () => {
    // Make invoke hang so we can observe busy state
    let resolveInvoke: ((v: unknown) => void) | undefined;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "security_get_status") return makeSecurityStatus();
      if (cmd === "security_start_fail2ban") {
        return new Promise(r => { resolveInvoke = r; });
      }
      return null;
    });

    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    // Start a long-running action
    act(() => {
      void result.current.startFail2ban();
    });

    // Should be busy now
    await vi.waitFor(() => {
      expect(result.current.isBusy("start-f2b")).toBe(true);
    });
    expect(result.current.f2bBusy).toBe(true);

    // Resolve it
    await act(async () => {
      resolveInvoke?.(null);
    });

    await vi.waitFor(() => {
      expect(result.current.isBusy("start-f2b")).toBe(false);
    });
  });

  it("reloads security status when sshParams.port changes (useEffect dependency)", async () => {
    setupInvokeForLoad();

    const initialParams = { ...mockSshParams, port: 22 };
    const { result, rerender } = renderHook(
      ({ params }) => useSecurityState(params, mockPushSuccess),
      { initialProps: { params: initialParams } },
    );

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    // Clear call history after initial load
    mockInvoke.mockClear();
    setupInvokeForLoad();

    // Re-render with updated port
    rerender({ params: { ...mockSshParams, port: 2222 } });

    await vi.waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("security_get_status", expect.objectContaining({ port: 2222 }));
    });
  });

  // ── E-6 + run() contract: rejected rule keeps the form open with values ──
  //
  // ROOT (shared with E-5): run() used to swallow the backend error and resolve
  // `void`, so addRule's `setShowAddRule(false)` + reset ran unconditionally —
  // the form cleared+closed even when the server REJECTED the rule. The additive
  // fix makes run() return a success boolean; addRule gates the close/clear on it.

  it("run() resolves true on success and false on backend failure (additive contract)", async () => {
    setupInvokeForLoad();
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    let okResult: boolean | undefined;
    await act(async () => {
      okResult = await result.current.run("probe-ok", async () => {});
    });
    expect(okResult).toBe(true);

    let failResult: boolean | undefined;
    await act(async () => {
      failResult = await result.current.run("probe-fail", async () => {
        throw new Error("BACKEND_REJECT");
      });
    });
    expect(failResult).toBe(false);
    // Internal toast-on-error preserved: error was surfaced, not thrown.
    expect(mockPushSuccess).toHaveBeenCalledWith(expect.any(String), "error", {
      detail: expect.stringContaining("BACKEND_REJECT"),
    });
  });

  it("E-6: addRule keeps the form open + retains values when the server REJECTS the rule", async () => {
    // invoke('security_firewall_add_rule') rejects; load() (security_get_status) is fine.
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "security_get_status") return makeSecurityStatus();
      if (cmd === "security_firewall_add_rule") throw new Error("SECURITY_UFW_INVALID_RULE");
      return null;
    });
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    const draft = { port: "443", proto: "tcp", action: "allow", from: "", comment: "VPN" };
    act(() => {
      result.current.setShowAddRule(true);
      result.current.setNewRule(draft);
    });

    await act(async () => {
      await result.current.addRule();
    });

    // The rejected rule must NOT clear the form nor close it — the user keeps
    // their values to correct + retry; the error toast already fired inside run().
    expect(result.current.showAddRule).toBe(true);
    expect(result.current.newRule).toEqual(draft);
    expect(mockPushSuccess).toHaveBeenCalledWith(expect.any(String), "error");
  });

  it("E-6 positive control: addRule clears + closes the form on success", async () => {
    setupInvokeForLoad();
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    act(() => {
      result.current.setShowAddRule(true);
      result.current.setNewRule({ port: "443", proto: "tcp", action: "allow", from: "", comment: "VPN" });
    });

    await act(async () => {
      await result.current.addRule();
    });

    // Success path: form closes and resets to the empty default.
    expect(result.current.showAddRule).toBe(false);
    expect(result.current.newRule).toEqual({ port: "", proto: "tcp", action: "allow", from: "", comment: "" });
  });

  it("applyFail2banPreset resolves the run() success boolean (true on success, false on failure)", async () => {
    // E-5 consumes this — the tab reverts the optimistic radio when this is false.
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "security_get_status") return makeSecurityStatus();
      if (cmd === "security_fail2ban_set_jail") throw new Error("SSH_CHANNEL_FAILED");
      return null;
    });
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));

    await vi.waitFor(() => {
      expect(result.current.loading).toBe(false);
    });

    let okFail: boolean | undefined;
    await act(async () => {
      okFail = await result.current.applyFail2banPreset("strict");
    });
    expect(okFail).toBe(false);

    // Now make it succeed.
    setupInvokeForLoad();
    let okSuccess: boolean | undefined;
    await act(async () => {
      okSuccess = await result.current.applyFail2banPreset("strict");
    });
    expect(okSuccess).toBe(true);
  });

});

describe("useSecurityState - error presentation (FIX-03)", () => {
  const TYPED_PASSWORD = "Sup3r-Secret-Pw";
  const params: SshParams = { ...mockSshParams, password: TYPED_PASSWORD };

  beforeEach(async () => {
    await i18n.changeLanguage("ru");
    vi.clearAllMocks();
  });

  async function mountAndFail(message: string, sshParams: SshParams = params) {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "security_get_status") return makeSecurityStatus();
      throw new Error(message);
    });
    const hook = renderHook(() => useSecurityState(sshParams, mockPushSuccess));
    await vi.waitFor(() => {
      expect(hook.result.current.loading).toBe(false);
    });
    mockPushSuccess.mockClear();
    await act(async () => {
      await hook.result.current.run("probe", async () => {
        throw new Error(message);
      });
    });
    return hook;
  }

  it("a known SSH code shows its translation, the code stays in the copyable detail", async () => {
    await mountAndFail("SSH_CHANNEL_FAILED|x");
    const expected = lookupSshError("SSH_CHANNEL_FAILED|x", i18n.t.bind(i18n));
    expect(expected).not.toBeNull();
    expect(mockPushSuccess).toHaveBeenCalledWith(expected, "error", {
      detail: expect.stringContaining("SSH_CHANNEL_FAILED"),
    });
  });

  it.each([
    ["SECURITY_UFW_REFUSE_DELETE_SSH", "refuse_delete_ssh"],
    ["SECURITY_UFW_SSH_REFUSED", "ssh_refused"],
    ["SECURITY_F2B_START_FAILED", "fail2ban_not_started"],
  ])("%s shows its mapped text and no copy detail for a bare code", async (code, key) => {
    await mountAndFail(code);
    expect(mockPushSuccess).toHaveBeenCalledWith(i18n.t(`server.security.errors.${key}`), "error");
  });

  it("a mapped marker with a payload drops the payload from the text and keeps it as detail", async () => {
    await mountAndFail("CERTBOT_TIMER_ENABLE_FAILED|disk quota exceeded");
    const [text, type, options] = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
    expect(type).toBe("error");
    expect(text).toBe(i18n.t("server.security.errors.certbot_timer_failed"));
    expect(text).not.toContain("disk quota");
    expect(options).toEqual({ detail: expect.stringContaining("disk quota exceeded") });
  });

  it("unknown text shows the generic sentence without the raw message, with a copy detail", async () => {
    await mountAndFail("ufw: ERROR: could not load logging rules");
    const [text, , options] = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
    expect(text).toBe("Операция не выполнена");
    expect(text).not.toContain("ufw");
    expect(options).toEqual({ detail: expect.stringContaining("could not load logging rules") });
  });

  it("the typed SSH password never reaches the toast or the copied detail", async () => {
    await mountAndFail(`sudo: authentication failed for ${TYPED_PASSWORD}`);
    for (const call of mockPushSuccess.mock.calls) {
      expect(JSON.stringify(call)).not.toContain(TYPED_PASSWORD);
    }
  });

  const typedAll = { host: "vpn-host.example.net", user: "deploy_user", password: TYPED_PASSWORD };

  it("the typed host and SSH user are removed from the copied detail of an unknown failure", async () => {
    await mountAndFail(
      `sudo: ${typedAll.user}@${typedAll.host} rejected ${typedAll.password}: no tty`,
      { ...mockSshParams, ...typedAll },
    );
    const [, , options] = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
    // The unmatched remainder proves the detail was kept and only the typed values were removed.
    expect(options.detail).toContain("no tty");
    for (const value of Object.values(typedAll)) {
      expect(JSON.stringify(mockPushSuccess.mock.calls)).not.toContain(value);
    }
  });

  it("the typed host and SSH user are removed from the detail of a mapped marker", async () => {
    await mountAndFail(
      `CERTBOT_TIMER_ENABLE_FAILED|${typedAll.user}@${typedAll.host} ${typedAll.password} disk quota exceeded`,
      { ...mockSshParams, ...typedAll },
    );
    const [, , options] = mockPushSuccess.mock.calls.find((c) => c[1] === "error")!;
    expect(options.detail).toContain("disk quota exceeded");
    for (const value of Object.values(typedAll)) {
      expect(JSON.stringify(mockPushSuccess.mock.calls)).not.toContain(value);
    }
  });

  it("a failed status load shows the generic sentence with a copy detail", async () => {
    mockInvoke.mockImplementation(async () => {
      throw new Error("weird failure from the ufw wrapper");
    });
    renderHook(() => useSecurityState(params, mockPushSuccess));
    await vi.waitFor(() => {
      expect(mockPushSuccess).toHaveBeenCalledWith("Операция не выполнена", "error", {
        detail: expect.stringContaining("weird failure"),
      });
    });
  });
});

describe("a server that does not answer", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("the state of the renewal timer stays unknown, it is not called off", async () => {
    const timer = { timer_enabled: true, timer_active: true, cron_present: false, auto_renewal_active: true };
    let answer: () => Promise<unknown> = async () => timer;
    mockInvoke.mockImplementation(async (cmd: string) =>
      cmd === "server_get_certbot_timer_status" ? answer() : makeSecurityStatus(),
    );
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));
    expect(result.current.certbotTimerLoading).toBe(true);
    await act(async () => { await result.current.loadCertbotTimerStatus(); });
    expect(result.current.certbotTimerStatus).toEqual(timer);

    answer = async () => { throw new Error("SSH_CHANNEL_FAILED|the server did not answer"); };
    await act(async () => { await result.current.loadCertbotTimerStatus(); });
    expect(result.current.certbotTimerStatus).toBeNull();
    expect(result.current.certbotTimerLoading).toBe(false);
  });

  it("a read that ended because the user left the server says nothing", async () => {
    let breakOff: (e: Error) => void = () => {};
    mockInvoke.mockImplementation(() => new Promise((_, reject) => { breakOff = reject; }));
    const { unmount } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));
    unmount();
    await act(async () => { breakOff(new Error("SSH_EXEC_FAILED|no exit status")); });
    expect(mockPushSuccess).not.toHaveBeenCalled();
  });
});

// IN-21 (whole-phase review): the status load reads the current presenter, so after a language
// switch its error sentence is in the new language although the SSH parameters did not change.
describe("load after a language switch", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("reports the failure in the current language", async () => {
    await i18n.changeLanguage("ru");
    mockInvoke.mockRejectedValue(new Error("unexpected status failure"));
    const { result } = renderHook(() => useSecurityState(mockSshParams, mockPushSuccess));
    await act(async () => { await Promise.resolve(); });
    mockPushSuccess.mockClear();
    await act(async () => { await i18n.changeLanguage("en"); });
    try {
      await act(async () => { await result.current.load(); });
      const calls = mockPushSuccess.mock.calls;
      const shown = String(calls[calls.length - 1]?.[0] ?? "");
      expect(shown).toBe(i18n.t("server.security.errors.backend_generic"));
    } finally {
      await i18n.changeLanguage("ru");
    }
  });
});
