import test from "node:test";
import assert from "node:assert/strict";
import { backupSummary, emptySchedule, fromCron, runTime, toCron } from "../../static/js/lib/backups.js";

const form = (patch) => ({ ...emptySchedule(), ...patch });

test("the simple choices become cron lines and come back the same", () => {
  for (const [patch, lines] of [
    [{}, ["30 2 * * *"]],
    [{ times: "17:00, 8:30" }, ["0 17 * * *", "30 8 * * *"]],
    [{ times: "02:00 12:00 18:00" }, ["0 2,12,18 * * *"]],
    [{ mode: "hours", every: 6 }, ["0 */6 * * *"]],
    [{ mode: "hours", every: 1 }, ["0 * * * *"]],
    [{ mode: "weekly", weekdays: [5, 1], times: "20:00" }, ["0 20 * * 1,5"]],
    [{ mode: "monthly", monthday: "L", times: "03:00" }, ["0 3 L * *"]],
    [{ mode: "off" }, []],
  ]) {
    assert.deepEqual(toCron(form(patch)).lines, lines);
    const back = fromCron(lines);
    assert.equal(back.mode, patch.mode || "daily");
    assert.deepEqual(toCron(back).lines.sort(), [...lines].sort());
  }
});

test("other lines stay untouched under custom", () => {
  for (const lines of [["0 8-20/2 * * 1-5"], ["30 2 1 * 1"], ["30 2 * * *", "0 3 * * 0"], ["15 */6 * * *"], ["0 */5 * * *"], ["0 2 * * SUN"]]) {
    const back = fromCron(lines);
    assert.equal(back.mode, "custom", lines[0]);
    assert.deepEqual(toCron(back).lines, lines);
  }
});

test("wrong entries are explained", () => {
  for (const patch of [{ times: "25:00" }, { times: "" }, { times: "2" }, { mode: "weekly", weekdays: [] }, { mode: "custom", custom: "  \n" }]) {
    assert.ok(toCron(form(patch)).error);
  }
});

test("times show in the schedule's zone", () => {
  // 19:30 UTC is 02:30 the next day in Jakarta.
  assert.match(runTime(Date.parse("2027-01-01T19:30:00Z") / 1000, "Asia/Jakarta"), /Sat.*2 Jan.*02:30/);
});

test("the summary says what needs attention", () => {
  const copy = { name: "x", sent: true, skipped: false };
  const data = (report, settings = { offsite: true }) => ({ settings, report: { copies: [copy], error: "", upload_error: "", ...report } });
  assert.match(backupSummary({ settings: {}, report: null }).text, /Waiting/);
  assert.match(backupSummary(data({})).text, /is in R2/);
  assert.equal(backupSummary(data({ error: "disk full" })).problem, true);
  assert.match(backupSummary(data({ upload_error: "down" })).text, /not in R2 yet: down/);
  assert.match(backupSummary(data({}, { offsite: false })).text, /only on the app's server/);
});
