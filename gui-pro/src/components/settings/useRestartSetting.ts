import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useOptionalVpn, RECONNECT_BUSY } from "../../shared/context/VpnContext";
import { revertTo } from "./revertTo";

interface RestartSettingOptions {
  /** The command that answers the stored value. */
  read: string;
  /** The command that stores it; it takes `{ enabled }`. */
  write: string;
  /**
   * The kind under which the drop journal files the reconnect of this switch
   * (`note_planned_restart`). Without one nothing is announced: that reconnect is a disconnect and
   * a connect of the user, and the journal counts neither as a drop.
   */
  plannedKind?: string;
  onSaved?: () => void;
  /** Without an argument: a text of the backend never reaches the screen (T-28-20). */
  onSaveFailed?: () => void;
}

export interface RestartSetting {
  checked: boolean;
  /** The write is under way. */
  busy: boolean;
  /** The question when to apply the change is open. */
  asking: boolean;
  /** Saved, but a busy connection flow dropped the reconnect: the row says when it takes effect. */
  appliesLater: boolean;
  change: (value: boolean) => void;
  reconnect: () => Promise<void>;
  later: () => Promise<void>;
  cancel: () => void;
}

/**
 * A switch that the VPN core reads only at its start, kept by the app in `app_settings.json`.
 *
 * With the VPN connected a change asks first, because it needs one reconnect. In any other status
 * (connecting, reconnecting, recovering, disconnecting, disconnected, error) nothing is asked: the
 * value is saved and the next connect picks it up (E-04).
 */
export function useRestartSetting({
  read,
  write,
  plannedKind,
  onSaved,
  onSaveFailed,
}: RestartSettingOptions): RestartSetting {
  const [checked, setChecked] = useState(false);
  const [busy, setBusy] = useState(false);
  // A late answer of the first read must not put back a switch the user has already pressed.
  const touched = useRef(false);

  useEffect(() => {
    invoke<boolean>(read)
      .then((value) => {
        if (!touched.current) setChecked(value === true);
      })
      .catch(() => {});
  }, [read]);

  /** Persist the choice; `true` when the app accepted it. A refusal puts the switch back. */
  const store = async (value: boolean): Promise<boolean> => {
    const reported = checked;
    touched.current = true;
    setBusy(true);
    setChecked(value);
    try {
      await invoke(write, { enabled: value });
      onSaved?.();
      return true;
    } catch {
      await revertTo(setChecked, reported, () => invoke<boolean>(read));
      onSaveFailed?.();
      return false;
    } finally {
      setBusy(false);
    }
  };

  // The VPN context is optional: the section also renders in tests and stories without it, where
  // there is simply no live connection to restart.
  const vpn = useOptionalVpn();
  // The newest status, for the code that runs after an await: the connection may have dropped while
  // the question was open or the write was going, and a reconnect then would start a connection the
  // user never asked for.
  const vpnRef = useRef(vpn);
  useEffect(() => {
    vpnRef.current = vpn;
  }, [vpn]);

  // The value the user asked for while the restart question is open (`null` = no question).
  const [asked, setAsked] = useState<boolean | null>(null);
  // One question and one reconnect per switch (E-04, T-37.1-25). A ref, not state: a second click
  // can land before React has re-rendered the dialog into the tree.
  const inFlight = useRef(false);
  // R3-01: set when the saved value could not be applied now (a busy connection flow dropped the
  // reconnect), so the row says when it will take effect. Cleared by the next change of the switch.
  const [appliesLater, setAppliesLater] = useState(false);

  const change = (value: boolean) => {
    if (inFlight.current) return;
    setAppliesLater(false);
    if (vpn?.status === "connected") {
      inFlight.current = true;
      setAsked(value);
      return;
    }
    void store(value);
  };

  // «Отмена», the close cross, Escape and a click outside: nothing is saved and the switch stays as
  // it was (owner UAT: a question with no way back made every click a saved change). The switch only
  // moves in `store`, so there is nothing on screen to put back.
  const cancel = () => {
    setAsked(null);
    inFlight.current = false;
  };

  // «При следующем подключении»: the setting is saved and the next connect picks it up.
  const later = async () => {
    const value = asked;
    setAsked(null);
    if (value === null) return;
    try {
      await store(value);
    } finally {
      inFlight.current = false;
    }
  };

  /** The entry of the journal, written by the reconnect itself once it has really started. */
  const announce = (kind: string) => async () => {
    try {
      await invoke("note_planned_restart", { kind });
    } catch {
      // Journal only; the reconnect goes ahead.
    }
    // R2-02: taken back when the session moved on while this step ran and the reconnect stopped.
    return async () => {
      await invoke("withdraw_planned_restart", { kind });
    };
  };

  // «Переподключить сейчас»: save, then reconnect once through the app's own save-and-reconnect
  // path. That path is a user disconnect plus a connect of the same server and it carries the
  // session overrides (Kill Switch and the rest), so no failover starts and no drop is counted
  // (E-01); the journal shows «плановый перезапуск» because of the entry
  // the reconnect's `before` step writes. R2-01: the announcement is made only in that step, once
  // the reconnect has really started. A request the DNS question or a busy flow drops never runs
  // it, so no planned-restart window opens over a session that keeps running (it would hide a real
  // drop and journal a core self-recovery or a user disconnect as planned). A journal failure must
  // not stop the reconnect the user asked for, and a refused setting must not restart anything.
  const reconnect = async () => {
    const value = asked;
    setAsked(null);
    if (value === null) return;
    try {
      const saved = await store(value);
      if (!saved || vpnRef.current?.status !== "connected") return;
      await vpnRef.current?.onReconnect(undefined, plannedKind ? announce(plannedKind) : undefined);
    } catch (e) {
      // The setting is saved. A stopped reconnect is said by App (R2-02) and a failed one by the
      // connection status. A busy flow drops the request unrun (R3-01): App rejects with a code and
      // says nothing, so the row says that the saved value applies on the next connect. The
      // cancelled DNS question resolves instead, and its silence is the user's own choice.
      if (e instanceof Error && e.message === RECONNECT_BUSY) setAppliesLater(true);
    } finally {
      inFlight.current = false;
    }
  };

  return { checked, busy, asking: asked !== null, appliesLater, change, reconnect, later, cancel };
}
