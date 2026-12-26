import { describe, it, expect } from "vitest";
import {
  sanitizeLogMessage,
  redactCredentialShapes,
  redactSecretValue,
  redactSecretValues,
  MAX_LOG_LEN,
} from "./sanitizeLogMessage";

/**
 * SAFETY-02 / D-29 (T-04-16): the shared frontend log-sanitizer must strip
 * credential-shaped substrings across multiple secret shapes and truncate.
 * These tests assert the secret VALUE is absent from the output — they fail on
 * a no-op passthrough (the bug we are closing) and pass once redaction runs.
 */
const SECRET = "S3cr3tP@ss";

describe("sanitizeLogMessage", () => {
  it("redacts password = \"...\" (quoted, spaced)", () => {
    const out = sanitizeLogMessage(`password = "${SECRET}"`);
    expect(out).not.toContain(SECRET);
    expect(out).toContain("password");
    expect(out).toContain("[redacted]");
  });

  it("redacts password: \"...\" (colon separator)", () => {
    const out = sanitizeLogMessage(`password: "${SECRET}"`);
    expect(out).not.toContain(SECRET);
  });

  it("redacts an unquoted bare password value", () => {
    const out = sanitizeLogMessage(`invalid password=${SECRET} at line 3`);
    expect(out).not.toContain(SECRET);
    // surrounding diagnostic context survives
    expect(out).toContain("at line 3");
  });

  it("redacts mixed-case and prefixed keys (Password, vpnPassword, newPassword)", () => {
    for (const key of ["Password", "vpnPassword", "newPassword", "VpnPassword", "new_password"]) {
      const out = sanitizeLogMessage(`${key}="${SECRET}"`);
      expect(out, `key=${key}`).not.toContain(SECRET);
    }
  });

  it("redacts the `password value: <secret>` Rust-error phrasing", () => {
    // The backend rejects with `invalid password value: <pw>` — there is a
    // descriptive word ("value") between the key and the colon.
    const out = sanitizeLogMessage(`invalid password value: ${SECRET}`);
    expect(out).not.toContain(SECRET);
    expect(out).toContain("invalid password");
  });

  it("redacts a JSON payload {\"password\":\"...\"}", () => {
    const out = sanitizeLogMessage(`backend rejected {"password":"${SECRET}"}`);
    expect(out).not.toContain(SECRET);
  });

  it("redacts a single-quoted value", () => {
    const out = sanitizeLogMessage(`password = '${SECRET}'`);
    expect(out).not.toContain(SECRET);
  });

  it("passes a non-secret message through unchanged (under the limit)", () => {
    const msg = "SSH_EXPORT_FAILED exit=1";
    expect(sanitizeLogMessage(msg)).toBe(msg);
  });

  it("truncates an over-long message to MAX_LOG_LEN", () => {
    const long = "x".repeat(MAX_LOG_LEN + 50);
    expect(sanitizeLogMessage(long)).toHaveLength(MAX_LOG_LEN);
  });

  it("redacts even when the secret sits inside an over-long dump (no leak after truncation)", () => {
    // Secret early, then long tail — redaction runs BEFORE truncation, so the
    // value never reaches the (truncated) output regardless of length.
    const dump = `password="${SECRET}" ` + "detail ".repeat(40);
    const out = sanitizeLogMessage(dump);
    expect(out).not.toContain(SECRET);
    expect(out.length).toBeLessThanOrEqual(MAX_LOG_LEN);
  });

  it("returns empty string for empty / non-string input", () => {
    expect(sanitizeLogMessage("")).toBe("");
    // @ts-expect-error — defensive guard against a non-string slipping in
    expect(sanitizeLogMessage(undefined)).toBe("");
  });
});

// ═══════════════════════════════════════════════════════
// G-32-12 — shape redaction and truncation are separable
// ═══════════════════════════════════════════════════════

describe("redactCredentialShapes", () => {
  it("redacts the same shapes as sanitizeLogMessage but does NOT truncate", () => {
    const dump = `password="${SECRET}" ` + "detail ".repeat(40);
    const out = redactCredentialShapes(dump);
    expect(out).not.toContain(SECRET);
    // The whole point of splitting it out: the copied error detail keeps the
    // whole redacted text and must not be clamped to the log-line cap of 80.
    expect(out.length).toBeGreaterThan(MAX_LOG_LEN);
  });

  it("returns empty string for empty / non-string input", () => {
    expect(redactCredentialShapes("")).toBe("");
    // @ts-expect-error — defensive guard against a non-string slipping in
    expect(redactCredentialShapes(undefined)).toBe("");
  });
});

// ═══════════════════════════════════════════════════════
// MR3-04 (D-07/D-08): ssh/sanitize.rs::validate_vpn_password allows `;` and
// `,` inside a VPN password, but the FE scrubber's bare-token VALUE class used
// to stop at those characters, so a password like `Ab;cd,ef!` only had its
// leading fragment `Ab` redacted and `;cd,ef!` leaked into the activity log.
// ═══════════════════════════════════════════════════════

describe("MR3-04: separators inside a password", () => {
  const SEMI_COMMA_SECRET = "Ab;cd,ef!";

  it("D-07: sanitizeLogMessage leaves no fragment of a `;`/`,`-bearing password", () => {
    const out = sanitizeLogMessage(`auth failed: password: ${SEMI_COMMA_SECRET}`);
    expect(out).not.toContain(SEMI_COMMA_SECRET);
    expect(out).not.toContain(";cd");
    expect(out).not.toContain(",ef!");
    expect(out).not.toContain("cd,ef");
    expect(out).toContain("[redacted]");
  });

  it("D-07: redactCredentialShapes masks the whole value and keeps trailing words", () => {
    const out = redactCredentialShapes(`password=${SEMI_COMMA_SECRET} next words stay`);
    expect(out).toBe("password=[redacted] next words stay");
  });

  it("D-08: a long English error with no credential key passes through unchanged", () => {
    const longEnglish =
      "Deploy failed: the server returned an unexpected response while restarting the service; " +
      "check the firewall, the disk space, and the systemd journal, then retry the operation " +
      "from the control panel …";
    expect(redactCredentialShapes(longEnglish)).toBe(longEnglish);
  });

  it("D-07 trade-off: a field glued to the password with no space is swallowed, not leaked", () => {
    // Recorded decision (WR-01, 03-REVIEW.md): allowing `;`/`,` inside the secret VALUE
    // means a log line that joins the next key=value pair directly onto the password with
    // NO separating whitespace loses that adjacent field too — this is the accepted
    // trade-off (over-redaction over leakage), not a bug.
    const out = redactCredentialShapes("password=Ab;cd,ef!,port=22");
    expect(out).not.toContain("Ab;cd,ef!");
    expect(out).not.toContain("port=22");
  });
});

describe("redactSecretValue", () => {
  it("scrubs a known secret out of free prose that has no key=value shape", () => {
    // The gap identity-redaction exists to close: no `:` or `=`, so the
    // shape-based redactor cannot see it.
    const prose = `authentication with password ${SECRET} failed`;
    expect(redactCredentialShapes(prose)).toContain(SECRET);
    expect(redactSecretValue(prose, SECRET)).not.toContain(SECRET);
  });

  it("scrubs EVERY occurrence, not just the first", () => {
    const out = redactSecretValue(`${SECRET} and again ${SECRET}`, SECRET);
    expect(out).not.toContain(SECRET);
  });

  it("leaks neither the value nor its length", () => {
    const out = redactSecretValue(`tried ${SECRET} once`, SECRET);
    expect(out).not.toContain(SECRET);
    expect(out).toBe("tried [redacted] once");
  });

  it("leaves the message alone when there is no secret to scrub", () => {
    expect(redactSecretValue("SSH_TIMEOUT|10.0.0.1", undefined)).toBe("SSH_TIMEOUT|10.0.0.1");
    expect(redactSecretValue("SSH_TIMEOUT|10.0.0.1", null)).toBe("SSH_TIMEOUT|10.0.0.1");
    expect(redactSecretValue("SSH_TIMEOUT|10.0.0.1", "")).toBe("SSH_TIMEOUT|10.0.0.1");
  });

  it("ignores a too-short secret instead of shredding the message into markers", () => {
    // A 1-2 char "secret" would match almost everywhere; replacing it globally
    // would destroy the log line for no security gain.
    expect(redactSecretValue("SSH_TIMEOUT|10.0.0.1", "1")).toBe("SSH_TIMEOUT|10.0.0.1");
    expect(redactSecretValue("SSH_TIMEOUT|10.0.0.1", "10")).toBe("SSH_TIMEOUT|10.0.0.1");
  });

  it("returns empty string for empty / non-string input", () => {
    expect(redactSecretValue("", SECRET)).toBe("");
    // @ts-expect-error — defensive guard against a non-string slipping in
    expect(redactSecretValue(undefined, SECRET)).toBe("");
  });
});

describe("redactSecretValues", () => {
  // IN-27 (whole-phase review): a server can echo a typed host in another case, and a JSON
  // error body carries a password with its quotes and backslashes escaped.
  it("removes a typed value echoed in another case", () => {
    const out = redactSecretValues("connect to VPN.Example.NET failed", ["vpn.example.net"]);
    expect(out).not.toMatch(/vpn\.example\.net/i);
    expect(out).toContain("failed");
  });

  it("removes the JSON-escaped form of a typed value", () => {
    const secret = 'pa"ss\\word';
    const body = JSON.stringify({ error: `bad password ${secret}` });
    const out = redactSecretValues(body, [secret]);
    expect(out).not.toContain(JSON.stringify(secret).slice(1, -1));
    expect(out).toContain("bad password");
  });

  it("removes every listed secret from the text", () => {
    const out = redactSecretValues("a hunter2pw b Tr0ub4dor c", ["hunter2pw", "Tr0ub4dor"]);
    expect(out).not.toContain("hunter2pw");
    expect(out).not.toContain("Tr0ub4dor");
    expect(out.startsWith("a ")).toBe(true);
  });

  it("removes overlapping secrets longest first so no tail of the longer one survives", () => {
    const out = redactSecretValues("x abcdef y", ["abc", "abcdef"]);
    expect(out).not.toContain("def");
    expect(out).toBe("x [redacted] y");
  });

  it("is order independent for overlapping secrets", () => {
    expect(redactSecretValues("x abcdef y", ["abcdef", "abc"])).toBe("x [redacted] y");
  });

  it("ignores empty, null, undefined, under-3-character and duplicate secrets", () => {
    expect(redactSecretValues("a ab abc b", [undefined, null, "", "ab"])).toBe("a ab abc b");
    expect(redactSecretValues("a abc b", ["abc", "abc"])).toBe("a [redacted] b");
  });

  it("returns the input for an absent list and an empty string for empty or non-string raw", () => {
    expect(redactSecretValues("a abc b", undefined)).toBe("a abc b");
    expect(redactSecretValues("", ["abc"])).toBe("");
    // @ts-expect-error — defensive guard against a non-string slipping in
    expect(redactSecretValues(undefined, ["abc"])).toBe("");
  });
});

describe("credential keys passwd and pwd (WR-10)", () => {
  it.each(["passwd: x1y2z3", "pwd=x1y2z3", "new_passwd = x1y2z3", "vpnPwd: x1y2z3"])(
    "redacts the value in %s",
    (text) => {
      const out = redactCredentialShapes(`login failed ${text} end`);
      expect(out).not.toContain("x1y2z3");
      expect(out).toContain("[redacted]");
      expect(out).toContain("login failed");
    },
  );
});

describe("sanitizeLogMessage truncation", () => {
  it("never leaves a lone UTF-16 surrogate at the cap", () => {
    const out = sanitizeLogMessage("a".repeat(MAX_LOG_LEN - 1) + "😀 tail");
    expect(out).toBe("a".repeat(MAX_LOG_LEN - 1));
    expect(out).toHaveLength(MAX_LOG_LEN - 1);
    expect(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])/.test(out)).toBe(false);
  });

  it("keeps a whole surrogate pair that fits under the cap", () => {
    const text = "a".repeat(MAX_LOG_LEN - 2) + "😀";
    expect(sanitizeLogMessage(text)).toBe(text);
  });
});
