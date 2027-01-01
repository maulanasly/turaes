import { html } from "../lib/html.js";
import { useEffect, useState } from "preact/hooks";
import { api, oapi } from "../lib/api.js";
import { dismiss, toast } from "../lib/toast.js";
import { confirmAction } from "../lib/confirm.js";
import { navigate, pageTitle } from "../lib/router.js";
import { fmtTime, fmtBytes, parseTs, fmtRangeLabel } from "../lib/format.js";
import { StatusBadge } from "../components/StatusBadge.js";
import { ServerSites } from "../components/ServerSites.js";
import { Chart } from "../components/Chart.js";

const RANGES = [["1h", 1], ["6h", 6], ["24h", 24], ["7d", 168]];
const rangeHours = (r) => (RANGES.find(([k]) => k === r) || [null, 24])[1];

export function ServerDetailView({ id, onChanged }) {
  const [busy, setBusy] = useState(null);
  const [server, setServer] = useState(null);
  const [apps, setApps] = useState([]);
  const [missing, setMissing] = useState(false);
  const [error, setError] = useState(null);
  const [reloadKey, setReloadKey] = useState(0);
  const [metrics, setMetrics] = useState([]);
  const [range, setRange] = useState("24h");
  const [statsErr, setStatsErr] = useState(null);

  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const [s, a] = await Promise.all([api(`/api/v1/servers/${id}`), oapi("/apps")]);
        if (cancelled) return;
        setServer(s.server);
        setApps((a.applications || []).filter((x) => x.server_id === id));
        setError(null);
      } catch (e) {
        if (cancelled) return;
        if (e.status === 404) setMissing(true);
        else if (e.status !== 401) setError(e.message);
      }
    })();
    return () => { cancelled = true; };
  }, [id, reloadKey]);

  useEffect(() => {
    const t = setInterval(() => { if (!document.hidden) setReloadKey((k) => k + 1); }, 30000);
    return () => clearInterval(t);
  }, []);

  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const r = await api(`/api/v1/servers/${id}/stats?hours=${rangeHours(range)}`);
        if (cancelled) return;
        setMetrics(r.metrics || []);
        setStatsErr(null);
      } catch (e) {
        if (cancelled) return;
        // 401 is handled centrally (Shell re-checks the session): keep
        // prior metrics instead of clearing or erroring.
        if (e.status === 401) return;
        if (e.status === 403) setStatsErr("operator access required");
        else setStatsErr(e.message);
      }
    })();
    return () => { cancelled = true; };
  }, [id, range]);

  const loadedName = server && server.id === id ? server.name : "Server";
  useEffect(() => { document.title = pageTitle(loadedName); }, [loadedName]);

  const reload = () => setReloadKey((k) => k + 1);

  const validate = async () => {
    setBusy("validate");
    try {
      const r = await api(`/api/v1/servers/${id}/validate`, { method: "POST" });
      toast[r.reachable ? "success" : "error"](r.reachable
        ? `${server.name} is reachable`
        : `${server.name} did not answer on its SSH port`);
    } catch (e) { toast.error(e.message); } finally { setBusy(null); reload(); onChanged?.(); }
  };

  const bootstrap = async () => {
    if (!(await confirmAction({
      title: `Bootstrap ${server.name}?`,
      body: "Installs and starts the turaes agent on this server over SSH.",
      confirmLabel: "Bootstrap",
    }))) return;
    const note = toast.info(`Bootstrapping ${server.name}…`, 0);
    setBusy("bootstrap");
    try {
      await api(`/api/v1/servers/${id}/bootstrap`, { method: "POST" });
      toast.success(`${server.name} bootstrapped`);
    } catch (e) { toast.error(e.message); } finally { dismiss(note); setBusy(null); reload(); onChanged?.(); }
  };

  const remove = async () => {
    if (!(await confirmAction({
      title: `Remove ${server.name}?`,
      body: "turaes stops managing this server. The agent on it is not uninstalled.",
      danger: true,
      confirmLabel: "Remove",
    }))) return;
    setBusy("remove");
    try {
      await api(`/api/v1/servers/${id}`, { method: "DELETE" });
      toast.success(`Removed ${server.name}`);
      onChanged?.();
      navigate("#/servers");
    } catch (e) { toast.error(e.message); setBusy(null); }
  };

  if (missing) {
    return html`<section class="panel"><p class="muted">Server not found.</p>
      <a href="#/servers">← Back to servers</a></section>`;
  }
  if (error && !server) {
    return html`<section class="panel"><p class="muted">Could not load server: ${error}</p>
      <div class="controls"><button class="btn" onClick=${reload}>Retry</button>
      <a href="#/servers">← Back to servers</a></div></section>`;
  }
  if (!server) return html`<section class="panel"><p class="muted">Loading…</p></section>`;

  const cpu = metrics.map((m) => ({ x: parseTs(m.recorded_at), y: m.cpu_pct }));
  const mem = metrics.map((m) => ({ x: parseTs(m.recorded_at), y: m.mem_bytes }));
  const latest = metrics[metrics.length - 1];
  const emptyHint = `No host samples in the ${fmtRangeLabel(range)}${server.is_local ? "" : ". A worker reports while its agent is connected"}.`;

  return html`
    <section class="panel">
      <div class="panel-head">
        <div>
          <a href="#/servers" class="muted">← Servers</a>
          <h1 class="identity"><span class="mono">${server.name}</span>
            <span class=${`badge ${server.status === "online" ? "running" : server.status === "offline" ? "failed" : "unknown"}`}>${server.status}</span></h1>
        </div>
        ${!server.is_local && html`<div class="controls">
          <button class="btn ghost" disabled=${busy !== null} onClick=${validate}>${busy === "validate" ? "Checking…" : "Check connection"}</button>
          <button class=${server.agent_version ? "btn ghost" : "btn"} disabled=${busy !== null} onClick=${bootstrap}>
            ${busy === "bootstrap" ? "Bootstrapping…" : server.agent_version ? "Bootstrap again" : "Bootstrap"}</button>
        </div>`}
      </div>
      ${error ? html`<div class="stale-note" role="status">
        <span>Could not refresh, showing the last known state: ${error}</span>
        <button class="btn small ghost" onClick=${reload}>Retry</button></div>` : null}
      ${!server.is_local && !server.agent_version && html`<div class="next-step">
        <span><strong>No agent yet.</strong> Check the connection, then bootstrap to install the agent. Bootstrap needs an SSH key registered with this server.</span>
      </div>`}
      <div class="table-wrap"><table>
        <tbody>
          <tr><th>Address</th><td class="mono break">${server.address}</td></tr>
          <tr><th>Last seen</th><td>${server.last_seen_at ? fmtTime(server.last_seen_at) : "n/a"}</td></tr>
          <tr><th>Agent version</th><td class="mono">${server.agent_version || "n/a"}</td></tr>
          <tr><th>Role</th><td>${server.is_local ? "control plane" : "worker"}</td></tr>
        </tbody>
      </table></div>
      <h2 style="margin-top:16px">Capacity <span class="muted small">· host CPU / memory</span></h2>
      <div class="range-bar">
        <div class="seg" role="radiogroup" aria-label="Capacity range">
          ${RANGES.map(([k]) => html`<button type="button" role="radio" aria-checked=${k === range}
            class=${k === range ? "active" : ""} onClick=${() => setRange(k)}>${k}</button>`)}
        </div>
        <span class="muted small" role="status">
          ${latest ? `latest ${latest.cpu_pct.toFixed(1)}% CPU · ${fmtBytes(latest.mem_bytes)} / ${fmtBytes(latest.mem_total_bytes)}` : "no samples"}
        </span>
      </div>
      ${statsErr
        ? html`<p class="muted">Capacity unavailable: ${statsErr}.</p>`
        : html`<div class="charts">
            <${Chart} title="CPU %" points=${cpu} color="var(--cpu)" formatY=${(v) => v.toFixed(1)}
              subtitle=${fmtRangeLabel(range)} rangeHours=${rangeHours(range)} emptyHint=${emptyHint} />
            <${Chart} title="Memory" points=${mem} color="var(--mem)" formatY=${fmtBytes}
              subtitle=${fmtRangeLabel(range)} rangeHours=${rangeHours(range)} emptyHint=${emptyHint} />
          </div>`}
      <h2 style="margin-top:16px">Applications on this server</h2>
      ${apps.length === 0
        ? html`<p class="muted">No apps placed here.</p>`
        : html`<div class="table-wrap"><table class="stacked"><thead><tr><th>Name</th><th>Status</th></tr></thead>
            <tbody>${apps.map((a) => html`<tr>
              <td data-label="Name"><a class="mono" href=${`#/apps/${a.id}/overview`}>${a.name}</a></td>
              <td data-label="Status"><${StatusBadge} status=${a.status} offline=${server.status === "offline"} /></td></tr>`)}</tbody></table></div>`}
      ${!server.is_local && html`<${ServerSites} id=${id} refreshKey=${reloadKey} />`}
      ${!server.is_local && html`<div class="danger-zone">
        <h3>Danger zone</h3>
        <p class="muted small">${apps.length > 0
          ? "Move or delete the applications on this server before removing it."
          : "Removing a server only unregisters it here."}</p>
        <button class="btn danger" disabled=${busy !== null || apps.length > 0} onClick=${remove}>Remove server</button>
      </div>`}
    </section>`;
}
