import { useCallback, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

/** The two codes the backend answers with; anything else (including null) means no warning. */
export type DnsWarningVariant = "router-filter-bypassed" | "no-dns";

export interface DnsWarningDialogProps {
  open: boolean;
  variant: DnsWarningVariant;
  /** Display text only: it is shown in the dialog and goes nowhere else (no activity log). */
  serverName: string;
  onConnectAnyway: (dontAskAgain: boolean) => void;
  onAddDns: () => void;
  onClose: () => void;
}

interface PendingConnect {
  configId: string;
  proceed: () => void;
}

interface Shown {
  open: boolean;
  variant: DnsWarningVariant;
  serverName: string;
}

/**
 * The warning that stands between a window connect and a server whose profile has Kill Switch on and
 * no DNS (D-17). `gateConnect` asks the backend first: no warning, or a failed read, runs `proceed`
 * at once, because a broken read must never be what stops a connect. A warning opens the dialog and
 * holds `proceed` until the user chooses.
 *
 * Only window connects go through here. The tray, the launch connect and a failover landing connect
 * without asking and say it on the plate (plan 36-14), so they never call this.
 */
export function useDnsWarningGate({ onAddDns }: { onAddDns: (configId: string) => void }) {
  const [shown, setShown] = useState<Shown>({ open: false, variant: "router-filter-bypassed", serverName: "" });
  const pendingRef = useRef<PendingConnect | null>(null);
  // A read in flight or a dialog on screen: a second request is dropped instead of queueing a second
  // question, and the connects behind it keep their own in-flight guards.
  const busyRef = useRef(false);
  const gateConnect = useCallback(
    async (configId: string, serverName: string, proceed: () => void): Promise<void> => {
      if (busyRef.current) return;
      busyRef.current = true;
      let variant: DnsWarningVariant | null = null;
      try {
        const answer = await invoke<unknown>("get_dns_warning", { id: configId });
        if (answer === "router-filter-bypassed" || answer === "no-dns") variant = answer;
      } catch {
        // A failed read means no warning: the connect the user asked for goes ahead.
      }
      if (variant === null) {
        busyRef.current = false;
        proceed();
        return;
      }
      pendingRef.current = { configId, proceed };
      setShown({ open: true, variant, serverName });
    },
    [],
  );

  const close = useCallback(() => {
    pendingRef.current = null;
    busyRef.current = false;
    // The variant and the name stay, so the dialog does not change text while it fades out.
    setShown((s) => ({ ...s, open: false }));
  }, []);

  const onConnectAnyway = useCallback(
    async (dontAskAgain: boolean): Promise<void> => {
      const pending = pendingRef.current;
      if (!pending) return;
      pendingRef.current = null;
      setShown((s) => ({ ...s, open: false }));
      if (dontAskAgain) {
        try {
          await invoke("dismiss_dns_warning", { id: pending.configId });
        } catch {
          // Not remembering the choice must not stop the connect the user just confirmed.
        }
      }
      busyRef.current = false;
      pending.proceed();
    },
    [],
  );

  const onAddDnsPressed = useCallback(() => {
    const pending = pendingRef.current;
    if (!pending) return;
    close();
    onAddDns(pending.configId);
  }, [close, onAddDns]);

  return {
    gateConnect,
    dialogProps: {
      ...shown,
      onConnectAnyway,
      onAddDns: onAddDnsPressed,
      onClose: close,
    } satisfies DnsWarningDialogProps,
  };
}
