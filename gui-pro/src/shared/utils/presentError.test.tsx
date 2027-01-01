import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import type { TFunction } from "i18next";
import { render, renderHook, screen, fireEvent, waitFor } from "@testing-library/react";
import { useTranslation } from "react-i18next";
import i18n from "../i18n";
import { activityLogSpy, installActivityLogSpy } from "../../test/fixtures";
import {
  BARE_ERROR_CODES,
  errorLogCode,
  presentError,
  redactErrorDetail,
  usePresentError,
} from "./presentError";
import { UNKNOWN_ERROR_FALLBACK } from "./formatError";
import { SnackBarProvider, useErrorReporter, useSnackBar } from "../ui/SnackBarContext";
import { useConfigMutations } from "../hooks/useConfigMutations";
import type { ConfigSummary } from "../hooks/useConfigList";

vi.mock("../hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

import { invoke } from "@tauri-apps/api/core";

const mockT = ((key: string, params?: Record<string, string>) => {
  if (params) return `${key}:${JSON.stringify(params)}`;
  return key;
}) as TFunction;

const ACTION = "errors.action.duplicate_config";

describe("presentError", () => {
  it("shows the action sentence and keeps the raw text as redacted detail", () => {
    const out = presentError(new Error("Failed to copy profile: access denied"), mockT, ACTION);
    expect(out.text).toBe(ACTION);
    expect(out.detail).toContain("access denied");
  });

  it.each([
    ["empty string", ""],
    ["undefined", undefined],
    ["null", null],
    ["non-Error object", { code: 5 }],
    ["the formatError fallback", new Error(UNKNOWN_ERROR_FALLBACK)],
  ])("gives the action sentence and no detail for %s", (_name, input) => {
    const out = presentError(input, mockT, ACTION);
    expect(out.text).toBe(ACTION);
    expect(out.detail).toBeUndefined();
  });

  it("maps the profile read and parse codes without leaking a detail", () => {
    const read = presentError("PROFILE_READ_FAILED|locked", mockT, ACTION);
    expect(read.text).toBe("errors.profile_read_failed");
    const parse = presentError("PROFILE_PARSE_FAILED", mockT, ACTION);
    expect(parse.text).toBe("errors.profile_parse_failed");
    expect(parse.detail).toBeUndefined();
  });

  it("maps the connection folder codes to their own sentences", () => {
    const notFound = presentError("CONFIG_NOT_FOUND", mockT, ACTION);
    expect(notFound).toEqual({ text: "errors.config_not_found" });
    const missing = presentError("CONFIG_FOLDER_MISSING", mockT, ACTION);
    expect(missing).toEqual({ text: "errors.config_folder_missing" });
    // IN-05 (whole-phase review): Explorer that did not start is not a missing folder.
    const notOpened = presentError("CONFIG_FOLDER_OPEN_FAILED", mockT, ACTION);
    expect(notOpened).toEqual({ text: "errors.config_folder_open_failed" });
  });

  it("maps the too-large list code to its own sentence with no raw code on screen", () => {
    const out = presentError("GEODATA_LIST_TOO_LARGE", mockT, ACTION);
    expect(out).toEqual({ text: "routing.geodata.list_too_large" });
    expect(out.text).not.toContain("GEODATA_LIST_TOO_LARGE");
  });

  it("tells the user a removal stopped because a site step is still running, in both languages", () => {
    const keyed = presentError("UNINSTALL_SITE_BUSY", mockT, "errors.action.uninstall_server");
    expect(keyed).toEqual({ text: "errors.uninstall_site_busy" });
    expect(BARE_ERROR_CODES.has("UNINSTALL_SITE_BUSY")).toBe(true);
    for (const [lng, needle] of [
      ["ru", "Сервер не изменён"],
      ["en", "The server was not changed"],
    ] as const) {
      const out = presentError(
        "UNINSTALL_SITE_BUSY",
        i18n.getFixedT(lng),
        "errors.action.uninstall_server",
      );
      expect(out.text).toContain(needle);
      expect(out.text).not.toContain("UNINSTALL_SITE_BUSY");
      expect(out.detail).toBeUndefined();
    }
  });

  it("shows the existing site-change sentence for a refused vpn.toml writer or redeploy", () => {
    // A settings write or a wizard redeploy refused during an unfinished site change.
    const out = presentError(
      "CAMOUFLAGE_BUSY",
      mockT,
      "errors.action.install_server",
    );
    expect(out).toEqual({ text: "server.service.camouflage.errors.CAMOUFLAGE_BUSY" });
    expect(out.text).not.toContain("CAMOUFLAGE_BUSY|");
  });

  it("shows the late-refusal sentence, never the raw code, for a site change that began during the install", () => {
    // The configure stage refuses after the endpoint was unpacked, so its sentence must not say
    // that the server is unchanged (G-39-18).
    const out = presentError(
      "CAMOUFLAGE_BUSY_DURING_INSTALL",
      mockT,
      "errors.action.install_server",
    );
    expect(out).toEqual({
      text: "server.service.camouflage.errors.CAMOUFLAGE_BUSY_DURING_INSTALL",
    });
    expect(out.text).not.toContain("CAMOUFLAGE_BUSY_DURING_INSTALL|");
  });
});

describe("presentError with known codes", () => {
  it("uses the SSH translation for a known code and keeps the raw detail for the copy button", () => {
    const out = presentError("SSH_TIMEOUT|203.0.113.4:22", mockT, ACTION);
    expect(out.text).toBe('sshErrors.timeout:{"target":"203.0.113.4:22"}');
    expect(out.detail).toBe("SSH_TIMEOUT|***:22");
  });

  it("shows the action sentence, not the value, when a backend part fails validation", () => {
    const out = presentError("SSH_INSTALL_FAILED|rm -rf /", mockT, ACTION);
    expect(out.text).toBe(ACTION);
    expect(out.text).not.toContain("rm -rf");
    expect(out.detail).toBeDefined();
  });

  it("does not show the raw detail of SSH_CONNECT_FAILED but offers it to copy", () => {
    const out = presentError("SSH_CONNECT_FAILED|handshake failed: kex error", mockT, ACTION);
    expect(out.text).toBe("sshErrors.connectFailed");
    expect(out.text).not.toContain("kex error");
    expect(out.detail).toContain("kex error");
  });

  it("gives a bare known code no detail", () => {
    const out = presentError("SSH_AUTH_FAILED", mockT, ACTION);
    expect(out.text).toBe("sshErrors.authFailed");
    expect(out.detail).toBeUndefined();
  });

  it("uses the path translation for a known COPY_ code", () => {
    const out = presentError("COPY_SOURCE_OUTSIDE_ROOTS", mockT, ACTION);
    expect(out.text).toBe("pathErrors.sourceOutsideRoots");
  });

  it.each(["SSH_SOMETHING_NEW|detail", "COPY_SOMETHING_NEW|x"])(
    "never shows the unknown code %s as text",
    (raw) => {
      const out = presentError(raw, mockT, ACTION);
      expect(out.text).toBe(ACTION);
      expect(out.detail).toBeDefined();
    },
  );

  // IN-24 (whole-phase review): the code table is looked up by own keys only, so backend text
  // that happens to be an Object.prototype name is not mistaken for a known code.
  it.each(["constructor", "__proto__|x", "toString"])(
    "treats the inherited name %s as unknown text",
    (raw) => {
      const out = presentError(raw, mockT, ACTION);
      expect(out.text).toBe(ACTION);
    },
  );

  it("localizes partial password rotation through the boundary", () => {
    const out = presentError(
      '{"kind":"SSH_ROTATE_PARTIAL_FAILED","was_rolled_back":false}',
      mockT,
      ACTION,
    );
    expect(out.text).toBe("sshErrors.rotatePartialUncertain");
  });
});

describe("redactErrorDetail", () => {
  it("removes the user name, the path, the password and the IPv4 address", () => {
    const out = redactErrorDetail(
      "open C:\\Users\\Иван Петров\\AppData\\Local\\x.toml failed password=hunter2 at 10.1.2.3",
    );
    for (const secret of ["Иван", "Петров", "hunter2", "10.1.2.3", "AppData", "x.toml"]) {
      expect(out).not.toContain(secret);
    }
  });

  it("scrubs forward-slash, verbatim and UNC paths", () => {
    const out = redactErrorDetail(
      "a C:/Users/bob/x.toml b \\\\?\\D:\\data\\y.toml c \\\\srv\\share\\z.toml d",
    );
    for (const leak of ["bob", "y.toml", "srv", "z.toml"]) {
      expect(out).not.toContain(leak);
    }
    expect(out).toContain("a ");
    expect(out).toContain(" d");
  });

  it("scrubs token-shaped values and keeps Unicode intact elsewhere", () => {
    const out = redactErrorDetail("токен token=abc123 не принят");
    expect(out).not.toContain("abc123");
    expect(out).toContain("не принят");
  });

  it("is a no-op for plain text", () => {
    expect(redactErrorDetail("access denied")).toBe("access denied");
  });

  describe("URLs stay readable (WR-09, WR-21)", () => {
    it.each([
      "download failed: https://github.com/TrustTunnel/x.tar.gz",
      "scp root@host:/etc/vpn.toml",
      "tt://?foo=bar",
    ])("leaves %s unchanged", (text) => {
      expect(redactErrorDetail(text)).toBe(text);
    });

    it("drops URL userinfo and a query token but keeps the scheme and the host", () => {
      const out = redactErrorDetail("fetch https://bob:pw@host/x?token=abc failed");
      expect(out).toContain("https://");
      expect(out).toContain("host/x");
      expect(out).not.toContain("bob:pw");
      expect(out).not.toContain("abc");
    });

    it("keeps file:/// and drops the user folder behind it", () => {
      const out = redactErrorDetail("open file:///C:/Users/Иван/x");
      expect(out).toContain("file:///");
      expect(out).not.toContain("Иван");
    });
  });

  describe("paths with spaces, Cyrillic included (WR-08)", () => {
    it("drops a drive path under a Cyrillic folder to its end", () => {
      const out = redactErrorDetail("read D:\\Профили\\Иван Петров\\x.toml failed");
      expect(out.startsWith("read ")).toBe(true);
      expect(out).not.toContain("Петров");
      expect(out).not.toContain("Иван");
      expect(out).not.toContain("x.toml");
    });

    it.each([
      ["a Program Files path", "open C:\\Program Files\\Иван Петров\\x now"],
      ["a UNC share", "open \\\\srv\\share$\\Иван Петров\\x now"],
    ])("drops %s with a space inside a folder name", (_name, text) => {
      const out = redactErrorDetail(text);
      expect(out.startsWith("open ")).toBe(true);
      expect(out).not.toContain("Петров");
      expect(out).not.toContain("Иван");
    });

    it("ends a space-bearing last segment at a colon terminator and keeps the cause", () => {
      const out = redactErrorDetail("D:\\keys\\id rsa: access denied (os error 5)");
      expect(out).not.toContain("keys");
      expect(out).not.toContain("rsa");
      expect(out).toContain(": access denied (os error 5)");
    });

    it("ends a path at a line break and leaves the next line intact", () => {
      const out = redactErrorDetail(
        "failed at D:\\Мои файлы\\Иван Петров\\k.toml\nsecond line is plain text",
      );
      expect(out).not.toContain("Петров");
      expect(out).not.toContain("k.toml");
      expect(out).toContain("\nsecond line is plain text");
    });
  });

  describe("credential shapes and addresses (WR-10)", () => {
    it.each([
      ["access_token=abc123", "access_token", "abc123"],
      ["client_secret: abc123", "client_secret", "abc123"],
      ["passwd: x1y2z3", "passwd", "x1y2z3"],
      ["pwd=x1y2z3", "pwd", "x1y2z3"],
      ["private_key=k1k2k3", "private_key", "k1k2k3"],
      ["psk=p1p2p3", "psk", "p1p2p3"],
      ["accessToken=abc123", "accessToken", "abc123"],
    ])("keeps the key and drops the value in %s", (text, key, value) => {
      const out = redactErrorDetail(`auth failed ${text} here`);
      expect(out).toContain(key);
      expect(out).not.toContain(value);
      expect(out).toContain("here");
    });

    it.each(["Authorization: Bearer abc.def.ghi", "sent Bearer abc.def.ghi to the server"])(
      "drops the bearer token in %s",
      (text) => {
        const out = redactErrorDetail(text);
        expect(out).not.toContain("abc.def.ghi");
        expect(out).toContain("Bearer");
      },
    );

    it.each([
      ["a compressed address", "peer 2001:db8::1 refused", "2001:db8::1"],
      ["a bracketed loopback with a port", "peer [::1]:443 refused", "::1"],
      [
        "the full eight-group form",
        "peer 2001:0db8:85a3:0000:0000:8a2e:0370:7334 refused",
        "8a2e",
      ],
    ])("masks %s like IPv4", (_name, text, fragment) => {
      const out = redactErrorDetail(text);
      expect(out).not.toContain(fragment);
      expect(out.startsWith("peer ")).toBe(true);
      expect(out).toContain(" refused");
    });

    it.each(["at 12:34:56 it failed", "std::fs::write failed", "Error::Io on write"])(
      "leaves %s unchanged",
      (text) => {
        expect(redactErrorDetail(text)).toBe(text);
      },
    );
  });
});

describe("errorLogCode", () => {
  it.each([
    ["a CODE|detail error", "SSH_DNS_FAILED|secret.example", "SSH_DNS_FAILED"],
    [
      "a CODE|detail error whose tail holds a user and host",
      "SSH_CONNECT_FAILED|ssh: connect to admin@vpn.example.com port 22: refused",
      "SSH_CONNECT_FAILED",
    ],
    [
      "a JSON error body with a kind field",
      '{"kind":"SSH_ROTATE_PARTIAL_FAILED","was_rolled_back":false}',
      "SSH_ROTATE_PARTIAL_FAILED",
    ],
    ["a JSON error body with a code field", '{"code":"SSH_SOMETHING_NEW"}', "SSH_SOMETHING_NEW"],
    ["a bare backend code", "CONFIG_FOLDER_MISSING", "CONFIG_FOLDER_MISSING"],
    ["a bare backend code with surrounding spaces", " SSH_PASSWORD_REJECTED ", "SSH_PASSWORD_REJECTED"],
    ["a bare security code", "SECURITY_UFW_ADD_FAILED", "SECURITY_UFW_ADD_FAILED"],
    ["a code listed ahead of its Rust site", "INVALID_VPN_MODE", "INVALID_VPN_MODE"],
    ["a bare SSH secret store code", "SSH_SECRET_SAVE_FAILED", "SSH_SECRET_SAVE_FAILED"],
    ["a bare secret store code", "SECRET_FOLDER_UNSAFE", "SECRET_FOLDER_UNSAFE"],
    ["the bare secret erase code", "SECRET_ERASE_FAILED", "SECRET_ERASE_FAILED"],
    ["a code with the code of its step", "WEB_PROGRAM|UPDATE_ROLLED_BACK", "WEB_PROGRAM|UPDATE_ROLLED_BACK"],
    ["a code whose tail only looks like one", "WEB_SITE|MY_HOST|restored", "WEB_SITE"],
  ])("returns the code for %s", (_name, input, expected) => {
    expect(errorLogCode(new Error(input))).toBe(expected);
  });

  it.each([
    ["an empty string", ""],
    ["undefined", undefined],
    ["a plain object", {}],
    ["the formatError fallback", "Unknown error"],
    ["free English text", "Connection reset by peer"],
    ["a bare host typed in capitals", "MYHOST"],
    ["a bare name with a digit and underscore", "ADMIN_1"],
    ["a bare code with a suffix", "CONFIG_FOLDER_MISSING_X"],
    ["a lower-case look-alike", "config_folder_missing"],
    ["a lower-case head before a pipe", "secret|SSH_DNS_FAILED"],
    ["a two-letter head before a pipe", "AB|x"],
    ["broken JSON", '{"kind":"SSH_X_FAILED"'],
    ["a JSON kind that is not code-shaped", '{"kind":"my host name"}'],
  ])("returns UNMAPPED for %s", (_name, input) => {
    const e = typeof input === "string" ? new Error(input) : input;
    expect(errorLogCode(e)).toBe("UNMAPPED");
  });
});

describe("BARE_ERROR_CODES", () => {
  it.each([
    "SOURCE_NOT_FOUND",
    "INVALID_SOURCE_PATH",
    "CONFIG_NAME_UNAVAILABLE",
    "PROFILE_EXISTS",
    "PROFILE_WRITE_FAILED",
    "INVALID_VPN_MODE",
    "INVALID_GROUP_ID",
    "GEODATA_GROUP_EMPTY",
  ])("lists %s ahead of its Rust site", (code) => {
    expect(BARE_ERROR_CODES.has(code)).toBe(true);
  });

  it.each([
    "GEODATA",
    "PT0S",
    "SNAPSHOT_CAPTURE_OK",
    "TT_CTRL_C_TEST_APP_MARKER",
    "TT_CTRL_C_TEST_CHILD_MARKER",
    "TT_CTRL_C_TEST_CONSOLE_EXE",
    "TT_CTRL_C_TEST_HELPER_PID",
    "F2B_PRESENCE",
    "F2B_ACTIVE",
    "F2B_STATUS",
    "UFW_PRESENCE",
    "UFW_VERBOSE",
    "UFW_NUMBERED",
    "VPN_PORT",
  ])("leaves out the non-error literal %s", (literal) => {
    expect(BARE_ERROR_CODES.has(literal)).toBe(false);
  });

  it("holds only code-shaped entries", () => {
    for (const code of BARE_ERROR_CODES) expect(code).toMatch(/^[A-Z][A-Z0-9_]{2,63}$/);
  });
});

describe("usePresentError log line (hook spy)", () => {
  beforeEach(() => {
    installActivityLogSpy();
  });

  function allLogStrings(): string[] {
    return activityLogSpy.mock.calls.flatMap((c) =>
      c.filter((a): a is string => typeof a === "string"),
    );
  }

  it("logs only the code for a CODE|detail error, never the typed host", () => {
    const { result } = renderHook(() => usePresentError());
    result.current(new Error("SSH_DNS_FAILED|secret.example"), "errors.action.ssh_connect");
    expect(activityLogSpy).toHaveBeenCalledTimes(1);
    expect(activityLogSpy).toHaveBeenCalledWith(
      "ERROR",
      "ui.error action=errors.action.ssh_connect code=SSH_DNS_FAILED",
    );
    for (const s of allLogStrings()) expect(s).not.toContain("secret.example");
  });

  it("logs neither the user nor the host of a russh tail", () => {
    const { result } = renderHook(() => usePresentError());
    result.current(
      new Error("SSH_CONNECT_FAILED|ssh: connect to admin@vpn.example.com port 22: refused"),
      "errors.action.ssh_connect",
    );
    expect(activityLogSpy).toHaveBeenCalledTimes(1);
    expect(activityLogSpy.mock.calls[0][1]).toBe(
      "ui.error action=errors.action.ssh_connect code=SSH_CONNECT_FAILED",
    );
    for (const s of allLogStrings()) {
      expect(s).not.toContain("admin");
      expect(s).not.toContain("vpn.example.com");
    }
  });

  it("logs UNMAPPED for free text and the kind of a rotation body", () => {
    const { result } = renderHook(() => usePresentError());
    result.current(new Error("Connection reset by peer"), "errors.action.generic");
    result.current(
      new Error('{"kind":"SSH_ROTATE_PARTIAL_FAILED","was_rolled_back":false}'),
      "errors.action.generic",
    );
    expect(activityLogSpy.mock.calls.map((c) => c[1])).toEqual([
      "ui.error action=errors.action.generic code=UNMAPPED",
      "ui.error action=errors.action.generic code=SSH_ROTATE_PARTIAL_FAILED",
    ]);
  });

  it.each(["MYHOST", "ADMIN_1"])("logs UNMAPPED for the bare token %s", (token) => {
    const { result } = renderHook(() => usePresentError());
    result.current(new Error(token), "errors.action.ssh_connect");
    expect(activityLogSpy).toHaveBeenCalledTimes(1);
    expect(String(activityLogSpy.mock.calls[0][1])).toMatch(/code=UNMAPPED$/);
    for (const s of allLogStrings()) expect(s).not.toContain(token);
  });

  it("logs a bare backend code as itself", () => {
    const { result } = renderHook(() => usePresentError());
    result.current(new Error("CONFIG_FOLDER_MISSING"), "errors.action.generic");
    expect(activityLogSpy.mock.calls[0][1]).toBe(
      "ui.error action=errors.action.generic code=CONFIG_FOLDER_MISSING",
    );
  });
});

describe("presentError secrets option", () => {
  it("removes a typed password that the backend put in free prose", () => {
    const raw = "auth with password hunter2pw failed";
    const out = presentError(new Error(raw), mockT, ACTION, { secrets: ["hunter2pw"] });
    expect(out.detail).toBeDefined();
    expect(out.detail).not.toContain("hunter2pw");
    const plain = presentError(new Error(raw), mockT, ACTION);
    expect(plain.text).toBe(ACTION);
    expect(plain.detail).toContain("hunter2pw");
  });

  it("removes a secret by exact value before shape redaction (IPv4-shaped secret)", () => {
    const out = presentError(new Error("auth Sx7pw-10.0.0.5 failed"), mockT, ACTION, {
      secrets: ["Sx7pw-10.0.0.5"],
    });
    expect(out.detail).not.toContain("Sx7pw");
    expect(out.detail).toContain("auth");
    expect(out.detail).toContain("failed");
  });

  it("removes a secret that looks like a drive path", () => {
    const out = presentError(new Error("bad value D:\\pw x9zz here"), mockT, ACTION, {
      secrets: ["D:\\pw x9zz"],
    });
    expect(out.detail).not.toContain("x9zz");
    expect(out.detail).toContain("bad value");
  });

  it("removes overlapping secrets longest first", () => {
    const out = redactErrorDetail("x abcdef y", ["abc", "abcdef"]);
    expect(out).not.toContain("def");
    expect(out).not.toContain("abc");
    expect(out.startsWith("x ")).toBe(true);
    expect(out.endsWith(" y")).toBe(true);
  });

  it("ignores empty, null, undefined and under-3-character secrets without throwing", () => {
    const raw = "plain failure with ab inside";
    expect(() => redactErrorDetail(raw, [undefined, null, "", "ab"])).not.toThrow();
    expect(redactErrorDetail(raw, [undefined, null, "", "ab"])).toBe(raw);
  });

  it("yields no detail for an empty raw text even with secrets", () => {
    expect(redactErrorDetail("", ["hunter2pw"])).toBe("");
    const out = presentError("", mockT, ACTION, { secrets: ["hunter2pw"] });
    expect(out.detail).toBeUndefined();
  });
});

describe("useErrorReporter secrets option", () => {
  function Reporter() {
    const report = useErrorReporter();
    return (
      <button
        onClick={() =>
          report(new Error("auth with password hunter2pw failed"), ACTION, {
            secrets: ["hunter2pw"],
          })
        }
      >
        report
      </button>
    );
  }

  afterEach(async () => {
    await i18n.changeLanguage("en");
  });

  it("copies a detail that lacks the typed value", async () => {
    installActivityLogSpy();
    await i18n.changeLanguage("ru");
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    render(
      <SnackBarProvider>
        <Reporter />
      </SnackBarProvider>,
    );
    fireEvent.click(screen.getByText("report"));
    const copy = await screen.findByRole("button", { name: "Скопировать подробности" });
    await waitFor(() => expect(copy).toBeVisible());
    fireEvent.click(copy);
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    const copied = writeText.mock.calls[0][0] as string;
    expect(copied).toContain("failed");
    expect(copied).not.toContain("hunter2pw");
  });
});

describe("duplicate-connection failure end to end", () => {
  const config = { id: "c1", name: "c1", path: "C:\\x\\c1.toml" } as ConfigSummary;
  let writeText: ReturnType<typeof vi.fn>;
  const RAW =
    "Failed to copy profile: access denied C:\\Users\\Иван Петров\\AppData\\x.toml password=hunter2";

  function Harness() {
    const pushSnack = useSnackBar();
    const { t } = useTranslation();
    const { handleDuplicate } = useConfigMutations({
      status: "disconnected",
      activeConfigPath: "",
      isSwitching: false,
      isLiveActive: () => false,
      onDisconnect: vi.fn(),
      reload: vi.fn(),
      refresh: vi.fn(),
      reloadAndReveal: vi.fn(),
      confirm: vi.fn(),
      pushSnack,
      t,
    });
    return <button onClick={() => void handleDuplicate(config)}>go</button>;
  }

  beforeEach(async () => {
    installActivityLogSpy();
    await i18n.changeLanguage("ru");
    writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    vi.mocked(invoke).mockReset();
    vi.mocked(invoke).mockRejectedValue(RAW);
  });

  afterEach(async () => {
    await i18n.changeLanguage("en");
  });

  it("shows the Russian action sentence and a working redacted copy button", async () => {
    render(
      <SnackBarProvider>
        <Harness />
      </SnackBarProvider>,
    );
    fireEvent.click(screen.getByText("go"));

    const copy = await screen.findByRole("button", { name: "Скопировать подробности" });
    await waitFor(() => expect(copy).toBeVisible());
    expect(screen.getByText("Не удалось создать копию подключения")).toBeVisible();
    expect(screen.queryByText(/access denied/)).toBeNull();

    fireEvent.click(copy);
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    const copied = writeText.mock.calls[0][0] as string;
    expect(copied).toContain("access denied");
    for (const secret of ["Иван", "Петров", "hunter2"]) {
      expect(copied).not.toContain(secret);
    }
  });

  it("writes one ui.error line with the code only to the activity log", async () => {
    render(
      <SnackBarProvider>
        <Harness />
      </SnackBarProvider>,
    );
    fireEvent.click(screen.getByText("go"));
    await screen.findByRole("alert");

    const lines = activityLogSpy.mock.calls.filter(
      (c) => typeof c[1] === "string" && c[1].startsWith("ui.error action=" + ACTION),
    );
    expect(lines).toHaveLength(1);
    expect(lines[0][0]).toBe("ERROR");
    expect(lines[0][1]).toBe(`ui.error action=${ACTION} code=UNMAPPED`);
    expect(String(lines[0][1])).not.toContain("err=");
    for (const secret of ["hunter2", "Иван", "Петров", "AppData", "access denied"]) {
      for (const call of activityLogSpy.mock.calls) {
        for (const arg of call) {
          if (typeof arg === "string") expect(arg).not.toContain(secret);
        }
      }
    }
  });
});
