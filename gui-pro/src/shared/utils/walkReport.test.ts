import { describe, it, expect, beforeEach } from "vitest";
import i18n from "../i18n";
import ru from "../i18n/locales/ru.json";
import en from "../i18n/locales/en.json";
import type { ConfigSummary } from "../hooks/useConfigList";
import {
  WALK_REASON_I18N,
  buildWalkReportDetail,
  distinctServerCount,
  walkReasonKey,
  type WalkReport,
} from "./walkReport";

// The twelve stable codes `session_override::walk_step_reason` can write (plan 36-12, 38-07, 43.1-02).
const REASON_CODES = [
  "no-answer",
  "server-unreachable",
  "no-traffic",
  "auth-failed",
  "certificate-failed",
  "adapter-failed",
  "protection-failed",
  "profile-missing",
  "profile-invalid",
  "profile-password-missing",
  "profile-endpoint-changed",
  "other",
];

function config(id: string, name: string): ConfigSummary {
  return {
    id,
    name,
    host: `${id}.example`,
    display_host: `${id}.example`,
    user: "u",
    path: `C:/data/configs/${id}.toml`,
    order: 0,
    last_used: false,
  };
}

function leaf(tree: unknown, dotted: string): unknown {
  return dotted.split(".").reduce<unknown>((node, part) => (node as Record<string, unknown> | undefined)?.[part], tree);
}

describe("walkReport", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
  });

  describe("distinctServerCount", () => {
    it("counts a server tried twice (its HTTP/2 attempt plus a later step) once", () => {
      const report: WalkReport = {
        exhausted: true,
        origin_id: "a",
        steps: [
          { config_id: "a", http2: false, reason: "no-answer" },
          { config_id: "b", http2: true, reason: "no-answer" },
          { config_id: "b", http2: false, reason: "no-traffic" },
        ],
      };
      expect(distinctServerCount(report)).toBe(2);
    });

    it("counts servers that are no longer in the list one by one, and zero for no steps", () => {
      expect(
        distinctServerCount({
          exhausted: true,
          origin_id: null,
          steps: [
            { config_id: null, http2: false, reason: "profile-missing" },
            { config_id: null, http2: false, reason: "profile-missing" },
          ],
        }),
      ).toBe(2);
      expect(distinctServerCount({ exhausted: true, origin_id: null, steps: [] })).toBe(0);
    });
  });

  describe("reason codes", () => {
    it("maps every one of the eleven codes to a key that exists in both ru.json and en.json", () => {
      for (const code of REASON_CODES) {
        const key = WALK_REASON_I18N[code];
        expect(key, code).toBeTruthy();
        expect(typeof leaf(ru, key), `${code} in ru`).toBe("string");
        expect(typeof leaf(en, key), `${code} in en`).toBe("string");
      }
      expect(Object.keys(WALK_REASON_I18N).sort()).toEqual([...REASON_CODES].sort());
    });

    it("maps an unknown code, even an inherited property name, to the generic reason", () => {
      expect(walkReasonKey("brand-new-code")).toBe("failover.reason.other");
      expect(walkReasonKey("constructor")).toBe("failover.reason.other");
      expect(walkReasonKey("")).toBe("failover.reason.other");
    });
  });

  describe("buildWalkReportDetail", () => {
    it("returns an empty string for a report with no steps", () => {
      const detail = buildWalkReportDetail(
        { exhausted: true, origin_id: null, steps: [] },
        [config("a", "Германия")],
        i18n.t,
      );
      expect(detail).toBe("");
    });

    it("writes one line per step in walk order and never shows the raw code", () => {
      const detail = buildWalkReportDetail(
        {
          exhausted: true,
          origin_id: "a",
          steps: [
            { config_id: "b", http2: true, reason: "brand-new-code" },
            { config_id: "a", http2: false, reason: "certificate-failed" },
          ],
        },
        [config("a", "Германия"), config("b", "Польша")],
        i18n.t,
      );
      expect(detail).toBe("Польша (HTTP/2) — неизвестная ошибка\nГермания — ошибка сертификата");
      expect(detail).not.toContain("brand-new-code");
    });

    // E-06: a server skipped because its password is not on this computer is a skipped candidate,
    // not a server failure; the line says so in both languages.
    it("names a skipped server without a password, in both languages", () => {
      expect(walkReasonKey("profile-password-missing")).toBe("failover.reason.profile_password_missing");
      const report: WalkReport = {
        exhausted: true,
        origin_id: "a",
        steps: [{ config_id: "a", http2: false, reason: "profile-password-missing" }],
      };
      expect(buildWalkReportDetail(report, [config("a", "Германия")], i18n.t)).toBe(
        "Германия — пароль не найден на этом компьютере",
      );
      i18n.changeLanguage("en");
      expect(buildWalkReportDetail(report, [config("a", "Berlin")], i18n.t)).toBe(
        "Berlin — password not on this computer",
      );
    });

    it("follows the language", () => {
      i18n.changeLanguage("en");
      const detail = buildWalkReportDetail(
        {
          exhausted: true,
          origin_id: "a",
          steps: [
            { config_id: "a", http2: false, reason: "auth-failed" },
            { config_id: "gone", http2: false, reason: "no-answer" },
          ],
        },
        [config("a", "Berlin")],
        i18n.t,
      );
      expect(detail).toBe(
        "Berlin — wrong login or password\nRemoved server — the server did not answer within 5 seconds",
      );
    });
  });
});
