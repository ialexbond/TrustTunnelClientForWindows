import type { ProxyKinds, ProxyStep } from "./proxyKinds";

type Say = (key: string) => string;

/**
 * The text under the key of a code, or null when there is none. Whitelist-first: free server prose
 * must never reach the i18n lookup, where ":" and "." are namespace and key separators and would
 * resolve to a fragment of the sentence. The keys are written out whole for `i18n:check`.
 */
function codeText(say: Say, code: string, keyOf: (code: string) => string): string | null {
  if (!/^[A-Z][A-Z0-9_]*$/.test(code)) return null;
  const key = keyOf(code);
  const text = say(key);
  return text === key ? null : text;
}

/** `WEB_VPN_STOPPED` and the like: the window has one text for the reason and for the refusal. */
function blockText(say: Say, code: string): string | null {
  if (!code.startsWith("WEB_")) return null;
  return codeText(say, code, (c) => `server.service.mtproto.web.block.${c.slice(4).toLowerCase()}`);
}

/**
 * 18-UAT: the sentence of a backend error code of the proxy, which may carry a `|`-delimited
 * payload ("MTPROTO_PORT_BUSY|8443|nginx"). null when the code has none.
 */
export function lookupMtProtoError(say: Say, error: string): string | null {
  const code = error.split("|")[0];
  return codeText(say, code, (c) => `server.service.mtproto.errors.${c}`) ?? blockText(say, code);
}

/** What is known about a change of the kinds that did not finish. */
export interface ChangeFacts {
  kinds: ProxyKinds;
  /** There was no proxy of the app before. */
  isNew: boolean;
  /** One of the ways worked before. A WEB that was lost did not. */
  worked: boolean;
  /** The steps the server reported as finished: what they did stays. */
  done: readonly ProxyStep[];
}

/** After these nobody can say what the proxy is doing now; the next reading of the server does. */
function outcomeUnknown(code: string): boolean {
  return code === "WEB_ROLLBACK_FAILED" || code === "WEB_CONNECTION_LOST" || code.startsWith("SSH_");
}

/**
 * Why the change stopped. The sentences of the windows for one step alone may say that the server
 * was not changed; here an earlier step may have changed it, so those codes have their own.
 */
function reasonText(say: Say, raw: string, otherText: (raw: string) => string | null): string | null {
  const bar = raw.indexOf("|");
  const area = bar < 0 ? "" : raw.slice(0, bar);
  const inner = raw.slice(bar + 1);
  const innerCode = inner.split("|")[0];
  if (area === "WEB_PROGRAM") {
    const why =
      codeText(say, innerCode, (c) => `server.service.mtproto.change.program_errors.${c}`) ??
      codeText(say, innerCode, (c) => `app.update.modal.errors.${c}`) ??
      otherText(inner);
    const failed = say("server.service.mtproto.change.program_failed");
    return why ? `${failed} ${why}` : failed;
  }
  if (area === "WEB_SITE") {
    return (
      codeText(say, innerCode, (c) => `server.service.mtproto.change.site_errors.${c}`) ??
      codeText(say, innerCode, (c) => `server.service.camouflage.errors.${c}`) ??
      otherText(inner) ??
      say("server.service.mtproto.change.site_failed")
    );
  }
  return (
    codeText(say, raw.split("|")[0], (c) => `server.service.mtproto.change.proxy_errors.${c}`) ??
    lookupMtProtoError(say, raw) ??
    otherText(raw)
  );
}

/** What is said of a proxy that a change left as it was. */
export function asBeforeText(say: Say, worked: boolean): string {
  return say(
    worked ? "server.service.mtproto.change.as_before" : "server.service.mtproto.change.unchanged",
  );
}

/**
 * What the window says about a change that did not finish: what of it is there, why it stopped, and
 * what the server has now. `otherText` knows the errors of the login; null when nothing of the
 * error is known.
 */
export function changeErrorText(
  say: Say,
  raw: string,
  facts: ChangeFacts,
  otherText: (raw: string) => string | null,
): string | null {
  const reason = reasonText(say, raw, otherText);
  if (reason === null) return null;
  const [code, ...parts] = raw.split("|");
  const { kinds, isNew, worked, done } = facts;
  // The settings are refused before the change touches anything of the proxy.
  const untouched = parts.includes("restored") || code === "WEB_NGINX_BROKEN";
  const said = [reason];
  // MTProto was installed and is kept: only WEB is missing.
  if (isNew && kinds.mtproto && done.includes("proxy") && !outcomeUnknown(code)) {
    said.unshift(say("server.service.mtproto.change.mtproto_only"));
  } else if (code !== "WEB_SITE" && untouched) {
    said.push(isNew ? say("server.service.mtproto.change.not_installed") : asBeforeText(say, worked));
  }
  const stayed = stayedText(say, done);
  if (stayed) said.push(stayed);
  return said.join(" ");
}

/** What a stopped change left on the server; null when nothing. */
export function stayedText(say: Say, done: readonly ProxyStep[]): string | null {
  const program = done.includes("program");
  const site = done.includes("site");
  if (program && site) return say("server.service.mtproto.change.stayed.both");
  if (program) return say("server.service.mtproto.change.stayed.program");
  return site ? say("server.service.mtproto.change.stayed.site") : null;
}
