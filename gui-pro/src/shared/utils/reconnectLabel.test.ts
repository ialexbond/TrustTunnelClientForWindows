import { describe, expect, it } from "vitest";

import i18n from "../i18n";
import { reconnectLabel } from "./reconnectLabel";

/**
 * The interpretation layer between the backend's two integers and the sentence a person reads.
 * Every case here is one the owner actually hit or asked for during 28-UAT (tests 1 and 3), so the
 * names say what the user sees rather than which branch runs.
 */
describe("reconnectLabel", () => {
  it("counts retries when one server is being retried", () => {
    // The server is not in question — it is the one on screen. What is in question is patience.
    expect(reconnectLabel({ attempt: 3, max: 10, failover: false })).toEqual({
      key: "status.reconnect_attempt",
      vars: { attempt: 3, max: 10 },
    });
  });

  it("says how long the pause is when the connection keeps breaking", () => {
    const label = reconnectLabel({ attempt: 1, max: 10, failover: false, pause_secs: 30 });
    expect(label).toEqual({ key: "status.reconnect_pause", vars: { seconds: 30 } });
    expect(i18n.t(label.key, { lng: "ru", ...label.vars })).toBe("Пауза 30 с: связь обрывается");
  });

  it("names the server and its place in the queue when a walk has somewhere to go", () => {
    expect(
      reconnectLabel({ attempt: 2, max: 4, failover: true, server: "NL Hip Hosting" }),
    ).toEqual({
      key: "status.failover_to_of",
      vars: { server: "NL Hip Hosting", attempt: 2, max: 4 },
    });
  });

  it("drops the position when there is only one candidate — «1 из 1» is the complaint itself", () => {
    // The words: «вообще это тупо, когда попытка один из одного». With a single candidate
    // the numbers carry nothing the sentence does not already say, so they are not shown at all.
    const label = reconnectLabel({ attempt: 1, max: 1, failover: true, server: "US relay7 PL" });
    expect(label).toEqual({ key: "status.failover_to", vars: { server: "US relay7 PL" } });
    expect(label.vars).not.toHaveProperty("attempt");
    expect(label.vars).not.toHaveProperty("max");
  });

  it("falls back to the position when the server has no readable name", () => {
    // Unreadable or unnamed config: say what is happening, never invent a server.
    expect(reconnectLabel({ attempt: 2, max: 4, failover: true, server: null })).toEqual({
      key: "status.failover_candidate",
      vars: { attempt: 2, max: 4 },
    });
  });

  it("falls back to a bare sentence when there is neither a name nor a useful position", () => {
    expect(reconnectLabel({ attempt: 1, max: 1, failover: true })).toEqual({
      key: "status.failover_next",
      vars: {},
    });
  });

  it("treats a blank or whitespace name as no name at all", () => {
    // A config saved with an empty name must not render «Переключение на «  »».
    expect(reconnectLabel({ attempt: 2, max: 3, failover: true, server: "   " })).toEqual({
      key: "status.failover_candidate",
      vars: { attempt: 2, max: 3 },
    });
  });

  it("ignores a server name on a plain reconnect", () => {
    // Defensive: naming the server the user is already on would add a word and no information.
    expect(reconnectLabel({ attempt: 2, max: 10, failover: false, server: "US relay7 PL" })).toEqual(
      { key: "status.reconnect_attempt", vars: { attempt: 2, max: 10 } },
    );
  });
});

/**
 * D-14: the walk reads «Пробую X — N из M». The label function only picks a key; the words live in
 * the locale files, so these cases render through the app's own i18n instance — the same path the
 * status line and the card take.
 */
describe("walk wording (D-14)", () => {
  const render = (lng: "ru" | "en", label: { key: string; vars: Record<string, string | number> }) =>
    i18n.t(label.key, { lng, ...label.vars });

  it("reads «Пробую X — N из M» for a named step, with no quotes around the name", () => {
    const label = reconnectLabel({ attempt: 2, max: 5, failover: true, server: "Германия" });
    expect(label.key).toBe("status.failover_to_of");
    expect(render("ru", label)).toBe("Пробую Германия — 2 из 5");
    expect(render("en", label)).toBe("Trying Германия — 2 of 5");
  });

  it("reads «Пробую X» when the walk has a single candidate", () => {
    const label = reconnectLabel({ attempt: 1, max: 1, failover: true, server: "Германия" });
    expect(render("ru", label)).toBe("Пробую Германия");
    expect(render("en", label)).toBe("Trying Германия");
  });

  it("reads «Пробую сервер N из M» when the name cannot be read, without inventing one", () => {
    const label = reconnectLabel({ attempt: 2, max: 5, failover: true, server: null });
    expect(render("ru", label)).toBe("Пробую сервер 2 из 5");
    expect(render("en", label)).toBe("Trying server 2 of 5");
  });
});

/**
 * D-07 / D-08: an attempt over HTTP/2 says so. The flag is a bool from the backend; the sentence
 * and the server name come from the existing fields, never from a protocol code.
 */
describe("HTTP/2 attempts (D-07, D-08)", () => {
  const render = (lng: "ru" | "en", label: { key: string; vars: Record<string, string | number> }) =>
    i18n.t(label.key, { lng, ...label.vars });

  it("names the lost server on the one HTTP/2 attempt of a walk", () => {
    const label = reconnectLabel({ attempt: 1, max: 1, failover: true, server: "Германия", http2_retry: true });
    expect(label).toEqual({ key: "status.failover_http2", vars: { server: "Германия" } });
    expect(render("ru", label)).toBe("Пробую Германия по HTTP/2");
    expect(render("en", label)).toBe("Trying Германия over HTTP/2");
  });

  it("says so without a name when the server name cannot be read", () => {
    for (const server of [null, undefined, "  "]) {
      const label = reconnectLabel({ attempt: 1, max: 1, failover: true, server, http2_retry: true });
      expect(label).toEqual({ key: "status.failover_http2_unnamed", vars: {} });
    }
    expect(render("ru", { key: "status.failover_http2_unnamed", vars: {} })).toBe("Пробую подключиться по HTTP/2");
  });

  it("marks an HTTP/2 attempt inside the single-server reconnect loop", () => {
    const label = reconnectLabel({ attempt: 2, max: 10, failover: false, http2_retry: true });
    expect(label).toEqual({ key: "status.reconnect_attempt_http2", vars: { attempt: 2, max: 10 } });
    expect(render("ru", label)).toBe("Попытка 2 из 10 (HTTP/2)");
    expect(render("en", label)).toBe("Attempt 2 of 10 (HTTP/2)");
  });

  it("leaves every label unchanged when the flag is false or absent", () => {
    expect(reconnectLabel({ attempt: 2, max: 10, failover: false, http2_retry: false }).key).toBe("status.reconnect_attempt");
    expect(reconnectLabel({ attempt: 2, max: 4, failover: true, server: "X", http2_retry: false }).key).toBe("status.failover_to_of");
  });
});
