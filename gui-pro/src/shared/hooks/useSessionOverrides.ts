import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { VpnStatus } from "../types";
import { isLiveStatus } from "../../components/settings/useSettingsState";

/** Why the live session runs HTTP/2; "none" when it does not (D-04, CORE-H3-01). */
export type Http2Reason = "none" | "fallback" | "core-recovery";

/** The protocol the live session really runs; null when unknown. */
export type ProtocolInUse = "http2" | "http3" | "auto";

export interface SessionOverrides {
  /** The live session keeps Kill Switch on although the profile has it off. */
  killswitchForced: boolean;
  /** The live session's local-network value when it differs from the profile, else null. */
  lanSession: boolean | null;
  /** The live session runs over HTTP/2 although the profile says HTTP/3 (the D-07 step). */
  http2Session: boolean;
  /** Why the session runs HTTP/2: the D-07 step or a core recovery. */
  http2Reason: Http2Reason;
  /** The protocol the session really runs, the value the drop journal and the report also read. */
  protocolInUse: ProtocolInUse | null;
}

const EMPTY: SessionOverrides = {
  killswitchForced: false,
  lanSession: null,
  http2Session: false,
  http2Reason: "none",
  protocolInUse: null,
};

const HTTP2_REASONS: readonly Http2Reason[] = ["none", "fallback", "core-recovery"];
const PROTOCOLS: readonly ProtocolInUse[] = ["http2", "http3", "auto"];

// Tolerant on purpose: the window may meet an older Rust answer during development, and a malformed
// reason or protocol must never hide the card, so an absent or unknown value reads as "none"/null.
function parseHttp2Reason(value: unknown): Http2Reason {
  return HTTP2_REASONS.find((reason) => reason === value) ?? "none";
}

function parseProtocolInUse(value: unknown): ProtocolInUse | null {
  return PROTOCOLS.find((protocol) => protocol === value) ?? null;
}

function parse(answer: unknown): SessionOverrides {
  if (typeof answer !== "object" || answer === null) return EMPTY;
  const { killswitchForced, lanSession, http2Session, http2Reason, protocolInUse } =
    answer as Record<string, unknown>;
  if (typeof killswitchForced !== "boolean") return EMPTY;
  if (lanSession !== null && typeof lanSession !== "boolean") return EMPTY;
  // An answer that omits the pin reads as "not pinned".
  if (http2Session !== undefined && typeof http2Session !== "boolean") return EMPTY;
  return {
    killswitchForced,
    lanSession,
    http2Session: http2Session === true,
    http2Reason: parseHttp2Reason(http2Reason),
    protocolInUse: parseProtocolInUse(protocolInUse),
  };
}

/**
 * What the live session runs for the server `configId` that its profile does not say (G-36-3):
 * Kill Switch kept on over a profile that has it off, a local-network value that differs, or HTTP/2
 * kept after the HTTP/3 fallback (G-36-7). The
 * profile stays unchanged (D-10); this only lets the settings tell the truth about the connection.
 *
 * The note is extra information: a failed or malformed answer gives the empty value, silently.
 */
export function useSessionOverrides(
  configId: string,
  enabled: boolean,
  status: VpnStatus,
): SessionOverrides {
  const [state, setState] = useState<{ key: string; value: SessionOverrides }>({
    key: "",
    value: EMPTY,
  });
  const live = enabled && isLiveStatus(status);

  useEffect(() => {
    if (!live) return;
    let cancelled = false;
    // Only the newest read may land: a slow earlier answer must not overwrite a later one.
    let seq = 0;
    // The status is part of the key: a failover landing changes the session without changing the id.
    const key = `${configId}|${status}`;
    const read = () => {
      const mine = ++seq;
      invoke("get_session_overrides", { id: configId })
        .then((answer: unknown) => {
          if (!cancelled && mine === seq) setState({ key, value: parse(answer) });
        })
        .catch(() => {
          if (!cancelled && mine === seq) setState({ key, value: EMPTY });
        });
    };
    read();
    // A core that recovers by itself can switch to HTTP/2 while the status stays «Подключено»;
    // the backend then sends this event and the view is read again.
    const unlistenPromise = listen("session-overrides-changed", read);
    return () => {
      cancelled = true;
      void unlistenPromise.then((unlisten) => unlisten()).catch(() => {});
    };
  }, [configId, live, status]);

  // A value belongs to the config and status it was read for; anything else shows nothing.
  return live && state.key === `${configId}|${status}` ? state.value : EMPTY;
}
