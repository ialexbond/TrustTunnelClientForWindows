import { describe, it, expect } from "vitest";
import { deriveCamouflageView } from "./camouflageView";
import type { CamouflageFailure, CamouflageStatus, CamouflageStatusKind } from "./useCamouflageState";

function status(kind: CamouflageStatusKind): CamouflageStatus {
  return { status: kind, domain: "vpn.example.org", managedByUs: kind !== "manual" };
}

function failure(kind: CamouflageFailure["kind"], operation: CamouflageFailure["operation"] = "enable"): CamouflageFailure {
  return { kind, operation, code: "CAMOUFLAGE_SITE_CHECK_FAILED", message: "m" };
}

function view(over: {
  loading?: boolean;
  busy?: boolean;
  failure?: CamouflageFailure | null;
  status?: CamouflageStatus | null;
}) {
  return deriveCamouflageView({ loading: false, busy: false, failure: null, status: null, ...over });
}

describe("deriveCamouflageView: priority", () => {
  it("is loading before anything else", () => {
    expect(view({ loading: true, busy: true, failure: failure("not_restored"), status: status("needs_restore") })).toBe(
      "loading",
    );
  });

  it("is applying while a change runs, ahead of the server's status and a failure", () => {
    expect(view({ busy: true, failure: failure("not_restored"), status: status("needs_restore") })).toBe("applying");
  });

  it("keeps the unfinished-change view even when the last restore failed again", () => {
    expect(view({ failure: failure("not_restored"), status: status("needs_restore") })).toBe("needs_restore");
  });

  it("shows a pending change as pending, ahead of a failure", () => {
    expect(view({ failure: failure("connection_lost"), status: status("pending") })).toBe("pending");
  });
});

describe("deriveCamouflageView: failures", () => {
  it.each(["not_restored", "connection_lost"] as const)("reads a %s failure as not restored", (kind) => {
    expect(view({ failure: failure(kind), status: status("off") })).toBe("failed_not_restored");
  });

  it("reads a broken status as not restored without any failure", () => {
    expect(view({ status: status("broken") })).toBe("failed_not_restored");
  });

  it("reads an undone switch-on as «did not turn on»", () => {
    expect(view({ failure: failure("restored", "enable"), status: status("off") })).toBe("failed_restored");
  });

  it.each(["disable", "replace", "restore_builtin"] as const)(
    "lets the status stay the truth after an undone %s",
    (operation) => {
      expect(view({ failure: failure("restored", operation), status: status("on_builtin") })).toBe("on_builtin");
    },
  );

  it("lets the status stay the truth after a refusal that changed nothing", () => {
    expect(view({ failure: failure("other"), status: status("off") })).toBe("off");
  });
});

describe("deriveCamouflageView: the status itself", () => {
  it("is unknown while no status could be read", () => {
    expect(view({ status: null })).toBe("unknown");
  });

  it.each(["off", "unavailable", "on_builtin", "on_custom", "manual"] as const)("passes %s through", (kind) => {
    expect(view({ status: status(kind) })).toBe(kind);
  });
});
