import { html } from "../lib/html.js";
import { useState, useEffect, useCallback } from "preact/hooks";
import { api, oapi } from "../lib/api.js";
import { toast } from "../lib/toast.js";
import { navigate } from "../lib/router.js";
import { fmtTime, fmtBytes } from "../lib/format.js";

function statusClass(s) {
  return s === "online" ? "running" : s === "offline" ? "failed" : "stopped";
}

// Host capacity sample attached by the API (`null` until the node is sampled).
function loadClass(pct) {
  return pct >= 90 ? "bad" : pct >= 75 ? "warn" : "";
}

function Capacity({ cap }) {
  if (!cap) return html`<span class="muted small">no sample</span>`;
  const cpu = Math.max(0, Math.min(100, cap.cpu_pct || 0));
  const memPct = cap.mem_total_bytes > 0
    ? Math.max(0, Math.min(100, (cap.mem_bytes / cap.mem_total_bytes) * 100))
    : 0;
  return html`<div class="capacity" title=${`CPU ${cpu.toFixed(1)}% · Memory ${fmtBytes(cap.mem_bytes)}/${fmtBytes(cap.mem_total_bytes)}`}>
    <div class="cap-row"><span class="muted">CPU</span>
      <div class="cap-track"><div class=${"cap-fill " + loadClass(cpu)} style=${`width:${cpu.toFixed(1)}%`}></div></div>
      <span class="mono">${cpu.toFixed(0)}%</span></div>
    <div class="cap-row"><span class="muted">MEM</span>
      <div class="cap-track"><div class=${"cap-fill mem " + loadClass(memPct)} style=${`width:${memPct.toFixed(1)}%`}></div></div>
      <span class="mono">${fmtBytes(cap.mem_bytes)}</span></div>
  </div>`;
}

export function ServersView({ onChanged }) {
  const [servers, setServers] = useState(null);
  const [apps, setApps] = useState([]);
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(null);

  const load = useCallback(async () => {
    try {
      const r = await api("/api/v1/servers");
      setServers(r.servers || []);
      setError(null);
    } catch (e) {
      // 401 is handled centrally (Shell re-checks the session): keep prior
      // data instead of faking an empty fleet.
      if (e.status === 401) return;
      setError(e.message);
    }
    try {
      const a = await oapi("/apps");
      setApps(a.applications || []);
    } catch { /* placement counts are advisory; never block the list */ }
  }, []);

  useEffect(() => {
    load();
    const t = setInterval(() => { if (!document.hidden) load(); }, 30000);
    return () => clearInterval(t);
  }, [load]);

  const appsOn = (id) => apps.filter((a) => a.server_id === id);
  const appDot = (a) =>
    a.status === "running" ? "ok"
    : (a.status === "unhealthy" || a.status === "failed") ? "bad" : "muted";

  const add = async (e) => {
    e.preventDefault();
    const fd = new FormData(e.target);
    const payload = Object.fromEntries([...fd.entries()].filter(([, v]) => v !== ""));
    if (payload.ssh_port) payload.ssh_port = Number(payload.ssh_port);
    setBusy("add");
    try {
      const r = await api("/api/v1/servers", { method: "POST", body: JSON.stringify(payload) });
      toast.success(`Added ${payload.name}`);
      onChanged?.();
      // The detail page holds the next steps: check the connection, bootstrap.
      navigate(`#/servers/${r.server.id}`);
    } catch (err) { toast.error(err.message); } finally { setBusy(null); }
  };

  if (error && servers === null) {
    return html`<section class="panel">
      <div class="panel-head"><h1>Servers</h1></div>
      <p class="muted">Could not load servers: ${error}</p>
      <div><button class="btn" onClick=${load}>Retry</button></div>
    </section>`;
  }

  const online = (servers || []).filter((s) => s.status === "online").length;
  const offline = (servers || []).filter((s) => s.status === "offline");
  const affectedApps = offline.flatMap((s) => appsOn(s.id));

  return html`
    <section class="panel">
      <div class="panel-head"><h1>Servers</h1></div>
      ${error ? html`<div class="stale-note" role="status">
        <span>Could not refresh, showing the last known state: ${error}</span>
        <button class="btn small ghost" onClick=${load}>Retry</button></div>` : null}
      ${servers !== null ? html`
        <div class="status-strip" aria-label="Fleet status">
          <div class="stat"><span>Fleet</span><span class="stat-value"><strong>${servers.length}</strong><span>server${servers.length === 1 ? "" : "s"}</span></span></div>
          <div class="stat"><span>Reachable</span><span class="stat-value"><strong>${online}</strong><span>online</span></span></div>
          <div class="stat"><span>Placed apps</span><span><strong>${apps.length}</strong></span></div>
          ${offline.length > 0 ? html`<div class="stat"><span>Offline</span><span class="stat-value"><strong>${offline.length}</strong><span>server${offline.length === 1 ? "" : "s"}</span></span></div>` : null}
        </div>` : null}
      ${offline.length > 0 ? html`<section class="panel notice notice-critical" role="alert" aria-label="Offline servers">
        <div class="panel-head"><strong>Offline: ${offline.map((s) => s.name).join(", ")}</strong></div>
        ${affectedApps.length > 0
          ? html`<div>Affected apps: ${affectedApps.map((a, i) => html`${i > 0 ? ", " : ""}<a class="mono" href=${`#/apps/${a.id}/overview`}>${a.name}</a>`)}
            </div>`
          : html`<div class="muted">No apps placed on the offline servers.</div>`}
      </section>` : null}
      ${servers === null
        ? html`<p class="muted">Loading…</p>`
        : servers.length === 0
          ? html`<p class="muted">No servers yet.</p>`
          : html`<div class="table-wrap"><table class="stacked">
            <thead><tr><th>Status</th><th>Name</th><th>Apps</th><th>Load</th><th>Agent</th><th>Last seen</th></tr></thead>
            <tbody>
              ${servers.map((s) => html`
                <tr>
                  <td data-label="Status"><span class=${"badge " + statusClass(s.status)}>${s.status}</span></td>
                  <td data-label="Name"><span><a class="mono" href=${`#/servers/${s.id}`}>${s.name}</a>${s.is_local ? html`<span class="muted small"> · local</span>` : null}</span></td>
                  <td data-label="Apps">${appsOn(s.id).length === 0
                    ? html`<span class="muted">none</span>`
                    : html`<div class="server-apps">${appsOn(s.id).map((a) => html`<div class="server-app">
                        <span class=${"dot " + (s.status === "offline" ? "muted" : appDot(a))} aria-hidden="true"></span>
                        <a href=${`#/apps/${a.id}/overview`}>${a.name}</a>
                        <span class="sr-only">${s.status === "offline" ? "server offline" : a.status}</span></div>`)}</div>`}</td>
                  <td data-label="Load"><${Capacity} cap=${s.capacity} /></td>
                  <td data-label="Agent" class="muted mono">${s.agent_version || "n/a"}</td>
                  <td data-label="Last seen" class="muted">${s.last_seen_at ? fmtTime(s.last_seen_at) : "n/a"}</td>
                </tr>`)}
            </tbody>
          </table></div>`}
      <form class="form" style="margin-top:14px" onSubmit=${add}>
        <h3>Add server</h3>
        <div class="row">
          <label>Name <input name="name" placeholder="worker-1" required /></label>
          <label>Address <input name="address" placeholder="10.0.0.12" required /></label>
        </div>
        <div class="row">
          <label>SSH host <input name="ssh_host" placeholder="10.0.0.12" /></label>
          <label>SSH user <input name="ssh_user" placeholder="root" /></label>
        </div>
        <div><button class="btn" type="submit" disabled=${busy === "add"}>${busy === "add" ? "Adding…" : "Add server"}</button></div>
      </form>
    </section>`;
}
