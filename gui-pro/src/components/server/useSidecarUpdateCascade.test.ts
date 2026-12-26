/**
 * useSidecarUpdateCascade: the one owner of "this server has an update" (D-05). It compares what
 * the panel's probe says about the server with GitHub's list and with what the app itself can
 * install, and remembers which update the user has seen.
 */
import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { useSidecarUpdateCascade } from "./useSidecarUpdateCascade";
import { type SshCredentials } from "./SshConnectForm";

// E-17 (Plan 09-13): GitHub sends the list in the order of publishing, so the newest version is not
// the first one here.
vi.mock("./useSidecarVersions", () => ({
  useSidecarVersions: () => ({
    versions: ["1.0.30", "1.0.33", "1.0.31"].map((version) => ({
      version,
      tag: `v${version}`,
      assetDownloadUrl: "",
      assetSizeBytes: 0,
      publishedAt: "",
    })),
    loading: false,
    error: null,
    refresh: vi.fn(),
  }),
}));

const CREDS: SshCredentials = {
  host: "10.0.0.1",
  port: "22",
  user: "root",
  password: "secret",
};

function renderCascade(onSidecarUpdateChange?: (hasUpdate: boolean) => void) {
  return renderHook(
    ({ creds }: { creds: SshCredentials | null }) =>
      useSidecarUpdateCascade({ creds, onSidecarUpdateChange }),
    { initialProps: { creds: CREDS as SshCredentials | null } },
  );
}

describe("useSidecarUpdateCascade", () => {
  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
  });

  it("knows an update only for a server whose version is known and older", () => {
    const { result } = renderCascade();
    expect(result.current.localSidecarAvailable).toBe(false);
    expect(result.current.sidecarUpdateVisible).toBe(false);

    act(() => result.current.setServerInfoVersion("1.0.33"));
    expect(result.current.localSidecarAvailable).toBe(false);

    // E-17: newer than the first entry of the list, older than its newest one.
    act(() => result.current.setServerInfoVersion("1.0.32"));
    expect(result.current.localSidecarAvailable).toBe(true);
    expect(result.current.sidecarUpdateVisible).toBe(true);
  });

  it("offers the version the app brings along before GitHub lists it", () => {
    const { result } = renderCascade();
    act(() => result.current.setServerInfoVersion("1.0.33", ["1.1.0", "1.1.0-mod.1"]));
    expect(result.current.localSidecarAvailable).toBe(true);
    act(() => result.current.setServerInfoVersion("1.1.0", ["1.1.0", "1.1.0-mod.1"]));
    // Our build is a choice, not an update of the official server.
    expect(result.current.localSidecarAvailable).toBe(false);
  });

  it("leaves a server with our build alone until there is a newer one of ours", () => {
    const { result } = renderCascade();
    act(() => result.current.setServerInfoVersion("1.0.31-mod.1", ["1.0.33", "1.0.31-mod.1"]));
    expect(result.current.localSidecarAvailable).toBe(false);
    act(() => result.current.setServerInfoVersion("1.0.31-mod.1", ["1.0.33", "1.0.33-mod.1"]));
    expect(result.current.localSidecarAvailable).toBe(true);
  });

  it("tells the app about the dot, first that there is none", () => {
    const onSidecarUpdateChange = vi.fn();
    const { result } = renderCascade(onSidecarUpdateChange);
    expect(onSidecarUpdateChange).toHaveBeenLastCalledWith(false);
    act(() => result.current.setServerInfoVersion("1.0.31"));
    expect(onSidecarUpdateChange).toHaveBeenLastCalledWith(true);
  });

  it("puts the dot out at once when the user has seen the update, and only the dot", () => {
    const onSidecarUpdateChange = vi.fn();
    const { result } = renderCascade(onSidecarUpdateChange);
    // Nothing to dismiss yet: no mark for an empty version may appear.
    act(() => result.current.handleSidecarUpdateSeen());
    expect(sessionStorage).toHaveLength(0);

    act(() => result.current.setServerInfoVersion("1.0.31"));
    act(() => result.current.handleSidecarUpdateSeen());
    expect(sessionStorage.getItem("tt_dismissed_update_1.0.33")).toBe("true");
    expect(result.current.sidecarUpdateVisible).toBe(false);
    expect(onSidecarUpdateChange).toHaveBeenLastCalledWith(false);
    // The arrow on the Overview card stays until the update is installed.
    expect(result.current.localSidecarAvailable).toBe(true);
    // The next version is a new reason for the dot.
    act(() => result.current.setServerInfoVersion("1.0.31", ["1.0.34"]));
    expect(result.current.sidecarUpdateVisible).toBe(true);
  });

  it("UAT-2: the dot is put out for one launch of the app, not for ever", () => {
    // A mark from the older, permanent scope says nothing.
    localStorage.setItem("tt_dismissed_update_1.0.33", "true");
    const fresh = renderCascade();
    act(() => fresh.result.current.setServerInfoVersion("1.0.31"));
    expect(fresh.result.current.sidecarUpdateVisible).toBe(true);
    fresh.unmount();

    sessionStorage.setItem("tt_dismissed_update_1.0.33", "true");
    const seen = renderCascade();
    act(() => seen.result.current.setServerInfoVersion("1.0.31"));
    expect(seen.result.current.localSidecarAvailable).toBe(true);
    expect(seen.result.current.sidecarUpdateVisible).toBe(false);
  });

  it("E-10: forgets the server the user has left", () => {
    const { result, rerender } = renderCascade();
    act(() => result.current.setServerInfoVersion("1.0.31"));
    expect(result.current.localSidecarAvailable).toBe(true);
    rerender({ creds: null });
    expect(result.current.localSidecarAvailable).toBe(false);
    // Back on a server: nothing is known about it before its own probe.
    rerender({ creds: { ...CREDS, host: "10.0.0.2" } });
    expect(result.current.localSidecarAvailable).toBe(false);
  });
});
