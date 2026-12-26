import { describe, it, expect, beforeEach, vi } from "vitest";
import { StrictMode, createElement, type ReactNode } from "react";
import { render, renderHook, screen, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../i18n";
import { SnackBarProvider, useSnackBar } from "../ui/SnackBarContext";
import { useSecretMigrationNotice } from "./useSecretMigrationNotice";

const WARNING = "SECRET_MIGRATION_INCOMPLETE|vpn=2,ssh=0,cause=SECRET_FOLDER_UNSAFE";

function mockBackend(result: string | null | Error) {
  vi.mocked(invoke).mockImplementation(((cmd: string) => {
    if (cmd === "take_secret_migration_warning") {
      return result instanceof Error ? Promise.reject(result) : Promise.resolve(result);
    }
    return Promise.resolve(undefined);
  }) as unknown as typeof invoke);
}

const calls = (cmd: string) => vi.mocked(invoke).mock.calls.filter(([c]) => c === cmd);
const logLines = () =>
  calls("write_activity_log").map(([, args]) => args as { tag: string; message: string; details?: string });

describe("useSecretMigrationNotice (D-05)", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
  });

  it("pushes one calm warning with the string as copyable detail and logs the code head only", async () => {
    mockBackend(WARNING);
    const push = vi.fn();
    renderHook(() => useSecretMigrationNotice(push));
    await waitFor(() => expect(push).toHaveBeenCalledTimes(1));
    expect(push).toHaveBeenCalledWith(i18n.t("secrets.migration_failed"), "warning", { detail: WARNING });
    expect(logLines()).toEqual([
      expect.objectContaining({ message: "secrets.migration.failed code=SECRET_MIGRATION_INCOMPLETE" }),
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
    expect(logged).toContain("secrets.migration.failed code=SECRET_MIGRATION_INCOMPLETE");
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
