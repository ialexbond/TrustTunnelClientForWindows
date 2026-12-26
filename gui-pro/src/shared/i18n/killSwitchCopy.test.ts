import { describe, it, expect } from "vitest";
import ru from "./locales/ru.json";
import en from "./locales/en.json";
import { parseReleaseNotes } from "../utils/parseReleaseNotes";
// Raw import: the test checks the SHIPPED bytes of the notes file, not a copy.
import realNotes from "../release-notes/RELEASE_NOTES.ru.md?raw";

// Verbatim from the `## Approved wording` table of 40-KILL-SWITCH-DECISIONS.md
// (owner approved 2026-11-13, unchanged). An edit here must follow a new owner approval.
const APPROVED_HELP_RU =
  "Защита может пропасть при смене сервера, переподключении или сбое программы.";
const APPROVED_HELP_EN =
  "Protection may drop when the server changes, the app reconnects or the program crashes.";
const APPROVED_RELEASE_LINE =
  "Если Kill Switch включён и связь с сервером пропала, интернет остаётся закрытым, пока сервер не ответит или вы не нажмёте «Отключить».";

const tooltips = (locale: unknown): Record<string, string> =>
  (locale as { tooltips: Record<string, string> }).tooltips;

describe("Kill Switch help line (D-21)", () => {
  const helpRu = tooltips(ru).kill_switch_detailed;
  const helpEn = tooltips(en).kill_switch_detailed;

  it("RU help ends with the approved sentence", () => {
    expect(helpRu.endsWith(` ${APPROVED_HELP_RU}`)).toBe(true);
  });

  it("EN help ends with the approved sentence", () => {
    expect(helpEn.endsWith(` ${APPROVED_HELP_EN}`)).toBe(true);
  });

  it("the Phase 36 gap sentence is gone in both languages", () => {
    expect(helpRu).not.toContain("снимается и ставится заново");
    expect(helpEn).not.toContain("briefly lifted and set up again");
  });

  it("the text before the replaced sentence is unchanged", () => {
    expect(helpRu.startsWith("При потере VPN-соединения весь интернет-трафик блокируется")).toBe(true);
    expect(helpRu).toContain("пока не включён «Доступ к локальной сети»");
    expect(helpEn.startsWith("When the VPN connection drops, all internet traffic is blocked")).toBe(true);
    expect(helpEn).toContain("unless \"Local network access\" is on");
  });

  it("the new sentence has no technical words and no raw code", () => {
    for (const sentence of [APPROVED_HELP_RU, APPROVED_HELP_EN]) {
      expect(sentence).not.toMatch(/WFP|core|ядро|recovery|TUN/i);
      expect(sentence).not.toMatch(/[a-z]+_[a-z_]+/);
    }
  });
});

describe("3.3.0 release note (D-22)", () => {
  it("has a 3.3.0 section with Безопасность and the approved hold line", () => {
    const section = parseReleaseNotes(realNotes, "3.3.0");
    expect(section).not.toBeNull();
    expect(section).toContain("### Безопасность");
    expect(section).toContain(APPROVED_RELEASE_LINE);
  });

  it("the hold line is one list item on one line", () => {
    // The checkout may use CRLF line endings, so split on both.
    expect(realNotes.split(/\r?\n/)).toContain(`- ${APPROVED_RELEASE_LINE}`);
  });

  it("the 3.2.0 section is untouched", () => {
    const section = parseReleaseNotes(realNotes, "3.2.0");
    expect(section).not.toBeNull();
    expect(section).toContain(
      "Если включено аварийное отключение интернета, защита от обхода VPN учитывает и IPv6-трафик.",
    );
    expect(section).not.toContain(APPROVED_RELEASE_LINE);
  });
});
