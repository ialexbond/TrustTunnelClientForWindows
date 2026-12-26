/**
 * Private and link-local ranges behind the «Доступ к локальной сети» switch.
 *
 * The Kill Switch blocks the routed set minus `[listener.tun] excluded_routes`, so excluding the
 * private ranges lets the router page, printers and shares through with no core change and no new
 * profile key. `killswitch_allow_ports` cannot do this: it allows local ports, not remote hosts.
 * The core has no default list (an absent key is an empty list), so these five are the app's own
 * set. They are ordinary `excluded_routes` entries, which keeps the profile official-client
 * compatible; the Rust side reads the same five strings.
 */
export const LAN_RANGES = [
  "10.0.0.0/8",
  "169.254.0.0/16",
  "172.16.0.0/12",
  "192.168.0.0/16",
  "224.0.0.0/3",
] as const;

const LAN_SET: ReadonlySet<string> = new Set(LAN_RANGES);

/** True only when every one of the five ranges is present; a partial list reads as off. */
export function lanAllowed(excluded: readonly string[] | undefined): boolean {
  const present = new Set((excluded ?? []).map((route) => route.trim()));
  return LAN_RANGES.every((range) => present.has(range));
}

/**
 * Adds the missing ranges at the end (never twice), or removes exactly the five strings and keeps
 * every other entry (IPv6 locals, endpoint routes, the user's own) in its original order.
 */
export function withLanAllowed(excluded: readonly string[] | undefined, on: boolean): string[] {
  const current = [...(excluded ?? [])];
  if (!on) return current.filter((route) => !LAN_SET.has(route.trim()));
  const present = new Set(current.map((route) => route.trim()));
  return [...current, ...LAN_RANGES.filter((range) => !present.has(range))];
}
