// A schedule as the form shows it, and as the cron lines the server takes.

export const HOURS = [1, 2, 3, 4, 6, 8, 12];
export const WEEKDAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
export const MAX_LINES = 4;

export const MODES = [
  ["daily", "Daily"], ["hours", "Every few hours"], ["weekly", "Weekly"],
  ["monthly", "Monthly"], ["custom", "Custom"], ["off", "No schedule"],
];

const num = (text, max) => /^\d{1,2}$/.test(text) && Number(text) <= max ? Number(text) : null;
const clock = (hour, minute) => `${String(hour).padStart(2, "0")}:${String(minute).padStart(2, "0")}`;

// "08:30, 17:00" as [[8, 30], [17, 0]], or null when a time is wrong.
export function parseTimes(text) {
  const parts = String(text || "").split(/[,\s]+/).filter(Boolean);
  const times = parts.map((p) => {
    const m = /^(\d{1,2}):(\d{2})$/.exec(p);
    return m && Number(m[1]) < 24 && Number(m[2]) < 60 ? [Number(m[1]), Number(m[2])] : null;
  });
  return times.length > 0 && times.every(Boolean) ? times : null;
}

// Returns {lines} or {error}.
export function toCron(form) {
  if (form.mode === "off") return { lines: [] };
  if (form.mode === "custom") {
    const lines = form.custom.split("\n").map((l) => l.trim()).filter(Boolean);
    return lines.length > 0 ? { lines } : { error: "Enter at least one cron line." };
  }
  if (form.mode === "hours") {
    return { lines: [`0 ${form.every === 1 ? "*" : `*/${form.every}`} * * *`] };
  }
  const times = parseTimes(form.times);
  if (!times) return { error: "Enter times like 02:30, separated by commas." };
  let days = "* * *";
  if (form.mode === "weekly") {
    if (form.weekdays.length === 0) return { error: "Choose at least one day." };
    days = `* * ${[...form.weekdays].sort((a, b) => a - b).join(",")}`;
  }
  if (form.mode === "monthly") days = `${form.monthday} * *`;
  // Times with the same minute fit on one line.
  const byMinute = new Map();
  for (const [hour, minute] of times) {
    byMinute.set(minute, [...new Set([...(byMinute.get(minute) || []), hour])].sort((a, b) => a - b));
  }
  if (byMinute.size > MAX_LINES) return { error: `Use at most ${MAX_LINES} different minutes.` };
  return { lines: [...byMinute].map(([minute, hours]) => `${minute} ${hours.join(",")} ${days}`) };
}

export function emptySchedule() {
  return { mode: "daily", times: "02:30", every: 6, weekdays: [0], monthday: "1", custom: "" };
}

// The form for stored cron lines. What the simple choices cannot express
// stays as it is under Custom.
export function fromCron(lines) {
  const base = { ...emptySchedule(), custom: lines.join("\n") };
  if (lines.length === 0) return { ...base, mode: "off" };
  const custom = { ...base, mode: "custom" };
  const rows = lines.map((l) => l.trim().split(/\s+/));
  if (rows.some((r) => r.length !== 5)) return custom;
  const [minute, hour, , ,] = rows[0];
  const every = hour === "*" ? 1 : Number((/^\*\/(\d+)$/.exec(hour) || [])[1]);
  if (rows.length === 1 && minute === "0" && HOURS.includes(every) && rows[0].slice(2).join(" ") === "* * *") {
    return { ...base, mode: "hours", every };
  }
  const days = rows[0].slice(2).join(" ");
  const times = [];
  for (const r of rows) {
    const m = num(r[0], 59);
    const hours = r[1].split(",").map((h) => num(h, 23));
    if (m === null || hours.includes(null) || r.slice(2).join(" ") !== days) return custom;
    times.push(...hours.map((h) => clock(h, m)));
  }
  const form = { ...base, times: times.sort().join(", ") };
  const [day, month, weekday] = rows[0].slice(2);
  if (days === "* * *") return { ...form, mode: "daily" };
  if (month === "*" && weekday === "*" && (day === "L" || (num(day, 31) || 0) > 0)) {
    return { ...form, mode: "monthly", monthday: day };
  }
  const weekdays = weekday.split(",").map((d) => num(d, 6));
  if (day === "*" && month === "*" && !weekdays.includes(null)) return { ...form, mode: "weekly", weekdays };
  return custom;
}

const ZONES = { "Asia/Jakarta": "WIB", "Asia/Makassar": "WITA", "Asia/Jayapura": "WIT" };
export const zoneLabel = (zone) => ZONES[zone] || zone;

// "Sat 2 Jan, 02:30" in the schedule's own zone, not the browser's.
export function runTime(unix, zone) {
  return new Date(unix * 1000).toLocaleString("en-GB", {
    timeZone: zone, weekday: "short", day: "numeric", month: "short", hour: "2-digit", minute: "2-digit",
  });
}

export const REASONS = { schedule: "Scheduled", manual: "Back up now", deploy: "Before a new build" };

// One line about how the backups are doing, and whether to worry.
export function backupSummary(data) {
  const { report, settings } = data;
  if (!report) return { text: "Waiting for the server. If this stays, its agent may need an update.", problem: false };
  if (report.error) return { text: `The last backup failed: ${report.error}`, problem: true };
  if (data.pending) return { text: "Making a copy…", problem: false };
  const last = report.copies[report.copies.length - 1];
  if (!last) return { text: "No copies yet.", problem: false };
  if (!settings.offsite) return { text: "The last backup worked. Copies are only on the app's server.", problem: false };
  if (report.upload_error) return { text: `The last backup worked, but it is not in R2 yet: ${report.upload_error}`, problem: true };
  return { text: last.sent || last.skipped ? "The last backup worked and is in R2." : "The last backup worked. Sending it to R2…", problem: false };
}
