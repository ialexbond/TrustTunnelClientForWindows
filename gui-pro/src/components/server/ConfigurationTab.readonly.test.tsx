import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import { ConfirmDialogProvider } from "../../shared/ui/ConfirmDialogProvider";
import { SnackBarProvider } from "../../shared/ui/SnackBarContext";
import i18n from "../../shared/i18n";
import { ConfigurationTab } from "./ConfigurationTab";
import { makeBundle } from "../../test/fixtures";

// Phase 37 UI-03: the read-only configuration tab must never gain the
// unsaved-changes footer, its save/cancel actions or any editable field.

const mockInvoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
}));

vi.mock("@tauri-apps/plugin-shell", () => ({
  open: vi.fn(() => Promise.resolve()),
}));

vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: vi.fn() }),
}));

const SSH_PARAMS = { host: "192.0.2.10", port: "22", user: "admin", password: "x" };

function renderTab() {
  return render(
    <SnackBarProvider>
      <ConfirmDialogProvider>
        <ConfigurationTab sshParams={SSH_PARAMS} onNavigateToTab={vi.fn()} />
      </ConfirmDialogProvider>
    </SnackBarProvider>,
  );
}

describe("ConfigurationTab stays read-only (Phase 37 UI-03)", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
    mockInvoke.mockReset();
  });

  it("after load shows no save, cancel or reconnect action and no unsaved footer", async () => {
    mockInvoke.mockResolvedValueOnce(makeBundle());
    renderTab();

    // Wait for the loaded state: the file accordions render only after the bundle arrives.
    await waitFor(() =>
      expect(screen.getAllByRole("button", { expanded: false }).length).toBeGreaterThan(0),
    );

    // Guard against a vacuous pass: the keys must resolve to the real Russian labels.
    expect(i18n.t("buttons.save")).toBe("Сохранить");
    expect(i18n.t("buttons.cancel")).toBe("Отмена");
    expect(screen.queryByRole("button", { name: "Сохранить" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Отмена" })).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Сохранить и переподключить" }),
    ).toBeNull();
    expect(screen.queryByRole("group", { name: /несохран|unsaved/i })).toBeNull();
  });

  it("after load exposes no editable text field", async () => {
    mockInvoke.mockResolvedValueOnce(makeBundle());
    renderTab();

    await waitFor(() =>
      expect(screen.getAllByRole("button", { expanded: false }).length).toBeGreaterThan(0),
    );

    expect(screen.queryAllByRole("textbox")).toHaveLength(0);
  });
});
