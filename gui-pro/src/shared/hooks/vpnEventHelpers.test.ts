import { describe, it, expect, beforeEach } from "vitest";
import i18n from "../i18n";
import {
  REASON_CODE_I18N,
  CORE_MESSAGE_I18N,
  makeLocalizeError,
  localizeVpnError,
  isProfilePasswordMissingError,
  isHttp2AloneError,
  http3MayHelp,
  reasonKey,
} from "./vpnEventHelpers";

// Phase 28 (28-03, D-05) — the exhausted-queue verdict is its OWN sentence.
//
// The backend never sends prose: it sets a terminal Error carrying a stable ASCII reason code and
// this map turns it into a localized message at the presentation boundary (T-28-13). 28-02 minted
// `failover-exhausted` as a code DISTINCT from `reconnect-gave-up` precisely so «этот сервер не
// вернулся» and «ни один сервер не ответил» cannot collapse into one message — that distinction is
// only real once the map keeps them apart too.

describe("vpnEventHelpers — reason-code localization", () => {
  beforeEach(() => {
    i18n.changeLanguage("ru");
  });

  it("distinguishes unavailable downloads from invalid routing rules without alarming disk advice", () => {
    const localize = makeLocalizeError(i18n);
    expect(localize("routing-rules-apply-failed")).toMatch(/разделе «Маршрутизация»/i);
    expect(localize("routing-data-unavailable")).toMatch(/списки сайтов/i);
    expect(localizeVpnError("routing-data-unavailable", i18n)).toBe(localize("routing-data-unavailable"));
    expect(localize("routing-data-unavailable")).not.toMatch(/диск|старые настройки|отменено/i);
    i18n.changeLanguage("en");
    expect(localize("routing-data-unavailable")).toMatch(/download the site lists/i);
  });

  it("maps the exhausted-queue code to its own key, not the reconnect-gave-up one", () => {
    // The exact token `connectivity::FAILOVER_EXHAUSTED_REASON` writes.
    expect(REASON_CODE_I18N["failover-exhausted"]).toBe("errors.failover_exhausted");
    // …and the one-server give-up keeps its own key. Two failures, two messages.
    expect(REASON_CODE_I18N["reconnect-gave-up"]).toBe("errors.reconnect_gave_up");
    expect(REASON_CODE_I18N["failover-exhausted"]).not.toBe(REASON_CODE_I18N["reconnect-gave-up"]);
  });

  it("renders the exhausted queue as a plain Russian statement that no server answered", () => {
    const localize = makeLocalizeError(i18n);
    const text = localize("failover-exhausted");

    // Not the raw token — the whole point of the map (D-29: the user never sees wire codes).
    expect(text).not.toBe("failover-exhausted");
    expect(text).toBeTruthy();
    // The honest sentence D-05 names: none of the servers answered.
    expect(text).toMatch(/ни один/i);
    expect(text).toMatch(/сервер/i);
    // And it is a DIFFERENT sentence from the single-server give-up.
    expect(text).not.toBe(localize("reconnect-gave-up"));
  });

  it("mirrors the key in English", () => {
    i18n.changeLanguage("en");
    const localize = makeLocalizeError(i18n);
    const text = localize("failover-exhausted");
    expect(text).not.toBe("failover-exhausted");
    expect(text).not.toBe(localize("reconnect-gave-up"));
    i18n.changeLanguage("ru");
  });

  it("leaves an unknown code and a null error exactly as they arrive (the SAFETY-03 seam)", () => {
    const localize = makeLocalizeError(i18n);
    // An older sanitized backend message still renders verbatim rather than vanishing.
    expect(localize("some-code-nobody-mapped")).toBe("some-code-nobody-mapped");
    expect(localize(null)).toBeNull();
    expect(localize(undefined)).toBeNull();
  });

  it("names the routing-rules file as the cause, in Russian, and points at the routing screen", () => {
    // D-02 (30.1 blocker 2). The backend now refuses the connect when `routing_rules.json` cannot
    // be parsed. The refusal is worth nothing if it reaches the user as the token — this is the
    // row that turns it into a sentence somebody can act on.
    i18n.changeLanguage("ru");
    const localize = makeLocalizeError(i18n);
    const text = localize("routing-rules-unreadable");

    expect(text).not.toBe("routing-rules-unreadable");
    // Russian, not the English serde message and not a passthrough token.
    expect(text).toMatch(/[а-яё]/i);
    // It must name the CAUSE (the routing rules) rather than say «что-то пошло не так», and point
    // at the screen that owns the recovery — the reset lives where the rules live, not on the
    // connect-failure surface.
    expect(text).toMatch(/маршрутизац/i);
    // Distinct from every neighbouring failure: sending somebody to check their servers when
    // their rule file is the broken thing is the wrong screen with a confident voice.
    expect(text).not.toBe(localize("reconnect-gave-up"));
    expect(text).not.toBe(localize("failover-exhausted"));
    expect(text).not.toBe(localize("sidecar-exit"));
  });

  it("does not leak the parser's own text — the code is the whole payload", () => {
    // D-09/D-29: the serde error is English and unbounded (it can quote the file). The map keys
    // off a fixed token, so anything carrying parser detail stays unmapped and is NOT dressed up
    // as a localized message.
    const localize = makeLocalizeError(i18n);
    const raw = "Failed to parse routing_rules.json: expected `,` at line 12 column 3";
    expect(localize(raw)).toBe(raw);
  });

  // ─── 30.1 regression defect 1: a refused connect names the FILE, not the server ───
  //
  // The path-confinement guard refuses a `.toml` that is not inside the app's data folder. It
  // used to pass `None` as the reason, and `None` renders the generic «Не удалось выполнить
  // подключение к серверу» — a sentence that blames a server the app never contacted. The
  // owner saw it six times in six seconds while the actual problem was a file in the wrong
  // folder. These tests pin that the code exists, that it renders its OWN sentence, and that
  // the sentence is not the generic fallback.

  it("maps the path-refusal code to its own key, distinct from the generic connection failure", () => {
    // The exact token `lifecycle::CONFIG_OUTSIDE_DATA_DIR_REASON` writes.
    expect(REASON_CODE_I18N["config-outside-data-dir"]).toBe("errors.config_outside_data_dir");
    // The generic fallback the refusal used to render has its own separate key, and the two must
    // never converge: one says «the server did not answer», the other «the file is in the wrong
    // place». Collapsing them re-creates the defect with an i18n key in front of it.
    expect(REASON_CODE_I18N["config-outside-data-dir"]).not.toBe("errors.connection_failed");
  });

  it("renders the path refusal as a Russian sentence about the FILE, never the generic server failure", () => {
    const localize = makeLocalizeError(i18n);
    const text = localize("config-outside-data-dir");

    // Not the raw token (D-29: the user never sees wire codes).
    expect(text).not.toBe("config-outside-data-dir");
    // Nor the guard's English sentence, which used to reach the red banner verbatim.
    expect(text).not.toMatch(/Access denied/i);
    // It names the config FILE as the subject — the real cause.
    expect(text).toMatch(/конфиг/i);
    expect(text).toMatch(/папк/i);
    // And it is NOT the generic «Не удалось подключиться к серверу» this used to fall back to.
    expect(text).not.toBe(i18n.t("errors.connection_failed"));
  });

  it("mirrors the path-refusal key in English", () => {
    i18n.changeLanguage("en");
    const text = makeLocalizeError(i18n)("config-outside-data-dir");
    expect(text).not.toBe("config-outside-data-dir");
    expect(text).toMatch(/configuration file/i);
    i18n.changeLanguage("ru");
  });

  it("localizes the SAME code on the rejected-command channel, not only on the status event", () => {
    // The refusal reaches the user twice: as a terminal Error status (localizeError above) and as
    // the rejected promise of `invoke("vpn_connect")`, which every catch block used to render with
    // a bare `formatError`. Both channels now carry the same code, so both must resolve to the same
    // Russian sentence — a fix on one channel alone shows Russian in the snackbar and a raw ASCII
    // token in the red banner.
    const viaStatus = makeLocalizeError(i18n)("config-outside-data-dir");
    // Guard against the vacuous form of this test: if the code were unmapped, BOTH channels would
    // return the raw token and the equality below would hold while proving nothing.
    expect(viaStatus).not.toBe("config-outside-data-dir");
    // Tauri rejects with the string the command returned; an Error wrapper is the other shape a
    // catch block can receive. Both must land on the same sentence.
    expect(localizeVpnError("config-outside-data-dir", i18n)).toBe(viaStatus);
    expect(localizeVpnError(new Error("config-outside-data-dir"), i18n)).toBe(viaStatus);
  });

  it("passes an unmapped rejection through unchanged (the SAFETY-03 seam)", () => {
    // Every other catch site in the VPN hooks funnels through this helper now, so it must not
    // start swallowing or mangling the errors it does not know: an SSH sentence, a plugin error
    // and a non-string thrown value all keep today's behaviour.
    expect(localizeVpnError("SSH_AUTH_FAILED|bad password", i18n)).toBe("SSH_AUTH_FAILED|bad password");
    expect(localizeVpnError(new Error("boom"), i18n)).toBe("boom");
    expect(localizeVpnError(undefined, i18n)).toBe("Unknown error");
  });

  it("still localizes the pre-existing reason codes and fixed core phrases", () => {
    const localize = makeLocalizeError(i18n);
    // A regression here would mean the new entry displaced an existing one.
    for (const code of Object.keys(REASON_CODE_I18N)) {
      expect(localize(code)).not.toBe(code);
    }
    for (const phrase of Object.keys(CORE_MESSAGE_I18N)) {
      expect(localize(phrase)).not.toBe(phrase);
    }
  });

  // ─── AUD-08 / D-04: the core's own precise reason, six new `core-*` codes ───
  //
  // A failed first connect used to render «VPN отключён» (D-03, fixed in sidecar.rs/
  // lifecycle.rs) and, once honestly an Error, a generic timeout instead of the exact
  // reason the core reported in its first `Error: <code> <text>` log line. These six
  // codes are the localization half of that fix.

  const CORE_CODES: Record<string, string> = {
    "core-server-unreachable": "errors.core_server_unreachable",
    "core-server-unreachable-http2": "errors.core_server_unreachable_http2",
    "core-server-silent-http2": "errors.core_server_silent_http2",
    "core-auth-failed": "errors.auth_required",
    "core-certificate-failed": "errors.core_certificate_failed",
    "core-certificate-not-yet-valid": "errors.core_certificate_not_yet_valid",
    "core-version-mismatch": "errors.core_version_mismatch",
    "core-invalid-settings": "errors.core_invalid_settings",
    "core-address-in-use": "errors.core_address_in_use",
    "core-fatal-connectivity": "errors.core_fatal_connectivity",
  };

  it("maps each core-* reason code to its own i18n key", () => {
    for (const [code, key] of Object.entries(CORE_CODES)) {
      expect(REASON_CODE_I18N[code]).toBe(key);
    }
  });

  it("explains the certificate start date and gives practical clock advice on both error paths", () => {
    const code = "core-certificate-not-yet-valid";
    const localize = makeLocalizeError(i18n);
    const russian = localize(code);
    expect(russian).toMatch(/ещё не действует/i);
    expect(russian).toMatch(/дату и время на компьютере/i);
    expect(russian).toMatch(/если они верны.*администратору сервера/i);
    expect(russian).not.toBe(localize("core-certificate-failed"));
    expect(localizeVpnError(code, i18n)).toBe(russian);
    expect(localizeVpnError(new Error(code), i18n)).toBe(russian);
    i18n.changeLanguage("en");
    const english = localize(code);
    expect(english).toMatch(/not valid yet/i);
    expect(english).toMatch(/date and time on your computer/i);
    expect(english).toMatch(/server administrator/i);
  });

  it("renders every core-* code as a Russian sentence, never the raw token", () => {
    i18n.changeLanguage("ru");
    const localize = makeLocalizeError(i18n);
    for (const code of Object.keys(CORE_CODES)) {
      const text = localize(code);
      expect(text).not.toBe(code);
      expect(text).toBeTruthy();
      expect(text).toMatch(/[а-яё]/i);
    }
  });

  it("mirrors every core-* code in English", () => {
    i18n.changeLanguage("en");
    const localize = makeLocalizeError(i18n);
    for (const code of Object.keys(CORE_CODES)) {
      const text = localize(code);
      expect(text).not.toBe(code);
      expect(text).toBeTruthy();
    }
    i18n.changeLanguage("ru");
  });

  it("never renders a core-* failure as a disconnect — no new ru.json value contains «отключ»", () => {
    // D-04: neither the status card nor the notification may say «отключён» for a
    // failed first connect. Walking the ACTUAL rendered ru text (not just the key
    // names) is what a passing test proves; the raw JSON is also checked by a
    // Node-level acceptance command outside vitest (see PLAN.md acceptance criteria).
    i18n.changeLanguage("ru");
    const localize = makeLocalizeError(i18n);
    for (const code of Object.keys(CORE_CODES)) {
      const text = localize(code) ?? "";
      expect(text).not.toMatch(/отключ/i);
    }
  });

  it("does not swallow the core's own text — code 10 and code 6 collapse to the same sentence, never the parser's raw line", () => {
    // D-29/D-10: `core_exit_error_reason` (sidecar.rs) already strips the raw line down
    // to a fixed code before it ever reaches this map — this test guards the FE half of
    // that contract: the localized sentence never contains anything that looks like the
    // core's own log shape.
    const localize = makeLocalizeError(i18n);
    const text = localize("core-server-unreachable");
    expect(text).not.toMatch(/Error:\s*\d/);
  });

  // Phase 36: the session Kill Switch override the failover walk raises can fail to hold; the
  // backend sends the stable code `session-override-failed`, never a sentence.
  it("maps session-override-failed to its own key and renders it in both languages", () => {
    expect(REASON_CODE_I18N["session-override-failed"]).toBe("errors.session_override_failed");
    const localize = makeLocalizeError(i18n);
    i18n.changeLanguage("ru");
    expect(localize("session-override-failed")).toBe(
      "Подключение не запущено: не удалось включить его защиту. Попробуйте ещё раз",
    );
    i18n.changeLanguage("en");
    expect(localize("session-override-failed")).toBe(
      "Not connected: the protection of this connection could not be turned on. Try again",
    );
    i18n.changeLanguage("ru");
  });

  // 38-09: the spawn door could not read the profile and no protection edit was asked for. The
  // sentence names the file, never the Kill Switch, on both channels.
  it("maps profile-invalid and profile-missing to profile sentences in both languages", () => {
    expect(REASON_CODE_I18N["profile-invalid"]).toBe("errors.config_parse_error");
    expect(REASON_CODE_I18N["profile-missing"]).toBe("errors.config_not_found");
    const localize = makeLocalizeError(i18n);
    i18n.changeLanguage("ru");
    expect(localize("profile-invalid")).toBe("Ошибка в файле конфигурации. Проверьте конфиг.");
    expect(localizeVpnError("profile-missing", i18n)).toBe("Это подключение больше не найдено");
    i18n.changeLanguage("en");
    expect(localizeVpnError(new Error("profile-invalid"), i18n)).toBe(
      "Configuration parse error. Check your config file.",
    );
    expect(localize("profile-missing")).toBe("This connection can no longer be found");
    i18n.changeLanguage("ru");
  });

  // D-06: App asks this when the error is set, so the answer follows the reason code in either language.
  it("isProfilePasswordMissingError recognises the sentence just localized, in either language", () => {
    const localize = makeLocalizeError(i18n);
    for (const lang of ["ru", "en"]) {
      i18n.changeLanguage(lang);
      expect(isProfilePasswordMissingError(localize("profile-password-missing"), i18n)).toBe(true);
      expect(isProfilePasswordMissingError(localizeVpnError("profile-password-missing", i18n), i18n)).toBe(true);
      expect(isProfilePasswordMissingError(localize("profile-endpoint-changed"), i18n)).toBe(true);
      expect(isProfilePasswordMissingError(localize("core-server-unreachable"), i18n)).toBe(false);
      expect(isProfilePasswordMissingError(null, i18n)).toBe(false);
    }
    i18n.changeLanguage("ru");
  });

  // Only these two leave HTTP/3 as a way to the same server; the plain code also stands for a relay,
  // which carries no HTTP/3.
  it("offers HTTP/3 for a failure of HTTP/2 alone, on the code and on its sentence", () => {
    const localize = makeLocalizeError(i18n);
    for (const lang of ["ru", "en"]) {
      i18n.changeLanguage(lang);
      for (const code of Object.keys(REASON_CODE_I18N)) {
        const expected = code === "core-server-unreachable-http2" || code === "core-server-silent-http2";
        expect(http3MayHelp(code), code).toBe(expected);
        expect(isHttp2AloneError(localize(code), i18n), code).toBe(expected);
        // The sentence and the button next to it speak of the same thing.
        expect(/HTTP\/3/.test(localize(code) ?? ""), code).toBe(expected);
      }
    }
    i18n.changeLanguage("ru");
    expect(http3MayHelp(null)).toBe(false);
    expect(isHttp2AloneError(null, i18n)).toBe(false);
  });

  it("a server that accepts the connection is not said to be down or misspelled", () => {
    const text = makeLocalizeError(i18n)("core-server-silent-http2");
    expect(text).toMatch(/принимает соединение/);
    expect(text).not.toMatch(/адрес|запущен/);
  });

  it("reasonKey knows codes and core phrases, and nothing else", () => {
    expect(reasonKey("sidecar-exit")).toBe("errors.sidecar_exit");
    expect(reasonKey("Authorization failed")).toBe("errors.auth_required");
    expect(reasonKey("C:\\data\\home.toml is broken")).toBeNull();
  });

  // SEC-BIND-01: the password was saved for another server than the profile names now.
  it("maps profile-endpoint-changed on both channels, in both languages", () => {
    const localize = makeLocalizeError(i18n);
    for (const [lang, sentence] of [
      ["ru", "Сервер в этом подключении изменили вне приложения, поэтому пароль не отправлен"],
      ["en", "The server in this connection was changed outside the app, so the password was not sent"],
    ]) {
      i18n.changeLanguage(lang);
      expect(localize("profile-endpoint-changed")).toBe(sentence);
      expect(localizeVpnError(new Error("profile-endpoint-changed"), i18n)).toBe(sentence);
    }
    i18n.changeLanguage("ru");
  });

  // D-06 (38-07): the core was not started because no password for the profile exists on this
  // computer. Both channels (status event and rejected connect) show the sentence, never the code.
  it("maps profile-password-missing on both channels and renders it in both languages", () => {
    expect(REASON_CODE_I18N["profile-password-missing"]).toBe("errors.profile_password_missing");
    const localize = makeLocalizeError(i18n);
    i18n.changeLanguage("ru");
    expect(localize("profile-password-missing")).toBe(
      "Пароль для этого подключения не найден на этом компьютере",
    );
    expect(localizeVpnError("profile-password-missing", i18n)).toBe(
      "Пароль для этого подключения не найден на этом компьютере",
    );
    i18n.changeLanguage("en");
    expect(localize("profile-password-missing")).toBe(
      "The password for this connection is not on this computer",
    );
    expect(localizeVpnError(new Error("profile-password-missing"), i18n)).toBe(
      "The password for this connection is not on this computer",
    );
    i18n.changeLanguage("ru");
  });
});
