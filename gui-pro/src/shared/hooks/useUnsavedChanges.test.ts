import { describe, it, expect, afterEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { publishUnsaved, type UnsavedSnapshot } from "../utils/saveCoordinator";
import { useUnsavedChanges, unsavedBarState, canOfferReconnect } from "./useUnsavedChanges";

function snap(over: Partial<UnsavedSnapshot> = {}): UnsavedSnapshot {
  return { dirty: true, affectsTunnel: true, invalid: false, sources: ["routing"], ...over };
}

describe("unsavedBarState (D-01, D-05, D-14)", () => {
  it("is hidden when nothing is dirty, whatever the status", () => {
    expect(unsavedBarState(snap({ dirty: false, sources: [] }), "connected")).toBe("hidden");
    expect(unsavedBarState(snap({ dirty: false, sources: [] }), "connecting")).toBe("hidden");
  });

  it("is locked while connecting", () => {
    expect(unsavedBarState(snap(), "connecting")).toBe("locked");
  });

  it("is invalid for an invalid draft even with the VPN off", () => {
    expect(unsavedBarState(snap({ invalid: true }), "disconnected")).toBe("invalid");
  });

  it("is pending for connected, reconnecting and recovering", () => {
    expect(unsavedBarState(snap(), "connected")).toBe("pending");
    expect(unsavedBarState(snap(), "reconnecting")).toBe("pending");
    expect(unsavedBarState(snap(), "recovering")).toBe("pending");
  });

  it("is hidden with the VPN off, disconnecting or in error (auto-save territory)", () => {
    expect(unsavedBarState(snap(), "disconnected")).toBe("hidden");
    expect(unsavedBarState(snap(), "disconnecting")).toBe("hidden");
    expect(unsavedBarState(snap(), "error")).toBe("hidden");
  });
});

describe("canOfferReconnect (D-08)", () => {
  it("is true only for pending + connected + affectsTunnel", () => {
    expect(canOfferReconnect(snap(), "connected")).toBe(true);
    expect(canOfferReconnect(snap({ affectsTunnel: false }), "connected")).toBe(false);
    expect(canOfferReconnect(snap(), "reconnecting")).toBe(false);
    expect(canOfferReconnect(snap(), "recovering")).toBe(false);
    expect(canOfferReconnect(snap(), "connecting")).toBe(false);
    expect(canOfferReconnect(snap(), "disconnected")).toBe(false);
    expect(canOfferReconnect(snap({ dirty: false, sources: [] }), "connected")).toBe(false);
  });
});

describe("useUnsavedChanges", () => {
  afterEach(() => {
    publishUnsaved("routing", null);
  });

  it("follows the shared store", () => {
    const { result } = renderHook(() => useUnsavedChanges());
    expect(result.current.dirty).toBe(false);

    act(() => {
      publishUnsaved("routing", { dirty: true, affectsTunnel: true, invalid: false });
    });
    expect(result.current.dirty).toBe(true);
    expect(result.current.sources).toEqual(["routing"]);

    act(() => {
      publishUnsaved("routing", null);
    });
    expect(result.current.dirty).toBe(false);
  });
});
