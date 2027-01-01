import { describe, it, expect, afterEach, beforeEach, vi } from "vitest";
import { StrictMode, createElement, type ReactNode } from "react";
import { render, renderHook, screen, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../i18n";
import { SnackBarProvider, useSnackBar } from "../ui/SnackBarContext";
import { SECOND_LOOK_AFTER_MS, UNREAD_KEY, useSecretMigrationNotice } from "./useSecretMigrationNotice";

const WARNING = "SECRET_MIGRATION_INCOMPLETE|vpn=2,ssh=0,cause=SECRET_FOLDER_UNSAFE";
/** The old Windows password store could not be read; 1312 is what Windows says without a logon session. */
const UNREAD = "SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_CM_LIST_FAILED,os=1312";

type Answer = string | null | Error;

function mockBackend(result: Answer, second: Answer = null) {
  vi.mocked(invoke).mockImplementation(((cmd: string) => {
    const answer = (value: Answer) =>
      value instanceof Error ? Promise.reject(value) : Promise.resolve(value);
    if (cmd === "take_secret_migration_warning") return answer(result);
    if (cmd === "retry_ssh_secret_migration") return answer(second);
    return Promise.resolve(undefined);
  }) as unknown as typeof invoke);
}

const calls = (cmd: string) => vi.mocked(invoke).mock.calls.filter(([c]) => c === cmd);
const logLines = () =>
  calls("write_activity_log").map(([, args]) => args as { tag: string; message: string; details?: string });

describe("useSecretMigrationNotice (D-05)", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    localStorage.clear();
  });

  it("pushes one calm warning with the string as copyable detail and logs the same string", async () => {
    mockBackend(WARNING);
    const push = vi.fn();
    renderHook(() => useSecretMigrationNotice(push));
    await waitFor(() => expect(push).toHaveBeenCalledTimes(1));
    expect(push).toHaveBeenCalledWith(i18n.t("secrets.migration_failed"), "warning", { detail: WARNING });
    expect(logLines()).toEqual([
      expect.objectContaining({ message: `secrets.migration.failed code=${WARNING} try=1` }),
    ]);
    expect(logLines()[0].details).toBeUndefined();
  });

  it("shows nothing and logs nothing when the backend has no warning", async () => {
    mockBackend(null);
    const push = vi.fn();
    renderHook(() => useSecretMigrationNotice(push));
    await waitFor(() => expect(calls("take_secret_migration_warning")).toHaveLength(1));
    await Promise.resolve();
    expect(push).not.toHaveBeenCalled();
    expect(logLines()).toHaveLength(0);
  });

  it("logs a bare check_failed line and shows nothing when the check rejects", async () => {
    mockBackend(new Error("C:\\Users\\x\\secret exploded"));
    const push = vi.fn();
    renderHook(() => useSecretMigrationNotice(push));
    await waitFor(() => expect(logLines()).toHaveLength(1));
    expect(push).not.toHaveBeenCalled();
    expect(logLines()[0].message).toBe("secrets.migration.check_failed");
    expect(logLines()[0].details).toBeUndefined();
    expect(JSON.stringify(logLines())).not.toContain("Users");
  });

  // E-10 / D-29: only the fixed format may reach the detail; anything else is cut to the code head.
  it.each([
    "SECRET_MIGRATION_INCOMPLETE|vpn=1,ssh=0,cause=C:\\Users\\x",
    "SECRET_MIGRATION_INCOMPLETE|vpn=1,ssh=0,cause=BAD_CODE hunter2",
    "SECRET_MIGRATION_INCOMPLETE|vpn=1,ssh=0,cause=OK\nC:\\Users\\x\\profile.toml",
    "SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_CM_LIST_FAILED,os=hunter2",
    "password=hunter2 at C:\\Users\\x",
  ])("shows only the code head as detail for an unexpected string %j", async (odd) => {
    mockBackend(odd);
    const push = vi.fn();
    renderHook(() => useSecretMigrationNotice(push));
    await waitFor(() => expect(push).toHaveBeenCalledTimes(1));
    expect(push).toHaveBeenCalledWith(i18n.t("secrets.migration_failed"), "warning", {
      detail: "SECRET_MIGRATION_INCOMPLETE",
    });
    const logged = JSON.stringify(logLines());
    expect(logged).toContain("secrets.migration.failed code=SECRET_MIGRATION_INCOMPLETE try=1");
    expect(logged).not.toContain("Users");
    expect(logged).not.toContain("hunter2");
  });

  it("asks the backend once under StrictMode", async () => {
    mockBackend(WARNING);
    const push = vi.fn();
    renderHook(() => useSecretMigrationNotice(push), {
      wrapper: ({ children }: { children: ReactNode }) => createElement(StrictMode, null, children),
    });
    await waitFor(() => expect(push).toHaveBeenCalledTimes(1));
    expect(calls("take_secret_migration_warning")).toHaveLength(1);
  });

  it("renders one status item with the copy-details button through the real snackbar", async () => {
    mockBackend(WARNING);
    function Probe() {
      useSecretMigrationNotice(useSnackBar());
      return null;
    }
    render(createElement(SnackBarProvider, null, createElement(Probe)));
    const text = await screen.findByText(i18n.t("secrets.migration_failed"));
    const item = text.closest("[aria-live]") as HTMLElement;
    expect(item).toHaveAttribute("role", "status");
    expect(item).toHaveAttribute("aria-live", "polite");
    expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
  });
});

// SECRETS-NOTICE-01: seconds after the sign-in Windows may refuse to list its old password store.
// The user read that as "my passwords are not protected", although none was left to move.
describe("useSecretMigrationNotice, an old store that could not be read", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    localStorage.clear();
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  const start = async () => {
    const push = vi.fn();
    renderHook(() => useSecretMigrationNotice(push));
    await vi.advanceTimersByTimeAsync(SECOND_LOOK_AFTER_MS - 1);
    expect(calls("retry_ssh_secret_migration")).toHaveLength(0);
    expect(push).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(calls("retry_ssh_secret_migration")).toHaveLength(1);
    return push;
  };
  const messages = () => logLines().map((line) => line.message);

  it("looks again a little later and stays silent when that works", async () => {
    localStorage.setItem(UNREAD_KEY, "true");
    mockBackend(UNREAD);
    const push = await start();
    expect(push).not.toHaveBeenCalled();
    expect(messages()).toEqual([
      `secrets.migration.failed code=${UNREAD} try=1`,
      "secrets.migration.second_look_ok",
    ]);
    expect(localStorage.getItem(UNREAD_KEY)).toBeNull();
  });

  it("tells the user only when the start before it failed the same way", async () => {
    mockBackend(UNREAD, UNREAD);
    const first = await start();
    expect(first).not.toHaveBeenCalled();
    expect(messages()).toEqual([
      `secrets.migration.failed code=${UNREAD} try=1`,
      `secrets.migration.failed code=${UNREAD} try=2`,
    ]);

    vi.mocked(invoke).mockClear();
    const second = await start();
    expect(second).toHaveBeenCalledTimes(1);
    expect(second).toHaveBeenCalledWith(i18n.t("secrets.old_store_unread"), "warning", {
      detail: UNREAD,
    });
  });

  it("forgets the failed start once the store could be read", async () => {
    localStorage.setItem(UNREAD_KEY, "true");
    mockBackend(null);
    renderHook(() => useSecretMigrationNotice(vi.fn()));
    await vi.advanceTimersByTimeAsync(SECOND_LOOK_AFTER_MS);
    expect(calls("retry_ssh_secret_migration")).toHaveLength(0);
    expect(localStorage.getItem(UNREAD_KEY)).toBeNull();
  });

  it("tells at once when the second look finds a password that stayed in the old store", async () => {
    const stayed = "SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_WRITE_FAILED";
    mockBackend(UNREAD, stayed);
    const push = await start();
    expect(push).toHaveBeenCalledTimes(1);
    expect(push).toHaveBeenCalledWith(i18n.t("secrets.migration_failed"), "warning", {
      detail: stayed,
    });
    expect(localStorage.getItem(UNREAD_KEY)).toBeNull();
  });

  it("does not wait when a VPN password failed as well", async () => {
    mockBackend("SECRET_MIGRATION_INCOMPLETE|vpn=1,ssh=1,cause=SECRET_CM_LIST_FAILED,os=5");
    const push = vi.fn();
    renderHook(() => useSecretMigrationNotice(push));
    await vi.advanceTimersByTimeAsync(0);
    expect(push).toHaveBeenCalledTimes(1);
    expect(push.mock.calls[0][0]).toBe(i18n.t("secrets.migration_failed"));
  });
});
