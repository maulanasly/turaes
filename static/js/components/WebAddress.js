import { html } from "../lib/html.js";
import { useState } from "preact/hooks";
import { oapi } from "../lib/api.js";
import { toast } from "../lib/toast.js";
import { confirmAction } from "../lib/confirm.js";
import { markSaved } from "../lib/unsaved.js";
import { webOffConsequences, webSummary } from "../lib/appForm.js";
import { fmtTime } from "../lib/format.js";

// Shared by the banner and the settings: try now, whatever the last result was.
async function retry(app, web, onSaved) {
  if (web.state === "changed" && !(await confirmAction({
    title: "Replace the changed nginx file?",
    consequences: ["Changes made on the server are lost.", "turaes writes its own version and reloads nginx."],
    confirmLabel: "Replace it",
  }))) return;
  try {
    await oapi(`/apps/${app.id}/web/retry`, { method: "POST" });
    toast.success("The server tries again within about 15 seconds");
    onSaved();
  } catch (err) { toast.error(err.message); }
}

const retryLabel = (web) => web.state === "changed" ? "Restore" : "Try again";

// Shown on every tab until the address works.
export function WebBanner({ app, web, canRetry, onSaved }) {
  if (!web || web.state === "live") return null;
  const { label, text, problem } = webSummary(web);
  return html`<div class="next-step" role="status">
    <span><strong>${app.domain}: ${label}.</strong> ${text}</span>
    ${canRetry && problem && html`<span class="controls">
      <button class="btn small ghost" onClick=${() => retry(app, web, onSaved)}>${retryLabel(web)}</button></span>`}
  </div>`;
}

export function WebSettings({ app, web, onSaved }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const path = `/apps/${app.id}/web`;

  const save = async (e) => {
    e.preventDefault();
    const limit = Number(new FormData(e.target).get("max_body_mb"));
    setBusy(true);
    setError(null);
    try {
      await oapi(path, { method: "PUT", body: JSON.stringify({ max_body_mb: limit }) });
      toast.success(web ? "Saved" : `Setting up ${app.domain}`);
      markSaved(e.target);
      onSaved();
    } catch (err) { setError(err.message); } finally { setBusy(false); }
  };
  const stop = async () => {
    if (!(await confirmAction({
      title: `Stop managing ${app.domain}?`,
      consequences: webOffConsequences(app),
      confirmLabel: "Stop managing",
      danger: true,
    }))) return;
    setBusy(true);
    try {
      await oapi(path, { method: "DELETE" });
      toast.success("The server removes the nginx file and certificate");
      onSaved();
    } catch (err) { toast.error(err.message); } finally { setBusy(false); }
  };
  const state = web && webSummary(web);
  return html`
    <form class="form" data-unsaved noValidate onSubmit=${save}>
      <h2>Web address</h2>
      ${web ? html`
        <div class="table-wrap"><table><tbody>
          <tr><th>State</th><td>${state.label}${state.text ? `. ${state.text}` : ""}</td></tr>
          <tr><th>Address</th><td class="mono">${web.state === "live"
            ? html`<a href=${`https://${app.domain}`} target="_blank" rel="noopener">https://${app.domain}</a>` : app.domain}</td></tr>
          <tr><th>Certificate</th><td>${web.cert_expires_at
            ? `Valid until ${fmtTime(web.cert_expires_at)}, renews by itself` : "None yet"}</td></tr>
          <tr><th>Last report</th><td>${web.checked_at ? fmtTime(web.checked_at) : "None yet"}</td></tr>
        </tbody></table></div>
        ${web.config && html`<details class="callout"><summary>nginx file on the server</summary>
          <p class="muted small mono">/etc/nginx/sites-enabled/turaes-app-${app.name}.conf</p>
          <pre class="mono small">${web.config}</pre></details>`}`
        : html`<p class="muted small">${app.domain
          ? "Not set up. turaes can set up nginx and the HTTPS certificate on this app's server, and renew it."
          : "Save a primary domain under General first. Then turaes can set up nginx and the HTTPS certificate for it."}</p>`}
      ${(web || app.domain) && html`
        <label>Largest upload (MB)
          <input name="max_body_mb" type="number" min="1" max="1024" defaultValue=${web ? web.max_body_mb : 10}
            aria-invalid=${error ? "true" : null} aria-describedby=${error ? "web-error" : null} />
          ${error && html`<span class="form-error" id="web-error" role="alert">${error}</span>`}
        </label>
        <div class="controls">
          <button class="btn" type="submit" disabled=${busy}>${busy ? "Saving…" : web ? "Save" : "Set up HTTPS"}</button>
          ${web && html`
            <button class="btn ghost" type="button" disabled=${busy} onClick=${() => retry(app, web, onSaved)}>${retryLabel(web)}</button>
            <button class="btn ghost" type="button" disabled=${busy} onClick=${stop}>Stop managing</button>`}
        </div>`}
    </form>`;
}
