/**
 * Put a switch back after a refused write, on the value the APP reports.
 *
 * NOT the inverse of what was pressed: inverting locally assumes the write was the only thing that
 * could have changed the setting, and after a failure that assumption is exactly what is in doubt.
 * The FAB-05 re-read the geodata row already did is the pattern; this generalises it. If even the
 * re-read fails there is nothing to ask, so the switch falls back to the last value the app
 * reported — still a value it gave us, never one invented here.
 */
export async function revertTo(
  apply: (value: boolean) => void,
  lastReported: boolean,
  reread: () => Promise<boolean>
) {
  try {
    apply(await reread());
  } catch {
    apply(lastReported);
  }
}
