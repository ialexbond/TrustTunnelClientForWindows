import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { createRef } from "react";
import { screen, waitFor, within, act } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import i18n from "../../shared/i18n";
import { renderWithProviders } from "../../test/test-utils";
import { ConnectionPanel, type ConnectionPanelHandle } from "./ConnectionPanel";
import { captureListeners } from "../../test/fixtures/events";
import type { ConfigSummary } from "../../shared/hooks/useConfigList";
import {
  isSelfDeleting,
  clearSelfDelete,
  resetSelfDeleteGuard,
} from "../../shared/utils/selfDeleteGuard";

// IN-40: jsdom gives every element a 0 layout, so install a fake geometry on the scroll
// container to simulate "at bottom" vs "scrolled up". scrollTop is a real, settable jsdom
// property — we read it back to assert whether the panel force-scrolled the list.
function makeScrollable(el: HTMLElement, scrollHeight: number, clientHeight: number) {
  Object.defineProperty(el, "scrollHeight", { configurable: true, value: scrollHeight });
  Object.defineProperty(el, "clientHeight", { configurable: true, value: clientHeight });
}

// ── Tauri mocks ──────────────────────────────────────────────────────────────
// invoke is the single IPC seam. list_configs drives the rendered list; the mutation
// commands (delete_config / duplicate_config / rename_config) are the manifest writes the
// panel routes through. ping_config_endpoint is no-data (harmless).
const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

const TWO: ConfigSummary[] = [
  { id: "cfg-a", name: "Германия — Frankfurt", host: "de1.example.com", display_host: "de1.example.com", user: "swift-fox", path: "C:/app/a.toml", order: 0, last_used: true },
  { id: "cfg-b", name: "Нидерланды", host: "nl1.example.com", display_host: "nl1.example.com", user: "calm-owl", path: "C:/app/b.toml", order: 1, last_used: false },
];
const ONE: ConfigSummary[] = [TWO[0]];
const EMPTY: ConfigSummary[] = [];
const THREE: ConfigSummary[] = [
  ...TWO,
  { id: "cfg-c", name: "Швеция", host: "se1.example.com", display_host: "se1.example.com", user: "brave-elk", path: "C:/app/c.toml", order: 2, last_used: false },
];

const L = {
  switch: i18n.t("connection.card.switch"),
  empty: i18n.t("connection.empty.heading"),
  deleteConfirm: i18n.t("connection.delete.confirm"),
};

function setup(props?: Partial<Parameters<typeof ConnectionPanel>[0]>) {
  const onImport = vi.fn();
  const onConnect = vi.fn();
  const onDisconnect = vi.fn().mockResolvedValue(undefined);
  const onSwitchTo = vi.fn();
  const onReconnect = vi.fn().mockResolvedValue(undefined);
  const view = renderWithProviders(
    <ConnectionPanel
      onImport={onImport}
      status="disconnected"
      activeConfigPath=""
      onConnect={onConnect}
      onDisconnect={onDisconnect}
      onSwitchTo={onSwitchTo}
      onReconnect={onReconnect}
      {...props}
    />,
  );
  return { onImport, onConnect, onDisconnect, onSwitchTo, onReconnect, unmount: view.unmount };
}

describe("ConnectionPanel (production integration)", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    // TA-8: the selfDeleteGuard is a module-level singleton shared across ALL tests. Reset it (and
    // cancel any live 8000 ms TTL timer) before AND after each test so a mark leaked by one test's
    // real delete flow cannot bleed a stale mark / a pending timer into a sibling (order-dependent
    // flake, and a live timer leaking into the neighbouring secondVpn suite).
    resetSelfDeleteGuard();
  });

  afterEach(() => {
    resetSelfDeleteGuard();
  });

  // Truth: «Переключиться» on an inactive card calls onSwitchTo (the switchTo VPN action) —
  // a tunnel is active on another config (activeConfigPath set to the lead's path).
  it("«Переключиться» on an inactive card invokes onSwitchTo", async () => {
    const user = userEvent.setup();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(TWO);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    // The lead (cfg-a) is the active path → cfg-b is the inactive card whose primary reads
    // «Переключиться».
    const { onSwitchTo } = setup({ status: "connected", activeConfigPath: "C:/app/a.toml" });

    // Wait for the list to render both cards.
    await screen.findByText("Нидерланды");
    const switchBtns = await screen.findAllByRole("button", { name: L.switch });
    // cfg-b's card carries «Переключиться»; click it.
    await user.click(switchBtns[0]);
    expect(onSwitchTo).toHaveBeenCalledWith("C:/app/b.toml");
  });

  // G-03.1-5 regression pin: the live card's controls follow the SAME path match as the list.
  // A tray connect announces the extended-length (`\\?\`) spelling of the card's path; the live
  // card must still read «Отключить» and disconnect — never «Переключиться» onto itself.
  // Green on arrival (normalizePath already strips the prefix); it pins the symptom sites in the
  // panel (isLiveActive / the primary action) against the real spelling pair.
  it("a live card whose activeConfigPath is the verbatim spelling disconnects, it does not switch to itself", async () => {
    const user = userEvent.setup();
    const WIN: ConfigSummary[] = [
      { ...TWO[0], path: "C:\\app\\a.toml" },
      { ...TWO[1], path: "C:\\app\\b.toml" },
    ];
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(WIN);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    const { onDisconnect, onSwitchTo } = setup({
      status: "connected",
      activeConfigPath: "\\\\?\\C:\\app\\a.toml",
    });

    await screen.findByText("Нидерланды");
    const cards = await screen.findAllByTestId("config-card");
    expect(cards[0]).toHaveAttribute("data-lead", "true");
    await user.click(
      within(cards[0]).getByRole("button", { name: i18n.t("connection.card.disconnect") }),
    );

    await waitFor(() => expect(onDisconnect).toHaveBeenCalled());
    expect(onSwitchTo).not.toHaveBeenCalled();
  });

  // Truth: deleting the LAST config returns the list to empty-no-configs. delete_config →
  // reload (now returns the empty manifest) → ConfigList renders the empty state.
  it("deleting the last config returns the list to empty-no-configs", async () => {
    const user = userEvent.setup();
    // First list_configs → ONE; after delete the reload returns EMPTY.
    let listCallCount = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") {
        listCallCount += 1;
        return Promise.resolve(listCallCount === 1 ? ONE : EMPTY);
      }
      if (cmd === "delete_config") return Promise.resolve(EMPTY);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    setup();

    await screen.findByText("Германия — Frankfurt");

    // Open the overflow menu and click «Удалить».
    const actions = screen.getByRole("button", { name: i18n.t("connection.card.actions_label") });
    await user.click(actions);
    const menu = screen.getByRole("menu");
    await user.click(within(menu).getByText(i18n.t("connection.card.delete")));

    // The danger ConfirmDialog opens — confirm it.
    const confirmBtn = await screen.findByRole("button", { name: L.deleteConfirm });
    await user.click(confirmBtn);

    // delete_config fired with the config id, and the list reloaded to empty.
    await waitFor(() => {
      expect(invokeMock.mock.calls.some((c) => c[0] === "delete_config" && (c[1] as { id: string }).id === "cfg-a")).toBe(true);
    });
    await screen.findByTestId("empty-no-configs");
    expect(screen.getByText(L.empty)).toBeInTheDocument();
  });

  // Truth: «Дублировать» calls duplicate_config then reloads.
  it("«Дублировать» invokes duplicate_config", async () => {
    const user = userEvent.setup();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(ONE);
      if (cmd === "duplicate_config") return Promise.resolve(ONE);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    setup();
    await screen.findByText("Германия — Frankfurt");

    const actions = screen.getByRole("button", { name: i18n.t("connection.card.actions_label") });
    await user.click(actions);
    const menu = screen.getByRole("menu");
    await user.click(within(menu).getByText(i18n.t("connection.card.duplicate")));

    await waitFor(() => {
      expect(invokeMock.mock.calls.some((c) => c[0] === "duplicate_config" && (c[1] as { id: string }).id === "cfg-a")).toBe(true);
    });
  });

  // PP-9 (17-07, n-9): closing the edit modal starts a 200ms deferred setEditConfig(null) timer.
  // Unmounting the panel BEFORE that timer fires must NOT leave a setState-on-unmounted warning —
  // the unmount cleanup effect now clears editCloseTimer (it previously cleared only qrCloseTimer).
  it("clears editCloseTimer on unmount (no setState-on-unmounted after closing edit)", async () => {
    const user = userEvent.setup();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(ONE);
      if (cmd === "read_client_config") return Promise.resolve({});
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    // Spy on console.error so a React "setState on unmounted component" warning would be caught.
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const { unmount } = setup();
    await screen.findByText("Германия — Frankfurt");

    // Open «Изменить» → the ConfigEditView modal mounts.
    const actions = screen.getByRole("button", { name: i18n.t("connection.card.actions_label") });
    await user.click(actions);
    const menu = screen.getByRole("menu");
    await user.click(within(menu).getByText(i18n.t("connection.card.edit")));

    // Close it via the Modal's corner × (present regardless of the edit form's load state) — this
    // arms the 200ms deferred setEditConfig(null) timer.
    const closeBtn = await screen.findByRole("button", { name: i18n.t("buttons.close") });
    await user.click(closeBtn);

    // Unmount BEFORE the 200ms timer fires, then let real time pass its window.
    unmount();
    await new Promise((r) => setTimeout(r, 250));

    // No React setState-on-unmounted-component warning was emitted.
    expect(
      errorSpy.mock.calls.some((c) => String(c[0]).includes("unmounted component")),
    ).toBe(false);
    errorSpy.mockRestore();
  });

  // Truth: an active-config delete disconnects BEFORE deleting (disconnect-then-delete, D-03).
  it("active-config delete disconnects before delete_config (D-03)", async () => {
    const user = userEvent.setup();
    const callOrder: string[] = [];
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(ONE);
      if (cmd === "delete_config") { callOrder.push("delete_config"); return Promise.resolve(EMPTY); }
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    const onDisconnect = vi.fn().mockImplementation(() => { callOrder.push("disconnect"); return Promise.resolve(); });
    // cfg-a is the active config (its path matches activeConfigPath).
    setup({ status: "connected", activeConfigPath: "C:/app/a.toml", onDisconnect });

    await screen.findByText("Германия — Frankfurt");
    const actions = screen.getByRole("button", { name: i18n.t("connection.card.actions_label") });
    await user.click(actions);
    const menu = screen.getByRole("menu");
    await user.click(within(menu).getByText(i18n.t("connection.card.delete")));

    // The ACTIVE confirm copy uses the «Отключить и удалить» label.
    const confirmBtn = await screen.findByRole("button", { name: i18n.t("connection.delete.confirm_active") });
    await user.click(confirmBtn);

    await waitFor(() => expect(callOrder).toEqual(["disconnect", "delete_config"]));
  });

  // #7 (re-review): the self-delete mark must be armed AFTER the disconnect leg completes,
  // immediately before delete_config — NOT before the disconnect. If it were armed first, a SLOW
  // teardown (up to ~7s: graceful + hard-kill + DNS restore) could outlast the guard's TTL,
  // so the mark would already be gone by the time the fs Remove landed → the watcher would fire a
  // second red snackbar on top of the green success (the B2 double-snackbar bug resurfacing on its
  // flagship case: deleting the ACTIVE config while CONNECTED). Assert: at the instant delete_config
  // is invoked (which only happens AFTER onDisconnect resolves), the active path IS marked — so a
  // long disconnect cannot expire the mark before the file is even removed.
  it("#7: an active-config delete arms the self-delete mark AFTER a slow disconnect, right before delete_config", async () => {
    const user = userEvent.setup();
    // The beforeEach resetSelfDeleteGuard() already cleared any residual mark (guard is a singleton).
    let markedWhenDeleteInvoked: boolean | null = null;
    let markedDuringDisconnect: boolean | null = null;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(ONE);
      if (cmd === "delete_config") {
        // Capture the guard state at the exact moment the file is about to be removed.
        markedWhenDeleteInvoked = isSelfDeleting("C:/app/a.toml");
        return Promise.resolve(EMPTY);
      }
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    // A SLOW disconnect that resolves after a real delay; during it, the path must NOT yet be
    // marked (the mark is deferred to after the disconnect) so the TTL clock has not started early.
    const onDisconnect = vi.fn().mockImplementation(async () => {
      markedDuringDisconnect = isSelfDeleting("C:/app/a.toml");
      await new Promise((r) => setTimeout(r, 50));
    });
    setup({ status: "connected", activeConfigPath: "C:/app/a.toml", onDisconnect });

    await screen.findByText("Германия — Frankfurt");
    const actions = screen.getByRole("button", { name: i18n.t("connection.card.actions_label") });
    await user.click(actions);
    const menu = screen.getByRole("menu");
    await user.click(within(menu).getByText(i18n.t("connection.card.delete")));

    const confirmBtn = await screen.findByRole("button", { name: i18n.t("connection.delete.confirm_active") });
    await user.click(confirmBtn);

    await waitFor(() => expect(invokeMock.mock.calls.some((c) => c[0] === "delete_config")).toBe(true));
    try {
      // The mark was NOT armed during the disconnect leg (so a long teardown cannot expire it early)…
      expect(markedDuringDisconnect).toBe(false);
      // …but IS armed by the time delete_config removes the file (covering the fs Remove event).
      expect(markedWhenDeleteInvoked).toBe(true);
    } finally {
      // TA-8: clear in a finally so an assertion failure above can't leak the mark + its live TTL
      // timer into a sibling test. (afterEach's resetSelfDeleteGuard is the backstop.)
      clearSelfDelete("C:/app/a.toml");
    }
  });

  // Truth (11-UAT gap A): a machine upgraded from the old single-config build can hold ONE
  // server as TWO physical .toml files (legacy trusttunnel_client.toml + wizard
  // TrustTunnel_<user>.toml), which migration keeps as two manifest entries. The panel collapses
  // same-server (host+user) twins into a single card, keeping the connected file as the survivor.
  it("collapses two same-server files (host+user) into a single card", async () => {
    const DUP: ConfigSummary[] = [
      { id: "legacy", name: "Германия — Frankfurt", host: "de1.example.com", display_host: "de1.example.com", user: "swift-fox", path: "C:/app/trusttunnel_client.toml", order: 1, last_used: false },
      { id: "wizard", name: "Германия — Frankfurt", host: "de1.example.com", display_host: "de1.example.com", user: "swift-fox", path: "C:/app/TrustTunnel_swift-fox.toml", order: 0, last_used: true },
    ];
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(DUP);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    // The tunnel runs through the wizard file → it is the surviving (connected, lead) card.
    setup({ status: "connected", activeConfigPath: "C:/app/TrustTunnel_swift-fox.toml" });

    await screen.findByText("Германия — Frankfurt");
    expect(screen.getAllByTestId("config-card")).toHaveLength(1);
    // The single surviving card is the connected lead → its primary is «Отключить».
    expect(screen.getByRole("button", { name: i18n.t("connection.card.disconnect") })).toBeInTheDocument();
  });
});

// IN-45 (reveal-to-bottom on a USER add) + IN-49 (scroll is preserved NATIVELY — no custom restore;
// the only deliberate scroll move is the user-add reveal). jsdom has no real layout, so we fake the
// scroll geometry on the panel's single overflow-y-auto container.
describe("ConnectionPanel scroll behavior (IN-45/IN-49)", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    resetSelfDeleteGuard(); // TA-8: keep the singleton clean between suites too.
  });

  afterEach(() => {
    resetSelfDeleteGuard();
  });

  function renderPanel() {
    const ref = createRef<ConnectionPanelHandle>();
    const utils = renderWithProviders(
      <ConnectionPanel
        ref={ref}
        onImport={vi.fn()}
        status="disconnected"
        activeConfigPath=""
        onConnect={vi.fn()}
        onDisconnect={vi.fn().mockResolvedValue(undefined)}
        onSwitchTo={vi.fn()}
        onReconnect={vi.fn().mockResolvedValue(undefined)}
      />,
    );
    return { ref, ...utils };
  }

  function scroller(container: HTMLElement): HTMLElement {
    return container.querySelector(".overflow-y-auto") as HTMLElement;
  }

  // IN-45: a USER-initiated add (reload path → reveal flag) snaps the new card into view with an
  // INSTANT jump (scrollTop === scrollHeight), even when the user had scrolled UP.
  it("snaps to the new card on a user add (reload path), even scrolled up", async () => {
    let configs = TWO;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(configs);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    const { ref, container } = renderPanel();
    await screen.findByText("Нидерланды");
    const el = scroller(container);
    makeScrollable(el, 1100, 200);
    el.scrollTop = 100; // scrolled UP
    configs = THREE;
    await act(async () => {
      ref.current!.reload(); // user add → reveal flag set
    });
    await screen.findByText("Швеция");
    await waitFor(() => expect(el.scrollTop).toBe(1100));
  });

  // IN-45: a PASSIVE add (fs-watcher silent refresh(), no reveal flag) must NOT move the view.
  it("does NOT scroll on a passive refresh add", async () => {
    let configs = TWO;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(configs);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    const { ref, container } = renderPanel();
    await screen.findByText("Нидерланды");
    const el = scroller(container);
    makeScrollable(el, 1100, 200);
    el.scrollTop = 100;
    configs = THREE;
    await act(async () => {
      ref.current!.refresh(); // silent — must not move the view
    });
    await screen.findByText("Швеция"); // the new card rendered…
    expect(el.scrollTop).toBe(100); // …but the view did not move
  });

  // ─── Manual ping refresh (standalone path: the panel's OWN usePerConfigPing) ───
  //
  // With no App `source` injected the panel runs its internal ping loop, which is now MANUAL. Assert
  // the wiring end-to-end: no ping fires on mount (auto interval removed), and clicking the «Обновить
  // пинг» button runs one round — ping_config_endpoint invoked once per config.
  it("does NOT ping on mount, and the refresh button pings every config once on click", async () => {
    const user = userEvent.setup();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(TWO);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "ok", ms: 42 });
      return Promise.resolve(null);
    });
    setup();

    // Both cards render…
    await screen.findByText("Нидерланды");
    // …and NO ping fired automatically (the auto interval / on-mount ping is gone).
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "ping_config_endpoint").length,
    ).toBe(0);

    // Click «Обновить пинг» → exactly one round: one probe per config (TWO configs → 2 probes).
    await user.click(
      screen.getByRole("button", { name: i18n.t("connection.refresh_pings") }),
    );
    await waitFor(() =>
      expect(
        invokeMock.mock.calls.filter((c) => c[0] === "ping_config_endpoint").length,
      ).toBe(2),
    );
    expect(invokeMock).toHaveBeenCalledWith(
      "ping_config_endpoint",
      expect.objectContaining({ configPath: "C:/app/a.toml" }),
    );
    expect(invokeMock).toHaveBeenCalledWith(
      "ping_config_endpoint",
      expect.objectContaining({ configPath: "C:/app/b.toml" }),
    );
  });

  // ─── G-30.1-01 (30.1 UAT, T-14): the wiring, end to end ──────────────────────────────────────
  //
  // The per-surface behaviour is pinned in ConfigEditView / ConfigQr's own suites. What can only be
  // proven here is that the panel actually CONNECTS the fs signal to them: open a modal, delete the
  // file underneath it, and the modal must learn. Without the wiring both components keep their new
  // prop at its default and nothing on screen changes — which is exactly the shape of the bug.
  describe("G-30.1-01 — an open per-config modal learns its file was deleted", () => {
    /** invoke mock whose `config_file_exists` answer is switched mid-test via the returned setter. */
    function mockPanelIpc(initialExists: boolean) {
      let exists = initialExists;
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "list_configs") return Promise.resolve(ONE);
        if (cmd === "read_client_config") return Promise.resolve({ endpoint: {}, listener: { tun: {} } });
        if (cmd === "export_config_deeplink_local") return Promise.resolve("tt://deadbeef");
        if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
        if (cmd === "config_file_exists") return Promise.resolve(exists);
        return Promise.resolve(null);
      });
      return { deleteTheFile: () => { exists = false; } };
    }

    async function openCardMenuItem(user: ReturnType<typeof userEvent.setup>, itemKey: string) {
      await user.click(screen.getByRole("button", { name: i18n.t("connection.card.actions_label") }));
      const menu = screen.getByRole("menu");
      await user.click(within(menu).getByText(i18n.t(itemKey)));
    }

    it("the settings modal reaches its deleted-file state on the fs-watcher event", async () => {
      const user = userEvent.setup();
      const events = captureListeners();
      const { deleteTheFile } = mockPanelIpc(true);
      setup();
      await screen.findByText("Германия — Frankfurt");

      await openCardMenuItem(user, "connection.card.edit");
      // The ordinary editable form, while the file is still there.
      await screen.findByLabelText(i18n.t("connection.editView.credentials_password_aria"));
      expect(screen.queryByText(i18n.t("connection.editView.file_missing"))).toBeNull();

      // The user deletes the .toml in the file manager; the data-dir watcher fires.
      deleteTheFile();
      await act(async () => {
        events.emitEvent("configs-changed", undefined);
      });

      expect(await screen.findByText(i18n.t("connection.editView.file_missing"))).toBeInTheDocument();
      // And the save is gone with the form — nothing left to write into a file that is not there.
      expect(screen.queryByRole("button", { name: i18n.t("connection.editView.save") })).toBeNull();
    });

    it("the QR modal reaches its deleted-file state on the fs-watcher event", async () => {
      const user = userEvent.setup();
      const events = captureListeners();
      const { deleteTheFile } = mockPanelIpc(true);
      setup();
      await screen.findByText("Германия — Frankfurt");

      await openCardMenuItem(user, "connection.card.qr");
      await screen.findByLabelText(i18n.t("connection.qr.link_aria"));
      expect(screen.queryByText(i18n.t("connection.qr.file_missing"))).toBeNull();

      deleteTheFile();
      await act(async () => {
        events.emitEvent("configs-changed", undefined);
      });

      expect(await screen.findByText(i18n.t("connection.qr.file_missing"))).toBeInTheDocument();
      // The link the window exists for is NOT taken away.
      expect(screen.getByLabelText(i18n.t("connection.qr.link_aria"))).toBeInTheDocument();
    });

    it("asks about the OPEN config's own path, not the active one", async () => {
      const user = userEvent.setup();
      captureListeners();
      // TWO configs this time: a tunnel is up on cfg-a while the user opens the settings of the
      // INACTIVE cfg-b. The class this closes is «the app confuses one config for another», so the
      // question must name b.toml and nothing else — an implementation that reused the active
      // pointer would silently watch the wrong file and never notice b's deletion.
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "list_configs") return Promise.resolve(TWO);
        if (cmd === "read_client_config") return Promise.resolve({ endpoint: {}, listener: { tun: {} } });
        if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
        if (cmd === "config_file_exists") return Promise.resolve(true);
        return Promise.resolve(null);
      });
      setup({ status: "connected", activeConfigPath: "C:/app/a.toml" });
      await screen.findByText("Нидерланды");

      // cfg-b's own «…» menu (the second card's actions button).
      const actionButtons = screen.getAllByRole("button", { name: i18n.t("connection.card.actions_label") });
      await user.click(actionButtons[actionButtons.length - 1]);
      await user.click(within(screen.getByRole("menu")).getByText(i18n.t("connection.card.edit")));

      const askedPaths = () =>
        invokeMock.mock.calls
          .filter((c) => c[0] === "config_file_exists")
          .map((c) => (c[1] as { configPath: string }).configPath);
      await waitFor(() => expect(askedPaths()).toContain("C:/app/b.toml"));
      expect(askedPaths()).not.toContain("C:/app/a.toml");
    });

    it("says nothing about a deletion while the file is on disk", async () => {
      const user = userEvent.setup();
      const events = captureListeners();
      mockPanelIpc(true);
      setup();
      await screen.findByText("Германия — Frankfurt");

      await openCardMenuItem(user, "connection.card.edit");
      await screen.findByLabelText(i18n.t("connection.editView.credentials_password_aria"));
      await act(async () => {
        events.emitEvent("configs-changed", undefined);
      });

      expect(screen.queryByText(i18n.t("connection.editView.file_missing"))).toBeNull();
    });
  });

  // ─── G-30.1-01, third surface: the delete CONFIRMATION is also open against one config ───────
  //
  // The dialog is asynchronous — the user can sit on it while the file leaves the disk, and the
  // folder-as-truth reconcile inside list_configs then prunes the manifest entry before he presses
  // «Удалить». delete_config answers «Config not found in manifest»: a raw English backend string,
  // shown to somebody who confirmed an outcome he already had.
  describe("G-30.1-01 — the delete confirmation of an already-deleted config", () => {
    const BACKEND_NOT_FOUND = "Config not found in manifest";

    async function confirmDeleteOfTheOnlyCard(user: ReturnType<typeof userEvent.setup>) {
      await screen.findByText("Германия — Frankfurt");
      await user.click(screen.getByRole("button", { name: i18n.t("connection.card.actions_label") }));
      await user.click(within(screen.getByRole("menu")).getByText(i18n.t("connection.card.delete")));
      await user.click(await screen.findByRole("button", { name: L.deleteConfirm }));
    }

    it("reports the deletion in Russian instead of the backend's «not found»", async () => {
      const user = userEvent.setup();
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "list_configs") return Promise.resolve(ONE);
        if (cmd === "config_file_exists") return Promise.resolve(false);
        if (cmd === "delete_config") return Promise.reject(BACKEND_NOT_FOUND);
        if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
        return Promise.resolve(null);
      });
      setup();
      await confirmDeleteOfTheOnlyCard(user);

      expect(await screen.findByText(i18n.t("connection.snackbar.config_already_gone"))).toBeInTheDocument();
      expect(screen.queryByText(BACKEND_NOT_FOUND)).toBeNull();
    });

    it("still ATTEMPTS delete_config — its twin sweep and exclusion prune are not skipped", async () => {
      const user = userEvent.setup();
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "list_configs") return Promise.resolve(ONE);
        if (cmd === "config_file_exists") return Promise.resolve(false);
        if (cmd === "delete_config") return Promise.resolve(null);
        if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
        return Promise.resolve(null);
      });
      setup();
      await confirmDeleteOfTheOnlyCard(user);

      await waitFor(() =>
        expect(invokeMock.mock.calls.some((c) => c[0] === "delete_config")).toBe(true),
      );
    });

    it("keeps «Конфиг удалён» for an ordinary delete of a file that is still there", async () => {
      const user = userEvent.setup();
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "list_configs") return Promise.resolve(ONE);
        if (cmd === "config_file_exists") return Promise.resolve(true);
        if (cmd === "delete_config") return Promise.resolve(null);
        if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
        return Promise.resolve(null);
      });
      setup();
      await confirmDeleteOfTheOnlyCard(user);

      expect(await screen.findByText(i18n.t("connection.snackbar.config_deleted"))).toBeInTheDocument();
      expect(screen.queryByText(i18n.t("connection.snackbar.config_already_gone"))).toBeNull();
    });

    it("still surfaces a GENUINE delete failure — the absorption is scoped to a gone file", async () => {
      const user = userEvent.setup();
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "list_configs") return Promise.resolve(ONE);
        if (cmd === "config_file_exists") return Promise.resolve(true);
        if (cmd === "delete_config") return Promise.reject("Permission denied");
        if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
        return Promise.resolve(null);
      });
      setup();
      await confirmDeleteOfTheOnlyCard(user);

      // D-09: the failure surfaces as the action sentence; the raw backend text stays off screen.
      expect(await screen.findByText(i18n.t("errors.action.delete_config"))).toBeInTheDocument();
      expect(screen.queryByText("Permission denied")).toBeNull();
      expect(screen.queryByText(i18n.t("connection.snackbar.config_already_gone"))).toBeNull();
    });

    it("does not absorb a failure when the existence check itself could not answer", async () => {
      const user = userEvent.setup();
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "list_configs") return Promise.resolve(ONE);
        if (cmd === "config_file_exists") return Promise.reject(new Error("IPC unavailable"));
        if (cmd === "delete_config") return Promise.reject(BACKEND_NOT_FOUND);
        if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
        return Promise.resolve(null);
      });
      setup();
      await confirmDeleteOfTheOnlyCard(user);

      // An unanswered question is not evidence of a deletion — the failure surfaces as before.
      expect(await screen.findByText(i18n.t("errors.action.delete_config"))).toBeInTheDocument();
      expect(screen.queryByText(BACKEND_NOT_FOUND)).toBeNull();
    });
  });
});

// 37-12 (Scope of D-16 and D-17): an open connection editor belongs to the profile it was opened
// for, not to the active server. When failover or the tray moves the active path, the editor must
// stay open with its draft and must not read or write its profile again.
describe("ConnectionPanel: an open editor survives the active path moving", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    resetSelfDeleteGuard();
  });

  afterEach(() => {
    resetSelfDeleteGuard();
  });

  it("keeps the editor open with the edited MTU and touches the profile no more after the rerender", async () => {
    const user = userEvent.setup();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(TWO);
      if (cmd === "read_client_config") {
        return Promise.resolve({
          loglevel: "info",
          vpn_mode: "general",
          killswitch_enabled: false,
          endpoint: {
            hostname: "de1.example.com",
            addresses: ["198.51.100.10:443"],
            upstream_protocol: "http2",
            username: "swift-fox",
            password: "",
            dns_upstreams: ["1.1.1.1"],
          },
          listener: { tun: { mtu_size: 1280, change_system_dns: true, included_routes: [], excluded_routes: [] } },
        });
      }
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    const props = {
      onImport: vi.fn(),
      status: "disconnected" as const,
      onConnect: vi.fn(),
      onDisconnect: vi.fn().mockResolvedValue(undefined),
      onSwitchTo: vi.fn(),
      onReconnect: vi.fn().mockResolvedValue(undefined),
    };
    const view = renderWithProviders(<ConnectionPanel {...props} activeConfigPath="C:/app/a.toml" />);

    await screen.findByText("Нидерланды");
    const actions = screen.getAllByRole("button", { name: i18n.t("connection.card.actions_label") });
    await user.click(actions[0]);
    await user.click(within(screen.getByRole("menu")).getByText(i18n.t("connection.card.edit")));
    const mtu = await screen.findByLabelText(i18n.t("connection.editView.mtu"));
    await user.clear(mtu);
    await user.type(mtu, "1400");
    await user.tab();
    expect(screen.getByLabelText(i18n.t("connection.editView.mtu"))).toHaveValue("1400");

    const profileCalls = () =>
      invokeMock.mock.calls.filter((c) => c[0] === "read_client_config" || c[0] === "save_client_config").length;
    const before = profileCalls();

    // What a failover adoption does to the panel: the active path becomes the other server.
    view.rerender(<ConnectionPanel {...props} activeConfigPath="C:/app/b.toml" />);
    await act(async () => {
      await new Promise((r) => setTimeout(r, 50));
    });

    expect(screen.getByLabelText(i18n.t("connection.editView.mtu"))).toHaveValue("1400");
    expect(profileCalls()).toBe(before);
    expect(invokeMock.mock.calls.some((c) => c[0] === "save_client_config")).toBe(false);
  });
});

// Owner UAT 2026-12-26: this tab has no StatusPanel, so after the toast was gone nothing said why the
// connect had failed.
describe("ConnectionPanel: the reason of a failed connect stays above the list", () => {
  const TEXT = "Сервер принимает соединение, но по HTTP/2 не отвечает.";
  const FAILED = { status: "error", activeConfigPath: "C:/app/a.toml", error: TEXT } as const;
  const enable = () => screen.queryByRole("button", { name: i18n.t("connection.enable_http3") });

  beforeEach(async () => {
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string) =>
      Promise.resolve(cmd === "list_configs" ? TWO : cmd === "ping_config_endpoint" ? { status: "no-data" } : null),
    );
    await i18n.changeLanguage("ru");
  });

  it("shows the reason with its ×, and no button where HTTP/3 is no way out", async () => {
    const onDismissError = vi.fn();
    setup({ ...FAILED, onTryHttp3: vi.fn(), onDismissError });
    const block = await screen.findByRole("alert");
    expect(block).toBeVisible();
    expect(block).toHaveTextContent(TEXT);
    expect(enable()).not.toBeInTheDocument();
    await userEvent.click(within(block).getByRole("button", { name: i18n.t("buttons.close") }));
    expect(onDismissError).toHaveBeenCalledTimes(1);
  });

  it("offers HTTP/3 for the active profile", async () => {
    const onTryHttp3 = vi.fn();
    setup({ ...FAILED, offersHttp3: true, onTryHttp3 });
    await screen.findByText("Нидерланды");
    await userEvent.click(enable()!);
    expect(onTryHttp3).toHaveBeenCalledWith("C:/app/a.toml");
  });

  it("locks that button once the connect is on its way", async () => {
    setup({ ...FAILED, offersHttp3: true, onTryHttp3: vi.fn(), pendingConnectPath: "C:/app/a.toml" });
    await screen.findByText("Нидерланды");
    expect(enable()).toBeDisabled();
  });

  it.each([
    ["a switch is in flight", { isSwitching: true }],
    ["the session is connecting", { status: "connecting" }],
    ["the link is being restored", { status: "recovering" }],
    ["the password block speaks for this error", { isPasswordMissingError: true }],
    ["there is no text", { error: null }],
  ] as const)("shows nothing when %s", async (_label, props) => {
    setup({ ...FAILED, offersHttp3: true, onTryHttp3: vi.fn(), ...props });
    await screen.findByText("Нидерланды");
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    expect(enable()).not.toBeInTheDocument();
  });
});

// D-06 (38-10 review): «Подключение» is the default tab and has no StatusPanel, so a connect refused
// for a missing password must offer the sentence and «Ввести пароль» here too.
describe("ConnectionPanel: missing password on the connection tab (D-06)", () => {
  const PROFILE = {
    loglevel: "info",
    vpn_mode: "general",
    killswitch_enabled: false,
    endpoint: {
      hostname: "de1.example.com",
      addresses: ["198.51.100.10:443"],
      upstream_protocol: "http2",
      username: "swift-fox",
      dns_upstreams: ["1.1.1.1"],
    },
    listener: { tun: { mtu_size: 1280, change_system_dns: true, included_routes: [], excluded_routes: [] } },
  };
  const sentence = () => i18n.t("errors.profile_password_missing");
  const enterPassword = () => i18n.t("status.enter_password");
  const missingCalls = () => invokeMock.mock.calls.filter(([cmd]) => cmd === "endpoint_password_problem");

  function mockMissing(answer: boolean | "changed" | "reject") {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(TWO);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      if (cmd === "read_client_config") return Promise.resolve(PROFILE);
      if (cmd === "endpoint_password_problem") {
        if (answer === "reject") return Promise.reject("PROFILE_READ_FAILED|x");
        if (answer === "changed") return Promise.resolve("profile-endpoint-changed");
        return Promise.resolve(answer ? "profile-password-missing" : null);
      }
      return Promise.resolve(null);
    });
  }

  beforeEach(async () => {
    invokeMock.mockReset();
    resetSelfDeleteGuard();
    await i18n.changeLanguage("ru");
  });

  afterEach(() => {
    resetSelfDeleteGuard();
  });

  it("shows the sentence and «Ввести пароль»; the button opens this profile's editor on the password field", async () => {
    const user = userEvent.setup();
    mockMissing(true);
    setup({ status: "error", isPasswordMissingError: true, activeConfigPath: "C:/app/a.toml" });

    const button = await screen.findByRole("button", { name: enterPassword() });
    expect(screen.getByText(sentence())).toBeVisible();
    expect(missingCalls()).toEqual([["endpoint_password_problem", { configPath: "C:/app/a.toml" }]]);

    await user.click(button);
    const dialog = await screen.findByRole("dialog", { name: i18n.t("connection.editView.title") });
    const field = await within(dialog).findByLabelText(i18n.t("connection.editView.password_aria"));
    await waitFor(() => expect(field).toBeEnabled());
    await waitFor(() => expect(field).toHaveFocus());
    // The editor belongs to the active profile, not the other saved server.
    expect(invokeMock).toHaveBeenCalledWith("read_client_config", { configPath: "C:/app/a.toml" });
  });

  it("says that the server was changed outside the app, not that the password is not here", async () => {
    mockMissing("changed");
    setup({ status: "error", isPasswordMissingError: true, activeConfigPath: "C:/app/a.toml" });

    expect(await screen.findByRole("button", { name: enterPassword() })).toBeVisible();
    expect(screen.getByText(i18n.t("errors.profile_endpoint_changed"))).toBeVisible();
    expect(screen.queryByText(sentence())).not.toBeInTheDocument();
  });

  // 38-08 review: App's «Ввести пароль» on another tab goes through the handle, not the button.
  it("openEdit(path, { focus: \"password\" }) through the handle lands on the editable password field", async () => {
    mockMissing(true);
    const ref = createRef<ConnectionPanelHandle>();
    renderWithProviders(
      <ConnectionPanel
        ref={ref}
        onImport={vi.fn()}
        status="disconnected"
        activeConfigPath="C:/app/a.toml"
        onConnect={vi.fn()}
        onDisconnect={vi.fn().mockResolvedValue(undefined)}
        onSwitchTo={vi.fn()}
        onReconnect={vi.fn().mockResolvedValue(undefined)}
      />,
    );
    await screen.findByText("Нидерланды");

    act(() => ref.current!.openEdit("C:/app/b.toml", { focus: "password" }));

    const dialog = await screen.findByRole("dialog", { name: i18n.t("connection.editView.title") });
    const field = await within(dialog).findByLabelText(i18n.t("connection.editView.password_aria"));
    await waitFor(() => expect(field).toBeEnabled());
    await waitFor(() => expect(field).toHaveFocus());
    expect(invokeMock).toHaveBeenCalledWith("endpoint_password_problem", { configPath: "C:/app/b.toml" });
  });

  it("reads «Enter password» and the English sentence in English", async () => {
    await i18n.changeLanguage("en");
    mockMissing(true);
    setup({ status: "error", isPasswordMissingError: true, activeConfigPath: "C:/app/a.toml" });

    expect(await screen.findByRole("button", { name: "Enter password" })).toBeVisible();
    expect(screen.getByText("The password for this connection is not on this computer")).toBeVisible();
  });

  // Phase-close review: the block must not hang on the language the error was written in.
  it("keeps the block, in the new language, when the UI language changes while the error is shown", async () => {
    mockMissing(true);
    const props = {
      onImport: vi.fn(),
      onConnect: vi.fn(),
      onDisconnect: vi.fn().mockResolvedValue(undefined),
      onSwitchTo: vi.fn(),
      onReconnect: vi.fn().mockResolvedValue(undefined),
      activeConfigPath: "C:/app/a.toml",
      status: "error" as const,
      isPasswordMissingError: true,
    };
    const view = renderWithProviders(<ConnectionPanel {...props} />);
    await screen.findByRole("button", { name: enterPassword() });

    await act(async () => {
      await i18n.changeLanguage("en");
    });
    view.rerender(<ConnectionPanel {...props} />);

    expect(await screen.findByRole("button", { name: "Enter password" })).toBeVisible();
    expect(screen.getByText("The password for this connection is not on this computer")).toBeVisible();
  });

  it.each([
    ["the answer is false", "error", false, false],
    ["the read is rejected", "error", false, "reject"],
    ["a switch is in flight", "error", true, true],
    ["the session is connecting", "connecting", false, true],
  ] as const)("shows nothing when %s", async (_label, status, isSwitching, answer) => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    mockMissing(answer);
    setup({ status, isSwitching, isPasswordMissingError: true, activeConfigPath: "C:/app/a.toml" });

    await screen.findByText("Нидерланды");
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(screen.queryByRole("button", { name: enterPassword() })).not.toBeInTheDocument();
    expect(screen.queryByText(sentence())).not.toBeInTheDocument();
    if (status !== "error" || isSwitching) expect(missingCalls()).toHaveLength(0);
    // D-29: a rejected read logs nothing.
    expect(errorSpy).not.toHaveBeenCalled();
    errorSpy.mockRestore();
  });

  // 38-10 review: the presence question is asked again after the active profile is saved, so the
  // block leaves once the password is stored instead of staying until a new connect.
  it("drops the block after the active profile is saved with the password", async () => {
    const user = userEvent.setup();
    let saved = false;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(TWO);
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      if (cmd === "read_client_config") return Promise.resolve(PROFILE);
      if (cmd === "save_client_config") {
        saved = true;
        return Promise.resolve(null);
      }
      if (cmd === "endpoint_password_problem") return Promise.resolve(saved ? null : "profile-password-missing");
      return Promise.resolve(null);
    });
    const onConfigSaved = vi.fn();
    setup({ status: "error", isPasswordMissingError: true, activeConfigPath: "C:/app/a.toml", onConfigSaved });

    await user.click(await screen.findByRole("button", { name: enterPassword() }));
    const dialog = await screen.findByRole("dialog", { name: i18n.t("connection.editView.title") });
    const field = await within(dialog).findByLabelText(i18n.t("connection.editView.password_aria"));
    await waitFor(() => expect(field).toBeEnabled());
    await user.type(field, "n3w-pass");
    await user.click(within(screen.getByTestId("modal-footer")).getByRole("button", { name: i18n.t("connection.editView.save") }));

    await waitFor(() => expect(onConfigSaved).toHaveBeenCalledWith("C:/app/a.toml"));
    await waitFor(() => expect(screen.queryByRole("button", { name: enterPassword() })).not.toBeInTheDocument());
    expect(screen.queryByText(sentence())).not.toBeInTheDocument();
    // The panel's read after the save, not a new entry into the error state.
    expect(missingCalls().slice(-1)[0]).toEqual(["endpoint_password_problem", { configPath: "C:/app/a.toml" }]);
  });

  // 38-10 review: a profile without a password can fail for another reason; its error is not covered.
  it("shows nothing for another error even when the password is missing", async () => {
    mockMissing(true);
    setup({ status: "error", isPasswordMissingError: false, activeConfigPath: "C:/app/a.toml" });

    await screen.findByText("Нидерланды");
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(screen.queryByRole("button", { name: enterPassword() })).not.toBeInTheDocument();
    expect(screen.queryByText(sentence())).not.toBeInTheDocument();
    expect(missingCalls()).toHaveLength(0);
  });

  it("asks once per entry into the error state and drops the block when the error ends", async () => {
    mockMissing(true);
    const props = {
      onImport: vi.fn(),
      onConnect: vi.fn(),
      onDisconnect: vi.fn().mockResolvedValue(undefined),
      onSwitchTo: vi.fn(),
      onReconnect: vi.fn().mockResolvedValue(undefined),
      activeConfigPath: "C:/app/a.toml",
      isPasswordMissingError: true,
    };
    const view = renderWithProviders(<ConnectionPanel {...props} status="error" />);
    await screen.findByRole("button", { name: enterPassword() });
    view.rerender(<ConnectionPanel {...props} status="error" />);
    expect(missingCalls()).toHaveLength(1);

    view.rerender(<ConnectionPanel {...props} status="connecting" />);
    await waitFor(() => expect(screen.queryByRole("button", { name: enterPassword() })).not.toBeInTheDocument());

    view.rerender(<ConnectionPanel {...props} status="error" />);
    await screen.findByRole("button", { name: enterPassword() });
    expect(missingCalls()).toHaveLength(2);
  });
});
