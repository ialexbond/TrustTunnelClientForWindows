import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { renderHook } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import {
  useOpenEditorDraft,
  publishOpenEditor,
  hasDirtyOpenEditors,
  saveDirtyOpenEditors,
  resetOpenEditorsForTest,
  type OpenEditorKind,
} from "./useOpenEditorDraft";

// `invoke` is globally mocked in src/test/tauri-mock.ts; these tests read the calls it received.
const invokeMock = vi.mocked(invoke);

function flagCalls(command: string): unknown[] {
  return invokeMock.mock.calls
    .filter(([name]) => name === command)
    .map(([, args]) => args);
}

interface Props {
  id: string;
  kind: OpenEditorKind;
  dirty: boolean;
  save: () => Promise<boolean>;
}

function mount(props: Props) {
  return renderHook((p: Props) => useOpenEditorDraft(p), { initialProps: props });
}

describe("useOpenEditorDraft (Scope of D-16 and D-17)", () => {
  beforeEach(() => {
    resetOpenEditorsForTest();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(null);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("lists an editor while it is dirty and drops it when it turns clean or unmounts", () => {
    const save = vi.fn().mockResolvedValue(true);
    const view = mount({ id: "a", kind: "local", dirty: true, save });
    expect(hasDirtyOpenEditors()).toBe(true);

    view.rerender({ id: "a", kind: "local", dirty: false, save });
    expect(hasDirtyOpenEditors()).toBe(false);

    view.rerender({ id: "a", kind: "local", dirty: true, save });
    expect(hasDirtyOpenEditors()).toBe(true);
    view.unmount();
    expect(hasDirtyOpenEditors()).toBe(false);
  });

  it("runs the newest save function after a rerender with the editor still dirty", async () => {
    const first = vi.fn().mockResolvedValue(true);
    const second = vi.fn().mockResolvedValue(true);
    const view = mount({ id: "a", kind: "local", dirty: true, save: first });
    view.rerender({ id: "a", kind: "local", dirty: true, save: second });

    await expect(saveDirtyOpenEditors()).resolves.toBe(true);
    expect(first).not.toHaveBeenCalled();
    expect(second).toHaveBeenCalledTimes(1);
  });

  it("saves local editors before server editors, each once", async () => {
    const order: string[] = [];
    const server = vi.fn(async () => {
      order.push("server");
      return true;
    });
    const local = vi.fn(async () => {
      order.push("local");
      return true;
    });
    mount({ id: "srv", kind: "server", dirty: true, save: server });
    mount({ id: "loc", kind: "local", dirty: true, save: local });

    await expect(saveDirtyOpenEditors()).resolves.toBe(true);
    expect(order).toEqual(["local", "server"]);
    expect(local).toHaveBeenCalledTimes(1);
    expect(server).toHaveBeenCalledTimes(1);
  });

  it("stops at a save that resolves false and resolves false", async () => {
    const later = vi.fn().mockResolvedValue(true);
    mount({ id: "a", kind: "local", dirty: true, save: vi.fn().mockResolvedValue(false) });
    mount({ id: "b", kind: "server", dirty: true, save: later });

    await expect(saveDirtyOpenEditors()).resolves.toBe(false);
    expect(later).not.toHaveBeenCalled();
  });

  it("resolves false without throwing when a save throws", async () => {
    const later = vi.fn().mockResolvedValue(true);
    mount({ id: "a", kind: "local", dirty: true, save: vi.fn().mockRejectedValue(new Error("x")) });
    mount({ id: "b", kind: "server", dirty: true, save: later });

    await expect(saveDirtyOpenEditors()).resolves.toBe(false);
    expect(later).not.toHaveBeenCalled();
  });

  it("resolves true and calls nothing when no editor holds edits", async () => {
    await expect(saveDirtyOpenEditors()).resolves.toBe(true);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("tells Rust once when the first server editor turns dirty and once when the last turns clean", () => {
    const save = vi.fn().mockResolvedValue(true);
    const one = mount({ id: "s1", kind: "server", dirty: true, save });
    expect(flagCalls("set_server_edits_pending")).toEqual([{ pending: true }]);

    const two = mount({ id: "s2", kind: "server", dirty: true, save });
    expect(flagCalls("set_server_edits_pending")).toEqual([{ pending: true }]);

    one.rerender({ id: "s1", kind: "server", dirty: false, save });
    expect(flagCalls("set_server_edits_pending")).toEqual([{ pending: true }]);

    two.rerender({ id: "s2", kind: "server", dirty: false, save });
    expect(flagCalls("set_server_edits_pending")).toEqual([{ pending: true }, { pending: false }]);
  });

  it("never sends the server flag for a local editor alone", () => {
    const save = vi.fn().mockResolvedValue(true);
    const view = mount({ id: "l", kind: "local", dirty: true, save });
    view.unmount();
    expect(flagCalls("set_server_edits_pending")).toEqual([]);
  });

  it("keeps the open-editor flag equal to 'some editor of either kind holds edits'", () => {
    const save = vi.fn().mockResolvedValue(true);
    const local = mount({ id: "l", kind: "local", dirty: true, save });
    expect(flagCalls("set_open_editor_edits_pending")).toEqual([{ pending: true }]);

    const server = mount({ id: "s", kind: "server", dirty: true, save });
    expect(flagCalls("set_open_editor_edits_pending")).toEqual([{ pending: true }]);

    local.unmount();
    expect(flagCalls("set_open_editor_edits_pending")).toEqual([{ pending: true }]);

    server.unmount();
    expect(flagCalls("set_open_editor_edits_pending")).toEqual([
      { pending: true },
      { pending: false },
    ]);
  });

  it("does not throw or show anything when a flag command rejects, and logs a fixed message", async () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    invokeMock.mockRejectedValue(new Error("secret-id-and-values"));
    const save = vi.fn().mockResolvedValue(true);

    expect(() => mount({ id: "private-editor-id", kind: "server", dirty: true, save })).not.toThrow();
    await Promise.resolve();
    await Promise.resolve();

    expect(consoleError).toHaveBeenCalled();
    for (const call of consoleError.mock.calls) {
      expect(JSON.stringify(call)).not.toContain("secret-id-and-values");
      expect(JSON.stringify(call)).not.toContain("private-editor-id");
    }
  });

  it("publishOpenEditor(id, null) removes an entry published by hand", () => {
    publishOpenEditor("x", { kind: "local", save: async () => true });
    expect(hasDirtyOpenEditors()).toBe(true);
    publishOpenEditor("x", null);
    expect(hasDirtyOpenEditors()).toBe(false);
  });
});
