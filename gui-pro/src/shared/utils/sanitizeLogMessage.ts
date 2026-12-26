/**
 * Shared frontend log-sanitizer (SAFETY-02 / D-29, T-04-16).
 *
 * A Rust `Err(String)` echoed verbatim into the activity-log channel can leak
 * the VPN user's password — e.g. a backend error like
 * `invalid password value: S3cr3tP@ss` or a TOML dump containing
 * `password = "S3cr3tP@ss"`. Every credential error/persist-failed path that
 * writes a backend error string into the log MUST route it through this ONE
 * helper first, so there is a single, tested redaction contract instead of
 * bespoke per-call-site regexes that drift apart over time.
 *
 * What it does:
 *   1. Redacts credential-shaped substrings (the secret VALUE is replaced with
 *      a fixed `[redacted]` marker — the key name stays so the log is still
 *      diagnosable). Handles:
 *        - `password = "..."` / `password: "..."` (any spacing, quoted/unquoted)
 *        - mixed-case / prefixed keys: `Password`, `vpnPassword`, `newPassword`,
 *          `VpnPassword`, `new_password`, etc.
 *        - JSON payloads: `{"password":"..."}`
 *   2. Truncates the result to MAX_LOG_LEN (mirrors the existing
 *      `cert_fp_derive_failed` `.slice(0, 80)` precedent in UserModal) so a huge
 *      backend dump can't flood the log channel.
 *
 * The user-VISIBLE error message is NOT sanitized by this helper — only the
 * string that reaches the log channel. Call sites keep their own raw `formatError`
 * value for the on-screen message and pass it through here only for `activityLog`.
 */

/** Truncation length — mirrors UserModal's `cert_fp_derive_failed` `.slice(0, 80)`. */
export const MAX_LOG_LEN = 80;

const REDACTED = "[redacted]";

/**
 * Matches a credential key (password, with optional prefix like vpn/new and an
 * optional camelCase boundary) followed by an assignment (`=`, `:`) and a value
 * that is either quoted (`"..."` / `'...'`) or a bare run of non-space,
 * non-brace, non-quote characters (MR3-04, D-07: `,` and `;` are part of the
 * secret — ssh/sanitize.rs::validate_vpn_password allows both in a VPN
 * password, so the value ends at whitespace, a closing brace, or a quote, not
 * at those two characters). The KEY (group 1) + separator (group 2) are kept;
 * the VALUE is dropped.
 *
 * Built as a single source-string so we can recompile per call (regex /g state
 * is stateful and `sanitizeLogMessage` may run concurrently across renders).
 */
const CREDENTIAL_KEY = "(?:[a-z]*_?)?(?:passw(?:or)?d|pwd)";
// Separator between the key and the secret value. Handles:
//   - direct assignment:  `password=`, `password:` (any spacing)
//   - JSON key close:      `"password":`  (optional closing quote)
//   - a short descriptive word in between: `password value:` / `password is:`
//     (the Rust errors phrase it as `invalid password value: <secret>`). We
//     allow at most two short lowercase words so a long sentence can't pull an
//     unrelated trailing token in as a "secret".
const SEPARATOR = "[\"']?(?:\\s+[a-z]+){0,2}\\s*[:=]\\s*";
// quoted value (double or single) OR a bare token up to a delimiter/whitespace.
// MR3-04 (D-07): `,` and `;` were previously stop characters here, but
// `ssh/sanitize.rs::validate_vpn_password` PERMITS both in a VPN password —
// so a password like `Ab;cd,ef!` only had its leading `Ab` fragment redacted
// and the rest (`;cd,ef!`) leaked verbatim into the activity log. The bare
// value now ends only at whitespace, a closing brace, or a quote — the
// CREDENTIAL_KEY + SEPARATOR prefix (unchanged) is what keeps prose without a
// credential key out of the capture (D-08), not this class.
// WR-01 (03-REVIEW.md): accepted trade-off — a log line that glues the NEXT
// key=value pair directly onto the password with no separating whitespace
// (e.g. `password=Ab;cd,ef!,port=22`) now has that adjacent field swallowed
// into the redacted span too; over-redaction, never leakage, is the intended
// failure mode (see the `D-07 trade-off` test in sanitizeLogMessage.test.ts).
const VALUE = `(?:"[^"]*"|'[^']*'|[^\\s}"']+)`;

function buildRedactor(): RegExp {
  // `i` → mixed-case keys (Password, VpnPassword); `g` → every occurrence.
  return new RegExp(`(${CREDENTIAL_KEY})(${SEPARATOR})(${VALUE})`, "gi");
}

/**
 * Strip credential-shaped substrings WITHOUT truncating.
 *
 * Credential-shape redaction without the log-line cap. `redactErrorDetail`
 * (presentError.ts) builds the copied error detail from it, where the whole
 * redacted text is wanted. `sanitizeLogMessage` composes it with the
 * MAX_LOG_LEN cap and its contract is unchanged. No activity-log line carries
 * a backend error tail (D-29), so nothing logs the output of this function
 * directly.
 */
export function redactCredentialShapes(raw: string): string {
  if (typeof raw !== "string" || raw.length === 0) return "";
  return raw.replace(
    buildRedactor(),
    (_full, key: string, sep: string) => `${key}${sep}${REDACTED}`,
  );
}

/**
 * Replace every occurrence of a KNOWN secret with the redaction marker.
 *
 * `redactCredentialShapes` is shape-based: it needs a `password: <value>` /
 * `password = "<value>"` pattern to recognise a secret. That covers the errors
 * the backend is known to produce, but not free prose — a message reading
 * `authentication with password hunter2 failed` has no `:` or `=` and sails
 * straight through. Where the call site HOLDS the credential (useServerState
 * has `sshPassword` in hand), identity beats shape: we can scrub the exact
 * value regardless of how the surrounding sentence is worded.
 *
 * The secret never leaves memory — it is only ever compared against, and what
 * lands in the log is a fixed marker that carries neither the value nor its
 * length. A short/empty secret is ignored rather than being replaced globally,
 * which would shred the message into markers for no security gain.
 */
export function redactSecretValue(raw: string, secret: string | undefined | null): string {
  if (typeof raw !== "string" || raw.length === 0) return "";
  if (typeof secret !== "string" || secret.length < 3) return raw;
  return raw.split(secret).join(REDACTED);
}

/**
 * Replace every occurrence of every KNOWN secret with the redaction marker (WR-15).
 *
 * The list form of `redactSecretValue` for a screen that holds several typed values
 * (password, host, user name). Entries that are not strings or are shorter than 3
 * characters are ignored, duplicates are collapsed, and the rest are applied longest
 * first: with `abc` and `abcdef` in the list, `x abcdef y` loses the whole `abcdef` and no
 * `def` is left behind. An absent list returns the text unchanged.
 *
 * IN-27: matching ignores case (a server echoes a host as `VPN.Example.NET`) and each value is
 * also removed in its JSON-escaped form (an error body quotes a password as `pa\"ss`). Removing
 * a case variant of a password costs nothing. Values under 3 characters stay a known limit.
 */
export function redactSecretValues(
  raw: string,
  secrets: ReadonlyArray<string | null | undefined> | undefined,
): string {
  if (typeof raw !== "string" || raw.length === 0) return "";
  if (!secrets || secrets.length === 0) return raw;
  const variants = new Set<string>();
  for (const s of secrets) {
    if (typeof s !== "string" || s.length < 3) continue;
    variants.add(s);
    variants.add(JSON.stringify(s).slice(1, -1));
  }
  let out = raw;
  for (const v of [...variants].sort((a, b) => b.length - a.length)) {
    out = out.replace(new RegExp(v.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "gi"), REDACTED);
  }
  return out;
}

/**
 * Strip credential-shaped substrings and truncate. Stable contract — see file
 * header. Non-secret messages pass through unchanged (truncated only if over
 * MAX_LOG_LEN).
 */
export function sanitizeLogMessage(raw: string): string {
  if (typeof raw !== "string" || raw.length === 0) return "";

  const redacted = redactCredentialShapes(raw);

  if (redacted.length <= MAX_LOG_LEN) return redacted;
  // Step back one unit when the cut would split a surrogate pair, so the log never gets
  // a lone high surrogate (it would render as a replacement character).
  const last = redacted.charCodeAt(MAX_LOG_LEN - 1);
  const end = last >= 0xd800 && last <= 0xdbff ? MAX_LOG_LEN - 1 : MAX_LOG_LEN;
  return redacted.slice(0, end);
}
