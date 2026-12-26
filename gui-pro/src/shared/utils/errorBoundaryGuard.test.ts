import { describe, it, expect } from "vitest";
import en from "../i18n/locales/en.json";
import ru from "../i18n/locales/ru.json";
import { BARE_ERROR_CODES } from "./presentError";

/**
 * Source-scan guard for the error-presentation boundary (FIX-03, D-09, threat T-35-36).
 *
 * A caught error reaches the screen only through `presentError`, which never shows raw
 * input. This test fails when a production file hands `formatError(...)` output straight to
 * something the user sees (a snackbar push, an error callback, an error-state setter, a
 * `message:` / `error:` field) or calls the lookup-with-fallthrough wrappers
 * `translateSshError` / `translatePathError` outside `shared/utils`.
 *
 * Raw text kept in a wizard's own state for code checks is not a violation: only the
 * shapes below are. The `log-text` rule (D-29) fails an activity-log call whose text carries
 * `formatError(`, `String(e` or a `err=`, `raw=`, `host=`, `sni=`, `user=`, `username=`
 * template field: the log line is a fixed ASCII tag plus `code=${errorLogCode(e)}`.
 *
 * The locale half fails an unvalidated `{{placeholder}}` in an `sshErrors.*` / `errors.*`
 * sentence, and the Rust half keeps `BARE_ERROR_CODES` in step with the error sites.
 *
 * Text-scan limit, covered by review: a value assigned to a variable before it is shown
 * or logged (`const x = formatError(e); pushSnack(x, ...)`) is not seen by these rules.
 *
 * Raw text via `import.meta.glob` with root-absolute keys (`/src/...`), not `node:fs`: this
 * package's tsconfig does not ship `@types/node`.
 */

const modules = import.meta.glob("/src/**/*.{ts,tsx}", {
  query: "?raw",
  import: "default",
  eager: true,
}) as Record<string, string>;

/** The four files that ARE the boundary; they define and wrap the raw text on purpose. */
const BOUNDARY_FILES = [
  "/shared/utils/formatError.ts",
  "/shared/utils/presentError.ts",
  "/shared/utils/translateSshError.ts",
  "/shared/utils/translatePathError.ts",
];

/** Below this the glob has lost its subject and a green run means nothing. */
const MIN_SCANNED_FILES = 100;

const isScanned = (path: string): boolean =>
  !path.includes(".test.") &&
  !path.includes(".stories.") &&
  !path.includes("/test/") &&
  !path.includes("/_story/") &&
  !BOUNDARY_FILES.some((f) => path.endsWith(f));

/** Remove block comments and whole-line / trailing `//` comments (a `//` in a URL follows `:`). */
export function stripComments(source: string): string {
  return source
    .replace(/\/\*[\s\S]*?\*\//g, (m) => m.replace(/[^\n]/g, " "))
    .split("\n")
    .map((line) => line.replace(/(^|[^:"'`])\/\/.*$/, "$1"))
    .join("\n");
}

// A call that shows its argument to the user, given raw error text as the first argument:
// formatError output (bare or interpolated into a template), `String(e…)`, `e….message` or
// `(e… as Error).message`.
const RAW_ERROR_VAR = "e(?:rr(?:or)?)?\\d*";
const SHOWN_CALL_RE = new RegExp(
  "\\b(?:push\\w*|onError|set\\w*Error)\\s*\\(\\s*(?:" +
    [
      "formatError\\s*\\(",
      "`[^`]*\\$\\{\\s*formatError\\s*\\(",
      "String\\s*\\(\\s*" + RAW_ERROR_VAR + "\\b",
      RAW_ERROR_VAR + "\\.message\\b",
      "\\(\\s*" + RAW_ERROR_VAR + "\\s+as\\s+\\w+\\s*\\)\\.message\\b",
    ].join("|") +
    ")",
  "g",
);
// An activity-log call (`activityLog(` / `log(`, not `console.log`, or `note(`, the panel's own that
// goes quiet once it was left) whose first argument is an upper-case tag; the rest of the statement
// (up to `;`) must carry no raw error text.
const LOG_TEXT_RE = /(?<!console\.)\b(?:activityLog|log|note)\s*\(\s*["'`][A-Z]{3,8}["'`]\s*,([^;]*)/g;
const LOG_FORBIDDEN_RE =
  /formatError\s*\(|String\s*\(\s*e|(?<!\w)(?:err|raw|host|sni|user|username)=\$\{/;
// An object field that carries raw output toward the UI.
const FIELD_RE = /\b(?:message|error)\s*:\s*formatError\s*\(/g;
// The wrappers that fall through to raw input. Production code outside shared/utils uses presentError.
const WRAPPER_RE = /\b(?:translateSshError|translatePathError)\s*\(/g;

export interface Violation {
  line: number;
  rule: "formatError-to-ui" | "formatError-field" | "translate-wrapper" | "log-text";
  snippet: string;
}

/** Pure matcher: the violations in one file's source. `inSharedUtils` lifts only the wrapper rule. */
export function findViolations(source: string, inSharedUtils = false): Violation[] {
  const code = stripComments(source);
  const out: Violation[] = [];
  const scan = (re: RegExp, rule: Violation["rule"]) => {
    for (const m of code.matchAll(re)) {
      const index = m.index ?? 0;
      out.push({
        line: code.slice(0, index).split("\n").length,
        rule,
        snippet: m[0].replace(/\s+/g, " "),
      });
    }
  };
  scan(SHOWN_CALL_RE, "formatError-to-ui");
  scan(FIELD_RE, "formatError-field");
  if (!inSharedUtils) scan(WRAPPER_RE, "translate-wrapper");
  for (const m of code.matchAll(LOG_TEXT_RE)) {
    if (!LOG_FORBIDDEN_RE.test(m[1])) continue;
    const index = m.index ?? 0;
    out.push({
      line: code.slice(0, index).split("\n").length,
      rule: "log-text",
      snippet: m[0].replace(/\s+/g, " ").slice(0, 120),
    });
  }
  return out;
}

describe("error boundary source-scan guard (FIX-03)", () => {
  const scanned = Object.entries(modules).filter(([path]) => isScanned(path));

  it("has a subject: scans at least 100 production files, including known migrated ones", () => {
    expect(scanned.length).toBeGreaterThanOrEqual(MIN_SCANNED_FILES);
    const paths = scanned.map(([path]) => path);
    expect(paths.some((p) => p.endsWith("/components/wizard/useWizardState.ts"))).toBe(true);
    expect(paths.some((p) => p.endsWith("/components/wizard/ErrorStep.tsx"))).toBe(true);
    // The boundary files and the tests are out of the subject on purpose.
    expect(paths.some((p) => p.endsWith("/shared/utils/presentError.ts"))).toBe(false);
    expect(paths.some((p) => p.includes(".test."))).toBe(false);
  });

  it("no production file shows raw error text, logs it, or calls the fall-through wrappers", () => {
    const report: string[] = [];
    for (const [path, source] of scanned) {
      for (const v of findViolations(source, path.includes("/shared/utils/"))) {
        report.push(`${path}:${v.line} [${v.rule}] ${v.snippet}`);
      }
    }
    expect(report).toEqual([]);
  });

  describe("the matcher has teeth", () => {
    it("reports a snackbar push of raw formatError output", () => {
      const hits = findViolations(`pushSuccess(formatError(e), "error");`);
      expect(hits).toHaveLength(1);
      expect(hits[0].rule).toBe("formatError-to-ui");
    });

    it("reports the other shown-call shapes", () => {
      expect(findViolations(`onError(formatError(e));`)).toHaveLength(1);
      expect(findViolations(`setSpeedError(formatError(e));`)).toHaveLength(1);
      expect(findViolations("push(`Failed: ${formatError(e)}`, \"error\");")).toHaveLength(1);
      expect(findViolations(`pushSnackBar(\n  formatError(e),\n  "error",\n);`)).toHaveLength(1);
    });

    it("reports a message: or error: field fed with formatError", () => {
      expect(findViolations(`return { message: formatError(e) };`)[0].rule).toBe("formatError-field");
      expect(findViolations(`setState({ error: formatError(e) });`)[0].rule).toBe("formatError-field");
    });

    it("reports a call to either fall-through wrapper outside shared/utils, not inside", () => {
      expect(findViolations(`const s = translateSshError(e, t);`)[0].rule).toBe("translate-wrapper");
      expect(findViolations(`const s = translatePathError(e, t);`)[0].rule).toBe("translate-wrapper");
      expect(findViolations(`const s = translateSshError(e, t);`, true)).toEqual([]);
    });

    it("reports String(e) and .message handed to a shown call", () => {
      expect(findViolations(`pushSnack(String(e), "error");`)[0].rule).toBe("formatError-to-ui");
      expect(findViolations(`setError(err.message);`)[0].rule).toBe("formatError-to-ui");
      expect(findViolations(`pushSuccess((e as Error).message, "error");`)[0].rule).toBe("formatError-to-ui");
      expect(findViolations(`setError(String(error));`)).toHaveLength(1);
    });

    it("reports raw error text and typed values in an activity-log call (log-text)", () => {
      expect(findViolations(`activityLog("ERROR", "x", formatError(e));`)[0].rule).toBe("log-text");
      expect(findViolations("log(\"ERROR\", `x err=${y}`);")[0].rule).toBe("log-text");
      expect(findViolations("refs.activityLog(\"USER\", `x user=${u}`);")[0].rule).toBe("log-text");
      expect(findViolations("activityLog(\"STATE\", `x host=${h} sni=${s}`);")[0].rule).toBe("log-text");
      expect(findViolations("activityLog(\"ERROR\", `x raw=${r}`);")[0].rule).toBe("log-text");
      expect(findViolations("activityLog(\"USER\", `x username=${n}`);")[0].rule).toBe("log-text");
      expect(findViolations(`activityLog("ERROR", "x", String(e));`)[0].rule).toBe("log-text");
      expect(findViolations("note(\"ERROR\", `x err=${formatError(e)}`);")[0].rule).toBe("log-text");
    });

    it("ignores a code-only log line, console output and a log call that is not a tagged one", () => {
      expect(findViolations("activityLog(\"ERROR\", `x code=${errorLogCode(e)}`);")).toEqual([]);
      expect(findViolations("console.warn(`x err=${y}`);")).toEqual([]);
      expect(findViolations("console.log(\"ERROR\", `x err=${y}`);")).toEqual([]);
      expect(findViolations("logger.debug(`x host=${h}`);")).toEqual([]);
    });

    it("ignores comments and the safe shapes", () => {
      expect(findViolations(`// pushSuccess(formatError(e), "error")`)).toEqual([]);
      expect(findViolations(`/* translateSshError(e, t) */ const a = 1;`)).toEqual([]);
      expect(findViolations(`log("ERROR", sanitizeLogMessage(formatError(e)));`)[0].rule).toBe("log-text");
      expect(findViolations(`setErrorMessage(formatError(e));`)).toEqual([]);
      expect(findViolations(`const p = presentError(e, t, "errors.action.generic");`)).toEqual([]);
    });
  });
});

// ─── T-42: locale content review (FIX-03) ────────────────────────────────────

/** Every string leaf of a locale as `dotted.key -> value`. */
function leaves(tree: unknown, prefix = ""): Array<[string, string]> {
  if (typeof tree === "string") return [[prefix, tree]];
  if (tree === null || typeof tree !== "object") return [];
  return Object.entries(tree as Record<string, unknown>).flatMap(([k, v]) =>
    leaves(v, prefix ? `${prefix}.${k}` : k),
  );
}

/**
 * Placeholders allowed in `sshErrors.*` / `errors.*` sentences, with the validator that makes
 * each safe (translateSshError.ts, WR-13): a part that fails its validator makes the lookup
 * return null, so the boundary shows the action sentence instead. Never allowed there:
 * `path`, `detail`, `error`, `msg`. Hosts are the user's own typed SSH host and reach only the
 * screen, never the log.
 */
export const PLACEHOLDER_ALLOWED: Record<string, readonly string[]> = {
  "sshErrors.timeout": ["target"], // safeTarget: host plus port
  "sshErrors.userAlreadyExists": ["user"], // safeUserName
  "sshErrors.rulesWriteFailed": ["code"], // safeExitCode
  "sshErrors.updateConfigFailed": ["code"], // safeExitCode
  "sshErrors.usersAdvancedWriteFailed": ["code"], // safeExitCode
  "sshErrors.exportFailed": ["code"], // safeExitCode
  "sshErrors.uninstallFailed": ["code"], // safeExitCode
  "sshErrors.installFailed": ["code"], // safeExitCode
  "sshErrors.certRenewFailed": ["code"], // safeExitCode on the part before U+001F
  "sshErrors.exportFailedUsers": ["code", "users"], // safeExitCode, safeUserList
  "sshErrors.userNotInCredentials": ["user", "users"], // safeUserName, safeUserList
  "sshErrors.clientNameInvalid": ["user"], // safeEchoedName: the backend's echo alphabet
  "sshErrors.deeplinkExportFailed": ["code", "user"], // safeExitCode, safeUserName
  "sshErrors.dnsFailed": ["host"], // safeHost
  "sshErrors.networkUnreachable": ["host"], // safeHost
  "sshErrors.tlsHandshakeFailed": ["host"], // safeHost
  "sshErrors.connectionRefused": ["host", "port"], // safeHost, safePort
  // A fixed `panelName` prop literal in App.tsx, never backend text: no validator needed.
  "errors.panelCrash": ["panel"],
};

const NEVER_ALLOWED_PLACEHOLDERS = new Set(["path", "detail", "error", "msg"]);
const PLACEHOLDER_SCOPE_RE = /^(?:sshErrors|errors)\./;
const PLACEHOLDER_NAME_RE = /\{\{\s*([A-Za-z_][\w.]*)[^}]*\}\}/g;

const placeholderNames = (value: string): string[] =>
  [...value.matchAll(PLACEHOLDER_NAME_RE)].map((m) => m[1]);

/** The placeholder violations of a ru/en locale pair; an empty list means the rule holds. */
export function findPlaceholderViolations(
  ruTree: unknown,
  enTree: unknown,
  allowed: Record<string, readonly string[]>,
): string[] {
  const out: string[] = [];
  const perLocale: Array<[string, Map<string, string>]> = [
    ["ru", new Map(leaves(ruTree))],
    ["en", new Map(leaves(enTree))],
  ];
  for (const [locale, map] of perLocale) {
    for (const [key, value] of map) {
      if (!PLACEHOLDER_SCOPE_RE.test(key)) continue;
      for (const name of placeholderNames(value)) {
        if (NEVER_ALLOWED_PLACEHOLDERS.has(name)) {
          out.push(`${locale} ${key}: {{${name}}} is never allowed`);
        } else if (!allowed[key]?.includes(name)) {
          out.push(`${locale} ${key}: {{${name}}} is not on the allow-list`);
        }
      }
    }
    for (const [key, names] of Object.entries(allowed)) {
      const value = map.get(key);
      for (const name of names) {
        if (value === undefined || !placeholderNames(value).includes(name)) {
          out.push(`${locale} ${key}: allow-list entry {{${name}}} is stale`);
        }
      }
    }
  }
  return out;
}

/**
 * Russian values that are Latin-only on purpose: product, protocol and feature names a
 * Russian user reads as the name itself. Anything else Latin-only is untranslated English.
 */
const LATIN_ONLY_RU_ALLOWED = new Set([
  "Kill Switch",
  "Anti-DPI",
  "Post-Quantum",
  "Fail2ban",
  "Custom SNI",
  "YouTube",
  "Discord",
  "Let's Encrypt",
  "MTProto Proxy",
  "Ping",
  // Protocol names: the card shows the protocol in use as the bare name (37.1-13).
  "HTTP/2",
  "HTTP/3",
]);

describe("locale content (T-42, FIX-03)", () => {
  const ruLeaves = leaves(ru);
  const enLeaves = leaves(en);

  it("has a subject: both locales carry hundreds of strings", () => {
    expect(ruLeaves.length).toBeGreaterThan(500);
    expect(enLeaves.length).toBeGreaterThan(500);
  });

  it("no value interpolates raw backend text ({{detail}}, {{error}}, {{msg}})", () => {
    const hits = [...ruLeaves, ...enLeaves]
      .filter(([, v]) => /\{\{\s*(detail|error|msg)\s*\}\}/.test(v))
      .map(([k]) => k);
    expect(hits).toEqual([]);
  });

  it("every placeholder in sshErrors.* and errors.* is on the validated allow-list (WR-13)", () => {
    expect(findPlaceholderViolations(ru, en, PLACEHOLDER_ALLOWED)).toEqual([]);
  });

  it("the allow-list lists exactly 18 keys and 22 pairs", () => {
    const keys = Object.keys(PLACEHOLDER_ALLOWED);
    const pairs = keys.reduce((n, k) => n + PLACEHOLDER_ALLOWED[k].length, 0);
    expect([keys.length, pairs]).toEqual([18, 22]);
  });

  describe("the placeholder rule has teeth", () => {
    const allowed = { "sshErrors.installFailed": ["code"] };
    const run = (ruTree: unknown, enTree: unknown = ruTree) =>
      findPlaceholderViolations(ruTree, enTree, allowed);

    it("reports {{path}} and any name that is never allowed", () => {
      expect(run({ sshErrors: { a: "x {{path}}" } }).filter((v) => v.includes("never"))).toHaveLength(2);
      expect(run({ errors: { a: "x {{detail}}" } }).filter((v) => v.includes("never"))).toHaveLength(2);
      expect(run({ sshErrors: { installFailed: "{{code}} {{msg}}" } })[0]).toContain("msg");
    });

    it("accepts an allow-listed pair", () => {
      expect(run({ sshErrors: { installFailed: "(код {{code}})" } })).toEqual([]);
    });

    it("reports a pair that is not on the list", () => {
      expect(run({ sshErrors: { installFailed: "{{code}} {{host}}" } })).toHaveLength(2);
      expect(run({ sshErrors: { installFailed: "{{code}}" }, errors: { b: "{{host}}" } })).toHaveLength(2);
    });

    it("reports a stale allow-list entry, per locale", () => {
      expect(run({ sshErrors: { other: "x" } })).toHaveLength(2);
      expect(
        run({ sshErrors: { installFailed: "{{code}}" } }, { sshErrors: { installFailed: "x" } }),
      ).toHaveLength(1);
    });

    it("does not scan keys outside sshErrors and errors", () => {
      expect(run({ sshErrors: { installFailed: "{{code}}" }, other: { a: "{{host}} {{path}}" } })).toEqual([]);
    });
  });

  it("no value shows an internal phase reference or a raw backend code", () => {
    const hits = [...ruLeaves, ...enLeaves]
      .filter(([, v]) => /\bPhase \d/.test(v) || /\b[A-Z][A-Z0-9]*_[A-Z0-9_]{2,}\b/.test(v))
      .map(([k]) => k);
    expect(hits).toEqual([]);
  });

  it("no Russian value is untranslated English, except product and protocol names", () => {
    const hits = ruLeaves
      .filter(([, v]) => {
        const text = v.replace(/\{\{[^}]*\}\}/g, "");
        return /[A-Za-z]{4,}/.test(text) && !/[А-Яа-яЁё]/.test(text);
      })
      .filter(([, v]) => !LATIN_ONLY_RU_ALLOWED.has(v) && !/^v\{\{from\}\} → v\{\{to\}\}$/.test(v))
      .map(([k, v]) => `${k}: ${v}`);
    expect(hits).toEqual([]);
  });
});

// ─── D-29: BARE_ERROR_CODES stays in step with the Rust error sites (plan 35-29) ──────────

const rustModules = import.meta.glob("/src-tauri/src/**/*.rs", {
  query: "?raw",
  import: "default",
  eager: true,
}) as Record<string, string>;

/** Below this the glob has lost its subject (68 Rust files at planning). */
const MIN_SCANNED_RUST_FILES = 60;

/**
 * Literals of the code shape the extraction rule finds although they are not error codes.
 * They stay out of `BARE_ERROR_CODES` on purpose (see its doc comment).
 */
const NOT_ERROR_LITERALS: ReadonlyMap<string, string> = new Map([
  ["GEODATA", "source label in geodata.rs"],
  ["PT0S", "task scheduler duration string"],
  ["TT_SHARE_GUARD_EVENT", "environment variable of the core (hotspot/guard.rs)"],
  ["TT_UPDATE_FROM_3_2_0", "environment variable of a test (update_from_3_2_0.rs)"],
  ["SNAPSHOT_CAPTURE_OK", "sentinel line of a snapshot capture"],
  ["F2B_PRESENCE", "sec_marker output marker (server_security.rs)"],
  ["F2B_ACTIVE", "sec_marker output marker (server_security.rs)"],
  ["F2B_STATUS", "sec_marker output marker (server_security.rs)"],
  ["UFW_PRESENCE", "sec_marker output marker (server_security.rs)"],
  ["UFW_VERBOSE", "sec_marker output marker (server_security.rs)"],
  ["UFW_NUMBERED", "sec_marker output marker (server_security.rs)"],
  ["VPN_PORT", "sec_marker output marker (server_security.rs)"],
  ["JAIL_LOCAL_KEPT", "answer of the Fail2ban script when the server's own settings stayed (server_security.rs)"],
  ["VPN_SS_WAITING_RECOVERY", "core state name matched in the core's raise_state line (sidecar.rs)"],
  ["VPN_SS_RECOVERING", "core state name matched in the core's raise_state line (sidecar.rs)"],
  ["VPN_SS_CONNECTED", "core state name matched in the core's raise_state line (sidecar.rs)"],
  ["VPN_SS_DISCONNECTED", "core state name matched in the core's raise_state line (sidecar.rs)"],
  ["TT_RESTORE_FAIL", "marker the merged respawn DNS script prints for a failed restore (dns_guard.rs)"],
  ["TT_SNAPSHOT", "marker line of the merged respawn DNS script before the snapshot output (dns_guard.rs)"],
  ["TT_SCRIPT_END", "last line of a complete answer of a root script (root_script.rs)"],
  ["TT_FILE_ABSENT", "answer of the reading script when the file is not there (user_files.rs)"],
  ["TT_READ_OK", "last line of the reading script's answer (user_files.rs)"],
]);

/** Codes 35-19 listed ahead of their Rust sites; each must now be found in the tree. */
const CODES_ADDED_AHEAD = [
  "SOURCE_NOT_FOUND",
  "INVALID_SOURCE_PATH",
  "CONFIG_NAME_UNAVAILABLE",
  "PROFILE_EXISTS",
  "PROFILE_WRITE_FAILED",
  "INVALID_VPN_MODE",
  "INVALID_GROUP_ID",
  "GEODATA_GROUP_EMPTY",
];

const CODE_LITERAL = '"([A-Z][A-Z0-9_]{2,63})"';

/**
 * The rule in the `BARE_ERROR_CODES` doc comment: a code-shaped literal that is the first
 * argument of `Err(`, the receiver of `.to_string()` / `.into()` / `.to_owned()`, the argument
 * of `String::from(`, or the value of a `const NAME: &str` / `&'static str`.
 */
const BARE_CODE_RES = [
  new RegExp(`\\bErr\\(\\s*${CODE_LITERAL}`, "g"),
  new RegExp(`${CODE_LITERAL}\\s*\\.\\s*(?:to_string|into|to_owned)\\s*\\(\\s*\\)`, "g"),
  new RegExp(`\\bString::from\\(\\s*${CODE_LITERAL}`, "g"),
  new RegExp(`\\bconst\\s+\\w+\\s*:\\s*&\\s*(?:'static\\s+)?str\\s*=\\s*${CODE_LITERAL}`, "g"),
];

/**
 * `#[cfg(test)]` and `#[cfg(all(test, ...))]` mark an item that exists only in a test build.
 * `cfg(not(test))` and `cfg(any(test, ...))` do not: they are production code.
 */
const TEST_ATTRIBUTE = /^#\[\s*cfg\s*\(\s*(?:test\s*|all\s*\(\s*test\s*(?:,[^()\]]*)?\)\s*)\)\s*\]/;

const isIdentChar = (c: string | undefined): boolean => c !== undefined && /[A-Za-z0-9_]/.test(c);

/**
 * If a comment, string, raw string or char literal starts at `i`, the index just after it;
 * otherwise -1. A lifetime (`'a`) is not a literal: only its quote is consumed. This is what lets
 * the scan below count braces without being fooled by a `"}"`, a `'}'` or a `// }`.
 */
function skipLiteralOrComment(s: string, i: number): number {
  const c = s[i];
  if (c === "/" && s[i + 1] === "/") {
    const eol = s.indexOf("\n", i);
    return eol === -1 ? s.length : eol;
  }
  if (c === "/" && s[i + 1] === "*") {
    let depth = 1;
    let j = i + 2;
    while (j < s.length && depth > 0) {
      if (s[j] === "/" && s[j + 1] === "*") {
        depth++;
        j += 2;
      } else if (s[j] === "*" && s[j + 1] === "/") {
        depth--;
        j += 2;
      } else {
        j++;
      }
    }
    return j;
  }
  if (c === "r" && (!isIdentChar(s[i - 1]) || (s[i - 1] === "b" && !isIdentChar(s[i - 2])))) {
    let j = i + 1;
    while (s[j] === "#") j++;
    if (s[j] === '"') {
      const close = `"${"#".repeat(j - i - 1)}`;
      const end = s.indexOf(close, j + 1);
      return end === -1 ? s.length : end + close.length;
    }
    return -1;
  }
  if (c === '"') {
    let j = i + 1;
    while (j < s.length && s[j] !== '"') j += s[j] === "\\" ? 2 : 1;
    return Math.min(j + 1, s.length);
  }
  if (c === "'") {
    if (s[i + 1] === "\\") {
      const end = s.indexOf("'", i + 3);
      return end === -1 ? s.length : end + 1;
    }
    if (s[i + 2] === "'") return i + 3;
    const cp = s.codePointAt(i + 1);
    if (cp !== undefined && cp > 0xffff && s[i + 3] === "'") return i + 4;
    return i + 1;
  }
  return -1;
}

/** The index just after the `}` that closes the `{` at `open`; the end of the text if it never closes. */
function endOfBlock(s: string, open: number): number {
  let depth = 0;
  let j = open;
  while (j < s.length) {
    const skip = skipLiteralOrComment(s, j);
    if (skip !== -1) {
      j = skip;
      continue;
    }
    if (s[j] === "{") depth++;
    else if (s[j] === "}" && --depth === 0) return j + 1;
    j++;
  }
  return s.length;
}

/**
 * R3-03: does a `|` at `at` open a closure's parameter list? It does where an expression can start:
 * at the start of the item, or after `=`, `,`, `(`, `{`, `;`, a `=>` arrow, or the `move` / `return`
 * keyword. After an operand (`a | b`, `a |= b`, a match pattern `A | B`) it is an operator.
 */
function opensClosure(s: string, at: number, from: number): boolean {
  let k = at - 1;
  while (k >= from && /\s/.test(s[k])) k--;
  if (k < from) return true;
  const prev = s[k];
  if ("=,({;".includes(prev)) return true;
  if (prev === ">") return s[k - 1] === "=";
  return /(?:^|[^A-Za-z0-9_])(?:move|return)$/.test(s.slice(Math.max(from, k - 7), k + 1));
}

/** The index just after the `|` that closes the closure parameter list opened at `at`. */
function endOfClosureParams(s: string, at: number): number {
  if (s[at + 1] === "|") return at + 2;
  let depth = 0;
  let j = at + 1;
  while (j < s.length) {
    const skip = skipLiteralOrComment(s, j);
    if (skip !== -1) {
      j = skip;
      continue;
    }
    const c = s[j];
    if (c === "(" || c === "[" || c === "{") depth++;
    else if (c === ")" || c === "]" || c === "}") depth--;
    else if (c === "|" && depth <= 0) return j + 1;
    j++;
  }
  return s.length;
}

/** Is the `<` at `at` the start of a generic argument list, and not a comparison or a shift? */
function opensGenerics(s: string, at: number): boolean {
  const before = s[at - 1];
  const after = s[at + 1];
  if (after === undefined || /[\s=<]/.test(after)) return false;
  // `Vec<T>`, `fn f<T>` and the turbofish `::<T>` touch the name; a comparison has a space before it.
  return isIdentChar(before) || before === ":";
}

/** Is the word `where` at `at`? */
function isWhereKeyword(s: string, at: number): boolean {
  return s.startsWith("where", at) && !isIdentChar(s[at - 1]) && !isIdentChar(s[at + 5]);
}

/**
 * The index just after the item that starts at `from` (its attributes already read). R2-05: the
 * attribute can mark a whole item or one element of a production list (an enum variant, a struct
 * field, a match arm), so the element's end is found with every bracket counted:
 *  - a `,` or `;` outside every bracket and every generic `<...>` ends it, after the separator;
 *  - a `{` block outside every bracket ends it after its closing brace (a fn, a module, a block arm);
 *  - a `)`, `]` or `}` that closes a list the element sits in ends it before that bracket, which is
 *    left for the production text (the enum's own `}` stays, and so does whatever follows it).
 * Angle brackets count only outside other brackets and only until a `=>` (a match arm guard may
 * compare with `<` or `>`); `->` and `=>` are never angles.
 *
 * R3-03: three shapes that look like a separator or a generic and are neither.
 *  - a `where` clause lists bounds with `,`; they do not end the item, only its `{` or `;` does;
 *  - the parameters of a closure (`|a, b|`) are skipped as one piece;
 *  - a `<` opens generics only when it touches the name before it (`Vec<T>`, `f<T>`, `::<T>`); a
 *    comparison (`a < b`) or a shift (`a << 1`, `a <= b`) is not an angle. This reads rustfmt's
 *    spacing: an unformatted `a<b` is taken as generics, the one shape this scan still guesses.
 */
function endOfItem(s: string, from: number): number {
  let depth = 0;
  let angles = 0;
  let countAngles = true;
  let inWhere = false;
  let j = from;
  while (j < s.length) {
    const skip = skipLiteralOrComment(s, j);
    if (skip !== -1) {
      j = skip;
      continue;
    }
    const c = s[j];
    if (depth > 0) {
      if (c === "(" || c === "[" || c === "{") depth++;
      else if (c === ")" || c === "]" || c === "}") depth--;
      j++;
      continue;
    }
    if (c === ")" || c === "]" || c === "}") return j;
    if (c === "|" && opensClosure(s, j, from)) {
      j = endOfClosureParams(s, j);
      continue;
    }
    if (c === "w" && angles === 0 && isWhereKeyword(s, j)) {
      inWhere = true;
      j += 5;
      continue;
    }
    if (c === "(" || c === "[") {
      depth++;
    } else if ((c === "-" || c === "=") && s[j + 1] === ">") {
      if (c === "=") {
        countAngles = false;
        angles = 0;
      }
      j += 2;
      continue;
    } else if (c === "<" && countAngles && opensGenerics(s, j)) {
      angles++;
    } else if (c === ">" && countAngles && angles > 0) {
      angles--;
    } else if (c === ";" && angles === 0) {
      return j + 1;
    } else if (c === "," && angles === 0 && !inWhere) {
      return j + 1;
    } else if (c === "{") {
      return endOfBlock(s, j);
    }
    j++;
  }
  return s.length;
}

/** The index just after the bracket that closes the `open` bracket at `at` (`[` or `(`). */
function endOfGroup(s: string, at: number): number {
  let depth = 0;
  let j = at;
  while (j < s.length) {
    const skip = skipLiteralOrComment(s, j);
    if (skip !== -1) {
      j = skip;
      continue;
    }
    const c = s[j];
    if (c === "(" || c === "[" || c === "{") depth++;
    else if ((c === ")" || c === "]" || c === "}") && --depth === 0) return j + 1;
    j++;
  }
  return s.length;
}

/** The index of the `}` that closes the block `from` sits in (left unread); the end of the text if none. */
function endOfEnclosingBlock(s: string, from: number): number {
  let depth = 0;
  let j = from;
  while (j < s.length) {
    const skip = skipLiteralOrComment(s, j);
    if (skip !== -1) {
      j = skip;
      continue;
    }
    const c = s[j];
    if (c === "(" || c === "[" || c === "{") depth++;
    else if (c === ")" || c === "]" || c === "}") {
      if (depth === 0) return j;
      depth--;
    }
    j++;
  }
  return s.length;
}

const INNER_TEST_ATTRIBUTE = /^#!\[\s*cfg\s*\(\s*test\s*\)\s*\]/;

/**
 * The Rust text without its test-only items. A door named in a test is not one, and a test module
 * can sit anywhere in a file, so the production code after it must still be read (the old cut at
 * the first `#[cfg(test)]` hid it). A test item that never closes is dropped to the end of the
 * file, the same as the old cut.
 *
 * R2-05: `#![cfg(test)]` is read by the same lexer, so one inside a string or a comment counts for
 * nothing. Before the first item (only comments and other inner attributes above it) it makes the
 * whole file a test module: no production text. Inside an inline module it drops that module's
 * body only.
 */
export function productionText(source: string): string {
  let out = "";
  let i = 0;
  let seenItem = false;
  while (i < source.length) {
    const skip = skipLiteralOrComment(source, i);
    if (skip !== -1) {
      if (source[i] !== "/") seenItem = true;
      out += source.slice(i, skip);
      i = skip;
      continue;
    }
    if (source[i] === "#" && source[i + 1] === "!") {
      const inner = INNER_TEST_ATTRIBUTE.exec(source.slice(i, i + 60));
      if (inner) {
        if (!seenItem) return "";
        i = endOfEnclosingBlock(source, i + inner[0].length);
        continue;
      }
      if (source[i + 2] === "[") {
        const end = endOfGroup(source, i + 2);
        out += source.slice(i, end);
        i = end;
        continue;
      }
    }
    if (source[i] === "#") {
      const attribute = TEST_ATTRIBUTE.exec(source.slice(i, i + 120));
      if (attribute) {
        seenItem = true;
        i = endOfItem(source, i + attribute[0].length);
        continue;
      }
    }
    if (!/\s/.test(source[i])) seenItem = true;
    out += source[i];
    i++;
  }
  return out;
}

/** The bare codes in one Rust file's production text. */
export function extractBareCodes(source: string): string[] {
  const text = productionText(source);
  const found = new Set<string>();
  for (const re of BARE_CODE_RES) {
    for (const m of text.matchAll(re)) found.add(m[1]);
  }
  return [...found].sort();
}

/**
 * Two-way comparison. `missing`: a code the Rust production text returns that the set does not
 * know (it would log as UNMAPPED). `stale`: a set entry with no `"CODE"` literal left in the
 * Rust production text (a rename, a removal or an invented entry).
 */
export function compareBareCodes(
  rustSources: Record<string, string>,
  known: ReadonlySet<string>,
  notErrors: ReadonlyMap<string, string>,
): { found: Set<string>; missing: string[]; stale: string[] } {
  const found = new Set<string>();
  let production = "";
  for (const source of Object.values(rustSources)) {
    for (const code of extractBareCodes(source)) found.add(code);
    production += `${productionText(source)}\n`;
  }
  const missing = [...found].filter((c) => !known.has(c) && !notErrors.has(c)).sort();
  const stale = [...known].filter((c) => !production.includes(`"${c}"`)).sort();
  return { found, missing, stale };
}

describe("BARE_ERROR_CODES sync with the Rust error sites (D-29, plan 35-29)", () => {
  it("has a subject: scans at least 60 Rust files", () => {
    expect(Object.keys(rustModules).length).toBeGreaterThanOrEqual(MIN_SCANNED_RUST_FILES);
  });

  it("every bare code in the Rust production text is in BARE_ERROR_CODES, and no entry is stale", () => {
    const { missing, stale } = compareBareCodes(rustModules, BARE_ERROR_CODES, NOT_ERROR_LITERALS);
    expect({ missing, stale }).toEqual({ missing: [], stale: [] });
  });

  it("the eight codes 35-19 listed ahead of their sites are found in the tree", () => {
    const { found } = compareBareCodes(rustModules, BARE_ERROR_CODES, NOT_ERROR_LITERALS);
    expect(CODES_ADDED_AHEAD.filter((c) => !found.has(c))).toEqual([]);
  });

  it("the non-error literals are really found by the rule (the exclusion list has no dead entry)", () => {
    const { found } = compareBareCodes(rustModules, BARE_ERROR_CODES, NOT_ERROR_LITERALS);
    expect([...NOT_ERROR_LITERALS.keys()].filter((c) => !found.has(c))).toEqual([]);
    expect(NOT_ERROR_LITERALS.size).toBe(22);
  });

  describe("the sync check has teeth", () => {
    const fixture = (body: string) => ({ "/src-tauri/src/fixture.rs": body });
    const none = new Map<string, string>();

    it("reports a code the set does not know", () => {
      const src = `fn f() -> Result<(), String> {\n    return Err("T35_FIXTURE_CODE".into());\n}\n`;
      expect(compareBareCodes(fixture(src), new Set(), none).missing).toEqual(["T35_FIXTURE_CODE"]);
      expect(compareBareCodes(fixture(src), new Set(["T35_FIXTURE_CODE"]), none).missing).toEqual([]);
    });

    it("finds each of the four positions", () => {
      const src = [
        `Err(\n    "T35_ONE"\n)`,
        `x = "T35_TWO".to_string();`,
        `y = String::from("T35_THREE");`,
        `const T35_FOUR: &str = "T35_FOUR_CODE";`,
        `const T35_FIVE: &'static str = "T35_FIVE_CODE";`,
      ].join("\n");
      expect(extractBareCodes(src)).toEqual([
        "T35_FIVE_CODE",
        "T35_FOUR_CODE",
        "T35_ONE",
        "T35_THREE",
        "T35_TWO",
      ]);
    });

    it("reports a set entry with no matching literal as stale", () => {
      const src = `fn f() { let _ = Err("T35_FIXTURE_CODE".into()); }\n`;
      const set = new Set(["T35_FIXTURE_CODE", "T35_FIXTURE_STALE"]);
      expect(compareBareCodes(fixture(src), set, none).stale).toEqual(["T35_FIXTURE_STALE"]);
    });

    it("does not scan a literal after a column-0 #[cfg(test)] line", () => {
      const src = `fn f() {}\n#[cfg(test)]\nmod tests {\n    fn g() { Err("T35_FIXTURE_CODE".into()) }\n}\n`;
      expect(extractBareCodes(src)).toEqual([]);
      expect(compareBareCodes(fixture(src), new Set(["T35_FIXTURE_CODE"]), none).stale).toEqual([
        "T35_FIXTURE_CODE",
      ]);
    });

    // The guard used to cut the file at the FIRST `#[cfg(test)]`. A test module in the middle of a
    // file then hid the production code after it (ssh/server/server_config.rs). It now skips the
    // test ITEMS only and reads every other region.
    describe("every production region is read, only test items are skipped", () => {
      const wrap = (body: string) => `fn first() { let _ = Err("FIRST_CODE".into()); }\n${body}\n`;
      const last = `fn last() { let _ = Err("LAST_CODE".into()); }`;
      const codes = (src: string) => extractBareCodes(src);

      it("reads the production code AFTER a test module in the middle of the file", () => {
        const src = wrap(
          `#[cfg(test)]\nmod tests {\n    fn t() { let _ = Err("TEST_ONLY_CODE".into()); }\n}\n${last}`,
        );
        expect(codes(src)).toEqual(["FIRST_CODE", "LAST_CODE"]);
      });

      it("reads several production regions between several test modules", () => {
        const src = [
          `fn a() { let _ = Err("CODE_A".into()); }`,
          `#[cfg(test)]\nmod one { fn t() { let _ = Err("TEST_ONE".into()); } }`,
          `fn b() { let _ = Err("CODE_B".into()); }`,
          `#[cfg(test)]\nmod two { fn t() { let _ = Err("TEST_TWO".into()); } }`,
          `fn c() { let _ = Err("CODE_C".into()); }`,
        ].join("\n");
        expect(codes(src)).toEqual(["CODE_A", "CODE_B", "CODE_C"]);
      });

      it("braces in strings, raw strings, chars and comments do not end a test module early", () => {
        const src = wrap(
          [
            `#[cfg(test)]`,
            `mod tests {`,
            `    const S: &str = "}";`,
            `    const R: &str = r#"} " }"#;`,
            `    fn t<'a>(x: &'a str) -> &'a str {`,
            `        let _c = '}';`,
            `        let _q = '\\'';`,
            `        // } not a close`,
            `        /* } /* nested } */ still comment } */`,
            `        let _ = Err("TEST_ONLY_CODE".into());`,
            `        x`,
            `    }`,
            `}`,
            last,
          ].join("\n"),
        );
        expect(codes(src)).toEqual(["FIRST_CODE", "LAST_CODE"]);
      });

      it("skips a test item without a body and reads on", () => {
        const src = wrap(`#[cfg(test)]\nuse super::*;\n${last}`);
        expect(codes(src)).toEqual(["FIRST_CODE", "LAST_CODE"]);
      });

      it("skips a test item that has other attributes, and a test const with an array type", () => {
        const src = wrap(
          [
            `#[cfg(test)]`,
            `#[allow(dead_code)]`,
            `fn helper() -> [u8; 2] { let _ = Err("TEST_HELPER".into()); [0; 2] }`,
            `#[cfg(test)]`,
            `const PAIR: [u8; 2] = [1, 2];`,
            last,
          ].join("\n"),
        );
        expect(codes(src)).toEqual(["FIRST_CODE", "LAST_CODE"]);
      });

      it("skips cfg(all(test, ...)) items but reads cfg(not(test)) and cfg(any(test, ...))", () => {
        const src = [
          `#[cfg(all(test, windows))]\nfn only_test() { let _ = Err("ALL_TEST_CODE".into()); }`,
          `#[cfg(not(test))]\nfn prod() { let _ = Err("NOT_TEST_CODE".into()); }`,
          `#[cfg(any(test, windows))]\nfn both() { let _ = Err("ANY_TEST_CODE".into()); }`,
        ].join("\n");
        expect(codes(src)).toEqual(["ANY_TEST_CODE", "NOT_TEST_CODE"]);
      });

      it("an attribute named inside a comment or a string is not a test item", () => {
        const src = [
          `// #[cfg(test)] is how a test module starts`,
          `fn a() { let _ = ("#[cfg(test)]", Err("AFTER_COMMENT_CODE".into())); }`,
          `fn b() { let _ = Err("AFTER_STRING_CODE".into()); }`,
        ].join("\n");
        expect(codes(src)).toEqual(["AFTER_COMMENT_CODE", "AFTER_STRING_CODE"]);
      });

      it("a test module that never closes is skipped to the end, like the old cut", () => {
        const src = wrap(`#[cfg(test)]\nmod tests {\n    fn t() { let _ = Err("TEST_ONLY_CODE".into()); }\n`);
        expect(codes(src)).toEqual(["FIRST_CODE"]);
      });

      it("a file that is a test module as a whole has no production text", () => {
        expect(codes(`#![cfg(test)]\nfn t() { let _ = Err("TEST_ONLY_CODE".into()); }\n`)).toEqual([]);
      });

      // R2-05: a `#[cfg(test)]` on one variant, field or arm marks that element only. It ends at
      // the `,` after it or before the `}` that closes its list, never at the next item's block.
      describe("a test-only element inside a production list skips that element only", () => {
        it("an enum variant: the production enum after the list is read", () => {
          const src = [
            `enum Origin {`,
            `    Real,`,
            `    /// A test override.`,
            `    #[cfg(test)]`,
            `    TestOverride,`,
            `}`,
            ``,
            `/// Why it failed.`,
            `pub enum Refusal { Missing }`,
            `fn refuse() -> Result<(), String> { Err("AFTER_VARIANT_CODE".into()) }`,
          ].join("\n");
          expect(codes(src)).toEqual(["AFTER_VARIANT_CODE"]);
          expect(productionText(src)).toContain("pub enum Refusal { Missing }");
          expect(productionText(src)).not.toContain("TestOverride");
        });

        it("the last variant without a trailing comma ends before the closing brace", () => {
          const src = `enum E {\n    A,\n    #[cfg(test)]\n    Fake\n}\nfn f() { let _ = Err("AFTER_LAST_VARIANT".into()); }\n`;
          expect(codes(src)).toEqual(["AFTER_LAST_VARIANT"]);
          expect(productionText(src)).not.toContain("Fake");
        });

        it("a struct field, including one with a generic type", () => {
          const src = [
            `struct State {`,
            `    #[cfg(test)]`,
            `    probe: HashMap<String, u8>,`,
            `    #[cfg(test)]`,
            `    last: Vec<u8>`,
            `}`,
            `fn f() -> Result<(), String> { Err("AFTER_FIELD_CODE".into()) }`,
          ].join("\n");
          expect(codes(src)).toEqual(["AFTER_FIELD_CODE"]);
          expect(productionText(src)).not.toContain("probe");
        });

        it("a match arm: the following arms of the production match are read", () => {
          const src = [
            `fn f(p: Probe) -> Option<String> {`,
            `    match p {`,
            `        #[cfg(test)]`,
            `        Probe::Fake => None,`,
            `        Probe::Real => return Err("AFTER_ARM_CODE".into()),`,
            `        #[cfg(test)]`,
            `        Probe::Slow(n) if n > 1 => { let _ = Err("TEST_ARM_CODE".into()); None }`,
            `        Probe::Other => Err("LAST_ARM_CODE".into()),`,
            `    }`,
            `}`,
          ].join("\n");
          expect(codes(src)).toEqual(["AFTER_ARM_CODE", "LAST_ARM_CODE"]);
        });

        it("a test fn with generic parameters is still skipped as a whole", () => {
          const src = wrap(
            `#[cfg(test)]\nfn helper<A, B>(a: A, b: B) -> Result<A, B> { let _ = Err("TEST_GENERIC".into()); Ok(a) }\n${last}`,
          );
          expect(codes(src)).toEqual(["FIRST_CODE", "LAST_CODE"]);
        });

        // R3-03: three shapes the end-of-item scan used to misread. Each had no instance in the tree.
        it("a test fn with a where clause of several bounds is skipped as a whole", () => {
          const src = wrap(
            `#[cfg(test)]\nfn helper<T>(t: T) -> T\nwhere\n    T: Clone,\n    T: Default,\n{ let _ = Err("TEST_WHERE_CODE".into()); t }\n${last}`,
          );
          expect(codes(src)).toEqual(["FIRST_CODE", "LAST_CODE"]);
          expect(productionText(src)).not.toContain("TEST_WHERE_CODE");
          const inline = wrap(`#[cfg(test)] fn f<T>() where T: A, T: B { let _ = Err("TEST_WHERE_INLINE".into()); }\n${last}`);
          expect(codes(inline)).toEqual(["FIRST_CODE", "LAST_CODE"]);
        });

        it("a test statement with a closure keeps the comma between the pipes inside the item", () => {
          const src = [
            `fn f() -> Result<(), String> {`,
            `    #[cfg(test)]`,
            `    let probe = |a, b| Err::<(), String>("TEST_CLOSURE_CODE".into());`,
            `    #[cfg(test)]`,
            `    let moved = move |x: Vec<u8>, y: (u8, u8)| x.len() + y.0 as usize;`,
            `    Err("AFTER_CLOSURE_CODE".into())`,
            `}`,
          ].join("\n");
          expect(codes(src)).toEqual(["AFTER_CLOSURE_CODE"]);
          expect(productionText(src)).not.toContain("TEST_CLOSURE_CODE");
          expect(productionText(src)).not.toContain("moved");
        });

        it("a test statement that compares with < does not swallow the production code after it", () => {
          const src = [
            `fn f(a: u8, b: u8) -> Result<(), String> {`,
            `    #[cfg(test)]`,
            `    let ok = a < b;`,
            `    if a == b { return Err("AFTER_COMPARE_CODE".into()); }`,
            `    #[cfg(test)]`,
            `    let shifted = a << 1 <= b;`,
            `    Err("LAST_COMPARE_CODE".into())`,
            `}`,
          ].join("\n");
          expect(codes(src)).toEqual(["AFTER_COMPARE_CODE", "LAST_COMPARE_CODE"]);
          expect(productionText(src)).not.toContain("let ok");
        });

        it("generics still count as angles: a struct field and a turbofish", () => {
          const src = [
            `struct S {`,
            `    #[cfg(test)]`,
            `    map: HashMap<String, Vec<u8>>,`,
            `}`,
            `fn f() -> Result<(), String> {`,
            `    #[cfg(test)]`,
            `    let v = Vec::<(u8, u8)>::new();`,
            `    Err("AFTER_GENERIC_CODE".into())`,
            `}`,
          ].join("\n");
          expect(codes(src)).toEqual(["AFTER_GENERIC_CODE"]);
          expect(productionText(src)).not.toContain("HashMap");
          expect(productionText(src)).not.toContain("Vec::<");
        });

        it("the real tree: ssh/mod.rs keeps the enum after its test-only variant", () => {
          const source = rustModules["/src-tauri/src/ssh/mod.rs"];
          expect(source).toMatch(/#\[cfg\(test\)\]\s*TestOverride,/);
          const text = productionText(source);
          expect(text).toContain("pub enum DataRootRefusal");
          expect(text).not.toMatch(/\bTestOverride,/);
        });
      });

      it("a #![cfg(test)] inside a string or a comment does not empty the file", () => {
        const src = [
          `const DOC: &str = "`,
          `#![cfg(test)]`,
          `";`,
          `// #![cfg(test)]`,
          `fn f() { let _ = Err("AFTER_INNER_TEXT".into()); }`,
        ].join("\n");
        expect(codes(src)).toEqual(["AFTER_INNER_TEXT"]);
      });

      it("a #![cfg(test)] after comments and other inner attributes still marks the whole file", () => {
        const src = `//! Test helpers.\n#![allow(dead_code)]\n#![cfg(test)]\nfn t() { let _ = Err("TEST_ONLY_CODE".into()); }\n`;
        expect(codes(src)).toEqual([]);
      });

      it("a #![cfg(test)] at the top of an inline module drops that module only", () => {
        const src = wrap(
          `mod helpers {\n    #![cfg(test)]\n    fn t() { let _ = Err("TEST_ONLY_CODE".into()); }\n}\n${last}`,
        );
        expect(codes(src)).toEqual(["FIRST_CODE", "LAST_CODE"]);
      });

      it("the stale check reads the same regions: a literal only inside a test module is stale", () => {
        const src = `fn a() {}\n#[cfg(test)]\nmod tests { fn t() { let _ = "ONLY_IN_TESTS"; } }\nfn z() {}\n`;
        expect(compareBareCodes(fixture(src), new Set(["ONLY_IN_TESTS"]), none).stale).toEqual(["ONLY_IN_TESTS"]);
      });

      it("the stale check keeps a code that lives in a production region after a test module", () => {
        const src = `#[cfg(test)]\nmod tests {}\nfn z() { let _ = Err("AFTER_TESTS".into()); }\n`;
        expect(compareBareCodes(fixture(src), new Set(["AFTER_TESTS"]), none).stale).toEqual([]);
      });
    });

    it("does not scan a literal in a non-error position", () => {
      expect(extractBareCodes(`let x = "T35_FIXTURE_CODE";\nlog("T35_FIXTURE_CODE");`)).toEqual([]);
    });

    it("does not count an excluded non-error literal as missing", () => {
      const src = `const MARK: &str = "T35_MARKER";`;
      const notErrors = new Map([["T35_MARKER", "marker"]]);
      expect(compareBareCodes(fixture(src), new Set(), notErrors).missing).toEqual([]);
    });
  });
});
