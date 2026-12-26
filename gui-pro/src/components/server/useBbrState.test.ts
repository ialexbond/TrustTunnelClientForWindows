import { describe, it, expect, beforeEach, vi, type Mock } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { useBbrState } from "./useBbrState";

const mockInvoke = vi.mocked(invoke) as unknown as Mock;
const pushSuccess = vi.fn();

const TYPED_PASSWORD = "Sup3r-Secret-Pw";
const sshParams = { host: "203.0.113.4", port: 22, user: "root", password: TYPED_PASSWORD, keyPath: "" };

function failOn(cmd: string, message: string, bbrEnabled = false) {
  mockInvoke.mockImplementation(async (c: string) => {
    if (c === "detect_bbr_status") return bbrEnabled;
    if (c === cmd) throw new Error(message);
    return null;
  });
}

async function mount(params: typeof sshParams = sshParams) {
  const hook = renderHook(() => useBbrState(params, pushSuccess));
  await vi.waitFor(() => {
    expect(hook.result.current.loading).toBe(false);
  });
  return hook;
}

describe("useBbrState — a status that was not read", () => {
  it("is told apart from «off» until the server answers", async () => {
    vi.clearAllMocks();
    failOn("detect_bbr_status", "SSH_CONNECT_FAILED|cut");
    mockInvoke.mockRejectedValueOnce(new Error("SSH_CONNECT_FAILED|cut"));
    const { result } = await mount();
    expect(result.current).toMatchObject({ enabled: false, unread: true });

    failOn("", "", true);
    await act(async () => {
      await result.current.detect();
    });
    expect(result.current).toMatchObject({ enabled: true, unread: false });
  });
});

describe("useBbrState — error presentation (FIX-03)", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("ru");
    vi.clearAllMocks();
  });

  it("a failed enable pushes the sentence without a raw tail and the raw text as detail", async () => {
    failOn("enable_bbr", "sysctl: cannot stat /proc/sys/net/ipv4/tcp_congestion_control");
    const { result } = await mount();

    await act(async () => {
      await result.current.toggle();
    });

    expect(pushSuccess).toHaveBeenCalledWith("Не удалось включить BBR", "error", {
      detail: expect.stringContaining("sysctl"),
    });
    const [text] = pushSuccess.mock.calls.find((c) => c[1] === "error")!;
    expect(text).not.toContain("sysctl");
  });

  it("a failed disable pushes the disable sentence with detail", async () => {
    failOn("disable_bbr", "sed: can't read /etc/sysctl.conf", true);
    const { result } = await mount();

    await act(async () => {
      await result.current.toggle();
    });

    expect(pushSuccess).toHaveBeenCalledWith("Не удалось выключить BBR", "error", {
      detail: expect.stringContaining("sysctl.conf"),
    });
  });

  it("D-29: the typed SSH password reaches neither the activity log, the toast nor the detail", async () => {
    failOn("enable_bbr", `sudo rejected ${TYPED_PASSWORD} for root`);
    const { result } = await mount();

    await act(async () => {
      await result.current.toggle();
    });

    const logged = mockInvoke.mock.calls
      .filter((c) => c[0] === "write_activity_log")
      .map((c) => JSON.stringify(c[1]));
    expect(logged.length).toBeGreaterThan(0);
    expect(logged.join(" ")).not.toContain(TYPED_PASSWORD);
    expect(JSON.stringify(pushSuccess.mock.calls)).not.toContain(TYPED_PASSWORD);
  });

  it("D-29: the typed host and SSH user are removed from the copied detail", async () => {
    const typed = { host: "vpn-host.example.net", user: "deploy_user", password: TYPED_PASSWORD };
    failOn("enable_bbr", `sudo: ${typed.user}@${typed.host} rejected ${typed.password}: no tty`);
    const { result } = await mount({ ...sshParams, ...typed });

    await act(async () => {
      await result.current.toggle();
    });

    const [, , options] = pushSuccess.mock.calls.find((c) => c[1] === "error")!;
    // The unmatched remainder proves the detail was kept and only the typed values were removed.
    expect(options.detail).toContain("no tty");
    for (const value of Object.values(typed)) {
      expect(JSON.stringify(pushSuccess.mock.calls)).not.toContain(value);
    }
  });
});
