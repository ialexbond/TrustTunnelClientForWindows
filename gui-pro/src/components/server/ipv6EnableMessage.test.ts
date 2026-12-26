import { describe, it, expect } from "vitest";
import i18n from "../../shared/i18n";
import { ipv6EnableMessageKey } from "./ipv6EnableMessage";

// Owner check G1 (2026-11-14): IPv6 was switched on for a server whose profile names it by its
// domain, and the panel said there were no profiles of this server.
describe("ipv6EnableMessageKey", () => {
  const base = { profilesUpdated: 0, profilesFailed: 0 };

  it("names a failed profile first", () => {
    expect(ipv6EnableMessageKey({ ...base, profilesFailed: 1, profilesUpdated: 2 })).toBe(
      "server.service.ipv6.snack.profile_not_updated"
    );
  });

  it("says the profiles were updated when one was", () => {
    expect(ipv6EnableMessageKey({ ...base, profilesUpdated: 1, profilesByName: 1 })).toBe(
      "server.service.ipv6.snack.enabled"
    );
  });

  it("says profiles that connect by domain get IPv6 through the domain", () => {
    expect(ipv6EnableMessageKey({ ...base, profilesByName: 1, profilesUnchanged: 1 })).toBe(
      "server.service.ipv6.snack.by_domain"
    );
  });

  it("says profiles that already had the address are set up", () => {
    expect(ipv6EnableMessageKey({ ...base, profilesUnchanged: 2 })).toBe(
      "server.service.ipv6.snack.already"
    );
  });

  it("says there are no profiles only when none was found, also for an older answer", () => {
    expect(ipv6EnableMessageKey(base)).toBe("server.service.ipv6.snack.no_profiles");
  });

  it("has every sentence in both languages", () => {
    for (const lng of ["ru", "en"]) {
      for (const key of ["enabled", "profile_not_updated", "no_profiles", "by_domain", "already"]) {
        const full = `server.service.ipv6.snack.${key}`;
        expect(i18n.t(full, { lng }), `${lng}:${key}`).not.toBe(full);
      }
    }
    expect(i18n.t("server.service.ipv6.snack.by_domain", { lng: "ru" })).toMatch(/по домену/);
  });
});
