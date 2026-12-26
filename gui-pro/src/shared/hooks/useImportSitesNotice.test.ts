import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { captureListeners } from "../../test/fixtures/events";
import i18n from "../i18n";
import { useImportSitesNotice } from "./useImportSitesNotice";

describe("useImportSitesNotice", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.useFakeTimers({ toFake: ["performance"] });
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("says once per import that the list of sites stayed behind", async () => {
    const events = captureListeners();
    const push = vi.fn();
    renderHook(() => useImportSitesNotice(push));
    expect(events.count("import-sites-left-out")).toBe(1);

    // Three files dropped together.
    act(() => {
      for (let i = 0; i < 3; i++) events.emitEvent("import-sites-left-out");
    });
    expect(push).toHaveBeenCalledTimes(1);
    expect(push).toHaveBeenCalledWith(i18n.t("connection.snackbar.sites_left_out"), "warning");

    // Another import, later.
    vi.advanceTimersByTime(6_000);
    act(() => events.emitEvent("import-sites-left-out"));
    expect(push).toHaveBeenCalledTimes(2);
  });

  it("stops listening with the window", async () => {
    const events = captureListeners();
    const { unmount } = renderHook(() => useImportSitesNotice(vi.fn()));
    unmount();
    await act(async () => {
      await Promise.resolve();
    });
    expect(events.count("import-sites-left-out")).toBe(0);
  });
});
