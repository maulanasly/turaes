import { html } from "../lib/html.js";
import { useEffect, useState, useCallback } from "preact/hooks";
import { oapi } from "../lib/api.js";
import { serverName, runtimeLabel, fmtTime } from "../lib/format.js";
import { sortApps, filterApps } from "../lib/sort.js";
import { hostOffline, needsAttention } from "../lib/status.js";
import { roleAtLeast } from "../lib/access.js";
import { StatusBadge } from "../components/StatusBadge.js";
import { Skeleton } from "../components/Skeleton.js";

function AppList({ apps, servers }) {
  return html`
    <div class="table-wrap"><table class="stacked app-list">
      <thead><tr><th>Status</th><th>Name</th><th>Server</th><th>Route</th><th>Updated</th></tr></thead>
      <tbody>
        ${apps.map((a) => html`
          <tr>
            <td data-label="Status"><${StatusBadge} status=${a.status} offline=${hostOffline(servers, a)} /></td>
            <td data-label="Name"><a class="mono" href=${`#/apps/${a.id}/overview`}>${a.name}</a></td>
            <td data-label="Server">${serverName(servers, a.server_id)}</td>
            <td data-label="Route" class="mono small break">${a.kind === "worker" ? "background worker (no route)" : a.domain || "n/a"}</td>
            <td data-label="Updated" class="muted">${fmtTime(a.updated_at)}</td>
          </tr>`)}
      </tbody>
    </table></div>`;
}

function AppCard({ app, servers }) {
  return html`
    <a class="card" href=${`#/apps/${app.id}/overview`}>
      <h3>
        <span class="mono">${app.name}</span>
        <${StatusBadge} status=${app.status} offline=${hostOffline(servers, app)} />
      </h3>
      ${app.kind === "worker"
        ? html`<div class="stat"><span>Workload</span><span>Background worker</span></div>`
        : html`<div class="stat"><span>Domain</span><span class="mono">${app.domain || "n/a"}</span></div>`}
      <div class="stat"><span>Server</span><span class="mono">${serverName(servers, app.server_id)}</span></div>
      ${app.kind !== "worker" && html`<div class="stat"><span>Port</span><span class="mono">${app.port}</span></div>`}
      <div class="stat"><span>Managed by</span><span>${runtimeLabel(app.runtime)}</span></div>
    </a>`;
}

export function AppsView({ servers, role }) {
  const [apps, setApps] = useState(null);
  const [error, setError] = useState(null);
  const [q, setQ] = useState(() => {
    try { return sessionStorage.getItem("turaes-apps-q") || ""; } catch { return ""; }
  });
  const [sortKey, setSortKey] = useState(() => {
    try { return sessionStorage.getItem("turaes-apps-sort") || "name"; } catch { return "name"; }
  });
  const [filter, setFilter] = useState(() => {
    try { return sessionStorage.getItem("turaes-apps-filter") || "all"; } catch { return "all"; }
  });
  const [view, setView] = useState(() => {
    try { return sessionStorage.getItem("turaes-apps-view") || "list"; } catch { return "list"; }
  });

  const wantsLook = (a) => needsAttention(a) || hostOffline(servers, a);
  const canCreate = roleAtLeast(role, "admin");

  // List state survives list → detail → back (the views unmount on route change).
  useEffect(() => {
    try { sessionStorage.setItem("turaes-apps-q", q); } catch {}
  }, [q]);
  useEffect(() => {
    try { sessionStorage.setItem("turaes-apps-sort", sortKey); } catch {}
  }, [sortKey]);
  useEffect(() => {
    try { sessionStorage.setItem("turaes-apps-view", view); } catch {}
  }, [view]);
  useEffect(() => {
    try { sessionStorage.setItem("turaes-apps-filter", filter); } catch {}
  }, [filter]);

  const load = useCallback(async () => {
    try {
      const r = await oapi("/apps");
      setApps(r.applications || []);
      setError(null);
    } catch (e) {
      // 401 is handled centrally (Shell re-checks the session): keep prior
      // data instead of faking an empty fleet.
      if (e.status === 401) return;
      setError(e.message);
    }
  }, []);

  useEffect(() => {
    load();
    const t = setInterval(() => { if (!document.hidden) load(); }, 15000);
    return () => clearInterval(t);
  }, [load]);

  const filtered = sortApps(
    filterApps(apps || [], q),
    sortKey,
    (id) => serverName(servers, id),
  ).filter((a) => filter === "all" || wantsLook(a));
  const attentionCount = (apps || []).filter(wantsLook).length;

  const grouped = sortKey === "server" ? (() => {
    const groups = new Map();
    for (const a of filtered) {
      const key = serverName(servers, a.server_id);
      if (!groups.has(key)) groups.set(key, []);
      groups.get(key).push(a);
    }
    return [...groups.entries()];
  })() : null;

  return html`
    <section class="panel">
      <div class="panel-head">
        <h1>Applications</h1>
        <div class="controls">
          <div class="seg" role="radiogroup" aria-label="Application filter">
            <button type="button" role="radio" aria-checked=${filter === "all"}
              class=${filter === "all" ? "active" : ""} onClick=${() => setFilter("all")}>All</button>
            <button type="button" role="radio" aria-checked=${filter === "attention"}
              class=${filter === "attention" ? "active" : ""} onClick=${() => setFilter("attention")}>
              Attention${attentionCount > 0 ? ` (${attentionCount})` : ""}</button>
          </div>
          <div class="seg" role="radiogroup" aria-label="Applications view">
            <button type="button" role="radio" aria-checked=${view === "list"}
              class=${view === "list" ? "active" : ""} onClick=${() => setView("list")}>List</button>
            <button type="button" role="radio" aria-checked=${view === "cards"}
              class=${view === "cards" ? "active" : ""} onClick=${() => setView("cards")}>Cards</button>
          </div>
          <input class="search" placeholder="Search…" aria-label="Search applications" value=${q}
            onInput=${(e) => setQ(e.target.value)} />
          <select value=${sortKey} onChange=${(e) => setSortKey(e.target.value)} aria-label="Sort by">
            <option value="name">Sort: name</option>
            <option value="status">Sort: status</option>
            <option value="server">Sort: server</option>
            <option value="port">Sort: port</option>
            <option value="recent">Sort: recently updated</option>
          </select>
          ${canCreate && html`<a class="btn" href="#/apps/new">New app</a>`}
        </div>
      </div>
      ${error && apps !== null ? html`<div class="stale-note" role="status">
        <span>Could not refresh, showing the last known state: ${error}</span>
        <button class="btn small ghost" onClick=${load}>Retry</button></div>` : null}
      ${error && apps === null
        ? html`<p class="muted">Could not load applications: ${error}</p>
          <div><button class="btn" onClick=${load}>Retry</button></div>`
        : apps === null
        ? html`<${Skeleton} lines={4} height=${64} />`
        : apps.length === 0
          ? html`<p class="muted">No applications yet.</p>
            ${canCreate && html`<div class="controls"><a class="btn" href="#/apps/new">Create your first app</a>
              <a class="btn ghost" href="#/catalog">Start from a template</a></div>`}`
          : filtered.length === 0
          ? html`<p class="muted">No applications match this filter.</p>`
          : view === "list"
          ? (grouped
            ? html`${grouped.map(([server, items]) => html`
                <div class="section-band"><h2>${server}</h2><span class="muted small">${items.length} app${items.length === 1 ? "" : "s"}</span></div>
                <${AppList} apps=${items} servers=${servers} />`)}`
            : html`<${AppList} apps=${filtered} servers=${servers} />`)
          : grouped
          ? html`${grouped.map(([server, items]) => html`
              <div class="section-band"><h2>${server}</h2><span class="muted small">${items.length} app${items.length === 1 ? "" : "s"}</span></div>
              <div class="grid">
                ${items.map((a) => html`<${AppCard} app=${a} servers=${servers} />`)}
              </div>`)}`
          : html`<div class="grid">
              ${filtered.map((a) => html`<${AppCard} app=${a} servers=${servers} />`)}
            </div>`}
    </section>`;
}
