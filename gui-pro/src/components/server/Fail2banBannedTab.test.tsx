import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { Fail2banBannedTab } from "./Fail2banBannedTab";
import type { SecurityState, SshParams } from "./useSecurityState";
import { renderWithProviders as render } from "../../test/test-utils";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const { logSpy } = vi.hoisted(() => ({ logSpy: vi.fn() }));
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: logSpy }),
}));

// The tab only reads `state.load` (the reload after a confirmed unban).
const state = { load: vi.fn().mockResolvedValue(undefined) } as unknown as SecurityState;

describe("Fail2banBannedTab", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  it("D-29: the typed host and SSH user are removed from the copied detail of a failed unban", async () => {
    const sshParams: SshParams = {
      host: "vpn-host.example.net",
      port: 22,
      user: "deploy_user",
      password: "Sup3r-Secret-Pw",
    };
    vi.mocked(invoke).mockRejectedValue(
      new Error(
        `fail2ban-client: ${sshParams.user}@${sshParams.host} rejected ${sshParams.password}: socket timed out`,
      ),
    );
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });

    render(
      <Fail2banBannedTab
        state={state}
        jail={{ name: "sshd", banned_ips: ["203.0.113.4"] }}
        sshParams={sshParams}
      />,
    );
    fireEvent.click(await screen.findByTestId("unban-button-0"));
    fireEvent.click(await screen.findByRole("button", { name: i18n.t("errors.copy_details") }));

    await waitFor(() => {
      expect(writeText).toHaveBeenCalled();
    });
    const copied = String(writeText.mock.calls[0][0]);
    // The unmatched remainder proves the detail was kept and only the typed values were removed.
    expect(copied).toContain("socket timed out");
    expect(copied).not.toContain(sshParams.host);
    expect(copied).not.toContain(sshParams.user);
    expect(copied).not.toContain(sshParams.password);
  });

  // WR-11 (whole-phase review): an IP address is user data; the activity log carries none (D-29).
  it("D-29: a confirmed unban logs the event without the IP address", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    render(
      <Fail2banBannedTab
        state={state}
        jail={{ name: "sshd", banned_ips: ["203.0.113.77", "2001:db8::7"] }}
        sshParams={{ host: "h.example.net", port: 22, user: "u", password: "p" }}
      />,
    );
    fireEvent.click(await screen.findByTestId("unban-button-1"));

    await waitFor(() => expect(state.load).toHaveBeenCalled());
    const lines = logSpy.mock.calls.map((c) => c.join(" "));
    expect(lines.some((l) => l.includes("fail2ban.unbanned"))).toBe(true);
    expect(lines.join("\n")).not.toMatch(/203\.0\.113\.77|2001:db8::7/);
  });
});
