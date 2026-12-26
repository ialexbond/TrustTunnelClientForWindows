import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { useLeftRef } from "../../shared/hooks/useLeftRef";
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

export function useBbrState(sshParams: SshParams, pushSuccess: PushSuccess) {
  const { t } = useTranslation();
  const presentErr = usePresentError();
  const [enabled, setEnabled] = useState(false);
  /** The server did not answer: `enabled` says nothing. */
  const [unread, setUnread] = useState(false);
  const [loading, setLoading] = useState(true);
  const [toggling, setToggling] = useState(false);

  const { host, port, user, password, keyPath } = sshParams;

  const leftRef = useLeftRef();
  const detect = useCallback(async () => {
    if (leftRef.current) return;
    setLoading(true);
    try {
      const result = await invoke<boolean>("detect_bbr_status", { host, port, user, password, keyPath });
      setEnabled(result);
      setUnread(false);
    } catch {
      setEnabled(false);
      setUnread(true);
    } finally {
      setLoading(false);
    }
  }, [host, port, user, password, keyPath, leftRef]);

  useEffect(() => { void detect(); }, [detect]);

  const toggle = async () => {
    setToggling(true);
    const wasEnabled = enabled;
    try {
      if (wasEnabled) {
        await invoke<boolean>("disable_bbr", { host, port, user, password, keyPath });
        setEnabled(false);
        pushSuccess(t("server.service.bbr.snack.disabled"));
      } else {
        await invoke<boolean>("enable_bbr", { host, port, user, password, keyPath });
        setEnabled(true);
        pushSuccess(t("server.service.bbr.snack.enabled"));
      }
    } catch (e) {
      // Every typed value is scrubbed by exact match before the log line and the copied detail (D-29).
      const presented = presentErr(
        e,
        wasEnabled ? "server.service.bbr.snack.disable_error" : "server.service.bbr.snack.enable_error",
        { secrets: [password, host, user] },
      );
      if (presented.detail) pushSuccess(presented.text, "error", { detail: presented.detail });
      else pushSuccess(presented.text, "error");
      // Re-detect actual server state on error
      void detect();
    } finally {
      setToggling(false);
    }
  };

  return { enabled, unread, loading: loading || toggling, detect, toggle };
}
