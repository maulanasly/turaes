import { html } from "../lib/html.js";
import { useCallback, useEffect, useState } from "preact/hooks";
import { oapi } from "../lib/api.js";
import { toast } from "../lib/toast.js";
import { confirmAction } from "../lib/confirm.js";
import { markSaved } from "../lib/unsaved.js";
import { fmtBytes } from "../lib/format.js";
import {
  HOURS, MODES, REASONS, WEEKDAYS, backupSummary, emptySchedule, fromCron, runTime, toCron, zoneLabel,
} from "../lib/backups.js";

const plain = (message) => message.replace(/^invalid input: /, "");
const NUMBERS = ["keep_hours", "keep_days", "offsite_days", "offsite_months", "late_minutes"];
const ADVANCED = ["database", "time_zone", "recipient", "offsite", ...NUMBERS];

function FieldError({ errors, name }) {
  return errors[name]
    ? html`<span class="form-error" id=${`field-error-${name}`} role="alert">${errors[name]}</span>`
    : null;
}

function Field({ name, label, draft, set, errors, hint, ...input }) {
  return html`
    <label>${label}
      <input name=${name} autocomplete="off" value=${draft[name]}
        aria-invalid=${errors[name] ? "true" : null}
        aria-describedby=${errors[name] ? `field-error-${name}` : null}
        onInput=${(e) => set({ [name]: e.target.value })} ...${input} />
      ${hint && html`<span class="muted small">${hint}</span>`}
      <${FieldError} errors=${errors} name=${name} />
    </label>`;
}

function Check({ name, label, draft, set, disabled }) {
  return html`<label class="inline">
    <input type="checkbox" name=${name} checked=${draft[name]} disabled=${disabled}
      onChange=${(e) => set({ [name]: e.target.checked })} /> ${label}</label>`;
}

function ScheduleFields({ form, set, error, zone }) {
  const times = (hint) => html`
    <label>Time
      <input name="times" autocomplete="off" value=${form.times} placeholder="02:30"
        onInput=${(e) => set({ times: e.target.value })} />
      <span class="muted small">${hint} (${zoneLabel(zone)})</span>
    </label>`;
  const toggle = (day) => set({
    weekdays: form.weekdays.includes(day) ? form.weekdays.filter((d) => d !== day) : [...form.weekdays, day],
  });
  return html`
    <label>Schedule
      <select name="mode" value=${form.mode} onChange=${(e) => set({ mode: e.target.value })}>
        ${MODES.map(([mode, label]) => html`<option value=${mode}>${label}</option>`)}
      </select></label>
    ${form.mode === "daily" && times("One or more, separated by commas")}
    ${form.mode === "hours" && html`<label>Every
      <select name="every" value=${form.every} onChange=${(e) => set({ every: Number(e.target.value) })}>
        ${HOURS.map((h) => html`<option value=${h}>${h === 1 ? "hour" : `${h} hours`}</option>`)}
      </select></label>`}
    ${form.mode === "weekly" && html`
      <div class="controls" role="group" aria-label="Days">
        ${WEEKDAYS.map((name, day) => html`<label class="inline">
          <input type="checkbox" name="weekday" value=${day} checked=${form.weekdays.includes(day)} onChange=${() => toggle(day)} /> ${name}</label>`)}
      </div>
      ${times("One or more, separated by commas")}`}
    ${form.mode === "monthly" && html`<div class="row">
      <label>Day
        <select name="monthday" value=${form.monthday} onChange=${(e) => set({ monthday: e.target.value })}>
          ${Array.from({ length: 28 }, (_, i) => String(i + 1)).map((d) => html`<option value=${d}>${d}</option>`)}
          ${["29", "30", "31"].includes(form.monthday) && html`<option value=${form.monthday}>${form.monthday}</option>`}
          <option value="L">Last day</option>
        </select></label>
      ${times("One or more")}</div>`}
    ${form.mode === "custom" && html`<label>Cron lines, one per line
      <textarea name="custom" rows="3" class="mono" value=${form.custom} placeholder="0 8-20/2 * * 1-5"
        onInput=${(e) => set({ custom: e.target.value })}></textarea>
      <span class="muted small">Minute, hour, day, month, weekday (${zoneLabel(zone)}). A line with both a day and a weekday runs on either one.</span>
    </label>`}
    ${form.mode === "off" && html`<p class="muted small">Only when you press Back up now, and before new builds.</p>`}
    ${error && html`<span class="form-error" role="alert">${error}</span>`}`;
}

// The next runs, asked from the server so that they are the real ones.
function useNextRuns(lines, zone) {
  const [state, setState] = useState({ runs: [], error: null });
  const key = lines ? JSON.stringify([lines, zone]) : "";
  useEffect(() => {
    if (!key || lines.length === 0) { setState({ runs: [], error: null }); return undefined; }
    let live = true;
    const timer = setTimeout(() => {
      oapi("/backups/preview", { method: "POST", body: JSON.stringify({ schedules: lines, time_zone: zone }) })
        .then((r) => { if (live) setState({ runs: r.next_runs, error: null }); })
        .catch((e) => { if (live) setState({ runs: [], error: e.field === "time_zone" ? null : plain(e.message) }); });
    }, 300);
    return () => { live = false; clearTimeout(timer); };
  }, [key]);
  return state;
}

function Copies({ app, data }) {
  const [offsite, setOffsite] = useState(null);
  const zone = data.settings.time_zone;
  const copies = [...((data.report || {}).copies || [])].reverse();
  const load = async () => {
    setOffsite({ loading: true });
    try { setOffsite({ copies: (await oapi(`/apps/${app.id}/backups/offsite`)).copies }); }
    catch (err) { setOffsite({ error: err.message }); }
  };
  return html`
    ${copies.length > 0 && html`<details class="callout">
      <summary>On the app's server (${copies.length})</summary>
      <div class="table-wrap"><table class="stacked">
        <thead><tr><th>Made</th><th>Why</th><th>Size</th><th>Sent to R2</th></tr></thead>
        <tbody>${copies.map((c) => html`<tr key=${c.name}>
          <td data-label="Made"><span title=${c.name}>${runTime(c.taken_at, zone)}</span></td>
          <td data-label="Why">${REASONS[c.reason] || c.reason}</td>
          <td data-label="Size">${fmtBytes(c.size)}</td>
          <td data-label="Sent to R2">${c.sent ? "Yes" : c.skipped ? "A newer one was" : "No"}</td></tr>`)}</tbody>
      </table></div>
      <p class="muted small">In <span class="mono">app-backups/${app.name}</span> in the agent's directory, readable by root only.</p>
    </details>`}
    ${data.r2 && html`<details class="callout" onToggle=${(e) => { if (e.target.open && !offsite) load(); }}>
      <summary>In R2</summary>
      ${!offsite || offsite.loading ? html`<p class="muted small">Loading…</p>`
        : offsite.error ? html`<p class="form-error">${offsite.error}</p>`
        : offsite.copies.length === 0 ? html`<p class="muted small">None yet.</p>`
        : html`<ul class="small">${offsite.copies.map((c) => html`<li><span class="mono">${c.name}</span> · ${runTime(c.taken_at, zone)}</li>`)}</ul>
          <p class="muted small">To restore one, see "Restore an app's database" in docs/DEPLOY.md.</p>`}
    </details>`}`;
}

export function BackupSettings({ app }) {
  const [data, setData] = useState(null);
  const [loadError, setLoadError] = useState(null);
  const [form, setForm] = useState(emptySchedule());
  const [draft, setDraft] = useState(null);
  const [errors, setErrors] = useState({});
  const [busy, setBusy] = useState(false);
  const [advanced, setAdvanced] = useState(false);
  const path = `/apps/${app.id}/backups`;

  const show = (r) => {
    setData(r);
    setDraft(r.settings);
    setForm(fromCron(r.settings.schedules));
  };
  // Refreshes what the server says, without touching what is being edited.
  const refresh = useCallback(async () => {
    try {
      const r = await oapi(path);
      setData(r);
      setDraft((d) => d || r.settings);
      setLoadError(null);
      return r;
    } catch (err) { if (err.status !== 401) setLoadError(err.message); return null; }
  }, [path]);

  useEffect(() => {
    let live = true;
    refresh().then((r) => { if (live && r) setForm(fromCron(r.settings.schedules)); });
    const timer = setInterval(() => { if (!document.hidden) refresh(); }, 10000);
    return () => { live = false; clearInterval(timer); };
  }, [refresh]);

  const cron = toCron(form);
  const zone = draft ? draft.time_zone.trim() : "Asia/Jakarta";
  const next = useNextRuns(draft && cron.lines ? cron.lines : null, zone);

  if (!data || !draft) {
    return html`<div class="form"><h2>Backups</h2><p class="muted small">${loadError ? `Could not load: ${loadError}` : "Loading…"}</p></div>`;
  }
  const set = (patch) => {
    setDraft((d) => ({ ...d, ...patch }));
    setErrors((e) => Object.fromEntries(Object.entries(e).filter(([k]) => !(k in patch))));
  };
  const setSchedule = (patch) => {
    // Custom starts from what is set now.
    if (patch.mode === "custom" && form.mode !== "custom" && cron.lines) patch = { ...patch, custom: cron.lines.join("\n") };
    setForm((f) => ({ ...f, ...patch }));
    setErrors((e) => ({ ...e, schedules: undefined }));
  };

  const save = async (e) => {
    e.preventDefault();
    if (cron.error) { setErrors({ schedules: cron.error }); return; }
    const body = { ...draft, schedules: cron.lines };
    for (const name of NUMBERS) {
      const value = String(body[name]).trim();
      if (!/^\d+$/.test(value)) { setErrors({ [name]: "Enter a whole number." }); setAdvanced(true); return; }
      body[name] = Number(value);
    }
    const key = body.recipient.trim();
    if (key && key !== data.settings.recipient && !(await confirmAction({
      title: "Encrypt the copies in R2?",
      consequences: [
        "New copies in R2 can only be opened with the private key that belongs to this public key.",
        "turaes does not have that key. If you lose it, those copies are useless.",
        "Copies on the app's server, and those already in R2, stay as they are.",
      ],
      confirmLabel: "Encrypt",
    }))) return;
    setBusy(true);
    setErrors({});
    try {
      const wasOn = data.on;
      show(await oapi(path, { method: "PUT", body: JSON.stringify(body) }));
      markSaved(e.target);
      toast.success(wasOn ? "Saved" : "Backups are on. The first copy is made now");
    } catch (err) {
      const field = err.field || "schedules";
      if (ADVANCED.includes(field)) setAdvanced(true);
      setErrors({ [field]: plain(err.message) });
    } finally { setBusy(false); }
  };
  const act = async (work, done) => {
    setBusy(true);
    try { await work(); toast.success(done); await refresh(); }
    catch (err) { toast.error(err.message); } finally { setBusy(false); }
  };
  const run = () => act(() => oapi(`${path}/run`, { method: "POST" }), "The server makes a copy within about 15 seconds");
  const stop = async () => {
    if (!(await confirmAction({
      title: `Stop backing up ${app.name}?`,
      consequences: ["No more copies are made, also not before new builds.", "Copies already made stay on the server and in R2."],
      confirmLabel: "Stop backups",
      danger: true,
    }))) return;
    await act(() => oapi(path, { method: "DELETE" }), "Backups are off");
  };
  const fields = { draft, set, errors };
  const summary = data.on && backupSummary(data);
  const scheduleError = errors.schedules || cron.error || next.error;
  return html`
    <form class="form" data-unsaved noValidate onSubmit=${save}>
      <h2>Backups</h2>
      ${loadError && html`<p class="muted small">Could not refresh: ${loadError}</p>`}
      ${summary ? html`<p class=${summary.problem ? "form-error" : "muted small"} role="status">${summary.text}</p>`
        : html`<p class="muted small">Off. Turn it on to copy the app's SQLite database on a schedule, while the app keeps running.</p>`}
      ${data.on && html`<${Copies} app=${app} data=${data} />`}
      <${ScheduleFields} form=${form} set=${setSchedule} error=${scheduleError} zone=${zone} />
      ${!scheduleError && next.runs.length > 0 && html`
        <p class="muted small">Next: ${next.runs.map((t) => runTime(t, zone)).join(" · ")} ${zoneLabel(zone)}</p>`}
      <${Check} ...${fields} name="before_deploy" label="Also before each new build. If that copy fails, the build is not deployed." />
      <details class="callout" open=${advanced} onToggle=${(e) => setAdvanced(e.target.open)}>
        <summary>Advanced</summary>
        <div class="form" style="margin-top:12px">
        <div class="row">
          <${Field} ...${fields} name="database" label="Database file" placeholder="found by itself"
            hint="Only needed if the app has more than one." />
          <${Field} ...${fields} name="time_zone" label="Time zone" />
        </div>
        <div class="row">
          <${Field} ...${fields} name="keep_hours" label="Keep all copies for (hours)" inputmode="numeric" hint="On the app's server." />
          <${Field} ...${fields} name="keep_days" label="Then one per day for (days)" inputmode="numeric" hint="On the app's server." />
        </div>
        <${Check} ...${fields} name="offsite" disabled=${!data.r2 && !draft.offsite}
          label=${data.r2 ? "Send copies to R2" : "Send copies to R2 (R2 is not set up on turaes)"} />
        <${FieldError} errors=${errors} name="offsite" />
        ${draft.offsite && html`
          <div class="row">
            <${Field} ...${fields} name="offsite_days" label="In R2: one per day for (days)" inputmode="numeric" />
            <${Field} ...${fields} name="offsite_months" label="And one per month for (months)" inputmode="numeric" />
          </div>
          <${Field} ...${fields} name="recipient" label="Encrypt R2 copies with an age public key (optional)" placeholder="age1… (empty: no extra encryption)"
            hint="Make a key pair on your own computer with age-keygen. Keep the private key safe: without it the copies cannot be opened." />`}
        <${Field} ...${fields} name="late_minutes" label="Alert when a backup is late by (minutes)" inputmode="numeric" />
        </div>
      </details>
      <div class="controls">
        <button class="btn" type="submit" disabled=${busy}>${busy ? "Saving…" : data.on ? "Save" : "Turn on backups"}</button>
        ${data.on && html`
          <button class="btn ghost" type="button" disabled=${busy || data.pending} onClick=${run}>Back up now</button>
          <button class="btn ghost" type="button" disabled=${busy} onClick=${stop}>Stop backups</button>`}
      </div>
    </form>`;
}
