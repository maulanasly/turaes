import { html } from "../lib/html.js";
import { useEffect, useState } from "preact/hooks";
import { oapi } from "../lib/api.js";
import { toast } from "../lib/toast.js";
import { confirmAction } from "../lib/confirm.js";
import { markSaved } from "../lib/unsaved.js";
import {
  buildsPayload, buildsSummary, managesStore, repoErrors, storeSource, storeUrl, unfollowConsequences, workflowExample,
} from "../lib/appForm.js";

function FieldError({ errors, name }) {
  return errors[name]
    ? html`<span class="form-error" id=${`field-error-${name}`}>${errors[name]}</span>`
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

// The workflow the store takes builds from.
export function RepoFields(props) {
  return html`
    <${Field} ...${props} name="builds_repo" label="GitHub repository" placeholder="owner/repository"
      hint="Only this repository, branch and workflow can upload builds for the app." />
    <div class="row">
      <${Field} ...${props} name="builds_branch" label="Branch" placeholder="main" />
      <${Field} ...${props} name="builds_workflow" label="Workflow file" placeholder="deploy.yml" />
    </div>`;
}

export function AdminKeyField(props) {
  return html`<${Field} ...${props} name="builds_admin_token" label="Admin key of the store (optional)" type="password"
    hint="With it, you choose here which repository uploads the app. turaes remembers it for other apps." />`;
}

// What has to exist outside turaes before a build can arrive.
export function BuildsHelp({ name, draft, managed }) {
  const workflow = workflowExample(name, draft.builds_url,
    managed ? draft.builds_branch.trim() || "main" : "main", managed ? draft.builds_workflow.trim() || "deploy.yml" : "deploy.yml");
  return html`
    <details class="callout">
      <summary>What the repository needs</summary>
      ${managed ? null : html`
        <p class="muted small">The store must accept this repository. On the store's server, add this to <span class="mono">TURAES_BUILDS_SOURCES</span> in <span class="mono">/etc/turaes/builds.env</span>, with your own repository, and restart <span class="mono">turaes-builds</span>.</p>
        <pre class="mono small">${storeSource(name)}</pre>`}
      <p class="muted small">The repository needs this workflow. No secret is required.</p>
      <pre class="mono small">${workflow}</pre>
    </details>`;
}

// Turns deploying builds from GitHub on or off for an existing app.
export function BuildsSettings({ app, builds, onSaved }) {
  const [busy, setBusy] = useState(false);
  const [errors, setErrors] = useState({});
  const [stores, setStores] = useState([]);
  const [managed, setManaged] = useState([]);
  // The store's entry for this app: undefined until known, null if it has none.
  const [entry, setEntry] = useState(undefined);
  const [entryError, setEntryError] = useState(null);
  const [draft, setDraft] = useState({
    builds_url: builds ? builds.url : "", builds_token: "", builds_admin_token: "",
    builds_repo: "", builds_branch: "main", builds_workflow: "deploy.yml",
  });
  const set = (patch) => setDraft((d) => ({ ...d, ...patch }));
  const path = `/apps/${app.id}/builds`;
  const following = builds ? builds.url : "";

  useEffect(() => {
    let live = true;
    oapi("/build-stores").then((r) => {
      if (!live) return;
      setStores(r.stores || []);
      setManaged(r.managed || []);
      setDraft((d) => ({ ...d, builds_url: d.builds_url || (r.stores || [])[0] || "" }));
    }).catch(() => {});
    return () => { live = false; };
  }, [following]);

  useEffect(() => {
    let live = true;
    setEntry(undefined);
    setEntryError(null);
    if (!following || !managed.includes(following)) return undefined;
    oapi(`${path}/source`).then(({ source }) => {
      if (!live) return;
      setEntry(source);
      if (source) set({ builds_repo: source.repo, builds_branch: source.branch, builds_workflow: source.workflow });
    }).catch((err) => { if (live) setEntryError(err.message); });
    return () => { live = false; };
  }, [following, managed]);

  const url = storeUrl(draft.builds_url);
  const known = managed.includes(url);
  // The entry only says something about the store the app follows now.
  const here = url === following && known;
  const fixed = here && !!entry && entry.fixed;
  const editable = managesStore(draft, managed) && !fixed && !(here && entry === undefined);

  const save = async (e) => {
    e.preventDefault();
    const problems = editable ? repoErrors(draft) : {};
    setErrors(problems);
    if (Object.keys(problems).length > 0) return;
    const other = editable && here && entry && (entry.repo.toLowerCase() !== draft.builds_repo.trim().toLowerCase()
      || entry.workflow !== draft.builds_workflow.trim());
    if (other && !(await confirmAction({
      title: `Take ${app.name} from another workflow?`,
      consequences: [
        "Only the new repository and workflow can upload builds.",
        "The store deletes the builds of the old one. Builds already on turaes stay.",
        "The app keeps running until the new workflow uploads a build.",
      ],
      confirmLabel: "Change",
    }))) return;
    setBusy(true);
    try {
      await oapi(path, { method: "PUT", body: JSON.stringify(buildsPayload(draft, editable)) });
      toast.success(`${app.name} now takes builds from GitHub`);
      set({ builds_token: "", builds_admin_token: "" });
      markSaved(e.target);
      const r = await oapi("/build-stores").catch(() => null);
      if (r) { setStores(r.stores || []); setManaged(r.managed || []); }
      onSaved();
    } catch (err) {
      setErrors({ [err.field || "builds_url"]: err.message });
    } finally { setBusy(false); }
  };
  const stop = async () => {
    if (!(await confirmAction({
      title: `Stop taking builds for ${app.name}?`,
      consequences: unfollowConsequences(app, managed.includes(following) && !(entry && entry.fixed)),
      confirmLabel: "Stop taking builds",
      danger: true,
    }))) return;
    setBusy(true);
    try {
      const r = await oapi(path, { method: "DELETE" });
      if (r && r.note) toast.error(r.note);
      else toast.success("New builds are no longer deployed");
      onSaved();
    } catch (err) { toast.error(err.message); } finally { setBusy(false); }
  };
  const fields = { draft, set, errors };
  return html`
    <form class="form" data-unsaved noValidate onSubmit=${save}>
      <h2>Builds from GitHub</h2>
      <p class="muted small">${builds ? buildsSummary(builds) : "Off. Turn it on to deploy each new build by itself, starting with the newest."}</p>
      <div class="row">
        <${Field} ...${fields} name="builds_url" label="Build store" list="build-stores" placeholder="https://builds.example.com" />
        <datalist id="build-stores">${stores.map((s) => html`<option value=${s} />`)}</datalist>
        <${Field} ...${fields} name="builds_token" label="Read token" type="password"
          placeholder=${stores.includes(url) ? "already saved" : ""} />
      </div>
      ${!known && html`<${AdminKeyField} ...${fields} />`}
      ${editable && html`<${RepoFields} ...${fields} />`}
      ${fixed && html`<p class="muted small">Builds come from <span class="mono">${entry.repo}</span>, branch <span class="mono">${entry.branch}</span>, <span class="mono">${entry.workflow}</span>. This is set on the store's server and can only be changed there.</p>`}
      ${here && entry === undefined && html`<p class="muted small">${entryError ? `Could not ask the store which repository it accepts: ${entryError}` : "Asking the store which repository it accepts…"}</p>`}
      <${BuildsHelp} name=${app.name} draft=${draft} managed=${managesStore(draft, managed)} />
      <div class="controls">
        <button class="btn" type="submit" disabled=${busy}>${busy ? "Saving…" : builds ? "Save" : "Turn on builds"}</button>
        ${builds && html`<button class="btn ghost" type="button" disabled=${busy} onClick=${stop}>Stop taking builds</button>`}
      </div>
    </form>`;
}
