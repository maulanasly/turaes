import { html } from "../lib/html.js";
import { useEffect, useState, useCallback, useMemo, useRef } from "preact/hooks";
import { oapi } from "../lib/api.js";
import { toast } from "../lib/toast.js";
import { confirmAction } from "../lib/confirm.js";
import { buildsSummary, deployConsequences, restartConsequences, stopConsequences, startConsequences, rollbackConsequences, resourceLimitErrors, validateCommandLines, parseCommandArgv, textPatch, argvPatch, hasPendingDeployment, placementChanged } from "../lib/appForm.js";
import { fmtBytes, parseTs, fmtTime, fmtRangeLabel, timeAgo, shortHash, serverName, serverOptions, runtimeLabel } from "../lib/format.js";
import { BackupSettings } from "../components/Backups.js";
import { BuildsSettings } from "../components/Builds.js";
import { WebBanner, WebSettings } from "../components/WebAddress.js";
import { APP_TABS, SETTINGS_SECTIONS, navigate, pageTitle, pathFor, replaceRoute } from "../lib/router.js";
import { markSaved } from "../lib/unsaved.js";
import { canSeeTab, roleAtLeast } from "../lib/access.js";
import { activityTone, hostOffline, lifecycleActions, rollbackTargets } from "../lib/status.js";
import { RANGES, DEFAULT_RANGE, normalizeRange, rangeToHours } from "../lib/route.js";
import { StatusBadge, statusLabel } from "../components/StatusBadge.js";
import { HairlineFigure } from "../components/Hairline.js";
import { beaconValue, slotsValue, slotsInput } from "../lib/figureState.js";
import { Skeleton } from "../components/Skeleton.js";
import { Chart } from "../components/Chart.js";
import { ActionMenu } from "../components/ActionMenu.js";
import { LogViewer } from "../components/LogViewer.js";

const TAB_LABEL = {
  overview: "Overview",
  deployments: "Deployments",
  activity: "Activity",
  environment: "Environment",
  logs: "Logs",
  settings: "Settings",
};

function FieldError({ errors, name }) {
  return errors[name]
    ? html`<span class="form-error" id=${`field-error-${name}`}>${errors[name]}</span>`
    : null;
}

function Activity({ entries }) {
  if (!entries) return html`<p class="muted">Loading…</p>`;
  if (!entries.length) return html`<p class="muted">No recorded actions yet.</p>`;
  return html`
    <table class="table stacked">
      <thead><tr><th>When</th><th>Actor</th><th>Action</th><th>Detail</th></tr></thead>
      <tbody>
        ${entries.map((e) => html`
          <tr>
            <td data-label="When" class="mono small">${fmtTime(e.created_at)}</td>
            <td data-label="Actor">${e.actor_login || "system"}</td>
            <td data-label="Action" class="mono">${e.action}</td>
            <td data-label="Detail" class="mono small muted">${e.metadata || "n/a"}</td>
          </tr>`)}
      </tbody>
    </table>`;
}

function Kpi({ label, value }) {
  return html`<div class="kpi"><div class="kpi-label">${label}</div><div class="kpi-value">${value}</div></div>`;
}

const TAB_GROUPS = [
  { label: "Operate", tabs: ["overview", "logs"] },
  { label: "Release", tabs: ["deployments", "activity"] },
  { label: "Configure", tabs: ["environment", "settings"] },
];

function RecentActivity({ entries, appId }) {
  const items = (entries || []).slice(0, 5);
  if (!entries) return html`<p class="muted">Loading recent activity…</p>`;
  if (!items.length) return html`<p class="muted">No recorded actions yet.</p>`;
  return html`
    <ul class="timeline">
      ${items.map((e) => html`<li>
        <span class="mono small muted">${fmtTime(e.created_at)}</span>
        <span class=${"t-dot " + activityTone(e.action)} aria-hidden="true"></span>
        <span><a href=${`#/apps/${appId}/activity`}>${e.action}</a>
          <span class="muted"> · ${e.actor_login || "system"}</span></span>
      </li>`)}
    </ul>`;
}

function Overview({ data, range, onRange, updatedAt, loading, onRefresh, activity, appId, metricsError }) {
  const hours = rangeToHours(range);
  const rangeLabel = fmtRangeLabel(range);
  const metrics = data.metrics || [];
  const visitors = data.visitors || [];
  const cpu = metrics.map((m) => ({ x: parseTs(m.recorded_at), y: m.cpu_pct }));
  const mem = metrics.map((m) => ({ x: parseTs(m.recorded_at), y: m.mem_bytes }));
  const visitSeries = useMemo(() => {
    const map = new Map();
    for (const v of visitors) {
      const t = parseTs(v.recorded_at);
      map.set(t, (map.get(t) || 0) + v.visits);
    }
    return [...map.entries()].sort((a, b) => a[0] - b[0]).map(([x, y]) => ({ x, y }));
  }, [visitors]);
  const regions = useMemo(() => {
    const m = new Map();
    for (const v of visitors) {
      const e = m.get(v.region) || { visits: 0, uniques: 0 };
      e.visits += v.visits;
      e.uniques = Math.max(e.uniques, v.uniques);
      m.set(v.region, e);
    }
    return [...m.entries()].sort((a, b) => b[1].visits - a[1].visits);
  }, [visitors]);

  const last = metrics[metrics.length - 1];
  const totalVisits = regions.reduce((s, [, r]) => s + r.visits, 0);
  const maxUniques = regions.reduce((s, [, r]) => Math.max(s, r.uniques), 0);
  const cpuAvg = metrics.length
    ? metrics.reduce((s, m) => s + m.cpu_pct, 0) / metrics.length
    : null;
  const memPeak = metrics.length ? Math.max(...metrics.map((m) => m.mem_bytes)) : null;
  const freshness = updatedAt ? `updated ${timeAgo(Date.now() - updatedAt)}` : "loading…";
  const emptyHint = `No samples in the ${rangeLabel}: the app may have been down, or samples aged out of retention.`;

  return html`
    <div class="detail">
      <div class="range-bar">
        <div class="seg" role="radiogroup" aria-label="Time range">
          ${RANGES.map((r) => html`
            <button type="button" role="radio" aria-checked=${r === range}
              class=${r === range ? "active" : ""} disabled=${loading}
              onClick=${() => onRange(r)} title=${fmtRangeLabel(r)}>${r}</button>`)}
        </div>
        <div class="controls">
          <span class="muted small" role="status" title=${metricsError || ""}>${freshness} · ${rangeLabel}${metricsError ? " · stale" : ""}</span>
          <button type="button" class="btn small ghost" disabled=${loading} onClick=${onRefresh}>
            ${loading ? "Refreshing…" : "Refresh"}
          </button>
        </div>
      </div>
      <div class="kpis">
        <${Kpi} label=${`CPU avg (${rangeLabel})`} value=${cpuAvg === null ? "n/a" : `${cpuAvg.toFixed(1)}%`} />
        <${Kpi} label=${`Memory peak (${rangeLabel})`} value=${memPeak === null ? "n/a" : fmtBytes(memPeak)} />
        <${Kpi} label=${`Visits (${rangeLabel})`} value=${totalVisits} />
        <${Kpi} label="Unique visitors (latest per region)" value=${maxUniques} />
      </div>
      <div class="charts">
        <${Chart} title="CPU %" points=${cpu} color="var(--cpu)" formatY=${(v) => v.toFixed(1)}
          subtitle=${rangeLabel} rangeHours=${hours} emptyHint=${emptyHint} />
        <${Chart} title="Memory" points=${mem} color="var(--mem)" formatY=${fmtBytes}
          subtitle=${rangeLabel} rangeHours=${hours} emptyHint=${emptyHint} />
      </div>
      <${Chart} title="Visits observed" points=${visitSeries} color="var(--visits)" formatY=${(v) => Math.round(v)}
        subtitle=${rangeLabel} rangeHours=${hours} emptyHint=${emptyHint} />
      <div>
        <div class="section-band"><h2>Recent activity</h2><span class="muted small">latest first</span></div>
        <${RecentActivity} entries=${activity} appId=${appId} />
      </div>
      <div>
        <h2>Visitors by region <span class="muted small">· ${rangeLabel}, unique is latest per region (never summed)</span></h2>
        ${regions.length === 0
          ? html`<p class="muted">No visits recorded in the ${rangeLabel}.</p>`
          : html`<table class="stacked"><thead><tr><th>Region</th><th>Visits</th><th>Unique (latest)</th></tr></thead>
              <tbody>${regions.map(([region, r]) => html`
                <tr><td data-label="Region" class="mono">${region}</td><td data-label="Visits">${r.visits}</td><td data-label="Unique (latest)">${r.uniques}</td></tr>`)}
              </tbody></table>`}
      </div>
    </div>`;
}

function Deployments({ app, deployments, onRollbackTo, rollbackNote }) {
  if (!deployments) return html`<${Skeleton} lines={3} />`;
  const slots = slotsInput(app, deployments);
  const slotsLabel = `Deployment slots for ${app ? app.name : "this app"}: slot ${slots.active} live`
    + (slots.phase === "empty" ? ", nothing deployed yet"
      : slots.phase === "progress" ? ", a deploy is in progress"
      : slots.retained ? ", previous build retained for rollback" : ", up to date");
  const pending = hasPendingDeployment(deployments);
  const targets = rollbackTargets(deployments);
  return html`
    <div class="fig-row">
      <${HairlineFigure} figure="slots" value=${slotsValue(slots.active, slots.phase)} label=${slotsLabel} />
    </div>
    ${deployments.length === 0
      ? html`<p class="muted">No deployments yet.</p>`
      : html`<div class="table-wrap">
    ${rollbackNote && html`<p class="muted small">${rollbackNote}</p>`}
    ${pending && html`<p class="muted small" role="status">A deployment is still in progress, and this list refreshes automatically.</p>`}
    <table class="stacked">
      <thead><tr><th>Status</th><th>Version</th><th>Started</th><th>Finished</th><th></th></tr></thead>
      <tbody>
        ${deployments.map((d) => html`
          <tr>
            <td data-label="Status"><${StatusBadge} status=${d.status} /></td>
            <td data-label="Version">
              ${d.resolved_version && html`<div>${d.resolved_version}</div>`}
              <span class="mono">${shortHash(d.artifact_hash)}</span>
              ${d.artifact_hash && html`<button class="btn small ghost" onClick=${async () => {
                try {
                  await navigator.clipboard.writeText(d.artifact_hash);
                  toast.success("Version id copied");
                } catch {
                  toast.error("Copy failed. Select the id manually");
                }
              }}>Copy</button>`}
              ${d.artifact_hash && html`<details><summary class="muted small">full id</summary>
                <div class="mono small break">${d.artifact_hash}</div></details>`}
            </td>
            <td data-label="Started" class="muted">${fmtTime(d.started_at)}</td>
            <td data-label="Finished" class="muted">${fmtTime(d.finished_at)}</td>
            <td class="controls no-label">
              ${targets.has(d.id) && onRollbackTo && html`<button class="btn small ghost" onClick=${() => onRollbackTo(d.artifact_hash)}>
                Roll back to this
              </button>`}
              ${d.log && html`<details><summary class="muted">log</summary><pre class="log">${d.log}</pre></details>`}
            </td>
          </tr>`)}
      </tbody>
    </table>
    </div>`}`;
}

function Environment({ env, appId, reload, onDeploy, deploying }) {
  // Values only reach the process on a deploy, so offer it once one changed.
  const [pending, setPending] = useState(false);
  const [reveal, setReveal] = useState(false);
  const [busy, setBusy] = useState(false);
  const save = async (e) => {
    e.preventDefault();
    const fd = new FormData(e.target);
    const key = fd.get("key");
    const value = fd.get("value");
    setBusy(true);
    try {
      await oapi(`/apps/${appId}/env/${encodeURIComponent(key)}`, {
        method: "PUT",
        body: JSON.stringify({ value }),
      });
      toast.success(`Saved ${key}`);
      setPending(true);
      e.target.reset();
      markSaved(e.target);
      reload();
    } catch (err) {
      toast.error(err.message);
    } finally {
      setBusy(false);
    }
  };
  const remove = async (key) => {
    if (!(await confirmAction({ title: `Remove ${key}?`, danger: true, confirmLabel: "Remove" }))) return;
    setBusy(true);
    try {
      await oapi(`/apps/${appId}/env/${encodeURIComponent(key)}`, { method: "DELETE" });
      toast.success(`Removed ${key}`);
      setPending(true);
      reload();
    } catch (err) {
      toast.error(err.message);
    } finally {
      setBusy(false);
    }
  };
  return html`
    <div>
      ${pending ? html`<div class="next-step" role="status">
        <span>Saved. The running app picks this up on its next deploy.</span>
        <button class="btn small" disabled=${deploying} onClick=${async () => { if (await onDeploy()) setPending(false); }}>
          ${deploying ? "Deploying…" : "Deploy now"}</button></div>` : null}
      ${!env
        ? html`<${Skeleton} lines=${2} />`
        : env.length === 0
        ? html`<p class="muted">No variables.</p>`
        : html`<table class="stacked"><thead><tr><th>Key</th><th>Created</th><th></th></tr></thead>
            <tbody>${env.map((e) => html`
              <tr><td data-label="Key" class="mono">${e.key}</td><td data-label="Created" class="muted">${fmtTime(e.created_at)}</td>
              <td class="no-label"><button class="btn small ghost" disabled=${busy} onClick=${() => remove(e.key)}>Remove</button></td></tr>`)}
            </tbody></table>`}
      <form class="form" data-unsaved style="margin-top:12px" onSubmit=${save}>
        <div class="row">
          <label>Key <input name="key" placeholder="API_KEY" required /></label>
          <label>Value
            <span class="pw">
              <input name="value" type=${reveal ? "text" : "password"} placeholder="…" required />
              <button type="button" class="btn small ghost" onClick=${() => setReveal((v) => !v)}>
                ${reveal ? "Hide" : "Show"}
              </button>
            </span>
          </label>
        </div>
        <div><button class="btn" type="submit" disabled=${busy}>${busy ? "Saving…" : "Save variable"}</button></div>
      </form>
    </div>`;
}

function Domains({ appId }) {
  const [domains, setDomains] = useState(null);
  const [busy, setBusy] = useState(false);
  const [domainError, setDomainError] = useState(null);
  const domainInput = useRef(null);
  const load = useCallback(async () => {
    try {
      const r = await oapi(`/apps/${appId}/domains`);
      setDomains(r.domains || []);
    } catch { setDomains([]); }
  }, [appId]);
  useEffect(() => { load(); }, [load]);

  const add = async (e) => {
    e.preventDefault();
    const fd = new FormData(e.target);
    setDomainError(null);
    setBusy(true);
    try {
      await oapi(`/apps/${appId}/domains`, {
        method: "POST",
        body: JSON.stringify({ domain: fd.get("domain") }),
      });
      toast.success("Domain added");
      e.target.reset();
      markSaved(e.target);
      load();
    } catch (err) {
      if (err.field === "domain") {
        setDomainError(err.message);
        domainInput.current?.focus();
      }
      else toast.error(err.message);
    } finally { setBusy(false); }
  };
  const remove = async (d) => {
    if (!(await confirmAction({ title: `Remove ${d}?`, danger: true, confirmLabel: "Remove" }))) return;
    setBusy(true);
    try {
      await oapi(`/apps/${appId}/domains/${encodeURIComponent(d)}`, { method: "DELETE" });
      toast.success("Removed");
      load();
    } catch (err) { toast.error(err.message); } finally { setBusy(false); }
  };

  return html`
    <div>
      <h2>Domain aliases</h2>
      <p class="muted small">The primary domain is under General. Aliases lead here as well.</p>
      ${!domains || domains.length === 0
        ? html`<p class="muted">No aliases.</p>`
        : html`<table class="stacked"><tbody>${domains.map((d) => html`
            <tr><td data-label="Domain" class="mono">${d.domain}</td>
            <td class="no-label"><button class="btn small ghost" disabled=${busy} onClick=${() => remove(d.domain)}>Remove</button></td></tr>`)}
          </tbody></table>`}
      <form class="form" data-unsaved style="margin-top:10px" onSubmit=${add}>
        <div class="row">
          <label>Alias domain <input ref=${domainInput} name="domain" placeholder="www.example.com" required
            aria-invalid=${domainError ? "true" : null}
            aria-describedby=${domainError ? "alias-domain-error" : null}
            onInput=${() => setDomainError(null)} />
            ${domainError && html`<span class="form-error" id="alias-domain-error" role="alert">${domainError}</span>`}
          </label>
        </div>
        <div><button class="btn" type="submit" disabled=${busy}>${busy ? "Saving…" : "Add alias"}</button></div>
      </form>
    </div>`;
}

function EditForm({ app, builds, servers, onSaved, isOperator, live, onDeploy, deploying }) {
  const [needsDeploy, setNeedsDeploy] = useState(false);
  const [busy, setBusy] = useState(false);
  const [fieldErrors, setFieldErrors] = useState({});
  const [formError, setFormError] = useState(null);
  const [focusField, setFocusField] = useState(null);
  const [launchMode, setLaunchMode] = useState(app.command ? "command" : "binary");
  const formRef = useRef(null);
  const initialArgv = parseCommandArgv(app.command);

  useEffect(() => {
    if (!focusField || !formRef.current) return;
    formRef.current.elements.namedItem(focusField)?.focus();
    setFocusField(null);
  }, [focusField]);

  const submit = async (e) => {
    e.preventDefault();
    const fd = new FormData(e.target);
    const mem = String(fd.get("mem_limit_mb") || "").trim();
    const cpu = String(fd.get("cpu_quota_pct") || "").trim();
    const payload = {
      port: Number(fd.get("port")),
      domain: fd.get("domain"),
      runtime: fd.get("runtime"),
      server_id: fd.get("server_id"),
      health_path: fd.get("health_path"),
      metrics_path: fd.get("metrics_path"),
      auto_restart: fd.get("auto_restart") === "on",
      mem_limit_mb: mem === "" ? null : Number(mem),
      cpu_quota_pct: cpu === "" ? null : Number(cpu),
      local_only: fd.get("local_only") === "on",
    };
    const errors = resourceLimitErrors(payload.runtime, mem, cpu);
    if (app.kind !== "worker") {
      const port = Number(payload.port);
      if (!Number.isInteger(port) || port < 1 || port > 65535) {
        errors.port = "Enter a whole-number port from 1 to 65535.";
      }
    }
    if (!payload.server_id) errors.server_id = "Choose a server.";
    // Advanced launch: tri-state patches — unchanged keys are omitted so the
    // server keeps them, emptied values clear, new values replace.
    if (launchMode === "command" && app.kind !== "static") {
      const { lines, error } = validateCommandLines(fd.get("command"));
      if (error) {
        errors.command = error;
      } else {
        const patch = argvPatch(initialArgv, lines);
        if (patch.present) payload.command = patch.value;
      }
    } else if (app.command) {
      // Back to the stored binary: clearing argv re-points at it.
      payload.command = null;
    }
    if (fd.get("args") !== null) {
      const patch = textPatch(app.args, String(fd.get("args")).trim());
      if (patch.present) payload.args = patch.value ?? "";
    }
    if (fd.get("workdir") !== null && fd.get("workdir") !== undefined) {
      const patch = textPatch(app.workdir, String(fd.get("workdir")).trim());
      if (patch.present) payload.workdir = patch.value;
    }
    if (app.kind === "static" && fd.get("publish_dir") !== null && fd.get("publish_dir") !== undefined) {
      const patch = textPatch(app.publish_dir, String(fd.get("publish_dir")).trim());
      if (patch.present) payload.publish_dir = patch.value;
    }
    if (Object.keys(errors).length > 0) {
      const first = Object.keys(errors)[0];
      setFieldErrors(errors);
      setFormError("Correct the highlighted fields before saving.");
      setFocusField(first);
      return;
    }
    setFieldErrors({});
    setFormError(null);
    if (live && placementChanged(app, payload) && !(await confirmAction({
      title: `Move ${app.name}?`,
      body: "You changed the port, server or process manager.",
      consequences: ["The current process is taken out of service as soon as you save.", "The app stays down until you deploy it again."],
      confirmLabel: "Save and take down",
      danger: true,
    }))) return;
    setBusy(true);
    try {
      const saved = await oapi(`/apps/${app.id}`, { method: "PATCH", body: JSON.stringify(payload) });
      toast.success("Saved");
      markSaved(e.target);
      // The API adds a note exactly when only a redeploy brings the app back.
      if (saved.note) setNeedsDeploy(true);
      onSaved();
    } catch (err) {
      if (err.field) {
        setFieldErrors({ [err.field]: err.message });
        setFormError("Correct the highlighted field and try again.");
        setFocusField(err.field);
      } else {
        toast.error(err.message);
        setFormError(err.message);
      }
    } finally { setBusy(false); }
  };
  // Inputs are uncontrolled (defaultValue): Preact writes a `value` prop back to
  // the DOM on every render, so polls and validation errors would undo edits.
  return html`
    <form ref=${formRef} class="form" data-unsaved noValidate onSubmit=${submit}>
      <h2>General</h2>
      ${needsDeploy ? html`<div class="next-step" role="status">
        <span><strong>Deploy to finish.</strong> The app is not running at its new placement yet.</span>
        <button type="button" class="btn small" disabled=${deploying} onClick=${async () => { if (await onDeploy()) setNeedsDeploy(false); }}>
          ${deploying ? "Deploying…" : "Deploy now"}</button></div>` : null}
      <div class="row">
        ${app.kind !== "worker" ? html`
          <label>Port <input name="port" type="number" min="1" max="65535" defaultValue=${app.port} required
            aria-invalid=${fieldErrors.port ? "true" : null}
            aria-describedby=${fieldErrors.port ? "field-error-port" : null} />
            <${FieldError} errors=${fieldErrors} name="port" />
          </label>` : null}
        <label>Server
          <select name="server_id" aria-invalid=${fieldErrors.server_id ? "true" : null}
            aria-describedby=${fieldErrors.server_id ? "field-error-server_id" : null}>
            ${serverOptions(servers, app.server_id).map((s) => html`<option value=${s.id} selected=${s.id === app.server_id}>${s.name}</option>`)}
          </select>
          <${FieldError} errors=${fieldErrors} name="server_id" />
        </label>
      </div>
      ${app.kind !== "worker" ? html`
        <label>Primary domain <input name="domain" defaultValue=${app.domain || ""}
          aria-invalid=${fieldErrors.domain ? "true" : null}
          aria-describedby=${fieldErrors.domain ? "field-error-domain" : null} />
          <${FieldError} errors=${fieldErrors} name="domain" />
        </label>` : null}
      <div class="row">
        <label>Managed by
          <select name="runtime" aria-invalid=${fieldErrors.runtime ? "true" : null}
            aria-describedby=${fieldErrors.runtime ? "field-error-runtime" : null}>
            <option value="systemd" selected=${app.runtime === "systemd"}>systemd</option>
            ${(isOperator || app.runtime === "proc") && html`<option value="proc" selected=${app.runtime === "proc"}>turaes (proc)</option>`}
          </select>
          <${FieldError} errors=${fieldErrors} name="runtime" />
        </label>
        ${app.kind !== "worker" ? html`
          <label>Health path <input name="health_path" defaultValue=${app.health_path || "/health"}
            aria-invalid=${fieldErrors.health_path ? "true" : null}
            aria-describedby=${fieldErrors.health_path ? "field-error-health_path" : null} />
            <${FieldError} errors=${fieldErrors} name="health_path" />
          </label>` : null}
      </div>
      <div class="row">
        ${app.kind !== "worker" ? html`
          <label>Metrics path <input name="metrics_path" defaultValue=${app.metrics_path || ""}
            aria-invalid=${fieldErrors.metrics_path ? "true" : null}
            aria-describedby=${fieldErrors.metrics_path ? "field-error-metrics_path" : null} />
            <${FieldError} errors=${fieldErrors} name="metrics_path" />
          </label>` : null}
        <label class="inline"><input type="checkbox" name="auto_restart" defaultChecked=${app.auto_restart} /> Restart when unhealthy</label>
      </div>
      <div class="row">
        <label>Memory limit (MiB) <input name="mem_limit_mb" type="number" min="16" max="65536" defaultValue=${app.mem_limit_mb ?? ""} placeholder="unlimited"
          aria-invalid=${fieldErrors.mem_limit_mb ? "true" : null}
          aria-describedby=${fieldErrors.mem_limit_mb ? "field-error-mem_limit_mb" : null} />
          <${FieldError} errors=${fieldErrors} name="mem_limit_mb" />
        </label>
        <label>CPU limit (% of one core) <input name="cpu_quota_pct" type="number" min="1" max="6400" defaultValue=${app.cpu_quota_pct ?? ""} placeholder="unlimited"
          aria-invalid=${fieldErrors.cpu_quota_pct ? "true" : null}
          aria-describedby=${fieldErrors.cpu_quota_pct ? "field-error-cpu_quota_pct" : null} />
          <${FieldError} errors=${fieldErrors} name="cpu_quota_pct" />
        </label>
      </div>
      <label class="inline"><input type="checkbox" name="local_only" defaultChecked=${app.local_only}
        aria-invalid=${fieldErrors.local_only ? "true" : null}
        aria-describedby=${fieldErrors.local_only ? "field-error-local_only" : null} /> No internet access</label>
      <span class="muted small">Programs on the same server, like nginx, still reach it, and it reaches them. Needs systemd. Takes effect on the next deploy.</span>
      <${FieldError} errors=${fieldErrors} name="local_only" />
      <div class="section-band"><h2>Advanced launch</h2><span class="muted small">argv, working directory, source</span></div>
      ${app.kind !== "static" && !builds ? html`
        <div class="seg" role="radiogroup" aria-label="Launch mode">
          ${[["binary", "Stored binary"], ["command", "Explicit command"]].map(([m, label]) => html`
            <button type="button" role="radio" aria-checked=${launchMode === m}
              class=${launchMode === m ? "active" : ""}
              onClick=${() => setLaunchMode(m)}>${label}</button>`)}
        </div>` : null}
      ${launchMode === "command" && app.kind !== "static" ? html`
        <label>Command (one argument per line)
          <textarea name="command" rows="3" class="mono"
            defaultValue=${(initialArgv || []).join("\n")}
            aria-invalid=${fieldErrors.command ? "true" : null}
            aria-describedby=${fieldErrors.command ? "field-error-command" : null}></textarea>
          <span class="muted small">The first line is the executable (no shell). ${app.command ? "To go back to the stored binary, choose Stored binary above." : "Setting a command supersedes the stored binary and flat arguments."}</span>
          <${FieldError} errors=${fieldErrors} name="command" />
        </label>` : html`
        <p class="muted small">Runs ${builds
          ? "the newest build from GitHub"
          : html`<span class="mono">${app.command ? "the configured argv" : app.binary_path}</span>`}. No shell is involved.</p>
        ${app.kind !== "static" && !app.command ? html`
          <label>Arguments <input name="args" defaultValue=${app.args ?? ""} placeholder="none"
            aria-invalid=${fieldErrors.args ? "true" : null}
            aria-describedby=${fieldErrors.args ? "field-error-args" : null} />
            <span class="muted small">Passed as separate words, literally, so no pipes, globs or quoting.</span>
            <${FieldError} errors=${fieldErrors} name="args" />
          </label>` : null}`}
      <label>Working directory <input name="workdir" defaultValue=${app.workdir ?? ""} placeholder="app state directory" />
        <span class="muted small">Where the process runs. Empty the field to revert to the default.</span>
      </label>
      ${app.kind === "static" ? html`
        <label>Source directory <input name="publish_dir" defaultValue=${app.publish_dir ?? ""}
          aria-invalid=${fieldErrors.publish_dir ? "true" : null}
          aria-describedby=${fieldErrors.publish_dir ? "field-error-publish_dir" : null} />
          <span class="muted small">The files turaes serves. Takes effect on the next deploy.</span>
          <${FieldError} errors=${fieldErrors} name="publish_dir" />
        </label>` : null}
      <p class="muted small">Limits need the systemd runtime and take effect on the next deploy or restart. Launch changes take effect on the next deploy.</p>
      ${formError ? html`<p class="form-error" role="alert">${formError}</p>` : null}
      <div><button class="btn" type="submit" disabled=${busy}>${busy ? "Saving…" : "Save settings"}</button></div>
    </form>`;
}

const SECTION_LABEL = { general: "General", web: "Web address", builds: "Builds", backups: "Backups", delete: "Delete" };

// The sections that apply to this app and this person, in order.
function settingsSections(app, role, isOperator) {
  const canEdit = roleAtLeast(role, "admin");
  const operates = canEdit && isOperator;
  const remote = app.server_id !== "local";
  const shown = {
    general: true,
    web: app.kind !== "worker",
    builds: operates && app.kind === "service" && !app.command,
    backups: operates && app.kind !== "static" && remote,
    delete: canEdit,
  };
  return SETTINGS_SECTIONS.filter((s) => shown[s]);
}

function Settings({ app, section, builds, web, servers, role, onSaved, isOperator, live, onDeploy, deploying }) {
  const canEdit = roleAtLeast(role, "admin");
  const remote = app.server_id !== "local";
  const managesAddress = canEdit && isOperator && app.kind === "service" && remote;
  const sections = settingsSections(app, role, isOperator);
  const current = sections.includes(section) ? section : "general";
  const del = async () => {
    if (!(await confirmAction({
      title: `Delete ${app.name}?`,
      body: web
        ? `This stops and removes the app, and the nginx file and certificate for ${app.domain}. This cannot be undone.`
        : "This removes the app and stops it. This cannot be undone. Its data directory and backups stay.",
      danger: true,
      confirmLabel: "Delete",
    }))) return;
    try {
      await oapi(`/apps/${app.id}`, { method: "DELETE" });
      toast.success(`Deleted ${app.name}`);
      navigate("#/apps", { force: true });
    } catch (err) {
      toast.error(err.message);
    }
  };
  return html`
    <nav class="subnav" aria-label="Settings sections">
      ${sections.map((s) => html`
        <a class=${s === current ? "active" : ""} aria-current=${s === current ? "page" : null}
          href=${pathFor({ view: "app", id: app.id, tab: "settings", section: s })}>${SECTION_LABEL[s]}</a>`)}
    </nav>
    ${current === "general" && html`
      ${canEdit ? html`<${EditForm} app=${app} builds=${builds} servers=${servers} onSaved=${onSaved} isOperator=${isOperator}
        live=${live} onDeploy=${onDeploy} deploying=${deploying} />` : html`
        <p class="muted">Changing these settings needs the admin role.</p>
        ${!builds && html`<div class="table-wrap"><table><tbody>
          <tr><th>Binary</th><td class="mono break">${app.binary_path}</td></tr></tbody></table></div>`}`}`}
    ${current === "web" && html`
      ${managesAddress && html`<${WebSettings} app=${app} web=${web} onSaved=${onSaved} />`}
      <${Domains} appId=${app.id} />`}
    ${current === "builds" && html`<${BuildsSettings} app=${app} builds=${builds} onSaved=${onSaved} />`}
    ${current === "backups" && html`<${BackupSettings} key=${app.id} app=${app} />`}
    ${current === "delete" && html`<div class="danger-zone">
      <h2>Delete ${app.name}</h2>
      <p class="muted small">${remote ? "Stops the app and removes it from its server." : "Stops the app and removes it from turaes."} You are asked to confirm first.</p>
      <button class="btn danger" onClick=${del}>Delete application</button>
    </div>`}`;
}

export function AppDetailView({ id, tab, section, range: routeRange, role, servers, isOperator }) {
  const [app, setApp] = useState(null);
  const [notFound, setNotFound] = useState(false);
  const [error, setError] = useState(null);
  const [data, setData] = useState({});
  const [metricsAt, setMetricsAt] = useState(null);
  const [metricsError, setMetricsError] = useState(null);
  const [metricsLoading, setMetricsLoading] = useState(false);
  const [deployments, setDeployments] = useState(null);
  const [activity, setActivity] = useState(null);
  const [env, setEnv] = useState(null);
  // Name of the action in flight, so only its own button changes label.
  const [busy, setBusy] = useState(null);
  // undefined while unknown, null when the app has never been deployed.
  const [latest, setLatest] = useState(undefined);
  // Stale-response guard: loaders capture their route id and drop results
  // that resolve after navigation moved on (the view does not remount).
  const routeIdRef = useRef(null);
  useEffect(() => { routeIdRef.current = id; }, [id]);

  // One range drives CPU, memory and visitors. On Overview the URL decides, so
  // Back and shared links always show what they say; `lastRange` remembers the
  // choice for the other tabs and for the next visit.
  const [lastRange, setLastRange] = useState(() => {
    try { return normalizeRange(localStorage.getItem("turaes-range")); } catch { return DEFAULT_RANGE; }
  });
  const range = tab === "overview" ? normalizeRange(routeRange) : lastRange;
  const overviewPath = (r) => `#/apps/${id}/overview${r === DEFAULT_RANGE ? "" : `?range=${r}`}`;

  // Opening an app on a bare Overview link applies the remembered range once.
  useEffect(() => {
    if (tab === "overview" && !routeRange && lastRange !== DEFAULT_RANGE) replaceRoute(overviewPath(lastRange));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const [builds, setBuilds] = useState(null);
  const [web, setWeb] = useState(null);
  const loadApp = useCallback(async () => {
    try {
      const r = await oapi(`/apps/${encodeURIComponent(id)}`);
      if (id !== routeIdRef.current) return;
      setApp(r.application);
      setBuilds(r.builds || null);
      setWeb(r.web || null);
      setError(null);
    } catch (e) {
      if (id !== routeIdRef.current) return;
      if (e.status === 404) setNotFound(true);
      else if (e.status === 401) return;
      else setError(e.message);
    }
  }, [id]);

  const metricsSeq = useRef(0);
  const loadMetrics = useCallback(async () => {
    const mine = ++metricsSeq.current;
    setMetricsLoading(true);
    try {
      const h = rangeToHours(range);
      const [m, v] = await Promise.all([
        oapi(`/apps/${encodeURIComponent(id)}/stats?hours=${h}`),
        oapi(`/apps/${encodeURIComponent(id)}/visitors?hours=${h}`),
      ]);
      // A slower answer for the previous range must not paint over this one.
      if (mine !== metricsSeq.current || id !== routeIdRef.current) return;
      setData({ metrics: m.metrics || [], visitors: v.visitors || [] });
      setMetricsAt(Date.now());
      setMetricsError(null);
    } catch (e) {
      // Keep prior data on failure (stale badge), never blank the charts.
      if (mine !== metricsSeq.current || id !== routeIdRef.current) return;
      if (e.status !== 401) setMetricsError(e.message);
    } finally {
      if (mine === metricsSeq.current) setMetricsLoading(false);
    }
  }, [id, range]);

  const loadDeployments = useCallback(async () => {
    try {
      const r = await oapi(`/apps/${encodeURIComponent(id)}/deployments?limit=15`);
      if (id !== routeIdRef.current) return;
      setDeployments(r.deployments || []);
    } catch { if (id === routeIdRef.current) setDeployments([]); }
  }, [id]);

  const loadEnv = useCallback(async () => {
    try {
      const r = await oapi(`/apps/${encodeURIComponent(id)}/env`);
      if (id !== routeIdRef.current) return;
      setEnv(r.env || []);
    } catch { if (id === routeIdRef.current) setEnv([]); }
  }, [id]);

  const loadActivity = useCallback(async () => {
    try {
      const r = await oapi(`/audit?app=${encodeURIComponent(id)}&limit=50`);
      if (id !== routeIdRef.current) return;
      setActivity(r.audit || []);
    } catch { if (id === routeIdRef.current) setActivity([]); }
  }, [id]);

  useEffect(() => {
    loadApp();
    const t = setInterval(() => { if (!document.hidden) loadApp(); }, 15000);
    return () => clearInterval(t);
  }, [loadApp]);

  // The tab/range effect below does the fetch once the URL has changed.
  const changeRange = (next) => {
    const r = normalizeRange(next);
    setLastRange(r);
    try { localStorage.setItem("turaes-range", r); } catch {}
    navigate(overviewPath(r));
  };

  const refreshMetrics = useCallback(() => { loadMetrics(); }, [loadMetrics]);

  const loadLatest = useCallback(async () => {
    try {
      const r = await oapi(`/apps/${encodeURIComponent(id)}/deployments?limit=1`);
      if (id !== routeIdRef.current) return;
      setLatest((r.deployments || [])[0] || null);
    } catch { /* keep the last known deploy */ }
  }, [id]);

  useEffect(() => {
    if (tab === "overview") { loadMetrics(); loadActivity(); }
    if (tab === "deployments") loadDeployments();
    if (tab === "activity") loadActivity();
    if (tab === "environment" && canSeeTab(role, tab)) loadEnv();
  }, [tab, id, range, role, loadMetrics, loadDeployments, loadActivity, loadEnv]);

  useEffect(() => { loadLatest(); }, [loadLatest]);

  const loadedName = app && app.id === id ? app.name : null;
  const shownSection = loadedName && settingsSections(app, role, isOperator).includes(section) ? section : null;
  useEffect(() => {
    document.title = pageTitle(loadedName || "Application", tab === "overview" ? "" : SECTION_LABEL[shownSection] || TAB_LABEL[tab]);
  }, [loadedName, tab, shownSection]);

  // While a deployment is still queued or installing (typically a remote
  // node reconciling), poll the list so the tab settles into its terminal
  // state without a manual refresh.
  const deploymentPending = hasPendingDeployment(deployments);
  useEffect(() => {
    if (tab !== "deployments" || !deploymentPending) return undefined;
    const t = setInterval(() => {
      if (!document.hidden) {
        loadDeployments();
        loadLatest();
      }
    }, 5000);
    return () => clearInterval(t);
  }, [tab, deploymentPending, loadDeployments, loadLatest]);

  const refreshAll = () => { loadApp(); loadDeployments(); loadLatest(); loadActivity(); };

  // Confirm, run, report, refresh. Resolves true only when the call succeeded.
  const run = async (name, dialog, path, body, onDone) => {
    if (!(await confirmAction(dialog))) return false;
    setBusy(name);
    try {
      const result = await oapi(`/apps/${encodeURIComponent(id)}/${path}`, {
        method: "POST",
        ...(body ? { body: JSON.stringify(body) } : {}),
      });
      onDone(result);
      return true;
    } catch (e) {
      toast.error(e.message);
      return false;
    } finally {
      setBusy(null);
      refreshAll();
    }
  };

  const deploy = () => run("deploy", {
    title: `Deploy ${app.name}?`,
    body: builds
      ? "Deploys the build in use again, with the current variables and limits."
      : "Applies the current app version using its workload-specific deployment process.",
    consequences: deployConsequences(app, builds),
    confirmLabel: "Deploy",
  }, "deploy", null, (result) => {
    if (result.state === "unknown") {
      toast.info(`Deploy queued for ${serverName(servers, app.server_id)}, watch it land on the Deployments tab.`);
      navigate(`#/apps/${id}/deployments`);
    } else toast.success(`Deployed ${app.name}`);
  });

  // A worker acts on its next check-in, so claim only that it was asked.
  const settled = (done, asked) => (result) => {
    if (result.state === "unknown" && app.server_id !== "local") {
      toast.info(`${asked} queued for ${serverName(servers, app.server_id)}. The status updates when it is done.`);
    } else toast.success(done);
  };

  const rollback = () => run("rollback", {
    title: `Roll back ${app.name}?`,
    body: "Reverts this app to a previous deployed version.",
    consequences: rollbackConsequences(app),
    confirmLabel: "Roll back",
  }, "rollback", null, settled("Rolled back", "Rollback"));

  const rollbackTo = (hash) => run("rollback", {
    title: `Roll back ${app.name}?`,
    body: `Reverts this app to build ${shortHash(hash)}.`,
    consequences: rollbackConsequences(app, shortHash(hash)),
    confirmLabel: "Roll back",
  }, "rollback", { artifact_hash: hash }, settled("Rolled back", "Rollback"));

  const start = () => run("start", {
    title: `Start ${app.name}?`,
    body: "Brings the app back online.",
    consequences: startConsequences(app),
    confirmLabel: "Start",
  }, "start", null, settled(`Started ${app.name}`, "Start"));

  const stop = () => run("stop", {
    title: `Stop ${app.name}?`,
    body: "Traffic to this app will drop until it starts again.",
    consequences: stopConsequences(app),
    confirmLabel: "Stop",
    danger: true,
  }, "stop", null, settled(`Stopped ${app.name}`, "Stop"));

  const restart = () => run("restart", {
    title: `Restart ${app.name}?`,
    body: "The active process restarts; expect a brief interruption.",
    consequences: restartConsequences(app),
    confirmLabel: "Restart",
  }, "restart", null, settled(`Restarted ${app.name}`, "Restart"));

  const toggleMaintenance = () => {
    const on = !app.maintenance;
    return run("maintenance", {
      title: `Turn maintenance mode ${on ? "on" : "off"} for ${app.name}?`,
      body: on
        ? "Visitors will see the maintenance page. The app keeps running for instant restore."
        : "Traffic resumes to the live app.",
      confirmLabel: on ? "Maintenance on" : "Maintenance off",
    }, "maintenance", { enabled: on }, () => toast.success(`Maintenance mode ${on ? "on" : "off"} for ${app.name}`));
  };

  if (notFound) {
    return html`<section class="panel"><p class="muted">Application not found.</p>
      <a href="#/apps">← Back to applications</a></section>`;
  }
  // Only a first load can fail the page. Later failures keep the last data (and
  // any open form) on screen with a note.
  if (error && !app) {
    return html`<section class="panel"><p class="muted">Could not load application: ${error}</p>
      <div class="controls"><button class="btn" onClick=${loadApp}>Retry</button>
      <a href="#/apps">← Back to applications</a></div></section>`;
  }
  if (!APP_TABS.includes(tab)) {
    return html`<section class="panel"><p class="muted">Unknown tab “${tab}”.</p>
      <div><a class="btn ghost" href=${`#/apps/${id}/overview`}>Go to overview</a></div></section>`;
  }
  if (!app) return html`<section class="panel"><${Skeleton} lines={4} height=${28} /></section>`;

  const canOperate = roleAtLeast(role, "developer");
  const offline = hostOffline(servers, app);
  const neverDeployed = latest === null;
  const actions = lifecycleActions(app, !neverDeployed);
  const ACTIONS = {
    start: ["Start", "Starting…", start],
    stop: ["Stop", "Stopping…", stop],
    restart: ["Restart", "Restarting…", restart],
    rollback: ["Roll back", "Rolling back…", rollback],
    maintenance: [app.maintenance ? "Maintenance off" : "Maintenance on", "Updating…", toggleMaintenance],
  };
  const actionButton = (name, cls) => {
    const [label, running, onClick] = ACTIONS[name];
    return html`<button key=${name} class=${cls} disabled=${busy !== null} onClick=${onClick}>${busy === name ? running : label}</button>`;
  };
  const visibleTabs = TAB_GROUPS
    .map((g) => ({ ...g, tabs: g.tabs.filter((t) => canSeeTab(role, t)) }))
    .filter((g) => g.tabs.length > 0);

  return html`
    <section class="panel">
      <div class="panel-head">
        <div>
          <a href="#/apps" class="muted">← Applications</a>
          <h1 class="identity"><span class="mono">${app.name}</span> <${StatusBadge} status=${app.status} offline=${offline} /></h1>
          <div class="status-strip" aria-label="Application status">
            <div class="stat"><span>Server</span><span class="mono">${serverName(servers, app.server_id)}</span></div>
            ${app.kind === "worker"
              ? html`<div class="stat"><span>Workload</span><span>Background worker</span></div>`
              : html`<div class="stat"><span>Route</span><span class="mono">${app.domain
                ? html`<a href=${`${web && web.state === "live" ? "https" : "http"}://${app.domain}`} target="_blank" rel="noopener">${app.domain}<span class="sr-only"> (opens in a new tab)</span></a>` : "n/a"}</span></div>
                <div class="stat stat-minor"><span>Port</span><span class="mono">:${app.port}</span></div>`}
            <div class="stat stat-minor"><span>Managed by</span><span>${runtimeLabel(app.runtime)}</span></div>
            <div class="stat"><span>Last deploy</span><span>${latest
              ? html`<span class="mono" title=${latest.artifact_hash || ""}>${latest.resolved_version || shortHash(latest.artifact_hash)} · ${timeAgo(Date.now() - parseTs(latest.started_at))}</span>`
              : html`<span class="muted">${neverDeployed ? "never" : "…"}</span>`}</span></div>
          </div>
          <div class="fig-row">
            <${HairlineFigure} figure="beacon" value=${beaconValue(app.status)}
              label=${`Status signal for ${app.name}: ${statusLabel(app.status)}`} />
          </div>
          ${offline && html`<p class="muted small">${serverName(servers, app.server_id)} is offline. Last reported status: ${statusLabel(app.status)}.</p>`}
          ${builds && html`<p class="muted small">${buildsSummary(builds)}</p>`}
          ${app.kind !== "worker" && !neverDeployed && (["stopped", "failed", "unhealthy"].includes(app.status) || app.maintenance)
            && html`<p class="muted small">Visitors see the maintenance page while this app isn't running.</p>`}
        </div>
        <div class="controls">
          ${canOperate && html`
            <button class="btn" disabled=${busy !== null} onClick=${deploy}>${busy === "deploy" ? "Deploying…" : "Deploy"}</button>
            ${actions.primary.map((a) => actionButton(a, "btn ghost"))}
            <${ActionMenu}>${actions.more.map((a) => actionButton(a, "btn small ghost"))}</${ActionMenu}>`}
        </div>
      </div>
      ${error ? html`<div class="stale-note" role="status">
        <span>Could not refresh, showing the last known state: ${error}</span>
        <button class="btn small ghost" onClick=${loadApp}>Retry</button></div>` : null}
      <nav class="tabs" aria-label="Application sections">
        ${visibleTabs.map((g) => html`<span class="tab-group"><span class="tab-label" aria-hidden="true">${g.label}</span>${
          g.tabs.map((t) => html`
            <a class=${t === tab ? "active" : ""} aria-current=${t === tab ? "page" : null}
              href=${t === "overview" ? overviewPath(range) : `#/apps/${id}/${t}`}>${TAB_LABEL[t]}</a>`)
        }</span>`)}
      </nav>
      <${WebBanner} app=${app} web=${web} canRetry=${isOperator && roleAtLeast(role, "admin")} onSaved=${loadApp} />
      <div class="tab-body">
        ${!canSeeTab(role, tab) && html`<p class="muted">${TAB_LABEL[tab]} needs the developer role in this organization.</p>`}
        ${tab === "overview" && neverDeployed && html`<div class="next-step">
          <span><strong>${builds ? "Waiting for a build." : "Not deployed yet."}</strong> ${builds
            ? "turaes checks the build store every minute and deploys the first build it finds."
            : canOperate
            ? "Add environment variables first if the app needs them, then deploy to start it."
            : "A developer in this organization can deploy it."}</span>
          ${canOperate && !builds && html`<span class="controls">
            <a class="btn small ghost" href=${`#/apps/${id}/environment`}>Add variables</a>
            <button class="btn small" disabled=${busy !== null} onClick=${deploy}>${busy === "deploy" ? "Deploying…" : "Deploy now"}</button></span>`}
        </div>`}
        ${tab === "overview" && !neverDeployed && html`<${Overview} data=${data} range=${range} onRange=${changeRange}
          updatedAt=${metricsAt} loading=${metricsLoading} onRefresh=${refreshMetrics}
          activity=${activity} appId=${id} metricsError=${metricsError} />`}
        ${tab === "deployments" && html`<${Deployments} app=${app} deployments=${deployments}
          onRollbackTo=${!canOperate || app.command || app.kind === "static" ? null : rollbackTo}
          rollbackNote=${!canOperate ? null : app.command
            ? "Command apps do not retain prior argv configurations. Restore the desired command in turaes.yaml, run turaes apply, then deploy."
            : app.kind === "static"
            ? "Static rollback switches to the previous retained slot; selecting an arbitrary older deployment is not supported."
            : null} />`}
        ${tab === "activity" && html`<${Activity} entries=${activity} />`}
        ${tab === "environment" && canSeeTab(role, tab) && html`<${Environment} env=${env} appId=${id} reload=${loadEnv}
          onDeploy=${deploy} deploying=${busy === "deploy"} />`}
        ${tab === "logs" && canSeeTab(role, tab) && html`<${LogViewer} appId=${id}
          remoteServer=${app.server_id === "local" ? null : serverName(servers, app.server_id)} />`}
        ${tab === "settings" && canSeeTab(role, tab) && html`<${Settings} app=${app} section=${section} builds=${builds} web=${web} servers=${servers} role=${role} onSaved=${loadApp} isOperator=${isOperator}
          live=${!neverDeployed && app.status !== "stopped"} onDeploy=${deploy} deploying=${busy === "deploy"} />`}
      </div>
    </section>`;
}
