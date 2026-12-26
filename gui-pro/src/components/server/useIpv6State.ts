import { useCallback, useEffect, useRef, useState } from "react";
import { ipv6EnableMessageKey, type Ipv6EnableCounts } from "./ipv6EnableMessage";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { useLeftRef } from "../../shared/hooks/useLeftRef";
import { useConfirm } from "../../shared/ui/useConfirm";
import { usePresentError } from "../../shared/utils/presentError";

interface SshParams {
  host: string;
  port: number;
  user: string;
  password: string;
  keyPath?: string;
  [key: string]: unknown;
}

type PushSuccess = (
  msg: string,
  type?: "success" | "error",
  options?: { detail?: string },
) => void;

/**
 * What the Service tab shows for IPv6 access (D-23a, UI-SPEC S7).
 * `hidden` covers "detection pending", "detection failed" and "no usable IPv6": the card is not
 * rendered at all, so a server that cannot do IPv6 never hears about it.
 */
export type Ipv6CardState = "hidden" | "offer" | "applying" | "on";

export interface Ipv6State {
  state: Ipv6CardState;
  /** Asks first, then switches the server over. Runs one switch at a time. */
  requestEnable: () => Promise<void>;
}

interface DetectAnswer {
  state: "unavailable" | "offer" | "on";
}

/** Counts only: the server's IPv6 address never reaches the frontend (D-29). */
type EnableAnswer = Ipv6EnableCounts;

export function useIpv6State(sshParams: SshParams, pushSuccess: PushSuccess): Ipv6State {
  const { t } = useTranslation();
  const confirm = useConfirm();
  const presentErr = usePresentError();
  // One switch at a time: set when the question opens, cleared when the dialog is gone. A second
  // press in between (question open or switch running) starts nothing (CONN-11).
  const busyRef = useRef(false);
  const [state, setState] = useState<Ipv6CardState>("hidden");
  const { host, port, user, password, keyPath } = sshParams;

  const leftRef = useLeftRef();
  // Reads the server and answers the card state; it never touches React state itself, so the
  // effect below and the re-detection after a failed switch share one path.
  const detect = useCallback(async (): Promise<Ipv6CardState> => {
    if (leftRef.current) return "hidden";
    try {
      const answer = await invoke<DetectAnswer>("server_detect_ipv6", {
        host,
        port,
        user,
        password,
        keyPath,
      });
      // Silence is the default: only a usable answer shows the card, and nothing is ever pushed.
      return answer.state === "offer" || answer.state === "on" ? answer.state : "hidden";
    } catch {
      return "hidden";
    }
  }, [host, port, user, password, keyPath, leftRef]);

  useEffect(() => {
    let cancelled = false;
    void detect().then((next) => {
      if (!cancelled) setState(next);
    });
    return () => {
      cancelled = true;
    };
  }, [detect]);

  // The switch restarts the server, and with it the user's own tunnel, so it asks first (S7). The
  // dialog stays open while `runEnable` is pending: its Cancel, Escape and backdrop are locked.
  const runEnable = useCallback(async () => {
    setState("applying");
    try {
      const result = await invoke<EnableAnswer>("server_enable_ipv6", {
        host,
        port,
        user,
        password,
        keyPath,
      });
      setState("on");
      // Honest outcomes (owner check G1, 2026-11-14: «no profiles» was shown for profiles that
      // name the server by its domain): a failed profile, profiles updated, profiles that reach
      // the server by name and resolve IPv6 themselves, profiles that already had it, or none.
      pushSuccess(t(ipv6EnableMessageKey(result)));
    } catch (e) {
      // The backend already rolled the server back. Typed values are scrubbed by exact match
      // before the log line (D-29); only the sentence is shown, there is nothing to copy.
      const presented = presentErr(e, "server.service.ipv6.snack.enable_error", {
        secrets: [password, host, user],
      });
      pushSuccess(presented.text, "error");
      // The card shows what the server really is now.
      void detect().then(setState);
    }
  }, [host, port, user, password, keyPath, pushSuccess, t, presentErr, detect]);

  const requestEnable = useCallback(async () => {
    if (busyRef.current) return;
    busyRef.current = true;
    try {
      await confirm({
        title: t("server.service.ipv6.confirm_title"),
        message: t("server.service.ipv6.confirm_message"),
        variant: "warning",
        confirmText: t("server.service.ipv6.enable"),
        action: runEnable,
      });
    } finally {
      busyRef.current = false;
    }
  }, [confirm, t, runEnable]);

  return { state, requestEnable };
}
