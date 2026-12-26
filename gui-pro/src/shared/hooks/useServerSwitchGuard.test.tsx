import { useEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import i18n from "../i18n";
import type { VpnStatus } from "../types";
import { SnackBarProvider } from "../ui/SnackBarContext";
import { samePath } from "../utils/samePath";
import {
  getUnsavedSnapshot,
  hasUnsavedChanges,
  publishUnsaved,
  registerPeerDiscard,
  registerPeerSave,
  type PeerResult,
} from "../utils/saveCoordinator";
import { hasDirtyOpenEditors, publishOpenEditor, resetOpenEditorsForTest } from "./useOpenEditorDraft";
import { useServerSwitchGuard } from "./useServerSwitchGuard";

const DIRTY = { dirty: true, affectsTunnel: true, invalid: false } as const;
const TITLE = "Сохранить изменения?";

let cleanups: Array<() => void> = [];
let saver: ReturnType<typeof vi.fn<() => Promise<PeerResult>>>;
let discarder: ReturnType<typeof vi.fn<() => Promise<PeerResult>>>;
let proceed: ReturnType<typeof vi.fn<() => void>>;
// The latest guard, published after each render so the tests can call it like the app would.
const latest: { guard?: ReturnType<typeof useServerSwitchGuard> } = {};
const guard = () => latest.guard!;

beforeEach(() => {
  i18n.changeLanguage("ru");
  cleanups = [];
  // Like the real Routing hook: a successful write or revert clears the source's unsaved flag.
  saver = vi.fn<() => Promise<PeerResult>>(async () => {
    publishUnsaved("routing", null);
    return { ok: true, saved: true };
  });
  discarder = vi.fn<() => Promise<PeerResult>>(async () => {
    publishUnsaved("routing", null);
    return { ok: true };
  });
  proceed = vi.fn<() => void>();
  cleanups.push(registerPeerSave("routing", () => saver()));
  cleanups.push(registerPeerDiscard("routing", () => discarder()));
});

afterEach(() => {
  publishUnsaved("routing", null);
  publishUnsaved("settings", null);
  for (const fn of cleanups) fn();
});

function Harness({ status, active }: { status: VpnStatus; active: string }) {
  const current = useServerSwitchGuard({ status, activeConfigPath: active, samePath });
  useEffect(() => {
    latest.guard = current;
  });
  return <>{current.dialog}</>;
}

function renderGuard(status: VpnStatus = "connected", active = "A") {
  return render(
    <SnackBarProvider>
      <Harness status={status} active={active} />
    </SnackBarProvider>,
  );
}

function ask(path = "B") {
  act(() => {
    guard().requestSwitch(path, proceed);
  });
}

describe("useServerSwitchGuard: a user-chosen server switch (D-15, D-03)", () => {
  it("asks the save question with the VPN on and a dirty source, and does not switch yet", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    ask();
    expect(await screen.findByText(TITLE)).toBeInTheDocument();
    expect(proceed).not.toHaveBeenCalled();
  });

  it("save writes once, closes the dialog and switches once", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    ask();
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить" }));
    await waitFor(() => expect(proceed).toHaveBeenCalledTimes(1));
    expect(saver).toHaveBeenCalledTimes(1);
    // The modal fades out, so the title leaves the DOM a moment after the answer.
    await waitFor(() => expect(screen.queryByText(TITLE)).not.toBeInTheDocument());
  });

  it("a failing save keeps the dialog open, does not switch, keeps the edits and shows the error (E8)", async () => {
    renderGuard("connected");
    saver.mockImplementation(async () => ({ ok: false, error: new Error("disk full") }));
    publishUnsaved("routing", DIRTY);
    ask();
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить" }));
    expect(await screen.findByText("Не удалось сохранить настройки")).toBeInTheDocument();
    expect(screen.getByText(TITLE)).toBeInTheDocument();
    expect(proceed).not.toHaveBeenCalled();
    expect(hasUnsavedChanges()).toBe(true);
  });

  it("discard reverts once and switches once", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    ask();
    fireEvent.click(await screen.findByRole("button", { name: "Не сохранять" }));
    await waitFor(() => expect(proceed).toHaveBeenCalledTimes(1));
    expect(discarder).toHaveBeenCalledTimes(1);
    expect(saver).not.toHaveBeenCalled();
    await waitFor(() => expect(screen.queryByText(TITLE)).not.toBeInTheDocument());
  });

  it("cancel and Escape keep the server and the edits", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    ask();
    fireEvent.click(await screen.findByRole("button", { name: "Отмена" }));
    await waitFor(() => expect(screen.queryByText(TITLE)).not.toBeInTheDocument());
    expect(proceed).not.toHaveBeenCalled();
    expect(hasUnsavedChanges()).toBe(true);

    ask();
    await screen.findByText(TITLE);
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(screen.queryByText(TITLE)).not.toBeInTheDocument());
    expect(proceed).not.toHaveBeenCalled();
    expect(saver).not.toHaveBeenCalled();
    expect(discarder).not.toHaveBeenCalled();
    expect(getUnsavedSnapshot().dirty).toBe(true);
  });

  it("connecting to the server that is already active asks nothing", () => {
    renderGuard("connected", "C:/profiles/a.toml");
    publishUnsaved("routing", DIRTY);
    ask("C:\\profiles\\A.toml");
    expect(proceed).toHaveBeenCalledTimes(1);
    expect(screen.queryByText(TITLE)).not.toBeInTheDocument();
    expect(saver).not.toHaveBeenCalled();
  });

  it("with the VPN off and an auto-save pending, saves silently and then switches (D-03)", async () => {
    renderGuard("disconnected");
    publishUnsaved("routing", DIRTY);
    ask();
    await waitFor(() => expect(proceed).toHaveBeenCalledTimes(1));
    expect(saver).toHaveBeenCalledTimes(1);
    expect(screen.queryByText(TITLE)).not.toBeInTheDocument();
  });

  it("with the VPN off and a failing silent save, does not switch and shows the error", async () => {
    renderGuard("disconnected");
    saver.mockImplementation(async () => ({ ok: false, error: new Error("disk full") }));
    publishUnsaved("routing", DIRTY);
    ask();
    expect(await screen.findByText("Не удалось сохранить настройки")).toBeInTheDocument();
    expect(proceed).not.toHaveBeenCalled();
    expect(hasUnsavedChanges()).toBe(true);
  });

  it("with no dirty source, switches at once", () => {
    renderGuard("connected");
    ask();
    expect(proceed).toHaveBeenCalledTimes(1);
    expect(screen.queryByText(TITLE)).not.toBeInTheDocument();
  });

  it("a second request while the dialog is open is ignored", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    const other = vi.fn<() => void>();
    ask("B");
    await screen.findByText(TITLE);
    act(() => {
      guard().requestSwitch("C", other);
    });
    fireEvent.click(screen.getByRole("button", { name: "Не сохранять" }));
    await waitFor(() => expect(proceed).toHaveBeenCalledTimes(1));
    expect(other).not.toHaveBeenCalled();
  });
});

describe("useServerSwitchGuard: an automatic server switch (D-15, E-04, Scope of D-16 and D-17)", () => {
  const AUTO_SAVED = "Изменения сохранены автоматически: подключение переключено на другой сервер";

  afterEach(() => {
    resetOpenEditorsForTest();
  });

  async function autoSave(reason: "failover" | "tray" | "export" = "failover") {
    let result: boolean | undefined;
    await act(async () => {
      result = await guard().saveBeforeAutomaticSwitch(reason);
    });
    return result;
  }

  it("saves the dirty source once, says so, and resolves true", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    expect(await autoSave()).toBe(true);
    expect(saver).toHaveBeenCalledTimes(1);
    expect(await screen.findByText(AUTO_SAVED)).toBeInTheDocument();
    // E-04: no dialog and no switch of its own; the walk is already connecting.
    expect(proceed).not.toHaveBeenCalled();
    expect(screen.queryByText(TITLE)).not.toBeInTheDocument();
  });

  it("for an export says the changes were saved, without claiming a switch", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    expect(await autoSave("export")).toBe(true);
    expect(saver).toHaveBeenCalledTimes(1);
    expect(await screen.findByText("Изменения маршрутизации сохранены.")).toBeInTheDocument();
    expect(screen.queryByText(AUTO_SAVED)).not.toBeInTheDocument();
  });

  it("for a tray switch keeps the switch message", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    expect(await autoSave("tray")).toBe(true);
    expect(await screen.findByText(AUTO_SAVED)).toBeInTheDocument();
  });

  it("with nothing dirty resolves true, writes nothing and stays silent", async () => {
    renderGuard("connected");
    expect(await autoSave()).toBe(true);
    expect(saver).not.toHaveBeenCalled();
    expect(screen.queryByText(AUTO_SAVED)).not.toBeInTheDocument();
  });

  it("with a failing saver resolves false and shows the error", async () => {
    renderGuard("connected");
    saver.mockImplementation(async () => ({ ok: false, error: new Error("disk full") }));
    publishUnsaved("routing", DIRTY);
    expect(await autoSave()).toBe(false);
    expect(await screen.findByText("Не удалось сохранить настройки")).toBeInTheDocument();
    expect(screen.queryByText(AUTO_SAVED)).not.toBeInTheDocument();
    expect(hasUnsavedChanges()).toBe(true);
  });

  it("never saves an open editor: only the coordinator sources are written, the drafts stay", async () => {
    renderGuard("connected");
    const localSave = vi.fn<() => Promise<boolean>>(async () => true);
    const serverSave = vi.fn<() => Promise<boolean>>(async () => true);
    publishOpenEditor("local-editor", { kind: "local", save: localSave });
    publishOpenEditor("server-editor", { kind: "server", save: serverSave });
    publishUnsaved("routing", DIRTY);

    expect(await autoSave()).toBe(true);

    expect(saver).toHaveBeenCalledTimes(1);
    expect(localSave).not.toHaveBeenCalled();
    expect(serverSave).not.toHaveBeenCalled();
    expect(hasDirtyOpenEditors()).toBe(true);
  });
});
