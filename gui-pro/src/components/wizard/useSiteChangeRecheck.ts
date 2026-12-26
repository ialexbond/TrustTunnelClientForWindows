import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

export type SiteChangeRecheckPhase = "waiting" | "done" | "needs_restore" | "stopped";

/** Seconds between two reads of the server. */
const READ_INTERVAL_SECONDS = 15;
/** 20 reads x 15 s = the 5-minute maximum wait the owner set. */
const MAX_READS = 20;

interface Args {
  enabled: boolean;
  host: string;
  port: number;
  user: string;
  /** The chosen auth method only (`buildAuthArgs()`); read through a ref so a new object per render does not restart the loop. */
  authArgs: Record<string, unknown>;
}

/**
 * Re-checks a site change the server had not finished when the install was refused (G-39-18).
 *
 * Read-only (`camouflage_get_status`). Nothing here is logged: the arguments carry the SSH secret
 * and the answers carry the server's domain.
 */
export function useSiteChangeRecheck({ enabled, host, port, user, authArgs }: Args) {
  const [phase, setPhase] = useState<SiteChangeRecheckPhase>("waiting");
  const [elapsedSeconds, setElapsedSeconds] = useState(0);
  const [windowId, setWindowId] = useState(0);

  const argsRef = useRef({ host, port, user, authArgs });
  useEffect(() => {
    argsRef.current = { host, port, user, authArgs };
  });
  const reads = useRef(0);
  const elapsed = useRef(0);
  // Bumped by checkNow and on unmount: an answer that belongs to an older window is dropped.
  const generation = useRef(0);

  const read = useCallback(async (gen: number) => {
    reads.current += 1;
    let status: string | null;
    try {
      const a = argsRef.current;
      const s = await invoke<{ status?: string } | null | undefined>("camouflage_get_status", {
        host: a.host,
        port: a.port,
        user: a.user,
        ...a.authArgs,
      });
      status = s?.status ?? "off";
    } catch {
      // The state of the server is unknown: count the attempt and keep waiting.
      status = null;
    }
    if (generation.current !== gen) return;
    if (status === "needs_restore") setPhase("needs_restore");
    else if (status !== null && status !== "pending") setPhase("done");
    else if (reads.current >= MAX_READS) setPhase("stopped");
  }, []);

  const waiting = enabled && phase === "waiting";
  useEffect(() => {
    if (!waiting) return;
    const gen = generation.current;
    const id = setInterval(() => {
      elapsed.current += 1;
      setElapsedSeconds(elapsed.current);
      if (elapsed.current % READ_INTERVAL_SECONDS === 0) void read(gen);
    }, 1000);
    return () => clearInterval(id);
  }, [waiting, windowId, read]);

  useEffect(
    () => () => {
      generation.current += 1;
    },
    [],
  );

  /** Reads at once and opens a fresh 5-minute window. */
  const checkNow = useCallback(() => {
    generation.current += 1;
    reads.current = 0;
    elapsed.current = 0;
    setElapsedSeconds(0);
    setPhase("waiting");
    setWindowId((n) => n + 1);
    void read(generation.current);
  }, [read]);

  return { phase, elapsedSeconds, checkNow };
}
