/** The counts `server_enable_ipv6` answers with (counts only, D-29). */
export interface Ipv6EnableCounts {
  profilesUpdated: number;
  profilesFailed: number;
  /** Profiles that already held the address. Absent from an older backend. */
  profilesUnchanged?: number;
  /** Profiles that reach the server by name only and resolve IPv6 themselves. */
  profilesByName?: number;
}

/** The sentence after IPv6 was switched on, chosen from the counts. A failure wins, then an
 *  update, then name-only profiles, then profiles that already had the address; nothing found
 *  last. */
export function ipv6EnableMessageKey(result: Ipv6EnableCounts): string {
  if (result.profilesFailed > 0) return "server.service.ipv6.snack.profile_not_updated";
  if (result.profilesUpdated > 0) return "server.service.ipv6.snack.enabled";
  if ((result.profilesByName ?? 0) > 0) return "server.service.ipv6.snack.by_domain";
  if ((result.profilesUnchanged ?? 0) > 0) return "server.service.ipv6.snack.already";
  return "server.service.ipv6.snack.no_profiles";
}
