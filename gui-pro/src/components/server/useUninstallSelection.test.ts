import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, act, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { useUninstallSelection } from "./useUninstallSelection";

const server = (host: string) => ({ host, port: 22, user: "root", password: "x" });

describe("useUninstallSelection: a late answer is dropped", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("the parts of the server the dialog was closed for are not offered for the next one", async () => {
    let lateAnswer: (value: unknown) => void = () => {};
    vi.mocked(invoke).mockImplementation(((command: string, args: { host: string }) => {
      const first = args.host === "203.0.113.1";
      if (command === "security_get_status") {
        return first
          ? new Promise<unknown>((resolve) => { lateAnswer = resolve; })
          : Promise.resolve({ firewall: { installed: false }, fail2ban: { installed: false } });
      }
      return Promise.resolve(null);
    }) as typeof invoke);

    const hook = renderHook(
      ({ host, open }: { host: string; open: boolean }) => useUninstallSelection(server(host), open),
      { initialProps: { host: "203.0.113.1", open: true } },
    );
    hook.rerender({ host: "203.0.113.1", open: false });
    hook.rerender({ host: "203.0.113.2", open: true });
    await waitFor(() => expect(hook.result.current.loading).toBe(false));

    await act(async () => {
      lateAnswer({ firewall: { installed: true }, fail2ban: { installed: true } });
    });

    expect(hook.result.current.detected).toMatchObject({ ufw: false, fail2ban: false });
    expect(hook.result.current.selection).toMatchObject({ ufw: false, fail2ban: false });
  });
});
