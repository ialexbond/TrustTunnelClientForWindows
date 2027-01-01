import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { formatError, UNKNOWN_ERROR_FALLBACK } from "./formatError";
import { lookupSshError } from "./translateSshError";
import { lookupPathError } from "./translatePathError";
import { redactCredentialShapes, redactSecretValues } from "./sanitizeLogMessage";
import { useActivityLog } from "../hooks/useActivityLog";

/**
 * The single error-presentation boundary (FIX-03, D-09).
 *
 * A caught error never reaches the screen as raw text. The caller names the failed
 * action (an i18n key such as `errors.action.duplicate_config`); the user sees that
 * sentence. Whatever the backend said travels separately as `detail`, redacted, and is
 * only ever shown through the «Скопировать подробности» button.
 */
export interface PresentedError {
  /** Localized sentence safe to display. */
  text: string;
  /** Redacted raw error text for the clipboard; absent when there is nothing to copy. */
  detail?: string;
}

/**
 * Per-call options of the boundary.
 */
export interface PresentOptions {
  /**
   * Every value the calling screen holds and the user typed (password, host, SSH or VPN
   * user name). Each one of 3 or more characters is removed from the copied detail by
   * exact value BEFORE any shape redaction, so a typed password that happens to look like
   * a drive path or an IPv4 address leaves no fragment (WR-15, IN-12). Matching ignores
   * case and also covers the JSON-escaped form; a value under 3 characters is not removed.
   */
  secrets?: ReadonlyArray<string | null | undefined>;
}

// A drive letter counts only when no letter or digit stands before it, so the `s:/` of
// `https://` or the `t:/` of `scp root@host:/etc` is never read as a drive (WR-21).
const NO_ALNUM_BEFORE = String.raw`(?<![A-Za-z0-9])`;

// A user-profile folder: drive letter, `Users` / `Documents and Settings`, then the user
// name (any Unicode, spaces allowed) and whatever sits below it. Intermediate segments may
// hold spaces (they are followed by another separator); the last one ends at whitespace.
const USER_FOLDER_RE =
  /(?<![A-Za-z0-9])[A-Za-z]:[\\/]+(?:Users|Documents and Settings)[\\/]+[^\\/\r\n"'<>|]+(?:[\\/][^\\/\r\n"'<>|]*(?=[\\/]))*(?:[\\/][^\\/\s"'<>|]*)?/gi;

// Every other Windows path (WR-08). A segment may hold spaces and ends at a separator. The
// last segment runs to a terminator (`:` `;` `,` `)` followed by whitespace or the line end)
// when the line has one, else to the first whitespace. A line break, a quote or `<>|` always
// ends a path. Over-redaction is accepted; a surviving tail is not, so the last alternative
// needs no lookahead.
const PATH_SEGMENT = String.raw`[^\\/\r\n"'<>|]*[\\/]`;
const PATH_LAST = String.raw`(?:[^\r\n"'<>|]*?(?=[:;,)](?:\s|$))|[^\s"'<>|]*)`;
const PATH_TAIL = `(?:${PATH_SEGMENT})*${PATH_LAST}`;
// `\\?\C:\...` verbatim prefix, UNC `\\server\share\...`, and any remaining drive path.
const VERBATIM_PATH_RE = new RegExp(String.raw`\\\\\?\\` + PATH_TAIL, "gm");
const UNC_PATH_RE = new RegExp(String.raw`\\\\[^\s\\/"'<>|]+[\\/]` + PATH_TAIL, "gm");
const DRIVE_PATH_RE = new RegExp(NO_ALNUM_BEFORE + String.raw`[A-Za-z]:[\\/]` + PATH_TAIL, "gm");

// `scheme://user:pass@host`: the userinfo goes, the scheme and host stay readable (WR-09).
const URL_USERINFO_RE = /(\b[a-z][a-z0-9+.-]*:\/\/)[^\s/@"'<>]+@/gi;

// A credential key with an optional prefix (`access_token`, `client_secret`, `accessToken`),
// its separator, an optional `Bearer` / `Basic` scheme word that stays, and the value (WR-10).
const TOKEN_SHAPE_RE =
  /\b([A-Za-z0-9_-]*(?:token|secret|api[_-]?key|authorization|passwd|pwd|psk|private[_-]?key))(["']?\s*[:=]\s*)((?:Bearer|Basic)\s+)?("[^"]*"|'[^']*'|[^\s}"']+)/gi;
// A bearer token with no key in front of it.
const BEARER_RE = /\b(Bearer\s+)[^\s"'}]+/gi;
const IPV4_RE = /\b(?:\d{1,3}\.){3}\d{1,3}\b/g;
// IPv6: the full eight-group form and any form with `::`. A letter, digit, `:` or `.` right
// before the address, or a letter, digit or `:` right after it, prevents a match, so clock
// times (three groups, no `::`) and Rust paths (`std::fs::write`) stay readable.
const HEX_GROUP = "[0-9a-f]{1,4}";
const IPV6_RE = new RegExp(
  String.raw`(?<![0-9A-Za-z:.])(?:(?:${HEX_GROUP}:){7}${HEX_GROUP}|(?:${HEX_GROUP}(?::${HEX_GROUP}){0,6})?::(?:${HEX_GROUP}(?::${HEX_GROUP}){0,6})?)(?![0-9A-Za-z:]|\.[0-9])`,
  "gi",
);

/**
 * Scrub an error text before it is copied (D-09, D-29). Order matters: the caller's typed
 * values go first, by exact value, then URL userinfo, the Windows user folder and every
 * other Windows path, credential-shaped values, and IPv4 and IPv6 addresses. Works on JS
 * strings only, so a multi-byte character is never split. No length cap: the clipboard
 * wants the whole detail.
 */
export function redactErrorDetail(
  raw: string,
  secrets?: ReadonlyArray<string | null | undefined>,
): string {
  if (typeof raw !== "string" || raw.length === 0) return "";
  let out = redactSecretValues(raw, secrets).replace(URL_USERINFO_RE, "$1***@");
  out = out.replace(USER_FOLDER_RE, "<user-folder>");
  out = out.replace(VERBATIM_PATH_RE, "<path>");
  out = out.replace(UNC_PATH_RE, "<path>");
  out = out.replace(DRIVE_PATH_RE, "<path>");
  out = redactCredentialShapes(out);
  out = out.replace(
    TOKEN_SHAPE_RE,
    (_m, key: string, sep: string, scheme: string | undefined) => `${key}${sep}${scheme ?? ""}***`,
  );
  out = out.replace(BEARER_RE, "$1***");
  out = out.replace(IPV4_RE, "***");
  return out.replace(IPV6_RE, "***");
}

/** The log code of an error that carries no backend code (D-29: nothing else is logged). */
const UNMAPPED_CODE = "UNMAPPED";
const CODE_SHAPE_RE = /^[A-Z][A-Z0-9_]{2,63}$/;

/**
 * The bare codes the Rust error sites return (an error text with no `|`), so that
 * `errorLogCode` can tell `CONFIG_FOLDER_MISSING` from a host or user name typed in
 * capitals. Only exact membership counts: a prefix match would let a code-shaped user
 * value into the log.
 *
 * Source: the production half of every `gui-pro/src-tauri/src/**\/*.rs` file (the text
 * before its first line starting with `#[cfg(test)]`). Rule: a literal matching
 * `"[A-Z][A-Z0-9_]{2,63}"` that is the first argument of `Err(` (whitespace and line breaks
 * allowed), the receiver of `.to_string()`, `.into()` or `.to_owned()`, the argument of
 * `String::from(`, or the value of a `const NAME: &str` / `&'static str`.
 *
 * Left out, although the rule finds them (14 non-error literals): `GEODATA` (source label,
 * geodata.rs), `PT0S` (task_scheduler duration), `SNAPSHOT_CAPTURE_OK` (sentinel), the four
 * `TT_CTRL_C_TEST_*` environment names (console_ctrl.rs) and the seven `sec_marker` output
 * markers (`F2B_PRESENCE`, `F2B_ACTIVE`, `F2B_STATUS`, `UFW_PRESENCE`, `UFW_VERBOSE`,
 * `UFW_NUMBERED`, `VPN_PORT`; server_security.rs).
 *
 * Added ahead of their Rust sites (none is in the Rust tree when this set was written; a
 * code the backend does not return yet is never matched, so it adds no log text):
 * `SOURCE_NOT_FOUND`, `INVALID_SOURCE_PATH`, `CONFIG_NAME_UNAVAILABLE`, `PROFILE_EXISTS`,
 * `PROFILE_WRITE_FAILED` (plan 35-21 task 1) and `INVALID_VPN_MODE`, `INVALID_GROUP_ID`,
 * `GEODATA_GROUP_EMPTY` (plan 35-28 tasks 1 and 2).
 *
 * Enforcement: the two-way sync test in `errorBoundaryGuard.test.ts` (plan 35-29 task 2,
 * wave 3, after 35-21 and 35-28 have landed) fails on a renamed, dropped or misspelled
 * code. A miss is safe: a code missing here logs `UNMAPPED` and leaks nothing.
 */
export const BARE_ERROR_CODES: ReadonlySet<string> = new Set([
  "ADD_USER_NOT_RESTARTED",
  "AUTOSTART_REFUSED_SCHEDULER_UNAVAILABLE",
  "BENCHMARK_ALREADY_RUNNING",
  "CAMOUFLAGE_BUSY",
  "CAMOUFLAGE_BUSY_DURING_INSTALL",
  "CAMOUFLAGE_CANCELLED",
  "CAMOUFLAGE_CERT_NOT_REAL",
  "CAMOUFLAGE_CONNECTION_LOST",
  "CAMOUFLAGE_DISK_LOW",
  "CAMOUFLAGE_GUARD_FAILED",
  "CAMOUFLAGE_MANUAL_SITE",
  "CAMOUFLAGE_NOT_OURS",
  "CAMOUFLAGE_NO_MANUAL_SITE",
  "CAMOUFLAGE_PORT_IN_USE",
  "CAMOUFLAGE_PUBLISH_FAILED",
  "CAMOUFLAGE_ROLLBACK_FAILED",
  "CAMOUFLAGE_SITE_CHECK_FAILED",
  "CAMOUFLAGE_UNAVAILABLE",
  "CAMOUFLAGE_UPLOAD_FAILED",
  "CAMOUFLAGE_VPN_CHECK_FAILED",
  "CAMOUFLAGE_WEB_SERVER_FAILED",
  "CONFIG_FOLDER_MISSING",
  "CONFIG_FOLDER_OPEN_FAILED",
  "CONFIG_NAME_UNAVAILABLE",
  "CONFIG_NOT_FOUND",
  "COPY_SOURCE_OUTSIDE_ROOTS",
  "COPY_SOURCE_REPARSE_POINT",
  "COPY_SOURCE_UNRESOLVABLE",
  "DEEPLINK_SUBSCRIPTION_UNSUPPORTED",
  "DNS_WARNING_UNKNOWN_SERVER",
  "DROP_HOST_INVALID",
  "DROP_JOURNAL_ENCODE",
  "DROP_JOURNAL_UNAVAILABLE",
  "DROP_JOURNAL_WRITE",
  "DROP_KIND_UNKNOWN",
  "GEODATA_ALREADY_UPDATING",
  "GEODATA_GROUP_EMPTY",
  "GEODATA_LIST_TOO_LARGE",
  "GEODATA_PARSE_EMPTY",
  "GEOIP_NO_NETWORK",
  "GEOIP_RATE_LIMITED",
  "GEOIP_TIMEOUT",
  "HEALTH_CONFIG_NOT_FOUND",
  "HEALTH_NO_ADDRESS",
  "HEALTH_PROFILE_UNREADABLE",
  "HEALTH_TIMEOUT",
  "HEALTH_TLS_EXPIRED",
  "HEALTH_TLS_UNTRUSTED",
  "HEALTH_UNREACHABLE",
  "INVALID_GROUP_ID",
  "INVALID_SOURCE_PATH",
  "INVALID_VPN_MODE",
  "JOURNAL_WINDOW_INVALID",
  "LOGS_CLEAR_PARTIAL",
  "LOG_ARCHIVE_NOT_ZIP",
  "LOG_ARCHIVE_WRITE_FAILED",
  "LOG_RETENTION_INVALID",
  "MTPROTO_BUSY",
  "MTPROTO_FIX_FAILED",
  "MTPROTO_FOREIGN_PRESENT",
  "MTPROTO_INSTALL_CANCELLED",
  "MTPROTO_NOT_FOREIGN",
  "MTPROTO_NOT_OURS",
  "MTPROTO_UPGRADE_FIX_FAILED",
  "MTPROTO_UPGRADE_REQUIRED",
  "MTPROTO_UPGRADE_RESTORE_FAILED",
  "PROFILE_EXISTS",
  "PROFILE_PARSE_FAILED",
  "PROFILE_READ_FAILED",
  "PROFILE_WRITE_FAILED",
  "RELAY_ACCESS_MISSING",
  "RELAY_ACCESS_NOT_SAVED",
  "RELAY_CANCELLED",
  "RELAY_CHECK_FAILED",
  "RELAY_CONNECTION_LOST",
  "RELAY_CONNECT_FAILED",
  "RELAY_DOMAIN_ELSEWHERE",
  "RELAY_DOMAIN_INVALID",
  "RELAY_DOMAIN_IPV6_ELSEWHERE",
  "RELAY_DOMAIN_IS_MAIN",
  "RELAY_DOMAIN_NO_ADDRESS",
  "RELAY_DOMAIN_TAKEN",
  "RELAY_EXISTS",
  "RELAY_FILE_FAILED",
  "RELAY_HAS_VPN",
  "RELAY_INSTALL_FAILED",
  "RELAY_IS_MAIN",
  "RELAY_LINK_FAILED",
  "RELAY_MAIN_DOWN",
  "RELAY_MAIN_STOPPED",
  "RELAY_MAIN_UNREACHABLE",
  "RELAY_MAIN_UNREADABLE",
  "RELAY_NO_ROOT",
  "RELAY_NO_SPACE",
  "RELAY_PORT_INVALID",
  "RELAY_REMOVE_FAILED",
  "RELAY_ROLLBACK_FAILED",
  "RELAY_SERVES_ANOTHER",
  "RELAY_START_FAILED",
  "RELAY_SYSTEM_UNSUPPORTED",
  "RELAY_WRONG_SERVER",
  "REPORT_BAD_REQUEST",
  "REPORT_DROP_UNKNOWN",
  "RETRY_NOT_AVAILABLE",
  "RETRY_SESSION_LIVE",
  "SECRET_CM_CONFLICT",
  "SECRET_CM_DELETE_FAILED",
  "SECRET_CM_LIST_FAILED",
  "SECRET_CM_READ_FAILED",
  "SECRET_CM_TARGET_REFUSED",
  "SECRET_DELETE_FAILED",
  "SECRET_EMPTY",
  "SECRET_ERASE_FAILED",
  "SECRET_FOLDER_UNSAFE",
  "SECRET_LIST_FAILED",
  "SECRET_MIGRATION_INCOMPLETE",
  "SECRET_PROTECT_FAILED",
  "SECRET_TOO_LARGE",
  "SECRET_UNREADABLE",
  "SECRET_VERIFY_FAILED",
  "SECRET_WRITE_FAILED",
  "SECURITY_F2B_BAN_FAILED",
  "SECURITY_F2B_CONFIG_FAILED",
  "SECURITY_F2B_INSTALL_FAILED",
  "SECURITY_F2B_INVALID_BANTIME",
  "SECURITY_F2B_INVALID_FINDTIME",
  "SECURITY_F2B_INVALID_IP",
  "SECURITY_F2B_INVALID_JAIL",
  "SECURITY_F2B_INVALID_MAXRETRY",
  "SECURITY_F2B_PERSIST_FAILED",
  "SECURITY_F2B_PURGE_FAILED",
  "SECURITY_F2B_START_FAILED",
  "SECURITY_F2B_STOP_FAILED",
  "SECURITY_F2B_UNBAN_FAILED",
  "SECURITY_UFW_ADD_FAILED",
  "SECURITY_UFW_DELETE_FAILED",
  "SECURITY_UFW_ENABLE_FAILED",
  "SECURITY_UFW_INSTALL_FAILED",
  "SECURITY_UFW_INVALID_NUMBER",
  "SECURITY_UFW_INVALID_RULE",
  "SECURITY_UFW_REFUSE_DELETE_SSH",
  "SECURITY_UFW_SSH_REFUSED",
  "SECURITY_UFW_START_FAILED",
  "SECURITY_UFW_STOP_FAILED",
  "SETTINGS_UNREADABLE",
  "SITE_FORBIDDEN_TYPE",
  "SITE_NO_INDEX",
  "SITE_TOO_BIG",
  "SITE_TOO_MANY_FILES",
  "SITE_UNREADABLE",
  "SITE_UNSAFE_NAME",
  "SOURCE_NOT_FOUND",
  "SSH_ANOTHER_LOGIN_REQUIRED",
  "SSH_AUTH_FAILED",
  "SSH_CERTBOT_MISSING",
  "SSH_CERTBOT_PORT80_BUSY",
  "SSH_CERT_INVALID",
  "SSH_CONFIG_CREATE_FAILED",
  "SSH_CONNECTION_CLOSED",
  "SSH_CREDENTIALS_NOT_FOUND",
  "SSH_DELETE_USER_FAILED",
  "SSH_DPKG_LOCKED",
  "SSH_ENDPOINT_CONFIG_MISSING",
  "SSH_EXPORT_PORT_INVALID",
  "SSH_HOST_KEY_CHANGED",
  "SSH_HOST_KEY_NOT_ACCEPTED",
  "SSH_INSTALL_WRONG_PROGRAM",
  "SSH_JOURNAL_READ_FAILED",
  "SSH_JOURNAL_TIMEOUT",
  "SSH_KEY_REJECTED",
  "SSH_KNOWN_HOSTS_UNREADABLE",
  "SSH_LOGLEVEL_APPLY_FAILED",
  "SSH_LOGLEVEL_NOT_EFFECTIVE",
  "SSH_LOGLEVEL_READ_FAILED",
  "SSH_LOGLEVEL_UNIT_UNSUPPORTED",
  "SSH_OVER_ITS_OWN_VPN",
  "SSH_PACKAGE_DOWNLOAD_FAILED",
  "SSH_PASSWORD_LOGIN_OFF",
  "SSH_PASSWORD_REJECTED",
  "SSH_READ_CONFIG_FAILED",
  "SSH_ROOT_REQUIRED",
  "SSH_ROTATE_USER_NOT_FOUND",
  "SSH_SECRET_CLEAR_FAILED",
  "SSH_SECRET_LOAD_FAILED",
  "SSH_SECRET_SAVE_FAILED",
  "SSH_SERVICE_RESTART_FAILED",
  "SSH_SERVICE_START_FAILED",
  "SSH_SERVICE_STOP_FAILED",
  "TELEMT_CONFIG_WRITE_FAILED",
  "TELEMT_DOWNLOAD_FAILED",
  "TELEMT_HASH_MISMATCH",
  "TELEMT_SECRET_INVALID",
  "TELEMT_START_FAILED",
  "TELEMT_UNIT_INSTALL_FAILED",
  "TELEMT_UNSUPPORTED_ARCH",
  "TELEMT_USER_CREATE_FAILED",
  "TEMP_CLEANUP_APP_DATA_DIR",
  "TEMP_CLEANUP_NOT_A_FILE",
  "TEMP_CLEANUP_OUTSIDE_TEMP",
  "TEMP_CLEANUP_REPARSE_POINT",
  "TEMP_CLEANUP_UNRESOLVABLE",
  "UNINSTALL_SITE_BUSY",
  "UPDATE_BUSY",
  "UPDATE_CANNOT_RUN",
  "UPDATE_CHECKSUM_MALFORMED",
  "UPDATE_CHECKSUM_MISMATCH",
  "UPDATE_CHECKSUM_MISSING",
  "UPDATE_CHECK_FAILED",
  "UPDATE_CONNECTION_LOST",
  "UPDATE_DOWNLOAD_FAILED",
  "UPDATE_HASH_MISMATCH",
  "UPDATE_INTERRUPTED",
  "UPDATE_NO_BUILD",
  "UPDATE_NO_ROOM",
  "UPDATE_NO_ROOT",
  "UPDATE_ROLLED_BACK",
  "UPDATE_SERVER_DOWN",
  "VPN_TOML_RESTART_FAILED",
  "WATCHDOG_TIMEOUT",
  "WEB_BUSY",
  "WEB_CHANGED_MEANWHILE",
  "WEB_CHECK_FAILED",
  "WEB_CONFIG_UNREADABLE",
  "WEB_CONNECTION_LOST",
  "WEB_NGINX_BROKEN",
  "WEB_NOTHING_LEFT",
  "WEB_NO_DOMAIN",
  "WEB_NO_ROOT",
  "WEB_OWN_SITE",
  "WEB_PORT",
  "WEB_PROCESSOR",
  "WEB_ROLLBACK_FAILED",
  "WEB_SITE_BUSY",
  "WEB_SITE_CHANGED",
  "WEB_START_FAILED",
  "WEB_VPN_STOPPED",
  "WIZARD_PENDING_MARK_FAILED",
]);

/**
 * The only thing about an error that may reach the activity log (D-29): a stable code the
 * backend emits. It is the head before the first `|` of a `CODE|detail` error, the `kind`
 * or `code` field of a JSON error body, or a whole bare text that is a member of
 * `BARE_ERROR_CODES`. Every candidate must also match `^[A-Z][A-Z0-9_]{2,63}$`. Anything
 * else (free text, an empty value, a host or name typed in capitals) is `UNMAPPED`. Of the
 * tail only the code of an inner step may follow, and only one from `BARE_ERROR_CODES`.
 */
export function errorLogCode(e: unknown): string {
  const text = formatError(e).trim();
  if (text.startsWith("{")) {
    try {
      const parsed: unknown = JSON.parse(text);
      if (typeof parsed === "object" && parsed !== null) {
        const rec = parsed as Record<string, unknown>;
        for (const field of [rec.kind, rec.code]) {
          if (typeof field === "string" && CODE_SHAPE_RE.test(field)) return field;
        }
      }
    } catch {
      // Not JSON after all: nothing in it is trusted as a code.
    }
    return UNMAPPED_CODE;
  }
  const bar = text.indexOf("|");
  if (bar >= 0) {
    const head = text.slice(0, bar).trim();
    if (!CODE_SHAPE_RE.test(head)) return UNMAPPED_CODE;
    // `WEB_PROGRAM|UPDATE_ROLLED_BACK`: the code of a step inside a longer change says why.
    const inner = text.slice(bar + 1).split("|")[0].trim();
    return BARE_ERROR_CODES.has(inner) ? `${head}|${inner}` : head;
  }
  return BARE_ERROR_CODES.has(text) ? text : UNMAPPED_CODE;
}

/**
 * Known stable backend codes: the profile store (plan 35-01) and the connection folder
 * command (plan 35-10). Maps the leading `CODE` to an i18n key.
 */
const PROFILE_CODES: Record<string, string> = {
  PROFILE_READ_FAILED: "errors.profile_read_failed",
  PROFILE_PARSE_FAILED: "errors.profile_parse_failed",
  CONFIG_NOT_FOUND: "errors.config_not_found",
  CONFIG_FOLDER_MISSING: "errors.config_folder_missing",
  CONFIG_FOLDER_OPEN_FAILED: "errors.config_folder_open_failed",
  // A TrustTunnel 1.3.1 subscription link: the app does not fetch subscriptions yet.
  DEEPLINK_SUBSCRIPTION_UNSUPPORTED: "connection.import.error_subscription_link",
  // A settings write was refused because app_settings.json is damaged or locked (WR-01).
  SETTINGS_UNREADABLE: "errors.settings_unreadable",
  // A geodata text list over the 10 MB cap was refused (plan 35-12); the old list stays in use.
  GEODATA_LIST_TOO_LARGE: "routing.geodata.list_too_large",
  // A vpn.toml writer or a wizard redeploy was refused because a site change on the server is
  // unfinished (R2-CAM-WR-06); the site panel's own sentence says the same thing.
  CAMOUFLAGE_BUSY: "server.service.camouflage.errors.CAMOUFLAGE_BUSY",
  // The install's configure stage found a site change that began while the install ran; the
  // endpoint is already unpacked, so this sentence does not say that the server is unchanged.
  CAMOUFLAGE_BUSY_DURING_INSTALL: "server.service.camouflage.errors.CAMOUFLAGE_BUSY_DURING_INSTALL",
  // A removal stopped before it touched the server because a site step of this app was still
  // running for the whole 5-minute wait (R2-CAM-WR-07); the user is asked to try again later.
  UNINSTALL_SITE_BUSY: "errors.uninstall_site_busy",
  // The Telegram proxy is being changed at that moment: the removal of the protocol takes it along,
  // so it has to wait (phase 47).
  MTPROTO_BUSY: "server.service.mtproto.errors.MTPROTO_BUSY",
};

export function presentError(
  e: unknown,
  t: TFunction,
  actionKey: string,
  opts?: PresentOptions,
): PresentedError {
  const raw = formatError(e);
  const action = t(actionKey || "errors.action.generic");
  // Nothing to say: an empty or non-Error rejection has no text worth copying.
  if (raw.trim().length === 0 || raw === UNKNOWN_ERROR_FALLBACK) return { text: action };

  const code = raw.split("|")[0];
  // IN-24: own keys only — backend text such as `constructor` must not hit an inherited member.
  const profileKey = Object.prototype.hasOwnProperty.call(PROFILE_CODES, code)
    ? PROFILE_CODES[code]
    : undefined;
  // A known code resolves to its own sentence; an unknown one falls back to the action
  // sentence. Neither ever shows `raw` (D-09).
  const known = lookupSshError(raw, t) ?? lookupPathError(raw, t) ?? (profileKey ? t(profileKey) : null);

  // A bare known code (no `|detail`) carries nothing beyond what the sentence says.
  if (known !== null && !raw.includes("|") && !raw.trimStart().startsWith("{")) {
    return { text: known };
  }
  return { text: known ?? action, detail: redactErrorDetail(raw, opts?.secrets) };
}

/**
 * Hook form: also writes ONE `ui.error` line to the activity log, carrying the action key
 * and the stable error code only. The error tail (a host, an SSH or VPN user name, a path,
 * russh text) never reaches the log, even masked (D-29); the redacted text is reachable
 * only through the copy button.
 */
export function usePresentError(): (
  e: unknown,
  actionKey: string,
  opts?: PresentOptions,
) => PresentedError {
  const { t } = useTranslation();
  const { log } = useActivityLog();
  return useCallback(
    (e, actionKey, opts) => {
      log("ERROR", `ui.error action=${actionKey} code=${errorLogCode(e)}`);
      return presentError(e, t, actionKey, opts);
    },
    [t, log],
  );
}
