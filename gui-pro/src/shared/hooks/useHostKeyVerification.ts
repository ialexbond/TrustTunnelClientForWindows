import { useState, useEffect, useCallback } from "react";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";

interface HostKeyPayload {
  host: string;
  fingerprint: string;
}

export function useHostKeyVerification() {
  const [pending, setPending] = useState<HostKeyPayload | null>(null);

  useEffect(() => {
    const asked = listen<HostKeyPayload>("ssh-host-key-verify", (event) => {
      setPending(event.payload);
    });
    // The backend stopped waiting for this answer and refused the connection. The dialog goes
    // with its question: a click in it would decide nothing. A newer question stays.
    const expired = listen<HostKeyPayload>("ssh-host-key-verify-expired", (event) => {
      const { host, fingerprint } = event.payload;
      setPending((current) =>
        current?.host === host && current.fingerprint === fingerprint ? null : current,
      );
    });
    return () => {
      asked.then((f) => f());
      expired.then((f) => f());
    };
  }, []);

  // H1: the answer carries the host and fingerprint of the dialog the user saw, so the backend
  // applies it only to that question and ignores it if another one has replaced it meanwhile.
  const respond = useCallback(
    async (accepted: boolean) => {
      if (!pending) return;
      await invoke("confirm_host_key", {
        accepted,
        host: pending.host,
        fingerprint: pending.fingerprint,
      });
      // A newer question may have arrived while the answer was in flight: keep that one.
      setPending((current) => (current === pending ? null : current));
    },
    [pending],
  );

  return { pending, respond };
}
