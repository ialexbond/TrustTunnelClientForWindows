import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { errorLogCode } from "../../shared/utils/presentError";
import type { SshParams } from "./useServerStats";

// ═══════════════════════════════════════════════════════
// Types mirroring Rust server_geoip::GeoIpInfo struct.
// Source: gui-pro/src-tauri/src/ssh/server/server_geoip.rs
// ═══════════════════════════════════════════════════════

export interface GeoIpInfo {
  country: string;
  country_code: string;
  flag_emoji: string;
}

interface CachedGeoIp extends GeoIpInfo {
  fetched_at: string; // ISO
}

// ═══════════════════════════════════════════════════════
// localStorage cache with 30-day TTL (D-06).
// Pattern source: gui-pro/src/components/server/useMtProtoState.ts:41-73
// ═══════════════════════════════════════════════════════

const STORAGE_PREFIX = "tt_geoip_";
const TTL_MS = 30 * 24 * 60 * 60 * 1000; // 30 days

function getCacheKey(host: string): string {
  return `${STORAGE_PREFIX}${host}`;
}

// IN-08: PURE read — returns the cached geo or null (on miss / corrupt / expired)
// WITHOUT any localStorage write. It used to `removeItem` expired entries inline, which
// made it a side-effecting function unsafe to call from a render-path lazy useState
// initializer (it double-runs in StrictMode). Expired-entry cleanup now lives in the
// hook's effect (clearExpiredCache), so this stays safe to call during render.
function loadCache(host: string): GeoIpInfo | null {
  try {
    const raw = localStorage.getItem(getCacheKey(host));
    if (!raw) return null;
    const parsed = JSON.parse(raw) as CachedGeoIp;
    if (!parsed.country || !parsed.flag_emoji || !parsed.fetched_at) {
      return null;
    }
    const age = Date.now() - new Date(parsed.fetched_at).getTime();
    if (Number.isNaN(age) || age > TTL_MS) {
      // Expired or invalid date — treat as a miss (cleanup happens in the effect).
      return null;
    }
    return {
      country: parsed.country,
      country_code: parsed.country_code,
      flag_emoji: parsed.flag_emoji,
    };
  } catch {
    // Corrupt JSON or any other error — treat as cache miss.
    return null;
  }
}

// IN-08: the side-effecting half split out of loadCache. Removes the stored entry for a
// host when it is expired/invalid/corrupt, so a later mount refetches instead of reading
// stale JSON. Safe to call only from an effect (never the render path). Never throws.
function clearExpiredCache(host: string): void {
  try {
    const raw = localStorage.getItem(getCacheKey(host));
    if (!raw) return;
    let shouldRemove = false;
    try {
      const parsed = JSON.parse(raw) as CachedGeoIp;
      const age = Date.now() - new Date(parsed.fetched_at).getTime();
      shouldRemove =
        !parsed.country ||
        !parsed.flag_emoji ||
        !parsed.fetched_at ||
        Number.isNaN(age) ||
        age > TTL_MS;
    } catch {
      // Corrupt JSON — drop it.
      shouldRemove = true;
    }
    if (shouldRemove) localStorage.removeItem(getCacheKey(host));
  } catch {
    // localStorage unavailable — nothing to clean.
  }
}

function saveCache(host: string, info: GeoIpInfo): void {
  try {
    const cached: CachedGeoIp = {
      ...info,
      fetched_at: new Date().toISOString(),
    };
    localStorage.setItem(getCacheKey(host), JSON.stringify(cached));
  } catch {
    // localStorage может быть недоступен (privacy mode / quota) — не блокируем UI.
  }
}

// ═══════════════════════════════════════════════════════
// Best-effort cached country read (06-uat fix 14)
// ═══════════════════════════════════════════════════════
//
// readCachedCountryCode returns the GeoIP country_code already in the localStorage
// cache for a host, or "" when it is not (yet) cached / expired. It NEVER triggers a
// fetch and NEVER throws — it is used to OPTIONALLY brand the save-dialog default
// filename with a country prefix without blocking or slowing the save. When the
// country isn't readily available we simply omit the prefix (06-uat fix 14).
export function readCachedCountryCode(host: string): string {
  if (!host) return "";
  const cached = loadCache(host);
  return cached?.country_code || "";
}

// ═══════════════════════════════════════════════════════
// Hook (Phase 13, D-16)
// ═══════════════════════════════════════════════════════

/**
 * useServerGeoIp — fire-once GeoIP lookup с TTL-кешем в localStorage.
 *
 * - При монтировании: cache hit → сразу geo; cache miss/expired → invoke + save.
 * - Ошибка invoke → geo=null, error=<stable code>. Карточка Страна покажет `—` (D-14).
 * - Повторные renders не вызывают invoke (fire-once на host).
 */
export function useServerGeoIp(sshParams: SshParams) {
  // Only these five go into the call, never the whole object (H-01).
  const { host, port, user, password, keyPath } = sshParams;

  // WR-03 fix: reduce loadCache calls per mount (was 3 — two lazy initializers
  // plus one in the effect body). Now: 1 call at mount for `geo` lazy init +
  // 1 call in the effect body for consistency (same-tick race protection if
  // localStorage is mutated between init and effect). `loading` derives from
  // the already-initialized `geo` closure value — no extra localStorage read.
  const [geo, setGeo] = useState<GeoIpInfo | null>(() => loadCache(host));
  // React guarantees useState initializers run in order — `geo` is already set
  // via the previous useState call when this one runs, so reading `geo` here
  // is safe and avoids a second loadCache.
  const [loading, setLoading] = useState<boolean>(() => geo === null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;

    // Microtask hop so setState calls aren't synchronous in effect body
    // (react-hooks/set-state-in-effect). Microtask resolves before paint — no
    // visible flash for cache-hit users.
    void Promise.resolve().then(() => {
      if (cancelled) return;

      // Single loadCache call per effect run (WR-03 — was duplicated across init
      // and effect body before). On first mount with a fresh cache hit, this
      // matches the lazy-init already done in useState, so setGeo is a no-op.
      const cached = loadCache(host);
      if (cached) {
        setGeo(cached);
        setLoading(false);
        setError(null);
        return;
      }

      // Cache miss — invoke and persist. IN-08: drop any expired/corrupt stored entry
      // here (the cleanup moved out of the now-pure loadCache) before refetching.
      clearExpiredCache(host);
      setGeo(null);
      setLoading(true);
      setError(null);

      invoke<GeoIpInfo>("get_server_geoip", { host, port, user, password, keyPath })
        .then((info) => {
          if (cancelled) return;
          setGeo(info);
          saveCache(host, info);
        })
        .catch((e) => {
          if (cancelled) return;
          setGeo(null);
          // D-14: keep geo=null, card shows `—`. Only the stable code is kept (D-29): the raw
          // text can carry the typed host or user and nothing renders this state.
          setError(errorLogCode(e));
        })
        .finally(() => {
          if (cancelled) return;
          setLoading(false);
        });
    });

    return () => {
      cancelled = true;
    };
  }, [host, port, user, password, keyPath]);

  return { geo, loading, error };
}
