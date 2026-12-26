// Phase 13 / Plan 13-02 (Wave 1) — GREEN tests for the per-kind copy map.
//
// The 3 `it` names are inherited VERBATIM from the Wave-0 (13-01) `it.todo` scaffold so the plan's
// intent stays traceable. They lock the notificationCopy contract: exactly the 7 outcome kinds
// (no 2 transient states, D-01), each with an icon/color/title/body, and colours that resolve to
// design-system tokens rather than hardcoded hex (CLAUDE.md).
import { describe, it, expect } from "vitest";
import {
  CheckCircle2,
  RefreshCw,
  AlertTriangle,
  ArrowRightLeft,
  Power,
  Ban,
  Info,
  ShieldAlert,
  ShieldCheck,
  Wifi,
  WifiOff,
} from "lucide-react";
import {
  notificationCopy,
  buildBody,
  getNotificationCopy,
  getPlateActions,
  plateCloseCopy,
  plateNoteCopy,
  plateNoteColor,
  knownPlateNotes,
} from "./notificationCopy";

const EXPECTED_KINDS = [
  "connected",
  "connectionError",
  "reconnecting",
  "recovering",
  "autoSwitched",
  "autoConnected",
  "disconnected",
  // 13-10 (§A): the FE-only START kind, fired directly by the Rust setter (NOT the pure decider) the
  // moment a deliberate auto-switch begins, so the owner SEES «Переключение…» before the terminal
  // «Переключено автоматически» replaces it.
  "switching",
  // Phase 22 UAT: the FE-only VOLUNTARY save-and-reconnect start kind. Split from `reconnecting` so a
  // deliberate settings save no longer shows its link-drop body «Связь прервалась — идёт восстановление».
  "applyingSettings",
  // Part B (cancel notification): a USER CANCEL of an in-flight connect — «Подключение отменено». A
  // DIFFERENT event from `disconnected` (owner requirement); fired by the pure Rust decider
  // (NotifyKind::Cancelled) when the FE-raised `pending_cancel` intent is set on a terminal Disconnected.
  "cancelled",
  // Owner UAT 2026-10-28: the information plate of an in-session switch to HTTP/2.
  "http2Switched",
  // Phase 40 (D-12): the hold started / ended by recovery. Fired straight by the Rust `set_held`
  // edges, never by the pure decider.
  "connectionHeld",
  "connectionRestored",
  // Phase 41 (D-36): the hotspot of Windows was to share the VPN and does not.
  "hotspotDirect",
  "hotspotBlocked",
  "hotspotHindered",
  "hotspotUnable",
  "hotspotOff",
] as const;

describe("notificationCopy", () => {
  it("maps all 7 production kinds to icon/color/title/body", () => {
    // The 7 outcome kinds PLUS the 13-10 `switching` start kind — no more, no fewer.
    expect(Object.keys(notificationCopy).sort()).toEqual([...EXPECTED_KINDS].sort());

    // Each entry is well-formed: a Lucide icon component, a colour token, a non-empty title, and a
    // body builder that interpolates the live config display name.
    for (const kind of EXPECTED_KINDS) {
      const entry = notificationCopy[kind];
      // Lucide icons are forwardRef components — a renderable (function or forwardRef object).
      expect(["function", "object"]).toContain(typeof entry.icon);
      expect(entry.icon).toBeTruthy();
      expect(entry.iconColor.length).toBeGreaterThan(0);
      // 13-07: title/body are now per-language ({ ru, en }); both languages must be present.
      expect(entry.title.ru.length).toBeGreaterThan(0);
      expect(entry.title.en.length).toBeGreaterThan(0);
      expect(typeof entry.body.ru).toBe("function");
      expect(typeof entry.body.en).toBe("function");
    }

    // Spot-check the icon assignment + Russian title copy against the story surface (D-25).
    expect(notificationCopy.connected.icon).toBe(CheckCircle2);
    expect(notificationCopy.connected.title.ru).toBe("Подключено");
    expect(notificationCopy.connectionError.icon).toBe(AlertTriangle);
    expect(notificationCopy.reconnecting.icon).toBe(RefreshCw);
    expect(notificationCopy.recovering.icon).toBe(RefreshCw);
    expect(notificationCopy.autoSwitched.icon).toBe(ArrowRightLeft);
    expect(notificationCopy.autoConnected.icon).toBe(Power);
    // NEW «Отключено» entry the story lacked (Power icon, muted colour).
    expect(notificationCopy.disconnected.icon).toBe(Power);
    expect(notificationCopy.disconnected.title.ru).toBe("Отключено");
    // 13-10 (§A): the `switching` START kind — ArrowRightLeft + warning colour (mirrors autoSwitched),
    // bilingual «Переключение…» / "Switching…", and a start body with NO config-name interpolation.
    expect(notificationCopy.switching.icon).toBe(ArrowRightLeft);
    expect(notificationCopy.switching.iconColor).toBe("var(--color-status-warning)");
    expect(notificationCopy.switching.title.ru).toBe("Переключение…");
    expect(notificationCopy.switching.title.en).toBe("Switching…");
    // The start body is name-independent (the target is not yet chosen); passing a name changes nothing.
    // Review #6 (owner): the body is NEUTRAL — the kind fires for the MANUAL switch too, where «Связь
    // ухудшилась» would falsely claim the link degraded — AND IMPERSONAL (no first-person «я»): the plate
    // never speaks as a person, so «Переключаю сервер…» → «Переход на другой сервер».
    expect(buildBody("switching", "любой сервер", "ru")).toBe("Переход на другой сервер");
    expect(buildBody("switching", "any server", "en")).toBe("Moving to another server");

    // Phase 22 UAT: the `applyingSettings` START kind — the voluntary save-and-reconnect plate. Same
    // RefreshCw + warning family as `reconnecting`, bilingual «Переподключение» / "Reconnecting", but a
    // body that says the SAVE succeeded — NOT the involuntary «Связь прервалась …». Name-independent.
    expect(notificationCopy.applyingSettings.icon).toBe(RefreshCw);
    expect(notificationCopy.applyingSettings.iconColor).toBe("var(--color-status-warning)");
    expect(notificationCopy.applyingSettings.title.ru).toBe("Переподключение");
    expect(notificationCopy.applyingSettings.title.en).toBe("Reconnecting");
    expect(buildBody("applyingSettings", "любой сервер", "ru")).toBe("Настройки применены — переподключение");
    expect(buildBody("applyingSettings", "any server", "en")).toBe("Settings applied — reconnecting");

    // Part B (cancel notification): the `cancelled` kind — «Подключение отменено» / "Connection
    // cancelled", NEUTRAL (Ban icon + muted colour, like `disconnected`), name-independent body.
    expect(notificationCopy.cancelled.icon).toBe(Ban);
    expect(notificationCopy.cancelled.iconColor).toBe("var(--color-text-muted)");
    expect(notificationCopy.cancelled.title.ru).toBe("Подключение отменено");
    expect(notificationCopy.cancelled.title.en).toBe("Connection cancelled");
    // Body is name-independent (the connect was aborted); passing a name changes nothing.
    expect(buildBody("cancelled", "Германия", "ru")).toBe("Соединение не установлено");
    expect(buildBody("cancelled", "Germany", "en")).toBe("No connection was established");

    // Bodies interpolate the live config display name (never a hardcoded fixture, never a password).
    expect(buildBody("connected", "Германия — Frankfurt", "ru")).toContain("Германия — Frankfurt");
    expect(buildBody("connectionError", "Нидерланды", "ru")).toContain("Нидерланды");
    expect(buildBody("autoSwitched", "Швеция", "ru")).toContain("Швеция");
  });

  it("is bilingual (13-07): en titles/bodies differ from ru, name still interpolated", () => {
    // Russian is primary; English mirrors it. Titles must be the English words, and the body still
    // interpolates the live config display name in either language (D-29 — display name only).
    expect(getNotificationCopy("connected", "en").title).toBe("Connected");
    expect(getNotificationCopy("connected", "ru").title).toBe("Подключено");
    expect(getNotificationCopy("disconnected", "en").title).toBe("Disconnected");
    expect(getNotificationCopy("autoConnected", "en").title).toBe("Auto-connect on launch");
    // icon/colour are language-independent.
    expect(getNotificationCopy("connected", "en").icon).toBe(CheckCircle2);
    expect(getNotificationCopy("connected", "ru").icon).toBe(CheckCircle2);
    // Bodies: the name is interpolated in both languages.
    expect(buildBody("connected", "Sweden", "en")).toContain("Sweden");
    expect(buildBody("autoConnected", "Germany", "en")).toContain("Germany");
    // en body differs from ru body for the same kind+name (real translation, not a passthrough).
    expect(buildBody("connected", "X", "en")).not.toBe(buildBody("connected", "X", "ru"));
  });

  it("carries the × close label/tooltip pair in both languages (review #11)", () => {
    // The plate's close affordance copy lives with the kind map so the pair cannot drift; the
    // Russian pair doubles as the ConnectionToast defaults (Storybook/card usages unchanged).
    expect(plateCloseCopy.ru).toEqual({ label: "Закрыть уведомление", tooltip: "Закрыть" });
    expect(plateCloseCopy.en).toEqual({ label: "Close notification", tooltip: "Close" });
  });

  it("does NOT contain connecting or disconnecting entries (D-01 drops the 2 transient states)", () => {
    expect(notificationCopy).not.toHaveProperty("connecting");
    expect(notificationCopy).not.toHaveProperty("disconnecting");
  });

  it("colors resolve to --color-status-* / --color-text-muted tokens, no hardcoded hex", () => {
    const HEX = /#[0-9a-fA-F]{3,8}/;
    for (const kind of EXPECTED_KINDS) {
      const color = notificationCopy[kind].iconColor;
      // Every colour is a CSS var() referencing a design-system token, never a literal hex.
      expect(color).toMatch(/^var\(--color-(status-(connected|warning|error|info)|text-muted)\)$/);
      expect(color).not.toMatch(HEX);
    }
  });
});

describe("plateNoteCopy (Phase 36, D-11 / D-15 / D-17)", () => {
  it("carries exactly the five wire keys, each in ru and en", () => {
    expect(Object.keys(plateNoteCopy).sort()).toEqual(
      ["dnsMissing", "dnsRouterFilterBypassed", "failoverExhausted", "http2Fallback", "killswitchKept"].sort(),
    );
    for (const note of Object.values(plateNoteCopy)) {
      expect(note.ru.length).toBeGreaterThan(0);
      expect(note.en.length).toBeGreaterThan(0);
    }
  });

  it("says Kill Switch was kept on, in both languages (D-11)", () => {
    expect(plateNoteCopy.killswitchKept.ru).toBe("Kill Switch оставлен включённым");
    expect(plateNoteCopy.killswitchKept.en).toBe("Kill Switch kept on");
  });

  it("says the connection moved to HTTP/2 because HTTP/3 did not answer, in both languages (G-36-2)", () => {
    expect(plateNoteCopy.http2Fallback.ru).toBe("Переподключено по HTTP/2: HTTP/3 не отвечал");
    expect(plateNoteCopy.http2Fallback.en).toBe("Reconnected over HTTP/2: HTTP/3 did not answer");
    expect(plateNoteColor.http2Fallback).toBe("var(--color-text-muted)");
  });

  it("never shows a wire key as copy", () => {
    for (const [key, note] of Object.entries(plateNoteCopy)) {
      expect(note.ru).not.toContain(key);
      expect(note.en).not.toContain(key);
    }
  });
});

describe("knownPlateNotes (T-36-29)", () => {
  it("keeps the known keys in order, a warning first", () => {
    expect(knownPlateNotes(["killswitchKept", "http2Fallback"])).toEqual(["killswitchKept", "http2Fallback"]);
    expect(knownPlateNotes(["killswitchKept", "dnsMissing"])).toEqual(["dnsMissing", "killswitchKept"]);
  });

  it("knows the HTTP/2 fallback key", () => {
    expect(knownPlateNotes(["http2Fallback"])).toEqual(["http2Fallback"]);
  });

  it("drops unknown keys and non-string entries", () => {
    expect(knownPlateNotes(["somethingNew", 7, null, "dnsMissing"])).toEqual(["dnsMissing"]);
  });

  it("returns an empty list for a missing or non-array value", () => {
    expect(knownPlateNotes(undefined)).toEqual([]);
    expect(knownPlateNotes(null)).toEqual([]);
    expect(knownPlateNotes("killswitchKept")).toEqual([]);
  });

  it("keeps at most two notes and drops repeats, and the cut never takes the warning", () => {
    expect(
      knownPlateNotes(["killswitchKept", "killswitchKept", "dnsMissing", "dnsRouterFilterBypassed"]),
    ).toEqual(["dnsMissing", "killswitchKept"]);
    expect(knownPlateNotes(["killswitchKept", "http2Fallback", "dnsMissing"])).toEqual([
      "dnsMissing",
      "killswitchKept",
    ]);
    expect(knownPlateNotes(["killswitchKept", "http2Fallback", "dnsRouterFilterBypassed"])).toEqual([
      "killswitchKept",
      "http2Fallback",
    ]);
  });
});

describe("the HTTP/2 switch plate (owner UAT 2026-10-28)", () => {
  it("words the switch as calm information with the server's name", () => {
    expect(notificationCopy.http2Switched.icon).toBe(Info);
    expect(notificationCopy.http2Switched.iconColor).toBe("var(--color-status-info)");
    expect(getNotificationCopy("http2Switched", "ru").title).toBe("Переключено на HTTP/2");
    expect(getNotificationCopy("http2Switched", "en").title).toBe("Switched to HTTP/2");
    expect(buildBody("http2Switched", "Германия", "ru")).toBe(
      "«Германия» работает по HTTP/2: HTTP/3 был нестабилен",
    );
    expect(buildBody("http2Switched", "Germany", "en")).toBe(
      '"Germany" now runs over HTTP/2: HTTP/3 was unstable',
    );
  });
});

describe("hold plates (Phase 40, D-12 / S3)", () => {
  it("says the hold in the approved wording, in both languages, with a Disconnect action", () => {
    const held = notificationCopy.connectionHeld;
    expect(held.icon).toBe(ShieldAlert);
    expect(held.iconColor).toBe("var(--color-status-warning)");
    expect(held.title.ru).toBe("Нет связи с сервером");
    expect(held.title.en).toBe("No connection to the server");
    expect(buildBody("connectionHeld", "", "ru")).toBe("Kill Switch закрыл интернет");
    expect(buildBody("connectionHeld", "", "en")).toBe("Kill Switch closed the internet");
    expect(getPlateActions("connectionHeld", "ru")).toEqual([{ id: "disconnect", label: "Отключить" }]);
    expect(getPlateActions("connectionHeld", "en")).toEqual([{ id: "disconnect", label: "Disconnect" }]);
  });

  it("says the recovery in the approved wording, with no action", () => {
    const restored = notificationCopy.connectionRestored;
    expect(restored.icon).toBe(ShieldCheck);
    expect(restored.iconColor).toBe("var(--color-status-connected)");
    expect(restored.title.ru).toBe("Связь восстановлена");
    expect(restored.title.en).toBe("Connection restored");
    expect(buildBody("connectionRestored", "", "ru")).toBe("Интернет снова идёт через VPN");
    expect(buildBody("connectionRestored", "", "en")).toBe("The internet goes through the VPN again");
    expect(getPlateActions("connectionRestored", "ru")).toEqual([]);
  });

  it("never states a display name or any server data in the hold copy (D-29)", () => {
    for (const kind of ["connectionHeld", "connectionRestored"] as const) {
      for (const lang of ["ru", "en"] as const) {
        expect(buildBody(kind, "secret-server.example", lang)).not.toContain("secret-server");
      }
    }
  });

  it("gives an action to the hold plate only", () => {
    for (const kind of EXPECTED_KINDS) {
      if (kind === "connectionHeld") continue;
      expect(getPlateActions(kind, "ru")).toEqual([]);
      expect(getPlateActions(kind, "en")).toEqual([]);
    }
  });
});

describe("hotspot plates (Phase 41, D-36)", () => {
  const KINDS = [
    "hotspotDirect",
    "hotspotBlocked",
    "hotspotHindered",
    "hotspotUnable",
    "hotspotOff",
  ] as const;

  it.each([
    [
      "hotspotDirect",
      "Хот-спот без VPN",
      "Устройства выходят в интернет напрямую. Выключите и включите хот-спот в Windows",
    ],
    [
      "hotspotBlocked",
      "Хот-спот без интернета",
      "Kill Switch не выпускает устройства мимо VPN. Выключите и включите хот-спот в Windows",
    ],
    [
      "hotspotHindered",
      "Хот-спот не раздаёт VPN",
      "Причина — в настройках, «Авто-режим»",
    ],
    [
      "hotspotUnable",
      "Хот-спот без VPN",
      "Этот компьютер не может раздавать VPN. Устройства выходят в интернет напрямую",
    ],
    ["hotspotOff", "Хот-спот выключен", "Включите его снова в Windows"],
  ] as const)("%s says what the devices get and what helps", (kind, title, body) => {
    expect(notificationCopy[kind].title.ru).toBe(title);
    expect(buildBody(kind, "", "ru")).toBe(body);
    expect(notificationCopy[kind].iconColor).toBe("var(--color-status-warning)");
  });

  it("crosses the Wi-Fi out where the devices have no internet", () => {
    expect(notificationCopy.hotspotDirect.icon).toBe(Wifi);
    expect(notificationCopy.hotspotHindered.icon).toBe(Wifi);
    expect(notificationCopy.hotspotUnable.icon).toBe(Wifi);
    expect(notificationCopy.hotspotBlocked.icon).toBe(WifiOff);
    expect(notificationCopy.hotspotOff.icon).toBe(WifiOff);
  });

  it.each(KINDS)("%s has no button and names no configuration", (kind) => {
    for (const lang of ["ru", "en"] as const) {
      expect(getPlateActions(kind, lang)).toEqual([]);
      expect(buildBody(kind, "secret-server.example", lang)).not.toContain("secret-server");
      expect(notificationCopy[kind].title[lang]).not.toContain("secret-server");
    }
  });
});
