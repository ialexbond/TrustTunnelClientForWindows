// G-39-37: certbot's weekly-limit answer ends with «retry after 2026-11-13 15:16:30 UTC». Fixed digit
// counts and no nested quantifiers keep the match linear on any server-supplied text (T-39-209).
const LE_RETRY_AFTER = /retry after (\d{4})-(\d{2})-(\d{2}) (\d{2}):(\d{2}):(\d{2}) UTC/i;

/** The UTC instant certbot names in its rate-limit answer, or null when it is absent or not a real date. */
export function parseLetsEncryptRetryAfter(text: string): Date | null {
  const m = LE_RETRY_AFTER.exec(text);
  if (!m) return null;
  const [year, month, day, hour, minute, second] = m.slice(1).map(Number);
  const at = new Date(Date.UTC(year, month - 1, day, hour, minute, second));
  // Date.UTC rolls 2026-13-45 over silently; a round trip rejects such invented dates.
  if (
    Number.isNaN(at.getTime()) ||
    at.getUTCFullYear() !== year || at.getUTCMonth() !== month - 1 || at.getUTCDate() !== day ||
    at.getUTCHours() !== hour || at.getUTCMinutes() !== minute || at.getUTCSeconds() !== second
  ) {
    return null;
  }
  return at;
}

/** Day, month and time in the user's own time zone. */
export function formatLetsEncryptRetryTime(at: Date, language: string): string {
  return new Intl.DateTimeFormat(language, {
    day: "numeric", month: "long", hour: "2-digit", minute: "2-digit",
  }).format(at);
}
