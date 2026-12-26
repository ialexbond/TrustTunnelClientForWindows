import { useEffect, useSyncExternalStore } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  ADGUARD_DNS_EVENT,
  DNS_NOTICE_EVENT,
  type AdguardDnsEvent,
  type DnsNoticeEvent,
} from "../ipc/events";
import type { VpnStatus } from "../types";

// What the backend said about names in this session. It says each thing once, and the panels that
// show it come and go with the tabs, so one module-level store owns the listeners (the shape of
// useVpnHeld). The «Подключение» panel stays mounted, so the store lives as long as the window.

export interface DnsFlags {
  /** No name lookup is answered (38-25, G-38-12). */
  silent: boolean;
  /** AdGuard runs while names are silent: the likely cause (CONN-DNS-03). */
  adguardRuns: boolean;
  /** The server took the connection, but nothing has come back through the VPN yet. */
  noAnswer: boolean;
  /** AdGuard's DNS protection answers the names instead of the VPN (CONN-DNS-03). */
  adguardAnswers: boolean;
}

/** Closing the AdGuard hint hides it for good: it is advice, and the user has read it. */
const HINT_HIDDEN_KEY = "tt_adguard_hint_hidden";
// A store that cannot be written still keeps the hint closed until the next start.
let hintHidden = false;

function isHintHidden(): boolean {
  if (hintHidden) return true;
  try {
    return localStorage.getItem(HINT_HIDDEN_KEY) === "1";
  } catch {
    return false;
  }
}

const NO_NOTICE = { silent: false, adguardRuns: false, noAnswer: false };
const NONE: DnsFlags = { ...NO_NOTICE, adguardAnswers: false };

let flags: DnsFlags = NONE;
const subscribers = new Set<() => void>();
let unlisten: Array<Promise<() => void>> = [];
// Bumped on stop/reset so a callback from an earlier start cannot write into a later one.
let generation = 0;

function set(next: DnsFlags) {
  if (next === flags) return;
  flags = next;
  for (const notify of [...subscribers]) notify();
}

function start() {
  const mine = ++generation;
  unlisten = [
    listen<DnsNoticeEvent>(DNS_NOTICE_EVENT, (event) => {
      if (mine !== generation) return;
      const active = event.payload?.active === true;
      const noAnswer = active && event.payload?.no_answer === true;
      const silent = active && !noAnswer;
      const adguardRuns = silent && event.payload?.adguard === true;
      set({ ...flags, silent, adguardRuns, noAnswer });
    }),
    listen<AdguardDnsEvent>(ADGUARD_DNS_EVENT, (event) => {
      if (mine !== generation) return;
      set({ ...flags, adguardAnswers: event.payload?.active === true && !isHintHidden() });
    }),
  ];
  // A failed registration leaves the flags off.
  for (const pending of unlisten) pending.catch(() => {});
}

function stop() {
  generation++;
  flags = NONE;
  for (const pending of unlisten) void pending.then((off) => off()).catch(() => {});
  unlisten = [];
}

function subscribe(onChange: () => void): () => void {
  subscribers.add(onChange);
  if (subscribers.size === 1) start();
  return () => {
    subscribers.delete(onChange);
    if (subscribers.size === 0) stop();
  };
}

const getSnapshot = () => flags;

/**
 * The flags of the connected session. Any other status reads as none and forgets them: the next
 * session starts clean.
 */
export function useDnsFlags(status: VpnStatus): DnsFlags {
  const current = useSyncExternalStore(subscribe, getSnapshot);
  const connected = status === "connected";
  useEffect(() => {
    if (!connected) set(NONE);
  }, [connected]);
  return connected ? current : NONE;
}

/** Closes the notice on every panel. It shows again only if it is raised again. */
export function hideDnsNotice() {
  set({ ...flags, ...NO_NOTICE });
}

/** Closes the AdGuard hint on every panel, now and in later sessions. */
export function hideAdguardHint() {
  hintHidden = true;
  try {
    localStorage.setItem(HINT_HIDDEN_KEY, "1");
  } catch {
    // see `hintHidden`
  }
  set({ ...flags, adguardAnswers: false });
}

/** Test-only: forget the store between tests without calling unlisten. */
export function __resetDnsFlagsStoreForTests() {
  generation++;
  flags = NONE;
  hintHidden = false;
  subscribers.clear();
  unlisten = [];
}
