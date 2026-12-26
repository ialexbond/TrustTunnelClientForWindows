import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import type { VpnStatus } from "../types";
import { useSnackBar } from "../ui/SnackBarContext";
import { UnsavedChangesDialog } from "../ui/UnsavedChangesDialog";
import { usePresentError } from "../utils/presentError";
import { hasUnsavedChanges, saveAll } from "../utils/saveCoordinator";
import { isLiveStatus } from "../utils/vpnStatus";
import { hasDirtyOpenEditors, saveDirtyOpenEditors } from "./useOpenEditorDraft";

interface QuitGuardOptions {
  status: VpnStatus;
}

interface QuitGuard {
  dialog: ReactNode;
}

/** Fixed messages only: a command that fails here never echoes an argument, a path or a draft (D-29). */
async function sendQuitCommand(command: "quit_app" | "cancel_quit_request"): Promise<boolean> {
  try {
    await invoke(command);
    return true;
  } catch {
    console.error("quit command failed");
    return false;
  }
}

/**
 * Answers Rust's quit question (Phase 37, D-16, Scope of D-16 and D-17).
 *
 * Rust emits `app-quit-requested` for the tray «Выход» only, and only when it believes something
 * needs an answer; the window is the one that knows the edits and can save them. It asks when an
 * open editor (connection, user, Fail2ban) holds edits with the VPN on or off, or when the VPN is on
 * and Routing holds edits. With the VPN off Routing's own edits ask nothing: they save themselves
 * and Rust writes its stash of them on the way out.
 *
 * «Сохранить и выйти» saves Routing and then every open editor through its own save (server editors
 * send through their normal SSH apply), and quits only when all of that succeeded. No other path
 * runs an editor's save, so a server edit is never sent unless the user confirmed it here.
 */
export function useQuitGuard({ status }: QuitGuardOptions): QuitGuard {
  const { t } = useTranslation();
  const pushSnack = useSnackBar();
  const presentErr = usePresentError();

  const [open, setOpen] = useState(false);
  const [saving, setSaving] = useState(false);
  // Several clicks inside one tick all see the same rendered state, so the guard is a ref.
  const busyRef = useRef(false);
  const openRef = useRef(false);

  // The listener is registered once and must judge against the newest status.
  const statusRef = useRef(status);
  statusRef.current = status;

  const openDialog = useCallback((value: boolean) => {
    openRef.current = value;
    setOpen(value);
  }, []);

  const onQuitRequested = useCallback(() => {
    // A second request while the question is open must not stack another one.
    if (openRef.current) return;
    const needsAnswer = hasDirtyOpenEditors() || (isLiveStatus(statusRef.current) && hasUnsavedChanges());
    if (!needsAnswer) {
      void sendQuitCommand("quit_app");
      return;
    }
    openDialog(true);
  }, [openDialog]);

  // Read through a ref so the single registration below never calls a stale closure.
  const onQuitRequestedRef = useRef(onQuitRequested);
  onQuitRequestedRef.current = onQuitRequested;

  useEffect(() => {
    const unlistenPromise = listen("app-quit-requested", () => onQuitRequestedRef.current());
    return () => {
      void Promise.resolve(unlistenPromise).then((unlisten) => unlisten());
    };
  }, []);

  const handleSave = async () => {
    if (busyRef.current) return;
    busyRef.current = true;
    setSaving(true);
    try {
      const outcome = await saveAll();
      if (outcome.kind !== "ok") {
        // The dialog and every edit stay, so the user can fix the cause, quit without saving or cancel.
        if (outcome.kind === "save_failed") {
          const presented = presentErr(outcome.error, "errors.action.save_settings");
          pushSnack(presented.text, "error", presented.detail ? { detail: presented.detail } : undefined);
        }
        return;
      }
      // The editor presents its own failure or invalid field, but that sits behind this modal
      // question. So the question is closed and Rust's request cancelled, which lets the user see
      // the editor; the edits stay and the next tray quit asks again (WR-05).
      if (!(await saveDirtyOpenEditors())) {
        openDialog(false);
        void sendQuitCommand("cancel_quit_request");
        pushSnack(t("unsaved.quit.editor_refused"), "error");
        return;
      }
      await sendQuitCommand("quit_app");
    } finally {
      busyRef.current = false;
      setSaving(false);
    }
  };

  const handleDiscard = async () => {
    if (busyRef.current) return;
    busyRef.current = true;
    try {
      // Rust drops the stashes it should drop for the current VPN state; nothing is saved here.
      await sendQuitCommand("quit_app");
    } finally {
      busyRef.current = false;
    }
  };

  const handleCancel = () => {
    if (busyRef.current) return;
    openDialog(false);
    void sendQuitCommand("cancel_quit_request");
  };

  const dialog = (
    <UnsavedChangesDialog
      isOpen={open}
      variant="quit"
      saving={saving}
      onSave={() => void handleSave()}
      onDiscard={() => void handleDiscard()}
      onCancel={handleCancel}
    />
  );

  return { dialog };
}
