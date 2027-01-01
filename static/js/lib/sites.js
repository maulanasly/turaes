import { parseTs } from "./format.js";

const DAY = 24 * 3600 * 1000;
// Certbot renews 30 days before the end, so this means renewal keeps failing.
const LATE_DAYS = 14;

// What the certificate column says, and whether it needs attention.
export function certStatus(site, now = Date.now()) {
  if (!site.https) return { text: "No HTTPS", late: false };
  const ends = site.cert_expires_at ? parseTs(site.cert_expires_at) : NaN;
  if (Number.isNaN(ends)) return { text: "Date unknown", late: false };
  const days = Math.floor((ends - now) / DAY);
  if (days < 0) return { text: "Expired", late: true };
  return { text: `${days} ${days === 1 ? "day" : "days"} left`, late: days < LATE_DAYS };
}
