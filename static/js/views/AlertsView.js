import { html } from "../lib/html.js";
import { useCallback, useEffect, useRef, useState } from "preact/hooks";
import { oapi } from "../lib/api.js";
import { toast } from "../lib/toast.js";
import { confirmAction } from "../lib/confirm.js";
import { roleAtLeast } from "../lib/access.js";
import { fmtTime, parseTs, timeAgo } from "../lib/format.js";
import { Skeleton } from "../components/Skeleton.js";

// Platform alerts carry no org and need an admin to resolve (src/routes/alerts.rs).
function canResolve(role, alert) {
  return roleAtLeast(role, alert.org_id ? "developer" : "admin");
}

export function AlertsView({ role, onChanged }) {
  const [status, setStatus] = useState("firing");
  const [alerts, setAlerts] = useState(null);
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(null);
  const seq = useRef(0);

  const load = useCallback(async () => {
    const mine = ++seq.current;
    try {
      const r = await oapi(`/alerts?status=${status}&limit=200`);
      if (mine !== seq.current) return;
      setAlerts(r.alerts || []);
      setError(null);
    } catch (e) {
      if (mine !== seq.current || e.status === 401) return;
      setError(e.message);
    }
  }, [status]);

  useEffect(() => {
    setAlerts(null);
    load();
    const t = setInterval(() => { if (!document.hidden) load(); }, 30000);
    return () => { clearInterval(t); seq.current++; };
  }, [load]);

  const resolve = async (a) => {
    if (!(await confirmAction({
      title: "Resolve this alert?",
      body: a.subject,
      consequences: ["It moves to the resolved list.", "It fires again if the problem is still there at the next check."],
      confirmLabel: "Resolve",
    }))) return;
    setBusy(a.id);
    try {
      await oapi(`/alerts/${encodeURIComponent(a.id)}/resolve`, { method: "POST" });
      toast.success("Alert resolved");
    } catch (e) {
      toast.error(e.message);
    } finally {
      setBusy(null);
      load();
      onChanged?.();
    }
  };

  const firing = status === "firing";
  return html`
    <section class="panel">
      <div class="panel-head">
        <h1>Alerts</h1>
        <div class="seg" role="group" aria-label="Alert status">
          ${[["firing", "Firing"], ["resolved", "Resolved"]].map(([v, label]) => html`
            <button type="button" aria-pressed=${status === v} class=${status === v ? "active" : ""}
              onClick=${() => setStatus(v)}>${label}</button>`)}
        </div>
      </div>
      ${error ? html`<div class="stale-note" role="status">
        <span>Could not refresh alerts: ${error}</span>
        <button class="btn small ghost" onClick=${load}>Retry</button></div>` : null}
      ${alerts === null
        ? (error ? null : html`<${Skeleton} lines=${3} height=${32} />`)
        : alerts.length === 0
        ? html`<p class="muted">${firing ? "Nothing is firing." : "No resolved alerts yet."}</p>`
        : html`<div class="table-wrap"><table class="stacked">
            <thead><tr><th>Severity</th><th>Alert</th><th>${firing ? "Firing since" : "Resolved"}</th><th></th></tr></thead>
            <tbody>${alerts.map((a) => html`
              <tr key=${a.id}>
                <td data-label="Severity"><span class=${`badge ${a.severity === "critical" ? "failed" : "deploying"}`}>${a.severity}</span></td>
                <td data-label="Alert"><div>
                  ${a.application_id
                    ? html`<a href=${`#/apps/${a.application_id}/overview`}>${a.subject}</a>`
                    : a.subject}
                  ${a.detail ? html`<div class="muted small break">${a.detail}</div>` : null}
                </div></td>
                <td data-label=${firing ? "Firing since" : "Resolved"} class="muted" title=${fmtTime(firing ? a.fired_at : a.resolved_at)}>
                  ${timeAgo(Date.now() - parseTs(firing ? a.fired_at : a.resolved_at))}</td>
                <td class="no-label">${firing && canResolve(role, a)
                  ? html`<button class="btn small ghost" disabled=${busy !== null} onClick=${() => resolve(a)}>
                      ${busy === a.id ? "Resolving…" : "Resolve"}</button>` : null}</td>
              </tr>`)}</tbody>
          </table></div>`}
    </section>`;
}
