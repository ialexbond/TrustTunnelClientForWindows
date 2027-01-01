import { describe, it, expect } from "vitest";
import i18n from "../../shared/i18n";
import { BARE_ERROR_CODES } from "../../shared/utils/presentError";
import { changeErrorText, lookupMtProtoError, stayedText, type ChangeFacts } from "./mtProtoErrors";

const say = (lng: string) => (key: string) => i18n.t(key, { lng });
const ru = say("ru");
const nothingElse = () => null;

const SWITCH: ChangeFacts = { kinds: { mtproto: true, web: true }, isNew: false, worked: true, done: [] };
const INSTALL: ChangeFacts = { ...SWITCH, isNew: true, worked: false };

describe("codes of the proxy", () => {
  const codes = [...BARE_ERROR_CODES].filter((code) => /^(MTPROTO|WEB|TELEMT)_/.test(code));

  it("has a subject", () => {
    expect(codes).toEqual(expect.arrayContaining(["WEB_NO_ROOT", "WEB_VPN_STOPPED", "MTPROTO_BUSY"]));
  });

  it.each(codes.filter((code) => code.startsWith("WEB_") || code === "MTPROTO_BUSY"))(
    "%s reads as a sentence in both languages",
    (code) => {
      for (const lng of ["ru", "en"]) {
        const text = lookupMtProtoError(say(lng), code);
        expect(text, lng).toMatch(/\.$/);
        expect(text, lng).not.toContain("_");
      }
    },
  );

  it("never looks up what the server says in its own words", () => {
    expect(lookupMtProtoError(ru, "server.service.mtproto.card.title")).toBeNull();
    expect(lookupMtProtoError(ru, "Error: exit 1")).toBeNull();
    expect(lookupMtProtoError(ru, "WEB_SOMETHING_NEW")).toBeNull();
  });
});

describe("what the window says about a change that did not finish", () => {
  it.each<[string, string, ChangeFacts, string]>([
    [
      "the check failed, everything is as before",
      "WEB_CHECK_FAILED|restored",
      SWITCH,
      "WEB не прошёл проверку. Прокси работает как раньше.",
    ],
    [
      "a proxy that did not work before is only called unchanged",
      "WEB_NGINX_BROKEN",
      { ...SWITCH, worked: false, done: ["check"] },
      "Веб-сервер не принимает свои настройки: в них ошибка. Прокси не изменён.",
    ],
    [
      "the parts WEB stands on stay",
      "WEB_START_FAILED|restored",
      { ...SWITCH, done: ["check", "program", "site"] },
      "Прокси не запустился с новыми настройками. Прокси работает как раньше. Мод сервера и маскировка под сайт остались.",
    ],
    [
      "a new proxy has MTProto, only WEB is missing",
      "WEB_CHECK_FAILED|restored",
      { ...INSTALL, done: ["check", "site", "proxy"] },
      "MTProto установлен, но WEB не включился. WEB не прошёл проверку. Маскировка под сайт осталась.",
    ],
    [
      "a new proxy that is gone again",
      "WEB_CHECK_FAILED|restored",
      { ...INSTALL, kinds: { mtproto: false, web: true }, done: ["check", "proxy"] },
      "WEB не прошёл проверку. Прокси не установлен.",
    ],
    // nginx is asked before the change touches the proxy, which an install has put there by then.
    [
      "the web server refused its settings, everything is as before",
      "WEB_NGINX_BROKEN",
      { ...SWITCH, done: ["check", "proxy"] },
      "Веб-сервер не принимает свои настройки: в них ошибка. Прокси работает как раньше.",
    ],
    [
      "the web server refused its settings, a new proxy has MTProto",
      "WEB_NGINX_BROKEN",
      { ...INSTALL, done: ["check", "proxy"] },
      "MTProto установлен, но WEB не включился. Веб-сервер не принимает свои настройки: в них ошибка.",
    ],
    [
      "the web server refused its settings, a new proxy is gone again",
      "WEB_NGINX_BROKEN|restored",
      { ...INSTALL, kinds: { mtproto: false, web: true }, done: ["check", "proxy"] },
      "Веб-сервер не принимает свои настройки: в них ошибка. Прокси не установлен.",
    ],
    [
      "nobody knows what the proxy does now, so nothing is promised",
      "WEB_ROLLBACK_FAILED",
      { ...INSTALL, done: ["check", "proxy"] },
      "Не удалось вернуть прежние настройки прокси. Проверьте, работает ли он: если нет, удалите и установите заново.",
    ],
    [
      "the program was put back",
      "WEB_PROGRAM|UPDATE_ROLLED_BACK",
      SWITCH,
      "Не удалось поставить мод сервера. Он не заработал на этом сервере, и приложение вернуло прежнюю программу.",
    ],
    ["the program failed for a reason nobody named", "WEB_PROGRAM|exit 1", SWITCH, "Не удалось поставить мод сервера."],
    [
      "the website was refused after the program was put there",
      "WEB_SITE|CAMOUFLAGE_DISK_LOW",
      { ...SWITCH, done: ["check", "program"] },
      "На сервере мало места для сайта. Освободите место и повторите. Мод сервера остался.",
    ],
    [
      "the proxy was refused after the program and the website",
      "TELEMT_HASH_MISMATCH",
      { ...INSTALL, done: ["check", "program", "site"] },
      "Файл прокси на сервере не прошёл проверку подлинности. Повторите позже. Мод сервера и маскировка под сайт остались.",
    ],
    ["a reason of the switch", "WEB_VPN_STOPPED", SWITCH, i18n.t("server.service.mtproto.web.block.vpn_stopped", { lng: "ru" })],
  ])("%s", (_name, raw, facts, text) => {
    expect(changeErrorText(ru, raw, facts, nothingElse)).toBe(text);
  });

  it("the website speaks with its own sentences and promises nothing about the proxy", () => {
    const text = changeErrorText(ru, "WEB_SITE|CAMOUFLAGE_PORT_IN_USE|restored", SWITCH, nothingElse);
    expect(text).toBe(ru("server.service.camouflage.errors.CAMOUFLAGE_PORT_IN_USE"));
    expect(changeErrorText(ru, "WEB_SITE|exit 1", SWITCH, nothingElse)).toBe("Не удалось включить маскировку под сайт.");
  });

  it("the login speaks for itself, inside a step too", () => {
    const login = (raw: string) => (raw.startsWith("SSH_TIMEOUT") ? "Сервер не отвечает." : null);
    expect(changeErrorText(ru, "SSH_TIMEOUT|203.0.113.10:22", SWITCH, login)).toBe("Сервер не отвечает.");
    expect(changeErrorText(ru, "WEB_PROGRAM|SSH_TIMEOUT", SWITCH, login)).toBe(
      "Не удалось поставить мод сервера. Сервер не отвечает.",
    );
  });

  it("no reason of a later step says that the server was not changed", () => {
    const site: Record<string, string> = i18n.getResource("ru", "translation", "server.service.camouflage.errors");
    const claims = Object.keys(site).filter((code) => site[code].includes("Сервер не изменён"));
    expect(claims).not.toHaveLength(0);
    for (const code of claims) {
      expect(changeErrorText(ru, `WEB_SITE|${code}`, SWITCH, nothingElse)).not.toContain("Сервер не изменён");
    }
  });

  it("an unknown error is left to the general sentence", () => {
    expect(changeErrorText(ru, "bash: line 3: nft", SWITCH, nothingElse)).toBeNull();
  });

  it("names what a stopped change left behind", () => {
    expect(stayedText(ru, ["check", "program", "site"])).toBe("Мод сервера и маскировка под сайт остались.");
    expect(stayedText(ru, ["check", "program"])).toBe("Мод сервера остался.");
    expect(stayedText(ru, ["check", "site", "proxy"])).toBe("Маскировка под сайт осталась.");
    expect(stayedText(ru, ["check"])).toBeNull();
  });
});
