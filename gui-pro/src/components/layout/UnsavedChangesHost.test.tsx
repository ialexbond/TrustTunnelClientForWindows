import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import i18n from "../../shared/i18n";
import type { AppTab, VpnStatus } from "../../shared/types";
import { SnackBarProvider } from "../../shared/ui/SnackBarContext";
import {
  publishUnsaved,
  registerPeerDiscard,
  registerPeerSave,
  type PeerResult,
} from "../../shared/utils/saveCoordinator";
import { UnsavedChangesHost } from "./UnsavedChangesHost";

const DIRTY = { dirty: true, affectsTunnel: true, invalid: false } as const;
const APPLIES_NEXT = "Настройки сохранены. Они применятся при следующем подключении";

let cleanups: Array<() => void> = [];
let saver: ReturnType<typeof vi.fn<() => Promise<PeerResult>>>;
let discarder: ReturnType<typeof vi.fn<() => Promise<PeerResult>>>;
let onReconnect: ReturnType<typeof vi.fn<() => Promise<void>>>;

beforeEach(() => {
  i18n.changeLanguage("ru");
  cleanups = [];
  // Like the real Routing hook: a successful write clears the source's unsaved flag.
  saver = vi.fn<() => Promise<PeerResult>>(async () => {
    publishUnsaved("routing", null);
    return { ok: true, saved: true };
  });
  discarder = vi.fn<() => Promise<PeerResult>>(async () => {
    publishUnsaved("routing", null);
    return { ok: true };
  });
  onReconnect = vi.fn<() => Promise<void>>(async () => {});
  cleanups.push(registerPeerSave("routing", () => saver()));
  cleanups.push(registerPeerDiscard("routing", () => discarder()));
});

afterEach(() => {
  publishUnsaved("routing", null);
  publishUnsaved("settings", null);
  for (const fn of cleanups) fn();
});

function renderHost(activeTab: AppTab = "routing", status: VpnStatus = "connected") {
  const view = (tab: AppTab, st: VpnStatus) => (
    <SnackBarProvider>
      <div id="tabpanel-routing">
        <input aria-label="field" />
      </div>
      <button id="tab-routing" role="tab">
        routing
      </button>
      <UnsavedChangesHost activeTab={tab} status={st} onReconnect={onReconnect} />
    </SnackBarProvider>
  );
  const utils = render(view(activeTab, status));
  return {
    ...utils,
    rerenderHost: (tab: AppTab, st: VpnStatus) => utils.rerender(view(tab, st)),
  };
}

const makeDirty = () => act(() => publishUnsaved("routing", DIRTY));
const makeClean = () => act(() => publishUnsaved("routing", null));
const bar = () => screen.queryByRole("group", { name: "Несохранённые изменения" });
const liveRegion = () => screen.getByTestId("unsaved-live-region");

describe("UnsavedChangesHost: Routing bar while the VPN is on (D-01, D-04, D-06)", () => {
  it("shows the three buttons once a Routing edit is pending while connected", () => {
    renderHost("routing", "connected");
    expect(bar()).toBeNull();
    makeDirty();
    expect(bar()).toBeVisible();
    expect(screen.getByRole("button", { name: "Отменить изменения" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Сохранить" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Сохранить и переподключить" })).toBeEnabled();
  });

  it("saves once on «Сохранить», never reconnects and says the change applies next time", async () => {
    renderHost("routing", "connected");
    makeDirty();
    fireEvent.click(screen.getByRole("button", { name: "Сохранить" }));
    expect(await screen.findByText(APPLIES_NEXT)).toBeInTheDocument();
    expect(saver).toHaveBeenCalledTimes(1);
    expect(onReconnect).not.toHaveBeenCalled();
    await waitFor(() => expect(bar()).toBeNull());
  });

  it("shows no bar while the VPN is off (the edit auto-saves instead)", () => {
    renderHost("routing", "disconnected");
    makeDirty();
    expect(bar()).toBeNull();
  });

  it.each(["control", "connection", "settings", "about"] as const)(
    "renders no bar group on the %s tab even with a pending Routing edit (E-05)",
    (tab) => {
      renderHost(tab, "connected");
      makeDirty();
      expect(bar()).toBeNull();
      expect(screen.queryByRole("group")).toBeNull();
    },
  );

  it("hides the bar when the edit is undone by hand, with no save (E-03)", async () => {
    renderHost("routing", "connected");
    makeDirty();
    expect(bar()).toBeVisible();
    makeClean();
    await waitFor(() => expect(bar()).toBeNull());
    expect(saver).not.toHaveBeenCalled();
  });
});

describe("UnsavedChangesHost: live region (D-13, UI-18)", () => {
  it("is mounted before the bar, announces once on appearance and ignores later edits", () => {
    renderHost("routing", "connected");
    const region = liveRegion();
    expect(region).toHaveAttribute("role", "status");
    expect(region).toHaveAttribute("aria-live", "polite");
    expect(region).toHaveTextContent("");

    makeDirty();
    expect(liveRegion()).toBe(region);
    expect(region).toHaveTextContent("Есть несохранённые изменения");

    // A second publish while the bar stays visible must not touch the announcement.
    const observer = vi.fn();
    const mo = new MutationObserver(observer);
    mo.observe(region, { childList: true, characterData: true, subtree: true });
    act(() => publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: true }));
    mo.disconnect();
    expect(observer).not.toHaveBeenCalled();
    expect(region).toHaveTextContent("Есть несохранённые изменения");
  });

  it("clears when the bar leaves", async () => {
    renderHost("routing", "connected");
    makeDirty();
    makeClean();
    await waitFor(() => expect(liveRegion()).toHaveTextContent(""));
  });
});

describe("UnsavedChangesHost: a failed save (E-01)", () => {
  it("keeps the bar and shows the action sentence with copyable details", async () => {
    saver.mockImplementation(async () => ({ ok: false, error: new Error("disk full") }));
    renderHost("routing", "connected");
    makeDirty();
    fireEvent.click(screen.getByRole("button", { name: "Сохранить" }));
    expect(await screen.findByText("Не удалось сохранить настройки")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Скопировать подробности" })).toBeInTheDocument();
    expect(bar()).toBeVisible();
    expect(screen.queryByText("disk full")).toBeNull();
    expect(onReconnect).not.toHaveBeenCalled();
  });
});

describe("UnsavedChangesHost: save and reconnect (D-08, E-01, E-02)", () => {
  it("saves once and reconnects once for five rapid clicks", async () => {
    renderHost("routing", "connected");
    makeDirty();
    const button = screen.getByRole("button", { name: "Сохранить и переподключить" });
    for (let i = 0; i < 5; i++) fireEvent.click(button);
    expect(await screen.findByText("Настройки сохранены")).toBeInTheDocument();
    expect(saver).toHaveBeenCalledTimes(1);
    expect(onReconnect).toHaveBeenCalledTimes(1);
  });

  it("does not reconnect when the save fails, says so and keeps the bar (Phase 35 D-12)", async () => {
    saver.mockImplementation(async () => ({ ok: false, error: new Error("disk full") }));
    renderHost("routing", "connected");
    makeDirty();
    fireEvent.click(screen.getByRole("button", { name: "Сохранить и переподключить" }));
    expect(await screen.findByText("Не удалось сохранить настройки. VPN не переподключён.")).toBeInTheDocument();
    expect(onReconnect).not.toHaveBeenCalled();
    expect(bar()).toBeVisible();
    expect(screen.queryByText("disk full")).toBeNull();
  });

  it("reports a reconnect that ends in the error status", async () => {
    const view = renderHost("routing", "connected");
    onReconnect.mockImplementation(async () => {
      view.rerenderHost("routing", "error");
    });
    makeDirty();
    fireEvent.click(screen.getByRole("button", { name: "Сохранить и переподключить" }));
    expect(await screen.findByText("Настройки сохранены, но переподключиться не удалось.")).toBeInTheDocument();
    expect(onReconnect).toHaveBeenCalledTimes(1);
  });

  it("offers no reconnect while reconnecting, but keeps discard and save", () => {
    renderHost("routing", "reconnecting");
    makeDirty();
    expect(bar()).toBeVisible();
    expect(screen.queryByRole("button", { name: "Сохранить и переподключить" })).toBeNull();
    expect(screen.getByRole("button", { name: "Сохранить" })).toBeEnabled();
  });
});

describe("UnsavedChangesHost: first connect lock (D-05)", () => {
  it("disables discard and save with a hint, offers no reconnect, and keeps the edit", () => {
    renderHost("routing", "connecting");
    makeDirty();
    expect(screen.getByRole("button", { name: "Отменить изменения" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Сохранить" })).toBeDisabled();
    expect(screen.getByText("Дождитесь подключения, чтобы сохранить")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Сохранить и переподключить" })).toBeNull();
    expect(saver).not.toHaveBeenCalled();
  });
});

describe("UnsavedChangesHost: discard (D-09, E-01)", () => {
  it("discards at once with no confirmation", async () => {
    renderHost("routing", "connected");
    makeDirty();
    fireEvent.click(screen.getByRole("button", { name: "Отменить изменения" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    await waitFor(() => expect(discarder).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(bar()).toBeNull());
    expect(saver).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();
  });

  it("keeps the bar and shows the load sentence when the revert fails", async () => {
    discarder.mockImplementation(async () => ({ ok: false, error: new Error("unreadable") }));
    renderHost("routing", "connected");
    makeDirty();
    fireEvent.click(screen.getByRole("button", { name: "Отменить изменения" }));
    expect(await screen.findByText("Не удалось загрузить настройки")).toBeInTheDocument();
    expect(bar()).toBeVisible();
    expect(screen.queryByText("unreadable")).toBeNull();
  });
});

describe("UnsavedChangesHost: keyboard focus (UI-SPEC focus rules, UI-09)", () => {
  it("returns focus to the field that had it once the bar leaves after Save", async () => {
    renderHost("routing", "connected");
    const input = screen.getByLabelText("field");
    input.focus();
    makeDirty();
    const save = screen.getByRole("button", { name: "Сохранить" });
    save.focus();
    expect(document.activeElement).toBe(save);
    fireEvent.click(save);
    await waitFor(() => expect(bar()).toBeNull());
    expect(document.activeElement).toBe(input);
  });

  it("falls back to the active tab button when that field is gone", async () => {
    renderHost("routing", "connected");
    const input = screen.getByLabelText("field");
    input.focus();
    makeDirty();
    const save = screen.getByRole("button", { name: "Сохранить" });
    save.focus();
    input.remove();
    fireEvent.click(save);
    await waitFor(() => expect(bar()).toBeNull());
    expect(document.activeElement).toBe(document.getElementById("tab-routing"));
  });

  it("does not take focus when it was never inside the bar", async () => {
    renderHost("routing", "connected");
    const input = screen.getByLabelText("field");
    makeDirty();
    input.focus();
    makeClean();
    await waitFor(() => expect(bar()).toBeNull());
    expect(document.activeElement).toBe(input);
  });

  it("scrolls the focused Routing control into view, nearest, when the bar appears", () => {
    const scrollIntoView = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      writable: true,
      value: scrollIntoView,
    });
    try {
      renderHost("routing", "connected");
      const input = screen.getByLabelText("field");
      input.focus();
      makeDirty();
      expect(scrollIntoView).toHaveBeenCalledWith({ block: "nearest" });
      expect(scrollIntoView.mock.contexts[0]).toBe(input);
    } finally {
      delete (HTMLElement.prototype as { scrollIntoView?: unknown }).scrollIntoView;
    }
  });
});

describe("UnsavedChangesHost: invalid draft (D-14, bar side)", () => {
  it("shows the bar even with the VPN off, and Save focuses the first invalid field and writes nothing", () => {
    renderHost("routing", "disconnected");
    const input = screen.getByLabelText("field");
    input.setAttribute("aria-invalid", "true");
    act(() => publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: true }));
    expect(bar()).toBeVisible();
    expect(screen.queryByRole("button", { name: "Сохранить и переподключить" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Сохранить" }));

    expect(document.activeElement).toBe(input);
    expect(saver).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();
  });
});
