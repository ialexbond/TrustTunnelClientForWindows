/**
 * Frontend validators for Phase 15 Configuration UI.
 *
 * All validators return i18n KEY (string):
 *   - empty string ("") = valid
 *   - non-empty string  = i18n key under server.config.* for the error message
 *
 * These mirror backend `gui-pro/src-tauri/src/ssh/sanitize.rs` whitelists EXACTLY.
 * Backend remains the trust boundary (Pitfall 6 in 15-RESEARCH); frontend validators
 * exist only for UX feedback (early warnings, button-disabled states).
 *
 * Pair contract (per validator → backend mirror):
 *   validateListenAddress    ↔ sanitize.rs::validate_listen_address
 *   validateLogLevel         ↔ sanitize.rs::validate_log_level
 *   validateUrlPath          ↔ sanitize.rs::validate_url_path
 *   validateAuthStatusCode   ↔ sanitize.rs::validate_auth_status_code
 *   validateFqdnSni          ↔ sanitize.rs::validate_fqdn_sni
 */

const LOG_LEVELS = new Set(["", "trace", "debug", "info", "warn", "error"]);

/**
 * The status codes the server may answer a request without a password with (CAM-01), in the
 * order the wizard chooser shows them. One list for the chooser, the draft loader and
 * `validateAuthStatusCode`, so a code cannot be offered that the validator then refuses.
 */
export const NON_CONNECT_AUTH_CODES = [404, 403, 405, 407] as const;
export type NonConnectAuthCode = (typeof NON_CONNECT_AUTH_CODES)[number];

const AUTH_STATUS_CODES: ReadonlySet<number> = new Set(NON_CONNECT_AUTH_CODES);

/** True for a number that is exactly one of the whitelisted codes (a string "404" is not). */
export function isNonConnectAuthCode(v: unknown): v is NonConnectAuthCode {
  return typeof v === "number" && AUTH_STATUS_CODES.has(v);
}

const SHELL_METACHARS = /['"`$;|&(){}<>\n\r]/;

const IPV4_OCTET = "(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d)";
const IPV4_WITH_PORT = new RegExp(`^${IPV4_OCTET}(?:\\.${IPV4_OCTET}){3}:(\\d{1,5})$`);
const IPV6_WITH_PORT = /^\[([0-9A-Fa-f:.]+)\]:(\d{1,5})$/;

/** An IPv6 literal the URL parser accepts (the textual forms Rust's `Ipv6Addr` parses). */
function isIpv6Literal(s: string): boolean {
  try {
    return new URL(`http://[${s}]/`).hostname.length > 0;
  } catch {
    return false;
  }
}

/**
 * listen_address, whitelist-first (WR-24, SAFETY-01): "IPv4:port" (no leading zeros) or
 * "[IPv6]:port", port 1-65535, max 64 chars. The fixture
 * `src-tauri/tests/fixtures/listen_addresses.json` keeps this and sanitize.rs in step.
 */
export function validateListenAddress(v: string): string {
  if (!v) return "server.config.error_listen_address_empty";
  if (v.length > 64) return "server.config.error_listen_address_too_long";
  let port: string | undefined = IPV4_WITH_PORT.exec(v)?.[1];
  if (port === undefined) {
    const v6 = IPV6_WITH_PORT.exec(v);
    if (v6 && isIpv6Literal(v6[1])) port = v6[2];
  }
  if (port === undefined) {
    return SHELL_METACHARS.test(v)
      ? "server.config.error_listen_address_invalid"
      : "server.config.error_listen_address_format";
  }
  const n = Number(port);
  if (n < 1 || n > 65535) return "server.config.error_port_range";
  return "";
}

/** log_level enum: trace / debug / info / warn / error or empty. */
export function validateLogLevel(v: string): string {
  if (LOG_LEVELS.has(v)) return "";
  return "server.config.error_log_level";
}

/** URL path: starts with `/`, alphanumeric + `/-_.`, 1-255 chars. */
export function validateUrlPath(v: string): string {
  if (!v) return "server.config.error_path_empty";
  if (v.length > 255) return "server.config.error_path_too_long";
  if (!v.startsWith("/")) return "server.config.error_path_format";
  if (!/^[/A-Za-z0-9._-]+$/.test(v)) return "server.config.error_path_invalid";
  return "";
}

/** (non_connect_)auth_failure_status_code: 403, 404, 405 or 407 only (mirrors sanitize.rs::validate_auth_status_code). */
export function validateAuthStatusCode(code: number): string {
  if (AUTH_STATUS_CODES.has(code)) return "";
  return "server.config.error_auth_status_code";
}

/**
 * FQDN whitelist for allowed_sni / hostname / Custom SNI.
 *
 * Mirror of `gui-pro/src-tauri/src/ssh/sanitize.rs::validate_fqdn_sni`.
 * Empty string accepted (field optional in some contexts; chip editor enforces non-empty separately).
 *
 * Extracted from `UserModal.tsx::validateCustomSni` (Phase 14.1) to enable reuse
 * by AllowedSniEditor (Plan 06) and any future SNI input.
 */
export function validateFqdnSni(v: string): string {
  if (!v) return "";
  if (/\s/.test(v)) return "server.config.error_sni_spaces";
  // eslint-disable-next-line no-control-regex
  if (/[^\x00-\x7F]/.test(v)) return "server.config.error_sni_ascii_only";
  if (v.length > 253) return "server.config.error_sni_too_long";
  if (v.startsWith(".") || v.endsWith(".") || v.includes(".."))
    return "server.config.error_sni_format";
  const labels = v.split(".");
  for (const label of labels) {
    if (label.length === 0 || label.length > 63) return "server.config.error_sni_format";
    if (label.startsWith("-") || label.endsWith("-")) return "server.config.error_sni_format";
    if (!/^[a-zA-Z0-9-]+$/.test(label)) return "server.config.error_sni_format";
  }
  return "";
}
