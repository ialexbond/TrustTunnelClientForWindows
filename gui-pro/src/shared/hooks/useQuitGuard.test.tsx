import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import i18n from "../i18n";
import type { VpnStatus } from "../types";
import { Modal } from "../ui/Modal";
import { SnackBarProvider } from "../ui/SnackBarContext";
import {
  hasUnsavedChanges,
  publishUnsaved,
  registerPeerSave,
  type PeerResult,
} from "../utils/saveCoordinator";
import { hasDirtyOpenEditors, publishOpenEditor, resetOpenEditorsForTest } from "./useOpenEditorDraft";
import { useQuitGuard } from "./useQuitGuard";

const DIRTY = { dirty: true, affectsTunnel: true, invalid: false } as const;
const TITLE = "Сохранить изменения перед выходом?";

let cleanups: Array<() => void> = [];
let handler: ((event: { payload: unknown }) => void) | null;
let unlisten: ReturnType<typeof vi.fn<() => void>>;
let order: string[];
let routingSaver: ReturnType<typeof vi.fn<() => Promise<PeerResult>>>;
let localSave: ReturnType<typeof vi.fn<() => Promise<boolean>>>;
let serverSave: ReturnType<typeof vi.fn<() => Promise<boolean>>>;

const calls = (command: string) => vi.mocked(invoke).mock.calls.filter(([name]) => name === command);

beforeEach(() => {
  i18n.changeLanguage("ru");
  cleanups = [];
  order = [];
  handler = null;
  unlisten = vi.fn<() => void>();
  vi.mocked(invoke).mockReset();
  vi.mocked(invoke).mockImplementation(async (command: string) => {
    if (command === "quit_app") order.push("quit_app");
    return null;
  });
  vi.mocked(listen).mockReset();
  vi.mocked(listen).mockImplementation((async (eventName: string, cb: (event: { payload: unknown }) => void) => {
    if (eventName === "app-quit-requested") handler = cb;
    return unlisten;
  }) as unknown as typeof listen);
  // Like the real Routing hook: a successful write clears the source's unsaved flag.
  routingSaver = vi.fn<() => Promise<PeerResult>>(async () => {
    order.push("routing");
    publishUnsaved("routing", null);
    return { ok: true, saved: true };
  });
  localSave = vi.fn<() => Promise<boolean>>(async () => {
    order.push("local");
    return true;
  });
  serverSave = vi.fn<() => Promise<boolean>>(async () => {
    order.push("server");
    return true;
  });
  cleanups.push(registerPeerSave("routing", () => routingSaver()));
});

afterEach(() => {
  publishUnsaved("routing", null);
  publishUnsaved("settings", null);
  resetOpenEditorsForTest();
  for (const fn of cleanups) fn();
});

function Harness({ status, withEditorModal = false }: { status: VpnStatus; withEditorModal?: boolean }) {
  const { dialog } = useQuitGuard({ status });
  return (
    <>
      {withEditorModal && (
        <Modal isOpen onClose={editorClose} closeOnEscape>
          <p>editor body</p>
        </Modal>
      )}
      {dialog}
    </>
  );
}

const editorClose = vi.fn<() => void>();

function renderGuard(status: VpnStatus = "connected", withEditorModal = false) {
  const view = render(
    <SnackBarProvider>
      <Harness status={status} withEditorModal={withEditorModal} />
    </SnackBarProvider>,
  );
  return {
    ...view,
    setStatus: (next: VpnStatus) =>
      view.rerender(
        <SnackBarProvider>
          <Harness status={next} withEditorModal={withEditorModal} />
        </SnackBarProvider>,
      ),
  };
}

async function requestQuit() {
  await waitFor(() => expect(handler).not.toBeNull());
  await act(async () => {
    handler!({ payload: undefined });
  });
}

function addLocalEditor() {
  act(() => publishOpenEditor("conn", { kind: "local", save: () => localSave() }));
}

function addServerEditor() {
  act(() => publishOpenEditor("users", { kind: "server", save: () => serverSave() }));
}

describe("useQuitGuard: the tray quit question (D-16, Scope of D-16 and D-17)", () => {
  it("VPN on, Routing dirty: asks and does not invoke anything yet", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    await requestQuit();
    expect(await screen.findByText(TITLE)).toBeInTheDocument();
    expect(calls("quit_app")).toHaveLength(0);
    expect(calls("cancel_quit_request")).toHaveLength(0);
  });

  it.each([
    ["connected", "local"],
    ["connected", "server"],
    ["disconnected", "local"],
    ["disconnected", "server"],
  ] as const)("status %s, only a %s open editor dirty: asks", async (status, kind) => {
    renderGuard(status);
    if (kind === "local") addLocalEditor();
    else addServerEditor();
    await requestQuit();
    expect(await screen.findByText(TITLE)).toBeInTheDocument();
    expect(calls("quit_app")).toHaveLength(0);
  });

  it("VPN off, only Routing dirty and no open editor: quits at once without a dialog or a save", async () => {
    renderGuard("disconnected");
    publishUnsaved("routing", DIRTY);
    await requestQuit();
    await waitFor(() => expect(calls("quit_app")).toHaveLength(1));
    expect(screen.queryByText(TITLE)).not.toBeInTheDocument();
    expect(routingSaver).not.toHaveBeenCalled();
  });

  it("VPN off, Routing dirty and an open editor, «Выйти без сохранения»: quits once and saves nothing", async () => {
    renderGuard("disconnected");
    publishUnsaved("routing", DIRTY);
    addLocalEditor();
    await requestQuit();
    fireEvent.click(await screen.findByRole("button", { name: "Выйти без сохранения" }));
    await waitFor(() => expect(calls("quit_app")).toHaveLength(1));
    expect(routingSaver).not.toHaveBeenCalled();
    expect(localSave).not.toHaveBeenCalled();
  });

  it("«Сохранить и выйти»: Routing, then the local editor, then the server editor, then quit_app", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    addServerEditor();
    addLocalEditor();
    await requestQuit();
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить и выйти" }));
    await waitFor(() => expect(calls("quit_app")).toHaveLength(1));
    expect(order).toEqual(["routing", "local", "server", "quit_app"]);
    expect(routingSaver).toHaveBeenCalledTimes(1);
    expect(localSave).toHaveBeenCalledTimes(1);
    expect(serverSave).toHaveBeenCalledTimes(1);
  });

  it("a failing Routing save keeps the dialog, saves no editor, does not quit and shows the error (E8)", async () => {
    renderGuard("connected");
    routingSaver.mockImplementation(async () => ({ ok: false, error: new Error("disk full") }));
    publishUnsaved("routing", DIRTY);
    addLocalEditor();
    await requestQuit();
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить и выйти" }));
    expect(await screen.findByText("Не удалось сохранить настройки")).toBeInTheDocument();
    expect(screen.getByText(TITLE)).toBeInTheDocument();
    expect(localSave).not.toHaveBeenCalled();
    expect(calls("quit_app")).toHaveLength(0);
    expect(hasUnsavedChanges()).toBe(true);
  });

  it("an editor save that resolves false cancels the request, closes the question, keeps the editor and says why (WR-05)", async () => {
    renderGuard("connected");
    serverSave.mockImplementation(async () => false);
    addServerEditor();
    await requestQuit();
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить и выйти" }));
    await waitFor(() => expect(serverSave).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.queryByText(TITLE)).not.toBeInTheDocument());
    expect(calls("quit_app")).toHaveLength(0);
    expect(calls("cancel_quit_request")).toHaveLength(1);
    expect(hasDirtyOpenEditors()).toBe(true);
    expect(
      await screen.findByText("Не удалось сохранить: проверьте поля в открытом окне."),
    ).toBeInTheDocument();
    expect(screen.queryByText("Не удалось сохранить настройки")).not.toBeInTheDocument();
  });

  it("after a refused editor the next tray quit asks again", async () => {
    renderGuard("connected");
    serverSave.mockImplementation(async () => false);
    addServerEditor();
    await requestQuit();
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить и выйти" }));
    await waitFor(() => expect(screen.queryByText(TITLE)).not.toBeInTheDocument());

    await requestQuit();

    expect(await screen.findByText(TITLE)).toBeInTheDocument();
  });

  it("«Выйти без сохранения»: quits once, nothing is saved", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    addLocalEditor();
    addServerEditor();
    await requestQuit();
    fireEvent.click(await screen.findByRole("button", { name: "Выйти без сохранения" }));
    await waitFor(() => expect(calls("quit_app")).toHaveLength(1));
    expect(routingSaver).not.toHaveBeenCalled();
    expect(localSave).not.toHaveBeenCalled();
    expect(serverSave).not.toHaveBeenCalled();
  });

  it("«Отмена» cancels the request, closes the dialog and keeps every edit", async () => {
    renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    addLocalEditor();
    await requestQuit();
    fireEvent.click(await screen.findByRole("button", { name: "Отмена" }));
    await waitFor(() => expect(calls("cancel_quit_request")).toHaveLength(1));
    await waitFor(() => expect(screen.queryByText(TITLE)).not.toBeInTheDocument());
    expect(calls("quit_app")).toHaveLength(0);
    expect(hasUnsavedChanges()).toBe(true);
    expect(hasDirtyOpenEditors()).toBe(true);
  });

  it("Escape over an open editor modal cancels only the question; the editor's own close does not run", async () => {
    editorClose.mockClear();
    renderGuard("connected", true);
    addLocalEditor();
    await requestQuit();
    expect(await screen.findByText(TITLE)).toBeInTheDocument();
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(calls("cancel_quit_request")).toHaveLength(1));
    expect(editorClose).not.toHaveBeenCalled();
  });

  it("nothing dirty: quits at once without a dialog", async () => {
    renderGuard("connected");
    await requestQuit();
    await waitFor(() => expect(calls("quit_app")).toHaveLength(1));
    expect(screen.queryByText(TITLE)).not.toBeInTheDocument();
  });

  it("the listener reads the newest status, not the one at mount", async () => {
    const view = renderGuard("connected");
    publishUnsaved("routing", DIRTY);
    view.setStatus("disconnected");
    await requestQuit();
    await waitFor(() => expect(calls("quit_app")).toHaveLength(1));
    expect(screen.queryByText(TITLE)).not.toBeInTheDocument();
    expect(listen).toHaveBeenCalledTimes(1);
  });

  it("removes the listener on unmount", async () => {
    const view = renderGuard("connected");
    await waitFor(() => expect(handler).not.toBeNull());
    view.unmount();
    await waitFor(() => expect(unlisten).toHaveBeenCalledTimes(1));
  });
});
