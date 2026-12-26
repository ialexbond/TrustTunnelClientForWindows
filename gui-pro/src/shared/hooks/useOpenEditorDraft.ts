import { useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";

/**
 * Registry of open editors that hold unsaved edits (Phase 37, Scope of D-16 and D-17).
 *
 * An editor (connection editor in 37-07, user edit window in 37-08, Fail2ban «Своя конфигурация»
 * in 37-09) calls `useOpenEditorDraft` with `dirty` = the editor is open AND holds edits. The
 * quit question (37-13) reads `hasDirtyOpenEditors` / `saveDirtyOpenEditors`, and Rust learns two
 * booleans from here: "some open editor holds edits" (so a tray quit asks even with the VPN off,
 * and even for an invalid draft that is never stashed) and "some server editor holds edits" (so an
 * exit knows they exist, while it never sends them).
 *
 * This is deliberately NOT part of `saveCoordinator`: the Routing bar, the tab dot and the
 * server-switch guard read the coordinator, and an open editor must never show there (D-12, D-19)
 * or be saved by the bar's or a failover's saveAll. Only the quit question reads this registry.
 *
 * D-29: nothing here is logged except fixed messages; ids, fields and values never leave the module.
 */

export type OpenEditorKind = "local" | "server";

interface OpenEditorEntry {
  kind: OpenEditorKind;
  /** Runs the editor's own save. Resolves true when the edits were saved. */
  save: () => Promise<boolean>;
}

// Presence of an id means "open with unsaved edits". Map keeps insertion order.
const entries = new Map<string, OpenEditorEntry>();

let openEditorFlag = false;
let serverFlag = false;

function syncFlag(command: "set_open_editor_edits_pending" | "set_server_edits_pending", pending: boolean) {
  const report = () => console.error("open-editor flag sync failed");
  try {
    Promise.resolve(invoke(command, { pending })).catch(report);
  } catch {
    report();
  }
}

function syncFlagsWithRust() {
  const anyOpen = entries.size > 0;
  let anyServer = false;
  for (const entry of entries.values()) {
    if (entry.kind === "server") anyServer = true;
  }
  if (anyOpen !== openEditorFlag) {
    openEditorFlag = anyOpen;
    syncFlag("set_open_editor_edits_pending", anyOpen);
  }
  if (anyServer !== serverFlag) {
    serverFlag = anyServer;
    syncFlag("set_server_edits_pending", anyServer);
  }
}

/** Lists (entry) or removes (null) an open editor with unsaved edits. */
export function publishOpenEditor(id: string, entry: OpenEditorEntry | null): void {
  if (entry) entries.set(id, entry);
  else entries.delete(id);
  syncFlagsWithRust();
}

export function hasDirtyOpenEditors(): boolean {
  return entries.size > 0;
}

/**
 * Saves every listed editor, local ones first and then server ones (insertion order within a
 * kind), each once. Stops at the first save that resolves false or throws and resolves false; it
 * never reconnects anything. Resolves true when nothing is listed.
 */
export function saveDirtyOpenEditors(): Promise<boolean> {
  return saveInOrder();
}

async function saveInOrder(): Promise<boolean> {
  const listed = [...entries.values()];
  const ordered = [
    ...listed.filter((entry) => entry.kind === "local"),
    ...listed.filter((entry) => entry.kind === "server"),
  ];
  for (const entry of ordered) {
    try {
      if (!(await entry.save())) return false;
    } catch {
      return false;
    }
  }
  return true;
}

export interface UseOpenEditorDraftArgs {
  id: string;
  kind: OpenEditorKind;
  /** The editor is open AND holds edits. */
  dirty: boolean;
  save: () => Promise<boolean>;
}

export function useOpenEditorDraft({ id, kind, dirty, save }: UseOpenEditorDraftArgs): void {
  // The newest closure runs even when the editor re-rendered after it was listed.
  const saveRef = useRef(save);
  useEffect(() => {
    saveRef.current = save;
  });

  useEffect(() => {
    if (!dirty) {
      publishOpenEditor(id, null);
      return;
    }
    publishOpenEditor(id, { kind, save: () => saveRef.current() });
    return () => publishOpenEditor(id, null);
  }, [id, kind, dirty]);
}

/** Test-only: empties the registry and the mirrored flags without telling Rust. */
export function resetOpenEditorsForTest(): void {
  entries.clear();
  openEditorFlag = false;
  serverFlag = false;
}
