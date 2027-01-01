import { html } from "../lib/html.js";
import { useEffect, useState } from "preact/hooks";
import { api } from "../lib/api.js";
import { fmtTime } from "../lib/format.js";
import { certStatus } from "../lib/sites.js";

function Row({ site }) {
  const cert = certStatus(site);
  return html`<tr>
    <td data-label="Address"><a class="mono" href=${`${site.https ? "https" : "http"}://${site.domain}`} target="_blank" rel="noopener">${site.domain}</a></td>
    <td data-label="App">${site.app
      ? html`<a class="mono" href=${`#/apps/${site.app.id}/overview`}>${site.app.name}</a>`
      : html`<span class="muted">${site.port ? "not in turaes" : "redirect or files"}</span>`}</td>
    <td data-label="Port" class="mono">${site.port || ""}</td>
    <td data-label="Certificate"><span class=${cert.late ? "badge failed" : ""}
      title=${site.cert_expires_at ? `Ends ${fmtTime(site.cert_expires_at)}` : null}>${cert.text}</span></td>
    <td data-label="Managed by">${site.changed
      ? html`<a href=${`#/apps/${site.app.id}/settings/web`}>Changed outside turaes</a>`
      : site.managed ? "turaes" : html`<span title=${site.file}>By hand</span>`}</td>
  </tr>`;
}

// Every nginx site on a server. Sites set up by hand are only shown.
export function ServerSites({ id, refreshKey }) {
  const [data, setData] = useState(null);
  const [error, setError] = useState(null);
  useEffect(() => {
    let live = true;
    api(`/api/v1/servers/${id}/sites`)
      .then((r) => { if (live) { setData(r); setError(null); } })
      .catch((e) => { if (live && e.status !== 401) setError(e.message); });
    return () => { live = false; };
  }, [id, refreshKey]);

  return html`
    <h2 style="margin-top:16px">Web addresses <span class="muted small">· from nginx on this server</span></h2>
    ${error && html`<p class="muted">Could not load the list: ${error}</p>`}
    ${!data ? (error ? null : html`<p class="muted">Loading…</p>`)
      : !data.checked_at ? html`<p class="muted">Nothing reported yet. The server needs nginx and an up-to-date agent.</p>`
      : html`
        ${data.error && html`<div class="stale-note" role="status"><span>nginx does not accept its configuration, so changes cannot be applied: ${data.error}</span></div>`}
        ${data.sites.length === 0 ? html`<p class="muted">No sites.</p>` : html`
          <div class="table-wrap"><table class="stacked">
            <thead><tr><th>Address</th><th>App</th><th>Port</th><th>Certificate</th><th>Managed by</th></tr></thead>
            <tbody>${data.sites.map((s) => html`<${Row} key=${`${s.file} ${s.domain}`} site=${s} />`)}</tbody>
          </table></div>`}
        <p class="muted small">Checked ${fmtTime(data.checked_at)}. Sites managed by hand can only be changed on the server.</p>`}`;
}
