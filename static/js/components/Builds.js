import { html } from "../lib/html.js";
import { useEffect, useState } from "preact/hooks";
import { oapi } from "../lib/api.js";
import { toast } from "../lib/toast.js";
import { confirmAction } from "../lib/confirm.js";
import { buildsSummary, storeSource, unfollowConsequences, workflowExample } from "../lib/appForm.js";

function FieldError({ errors, name }) {
  return errors[name]
    ? html`<span class="form-error" id=${`field-error-${name}`}>${errors[name]}</span>`
    : null;
}

// What has to exist outside turaes before a build can arrive.
export function BuildsHelp({ name, url }) {
  return html`
    <details class="callout">
      <summary>What the repository needs</summary>
      <p class="muted small">1. The store must accept this repository. On the store's server, add this to <span class="mono">TURAES_BUILDS_SOURCES</span> in <span class="mono">/etc/turaes/builds.env</span>, with your own repository, and restart <span class="mono">turaes-builds</span>.</p>
      <pre class="mono small">${storeSource(name)}</pre>
      <p class="muted small">2. The repository needs this workflow. No secret is required.</p>
      <pre class="mono small">${workflowExample(name, url)}</pre>
    </details>`;
}

// Turns deploying builds from GitHub on or off for an existing app.
export function BuildsSettings({ app, builds, onSaved }) {
  const [busy, setBusy] = useState(false);
  const [errors, setErrors] = useState({});
  const [stores, setStores] = useState([]);
  const [url, setUrl] = useState(builds ? builds.url : "");
  const path = `/apps/${app.id}/builds`;

  useEffect(() => {
    let live = true;
    oapi("/build-stores").then((r) => {
      if (!live) return;
      setStores(r.stores || []);
      setUrl((u) => u || (r.stores || [])[0] || "");
    }).catch(() => {});
    return () => { live = false; };
  }, []);

  const save = async (e) => {
    e.preventDefault();
    const token = String(new FormData(e.target).get("builds_token") || "").trim();
    setBusy(true);
    setErrors({});
    try {
      await oapi(path, { method: "PUT", body: JSON.stringify(token ? { url, token } : { url }) });
      toast.success(`${app.name} now takes builds from GitHub`);
      e.target.reset();
      onSaved();
    } catch (err) {
      setErrors({ [err.field || "builds_url"]: err.message });
    } finally { setBusy(false); }
  };
  const stop = async () => {
    if (!(await confirmAction({
      title: `Stop taking builds for ${app.name}?`,
      consequences: unfollowConsequences(app),
      confirmLabel: "Stop taking builds",
      danger: true,
    }))) return;
    setBusy(true);
    try {
      await oapi(path, { method: "DELETE" });
      toast.success("New builds are no longer deployed");
      onSaved();
    } catch (err) { toast.error(err.message); } finally { setBusy(false); }
  };
  return html`
    <form class="form" noValidate onSubmit=${save}>
      <h2>Builds from GitHub</h2>
      <p class="muted small">${builds ? buildsSummary(builds) : "Off. Turn it on to deploy each new build by itself, starting with the newest."}</p>
      <div class="row">
        <label>Build store
          <input name="builds_url" list="build-stores" placeholder="https://builds.example.com" value=${url}
            aria-invalid=${errors.builds_url ? "true" : null}
            aria-describedby=${errors.builds_url ? "field-error-builds_url" : null}
            onInput=${(e) => setUrl(e.target.value)} />
          <datalist id="build-stores">${stores.map((s) => html`<option value=${s} />`)}</datalist>
          <${FieldError} errors=${errors} name="builds_url" />
        </label>
        <label>Read token
          <input name="builds_token" type="password" autocomplete="off"
            placeholder=${stores.includes(url.trim().replace(/\/+$/, "")) ? "already saved" : ""}
            aria-invalid=${errors.builds_token ? "true" : null}
            aria-describedby=${errors.builds_token ? "field-error-builds_token" : null} />
          <${FieldError} errors=${errors} name="builds_token" />
        </label>
      </div>
      <${BuildsHelp} name=${app.name} url=${url} />
      <div class="controls">
        <button class="btn" type="submit" disabled=${busy}>${busy ? "Saving…" : builds ? "Save" : "Turn on"}</button>
        ${builds && html`<button class="btn ghost" type="button" disabled=${busy} onClick=${stop}>Stop taking builds</button>`}
      </div>
    </form>`;
}
