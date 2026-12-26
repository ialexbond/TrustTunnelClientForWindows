import { useCallback, useEffect, useId, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { HelpHint, RowToggle, SettingsRow } from "../../shared/ui";
import { HOTSPOT_SHARING_EVENT } from "../../shared/ipc/events";

/** Whether this computer can share the VPN at all: a word with a text puts the switch out of reach.
 *  A Rust test reads this file for every word of `hotspot::Support` and `hotspot::Trouble`. */
const SUPPORT_KEYS: Partial<Record<string, string | null>> = {
  unknown: null,
  supported: null,
  no_adapter: "hotspot.support.no_adapter",
  policy: "hotspot.support.policy",
  unsupported: "hotspot.support.unsupported",
};

/** What keeps the hotspot from the VPN right now. */
const TROUBLE_KEYS: Partial<Record<string, string>> = {
  foreign: "hotspot.trouble.foreign",
  overlap: "hotspot.trouble.overlap",
  failed: "hotspot.trouble.failed",
  stuck: "hotspot.trouble.stuck",
  off: "hotspot.trouble.off",
};

/** Under the settings the state is asked again this often: a worker that hangs sends no event. */
const POLL_MS = 5000;

interface SharingWords {
  support: string;
  trouble: string | null;
}

/** The answer crosses from Rust untyped. Anything else than the two words changes nothing. */
function parseWords(answer: unknown): SharingWords | null {
  if (typeof answer !== "object" || answer === null) return null;
  const { support, trouble } = answer as Record<string, unknown>;
  if (typeof support !== "string") return null;
  return { support, trouble: typeof trouble === "string" ? trouble : null };
}

/** The two words of the backend, from its event and from its answer to a question. */
function useSharingWords(active: boolean): SharingWords {
  const [words, setWords] = useState<SharingWords>({ support: "unknown", trouble: null });
  const events = useRef(0);

  const ask = useCallback(() => {
    const asked = events.current;
    void invoke<unknown>("hotspot_share_state")
      .then((answer) => {
        const next = parseWords(answer);
        // An answer asked before the last event is older than it.
        if (next && asked === events.current) setWords(next);
      })
      .catch(() => {});
  }, []);

  // Listens before the first question, so that no change falls between them.
  useEffect(() => {
    let gone = false;
    let detach: (() => void) | undefined;
    void listen<unknown>(HOTSPOT_SHARING_EVENT, (event) => {
      const next = parseWords(event.payload);
      if (gone || !next) return;
      events.current += 1;
      setWords(next);
    })
      .then((stop) => {
        if (gone) stop?.();
        else detach = stop;
      })
      .catch(() => {})
      .finally(() => {
        if (!gone) ask();
      });
    return () => {
      gone = true;
      detach?.();
    };
  }, [ask]);

  useEffect(() => {
    if (!active) return;
    ask();
    const id = window.setInterval(() => {
      if (document.visibilityState === "visible") ask();
    }, POLL_MS);
    return () => window.clearInterval(id);
  }, [active, ask]);

  return words;
}

export interface HotspotSharingRowProps {
  /** Whether the settings are on screen: the tab is always mounted and only hidden by style. */
  active?: boolean;
  onSaved?: () => void;
  /** Without an argument: a text of the backend never reaches the screen (D-29). */
  onSaveFailed?: () => void;
}

/**
 * The one setting of the VPN sharing (41 D-36). The hotspot itself is turned on in Windows; with the
 * switch on, the app moves it to the VPN by itself. The line under the label says why that is not
 * possible here or did not work this time.
 */
export function HotspotSharingRow({ active = true, onSaved, onSaveFailed }: HotspotSharingRowProps) {
  const { t } = useTranslation();
  const lineId = useId();
  const { support, trouble } = useSharingWords(active);
  // A Rust setting: the worker follows it without the window. Unknown until the backend answers: a
  // press before that would store the opposite of what the user saw.
  const [wanted, setWanted] = useState<boolean | null>(null);
  const [writing, setWriting] = useState(false);
  // An answer asked before a write is older than the press, one asked during it may be.
  const writes = useRef(0);
  const inFlight = useRef(false);

  // Asked before the settings are on screen too: a switch that is off must not slide there in sight.
  useEffect(() => {
    if (inFlight.current) return;
    const asked = writes.current;
    void invoke<unknown>("hotspot_sharing")
      .then((answer) => {
        if (asked === writes.current) setWanted((now) => (typeof answer === "boolean" ? answer : (now ?? true)));
      })
      // Unreadable: the switch stays usable, with the state a fresh install has.
      .catch(() => setWanted((now) => now ?? true));
  }, [active]);

  const change = (checked: boolean) => {
    writes.current += 1;
    inFlight.current = true;
    setWriting(true);
    setWanted(checked);
    void invoke("set_hotspot_sharing", { enabled: checked })
      .then(() => onSaved?.())
      .catch(() => {
        setWanted(!checked);
        onSaveFailed?.();
      })
      .finally(() => {
        inFlight.current = false;
        setWriting(false);
      });
  };

  const label = t("hotspot.sharing.label");
  const refusal = SUPPORT_KEYS[support];
  const problem = trouble === null ? undefined : TROUBLE_KEYS[trouble];

  return (
    <SettingsRow
      separated
      label={label}
      description={t(refusal ?? problem ?? "hotspot.sharing.desc")}
      descriptionId={lineId}
      descriptionTone={!refusal && problem ? "warning" : "muted"}
      labelExtra={
        <HelpHint
          text={t("hotspot.sharing.help")}
          label={t("settings.help_more_about", { label })}
        />
      }
      control={
        <RowToggle
          checked={wanted === true && !refusal}
          onChange={change}
          busy={writing}
          disabled={wanted === null || Boolean(refusal)}
          aria-label={label}
          aria-describedby={lineId}
        />
      }
    />
  );
}
