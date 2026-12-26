import { renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi, type Mock } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { useBbrState } from "./useBbrState";
import { useCamouflageState } from "./useCamouflageState";
import { useIpv6State } from "./useIpv6State";
import { useMtProtoState } from "./useMtProtoState";
import { useRelayState } from "./useRelayState";
import { useSecurityState } from "./useSecurityState";

vi.mock("../../shared/hooks/useActivityLog", () => ({ useActivityLog: () => ({ log: vi.fn() }) }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
// Says yes and runs what was asked about.
vi.mock("../../shared/ui/useConfirm", () => ({
  useConfirm: () => async ({ action }: { action?: () => Promise<void> }) => {
    await action?.();
    return true;
  },
}));

const mockInvoke = vi.mocked(invoke) as unknown as Mock;
const SSH = { host: "198.51.100.10", port: 22, user: "admin", password: "main-secret" };
const push = vi.fn();

/** Each card, what it reads, and the call that reads it once more. */
const CARDS: [string, string, () => () => Promise<unknown>][] = [
  ["security", "security_get_status", () => useSecurityState(SSH, push).load],
  ["BBR", "detect_bbr_status", () => useBbrState(SSH, push).detect],
  ["MTProto", "mtproto_get_status", () => useMtProtoState(SSH, push).load],
  ["cover page", "camouflage_get_status", () => useCamouflageState(SSH, push).refresh],
  ["relay", "relay_get_status", () => useRelayState(SSH, [], push).refresh],
  // Reads the server again after a change that failed.
  ["IPv6", "server_detect_ipv6", () => useIpv6State(SSH, push).requestEnable],
];

describe("a change that ends after the user has left the server", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    mockInvoke.mockRejectedValue(new Error("SSH_CONNECTION_CLOSED"));
  });

  it.each(CARDS)("%s: does not log in again to read the state", async (_card, command, useRead) => {
    const reads = () => mockInvoke.mock.calls.filter(([name]) => name === command).length;
    const { result, unmount } = renderHook(useRead);
    await waitFor(() => expect(reads()).toBe(1));
    const readAgain = result.current;
    unmount();
    await readAgain();
    expect(reads()).toBe(1);
  });
});
