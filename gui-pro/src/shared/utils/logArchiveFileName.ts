/** `TrustTunnel-logs-2026-11-14_13-50.zip`: the default name of «Сохранить логи в архив». It sorts
 * by time and says what it is; the time is the PC's local time, like the logs inside. */
export function logArchiveFileName(now: Date): string {
  const two = (n: number) => String(n).padStart(2, "0");
  return (
    `TrustTunnel-logs-${now.getFullYear()}-${two(now.getMonth() + 1)}-${two(now.getDate())}` +
    `_${two(now.getHours())}-${two(now.getMinutes())}.zip`
  );
}
