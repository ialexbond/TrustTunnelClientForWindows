import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { act, renderHook, screen } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-shell";
import i18n from "../i18n";
import { hookWrapper } from "../../test/test-utils";
import { openExternalLink, useOpenExternalLink } from "./openExternalLink";

describe("openExternalLink", () => {
  beforeEach(() => {
    vi.mocked(open).mockReset();
    vi.mocked(open).mockResolvedValue(undefined);
  });

  it.each([
    ["https://github.com/x", "https://github.com/x"],
    ["HTTPS://Example.org/a", "HTTPS://Example.org/a"],
    ["  https://a.b  ", "https://a.b"],
  ])("opens %j", async (input, expected) => {
    const onBlocked = vi.fn();
    await expect(openExternalLink(input, onBlocked)).resolves.toBe(true);
    expect(open).toHaveBeenCalledWith(expected);
    expect(onBlocked).not.toHaveBeenCalled();
  });

  it.each([
    "http://a.b",
    "file:///C:/x",
    "javascript:alert(1)",
    "/relative",
    "",
    "   ",
    undefined,
    null,
    "https://a b",
    "https://",
  ])("refuses %j and reports it once as a scheme refusal", async (input) => {
    const onBlocked = vi.fn();
    await expect(openExternalLink(input, onBlocked)).resolves.toBe(false);
    expect(open).not.toHaveBeenCalled();
    expect(onBlocked).toHaveBeenCalledTimes(1);
    expect(onBlocked).toHaveBeenCalledWith("scheme");
  });

  it("reports a failed browser launch of an https link as open_failed, not as a scheme refusal", async () => {
    vi.mocked(open).mockRejectedValue(new Error("not allowed by scope"));
    const onBlocked = vi.fn();
    await expect(openExternalLink("https://a.b", onBlocked)).resolves.toBe(false);
    expect(onBlocked).toHaveBeenCalledTimes(1);
    expect(onBlocked).toHaveBeenCalledWith("open_failed");
  });

  it("opens an upper-case HTTPS link whose launch resolves and reports nothing", async () => {
    const onBlocked = vi.fn();
    await expect(openExternalLink("HTTPS://EXAMPLE.COM", onBlocked)).resolves.toBe(true);
    expect(onBlocked).not.toHaveBeenCalled();
  });
});

describe("useOpenExternalLink notices", () => {
  const URL_WITH_SECRET = "https://example.com/path?token=s3cret";
  let consoleSpies: Array<ReturnType<typeof vi.spyOn>>;

  beforeEach(() => {
    i18n.changeLanguage("ru");
    vi.mocked(open).mockReset();
    vi.mocked(open).mockResolvedValue(undefined);
    vi.mocked(invoke).mockClear();
    consoleSpies = (["log", "info", "warn", "error", "debug"] as const).map((m) =>
      vi.spyOn(console, m).mockImplementation(() => {}),
    );
  });

  afterEach(() => {
    consoleSpies.forEach((spy) => spy.mockRestore());
  });

  const openVia = async (href: string) => {
    const { result } = renderHook(() => useOpenExternalLink(), { wrapper: hookWrapper });
    await act(async () => {
      await result.current(href);
    });
  };

  it.each(["http://x", "javascript:alert(1)", "/relative"])(
    "shows the https-only notice for %j",
    async (href) => {
      await openVia(href);
      expect(screen.getByRole("alert")).toHaveTextContent(i18n.t("errors.link_blocked"));
    },
  );

  it("tells a valid https link whose browser launch failed that it could not be opened", async () => {
    vi.mocked(open).mockRejectedValue(new Error("no default browser"));
    await openVia(URL_WITH_SECRET);
    const alert = screen.getByRole("alert");
    expect(alert).toHaveTextContent("Не удалось открыть ссылку в браузере.");
    expect(alert).not.toHaveTextContent(i18n.t("errors.link_blocked"));
  });

  it("shows nothing for an upper-case HTTPS link that opens", async () => {
    await openVia("HTTPS://EXAMPLE.COM");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("never passes the URL to a log or console call (D-29)", async () => {
    vi.mocked(open).mockRejectedValue(new Error("no default browser"));
    await openVia(URL_WITH_SECRET);
    for (const spy of consoleSpies) {
      expect(JSON.stringify(spy.mock.calls)).not.toContain("s3cret");
    }
    expect(JSON.stringify(vi.mocked(invoke).mock.calls)).not.toContain("s3cret");
  });
});
