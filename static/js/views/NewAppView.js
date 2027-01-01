import { html } from "../lib/html.js";
import { useEffect, useState, useRef } from "preact/hooks";
import { replaceRoute } from "../lib/router.js";
import { api, getOrg, oapi } from "../lib/api.js";
import { toast } from "../lib/toast.js";
import { serverName, serverOptions } from "../lib/format.js";
import { roleAtLeast } from "../lib/access.js";
import {
  KINDS, STEPS, managesStore, storeUrl, emptyDraft, applyTemplate, kindInfo, stepErrors, buildPayload, reviewGroups, createConsequences,
  mapIssuesToFields, usesBuilds, managesWeb, canManageWeb,
} from "../lib/appForm.js";
import { AdminKeyField, BuildsHelp, RepoFields } from "../components/Builds.js";
import { Skeleton } from "../components/Skeleton.js";

// Static constraints/consequences explainer reused across steps.
function Callout({ title, notes }) {
  return html`
    <div class="callout" role="note">
      ${title ? html`<strong>${title}</strong>` : null}
      <ul>${notes.map((n) => html`<li>${n}</li>`)}</ul>
    </div>`;
}

function FieldError({ errors, name }) {
  return errors[name]
    ? html`<span class="form-error" id=${`field-error-${name}`}>${errors[name]}</span>`
    : null;
}

function ArgsField({ draft, set, fieldErrors }) {
  return html`
    <label>Arguments (optional)
      <input name="args" placeholder="--listen :8000 --config /etc/beruang.toml" value=${draft.args}
        aria-invalid=${fieldErrors.args ? "true" : null}
        aria-describedby=${fieldErrors.args ? "field-error-args" : null}
        onInput=${(e) => set({ args: e.target.value })} />
      <span class="muted small">Passed as separate words, literally (no shell), so no pipes, globs or quoting.</span>
      <${FieldError} errors=${fieldErrors} name="args" />
    </label>`;
}

// Unfinished drafts, kept in memory so Back and Forward do not lose them. Never
// written to storage: launch arguments can contain secrets.
const drafts = new Map();

function NewAppForm({ servers, onCreated, initial, isOperator, draftKey, stores, managed, proxy }) {
  const saved = drafts.get(draftKey);
  const [draft, setDraft] = useState(() => {
    if (saved) return saved.draft;
    const base = emptyDraft(servers[0] ? servers[0].id : "local");
    if (initial) applyTemplate(base, initial);
    if (stores.length > 0) {
      base.builds_url = stores[0];
      if (!initial || Object.keys(initial).length === 0) base.launchMode = "builds";
    }
    return base;
  });
  const [step, setStep] = useState(() => (saved ? saved.step : 0));
  const [busy, setBusy] = useState(false);
  const [fieldErrors, setFieldErrors] = useState({});
  const [formError, setFormError] = useState(null);
  const [focusField, setFocusField] = useState(null);
  const [preflightWarnings, setPreflightWarnings] = useState([]);
  const [preflightChecking, setPreflightChecking] = useState(false);
  const formRef = useRef(null);

  useEffect(() => { drafts.set(draftKey, { draft, step }); }, [draftKey, draft, step]);

  const set = (patch) => {
    setDraft((d) => ({ ...d, ...patch }));
    setFieldErrors((current) => {
      const next = { ...current };
      Object.keys(patch).forEach((field) => delete next[field]);
      return next;
    });
    setFormError(null);
  };
  const kind = kindInfo(draft.kind);
  const lastStep = STEPS.length - 1;

  useEffect(() => {
    if (!focusField || !formRef.current) return;
    formRef.current.elements.namedItem(focusField)?.focus();
    setFocusField(null);
  }, [focusField, step]);

  const next = () => {
    const errors = stepErrors(draft, step, managed);
    const firstField = Object.keys(errors)[0];
    setFieldErrors(errors);
    if (firstField) {
      setFormError("Correct the highlighted fields before continuing.");
      setFocusField(firstField);
      return;
    }
    setFormError(null);
    setStep((s) => Math.min(s + 1, lastStep));
  };
  const back = () => { setFormError(null); setStep((s) => Math.max(s - 1, 0)); };

  // Render every reported problem inline (a submit error carries at most
  // one `field`, while preflight reports carry the full `errors` array).
  const showIssues = (issues, summary) => {
    const { fieldErrors, firstField, step: target } = mapIssuesToFields(issues);
    if (!firstField) {
      toast.error(summary);
      setFormError(summary);
      return;
    }
    setFieldErrors(fieldErrors);
    setFormError(`Correct the highlighted field${Object.keys(fieldErrors).length > 1 ? "s" : ""} and try again.`);
    setStep(target);
    setFocusField(firstField);
  };

  const showApiError = (err) => {
    if (Array.isArray(err.errors) && err.errors.length > 0) {
      showIssues(err.errors);
      return;
    }
    if (err.field) {
      showIssues([{ field: err.field, detail: err.message }]);
      return;
    }
    toast.error(err.message);
    setFormError(err.message);
  };

  // Run the server preflight for the current draft. Returns true when the
  // draft would pass every blocking check.
  const runPreflight = async () => {
    let report;
    try {
      report = await oapi("/apps/preflight", {
        method: "POST",
        body: JSON.stringify(buildPayload(draft, managed)),
      });
    } catch (e) {
      // The preflight itself failed (auth, network): surface it globally and
      // let the user retry instead of blocking on a stale assumption.
      toast.error(e.message);
      setFormError(e.message);
      return false;
    }
    const issues = report.errors || [];
    if (issues.length > 0) {
      showIssues(issues);
      return false;
    }
    setFieldErrors({});
    setFormError(null);
    setPreflightWarnings(report.warnings || []);
    return true;
  };

  const confirm = async () => {
    setBusy(true);
    try {
      // Recheck immediately before writing: ports, quotas and domains may
      // have been claimed since the Review step ran its own check.
      if (!(await runPreflight())) return;
      const r = await oapi("/apps", { method: "POST", body: JSON.stringify(buildPayload(draft, managed)) });
      toast.success(`Created ${r.application.name}`);
      drafts.delete(draftKey);
      onCreated(r.application);
    } catch (err) {
      showApiError(err);
    } finally {
      setBusy(false);
    }
  };

  // Validate the full draft against the server whenever Review is shown,
  // so blockers surface before Create instead of after a failed submit.
  const preflightSeq = useRef(0);
  useEffect(() => {
    if (step !== lastStep) {
      setPreflightWarnings([]);
      return;
    }
    const seq = ++preflightSeq.current;
    setPreflightChecking(true);
    runPreflight().finally(() => {
      if (preflightSeq.current === seq) setPreflightChecking(false);
    });
    // runPreflight reads the draft captured when Review was entered.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [step]);

  return html`
    <form ref=${formRef} class="wizard" noValidate onSubmit=${(e) => { e.preventDefault(); step < lastStep ? next() : confirm(); }}>
      <ol class="wizard-steps" aria-label="Create app steps">
        ${STEPS.map((label, i) => html`
            <li class=${i === step ? "active" : i < step ? "done" : ""}>
              <button type="button" disabled=${i > step} aria-current=${i === step ? "step" : null}
              onClick=${() => { setFormError(null); setStep(i); }}>
              <span class="wizard-num" aria-hidden="true">${i < step ? "✓" : i + 1}</span>
              <span>${label}</span>
            </button>
          </li>`)}
      </ol>

      ${step === 0 ? html`
        <div class="section-band"><h2>What kind of workload?</h2><span class="muted small">this decides which fields you need</span></div>
        <div class="kind-grid" role="radiogroup" aria-label="Workload type">
          ${KINDS.map((k) => html`
            <button type="button" role="radio" aria-checked=${draft.kind === k.id}
              class=${"kind-card" + (draft.kind === k.id ? " active" : "")}
              onClick=${() => set({
                kind: k.id,
                ...(k.id !== "service" && draft.launchMode === "builds" ? { launchMode: "binary" } : {}),
              })}>
              <strong>${k.label}</strong>
              <span class="muted small">${k.blurb}</span>
            </button>`)}
        </div>
        <${Callout} title=${`How ${kind.label.toLowerCase()}s run`} notes=${kind.constraints} />` : null}

      ${step === 1 ? html`
        <div class="section-band"><h2>Process</h2><span class="muted small">${kind.label}</span></div>
        <div class="row">
          <label>Name <input name="name" maxlength="64" placeholder="beruang" value=${draft.name}
            aria-invalid=${fieldErrors.name ? "true" : null}
            aria-describedby=${fieldErrors.name ? "field-error-name" : null}
            onInput=${(e) => set({ name: e.target.value })} />
            <span class="muted small">Lowercase slug: becomes the service name on the server.</span>
            <${FieldError} errors=${fieldErrors} name="name" />
          </label>
          <label>Description (optional) <input name="description" placeholder="What this app does" value=${draft.description}
            onInput=${(e) => set({ description: e.target.value })} /></label>
        </div>
        ${draft.kind === "static" ? html`
          <label>Source directory on the server
            <input name="publish_dir" placeholder="/srv/beruang/dist" value=${draft.publish_dir}
              aria-invalid=${fieldErrors.publish_dir ? "true" : null}
              aria-describedby=${fieldErrors.publish_dir ? "field-error-publish_dir" : null}
              onInput=${(e) => set({ publish_dir: e.target.value })} />
            <span class="muted small">The files turaes serves. No build runs. Sync them yourself before deploying.</span>
            <${FieldError} errors=${fieldErrors} name="publish_dir" />
          </label>
          <label>Working directory (optional)
            <input name="workdir" placeholder="/srv/beruang" value=${draft.workdir}
              onInput=${(e) => set({ workdir: e.target.value })} />
            <span class="muted small">Where the file server runs. Defaults to the app state directory.</span>
          </label>` : html`
          <div class="section-band"><h2>Launch</h2><span class="muted small">where the program comes from</span></div>
          <div class="seg" role="radiogroup" aria-label="Launch mode">
            ${[
              ...(isOperator && draft.kind === "service" ? [["builds", "Builds from GitHub"]] : []),
              ["binary", "Prebuilt binary"], ["command", "Explicit command"],
            ].map(([m, label]) => html`
              <button type="button" role="radio" aria-checked=${draft.launchMode === m}
                class=${draft.launchMode === m ? "active" : ""}
                onClick=${() => set({ launchMode: m })}>${label}</button>`)}
          </div>
          ${draft.launchMode === "command" ? html`
            <label>Command (one argument per line)
              <textarea name="command" rows="3" class="mono" placeholder=${"/opt/venv/bin/python\nworker.py --queue default"}
                value=${draft.command}
                aria-invalid=${fieldErrors.command ? "true" : null}
                aria-describedby=${fieldErrors.command ? "field-error-command" : null}
                onInput=${(e) => set({ command: e.target.value })}></textarea>
              <span class="muted small">The first line is the executable (no shell), so write each argument on its own line.</span>
              <${FieldError} errors=${fieldErrors} name="command" />
            </label>` : usesBuilds(draft) ? html`
            <label>Build store
              <input name="builds_url" list="build-stores" placeholder="https://builds.example.com" value=${draft.builds_url}
                aria-invalid=${fieldErrors.builds_url ? "true" : null}
                aria-describedby=${fieldErrors.builds_url ? "field-error-builds_url" : null}
                onInput=${(e) => set({ builds_url: e.target.value })} />
              <datalist id="build-stores">${stores.map((s) => html`<option value=${s} />`)}</datalist>
              <span class="muted small">GitHub uploads builds there, and turaes deploys each new one.</span>
              <${FieldError} errors=${fieldErrors} name="builds_url" />
            </label>
            ${!stores.includes(storeUrl(draft.builds_url)) ? html`
              <label>Read token of the store
                <input name="builds_token" type="password" autocomplete="off" value=${draft.builds_token}
                  aria-invalid=${fieldErrors.builds_token ? "true" : null}
                  aria-describedby=${fieldErrors.builds_token ? "field-error-builds_token" : null}
                  onInput=${(e) => set({ builds_token: e.target.value })} />
                <span class="muted small">Needed the first time a store is used. turaes remembers it for other apps.</span>
                <${FieldError} errors=${fieldErrors} name="builds_token" />
              </label>` : null}
            ${!managed.includes(storeUrl(draft.builds_url)) ? html`
              <${AdminKeyField} draft=${draft} set=${set} errors=${fieldErrors} />` : null}
            ${managesStore(draft, managed) ? html`<${RepoFields} draft=${draft} set=${set} errors=${fieldErrors} />` : null}
            <${BuildsHelp} name=${draft.name.trim()} draft=${draft} managed=${managesStore(draft, managed)} />
            <${ArgsField} draft=${draft} set=${set} fieldErrors=${fieldErrors} />` : html`
            <label>Binary path
              <input name="binary_path" placeholder="/srv/beruang/target/release/beruang-gateway" value=${draft.binary_path}
                aria-invalid=${fieldErrors.binary_path ? "true" : null}
                aria-describedby=${fieldErrors.binary_path ? "field-error-binary_path" : null}
                onInput=${(e) => set({ binary_path: e.target.value })} />
              <span class="muted small">On turaes' own server. For another server, turaes copies it there on deploy.</span>
              <${FieldError} errors=${fieldErrors} name="binary_path" />
            </label>
            <${ArgsField} draft=${draft} set=${set} fieldErrors=${fieldErrors} />`}
          <label>Working directory (optional)
            <input name="workdir" placeholder="/srv/beruang" value=${draft.workdir}
              onInput=${(e) => set({ workdir: e.target.value })} />
            <span class="muted small">Where the process runs. Defaults to the app state directory.</span>
          </label>
          <label>Variables (optional)
            <textarea name="env" rows="3" class="mono" spellcheck=${false} placeholder=${"RUST_LOG=info\nAPI_KEY=…"} value=${draft.env}
              aria-invalid=${fieldErrors.env ? "true" : null}
              aria-describedby=${fieldErrors.env ? "field-error-env" : null}
              onInput=${(e) => set({ env: e.target.value })}></textarea>
            <span class="muted small">One NAME=value per line. Stored encrypted and never shown again. PORT is set by turaes.</span>
            <${FieldError} errors=${fieldErrors} name="env" />
          </label>`}
        ${draft.kind !== "worker" ? html`
          <div class="row">
            <label>Port <input name="port" type="number" min="1" max="65535" placeholder="8000" value=${draft.port}
              aria-invalid=${fieldErrors.port ? "true" : null}
              aria-describedby=${fieldErrors.port ? "field-error-port" : null}
              onInput=${(e) => set({ port: e.target.value })} />
              <span class="muted small">Must be free on the chosen server, and no two apps in turaes can share one.</span>
              <${FieldError} errors=${fieldErrors} name="port" />
            </label>
            <label>Health path <input name="health_path" placeholder="/health" value=${draft.health_path}
              onInput=${(e) => set({ health_path: e.target.value })} />
              <span class="muted small">Polled after start; traffic waits for a healthy response.</span>
            </label>
          </div>` : null}
        <${Callout} title="Native-process constraints" notes=${kind.constraints} />` : null}

      ${step === 2 ? html`
        <div class="section-band"><h2>Placement</h2><span class="muted small">where it runs and how it is reached</span></div>
        <div class="row">
          <label>Server
            <select name="server_id" value=${draft.server_id}
              aria-invalid=${fieldErrors.server_id ? "true" : null}
              aria-describedby=${fieldErrors.server_id ? "field-error-server_id" : null}
              onChange=${(e) => set({ server_id: e.target.value })}>
              ${serverOptions(servers, draft.server_id).map((s) => html`<option value=${s.id}>${s.name}</option>`)}
            </select>
            <${FieldError} errors=${fieldErrors} name="server_id" />
          </label>
          ${draft.kind !== "worker" ? html`
            <label>Domain (optional) <input name="domain" placeholder="app.example.com" value=${draft.domain}
              aria-invalid=${fieldErrors.domain ? "true" : null}
              aria-describedby=${fieldErrors.domain ? "field-error-domain" : null}
              onInput=${(e) => set({ domain: e.target.value })} />
              <span class="muted small">${managesWeb(draft)
                ? "Needs a DNS record that points to the chosen server."
                : proxy
                ? "Routes public traffic here. Leave blank to run with no public route."
                : "For your records only: this turaes does not route domains. Set up a web server that points to the app's port."}</span>
              <${FieldError} errors=${fieldErrors} name="domain" />
            </label>` : null}
        </div>
        ${isOperator && canManageWeb(draft) && draft.domain.trim() ? html`
          <label class="inline">
            <input name="web" type="checkbox" checked=${draft.web}
              aria-describedby=${fieldErrors.web ? "field-error-web" : null}
              onChange=${(e) => set({ web: e.target.checked })} /> Set up nginx and HTTPS for this domain
          </label>
          <${FieldError} errors=${fieldErrors} name="web" />` : null}
        <div class="row">
          <label>Managed by
            <select name="runtime" value=${draft.runtime}
              aria-invalid=${fieldErrors.runtime ? "true" : null}
              aria-describedby=${fieldErrors.runtime ? "field-error-runtime" : null}
              onChange=${(e) => set({ runtime: e.target.value })}>
              <option value="systemd">systemd (default)</option>
              ${isOperator && html`<option value="proc">turaes (proc)</option>`}
            </select>
            <${FieldError} errors=${fieldErrors} name="runtime" />
          </label>
          <label class="inline" style="align-self:end">
            <input name="auto_restart" type="checkbox" checked=${draft.auto_restart}
              onChange=${(e) => set({ auto_restart: e.target.checked })} /> Restart when unhealthy
          </label>
        </div>
        <div class="section-band"><h2>Resource limits <span class="muted small">optional</span></h2><span class="muted small">systemd only</span></div>
        <div class="row">
          <label>Memory limit (MiB) <input name="mem_limit_mb" type="number" min="16" max="65536" placeholder="512" value=${draft.mem_limit_mb}
            aria-invalid=${fieldErrors.mem_limit_mb ? "true" : null}
            aria-describedby=${fieldErrors.mem_limit_mb ? "field-error-mem_limit_mb" : null}
            onInput=${(e) => set({ mem_limit_mb: e.target.value })} />
            <${FieldError} errors=${fieldErrors} name="mem_limit_mb" />
          </label>
          <label>CPU limit (% of one core) <input name="cpu_quota_pct" type="number" min="1" max="6400" placeholder="100" value=${draft.cpu_quota_pct}
            aria-invalid=${fieldErrors.cpu_quota_pct ? "true" : null}
            aria-describedby=${fieldErrors.cpu_quota_pct ? "field-error-cpu_quota_pct" : null}
            onInput=${(e) => set({ cpu_quota_pct: e.target.value })} />
            <${FieldError} errors=${fieldErrors} name="cpu_quota_pct" />
          </label>
        </div>
        <span class="muted small">Enforced by systemd. The proc runtime cannot confine, so leave these blank there.</span>
        <label class="inline">
          <input name="local_only" type="checkbox" checked=${draft.local_only}
            aria-invalid=${fieldErrors.local_only ? "true" : null}
            aria-describedby=${fieldErrors.local_only ? "field-error-local_only" : null}
            onChange=${(e) => set({ local_only: e.target.checked })} /> No internet access
        </label>
        <span class="muted small">Programs on the same server, like nginx, still reach it, and it reaches them. Needs systemd.</span>
        <${FieldError} errors=${fieldErrors} name="local_only" />
        <label class="inline">
          <input name="strict" type="checkbox" checked=${draft.strict}
            aria-invalid=${fieldErrors.strict ? "true" : null}
            aria-describedby=${fieldErrors.strict ? "field-error-strict" : null}
            onChange=${(e) => set({ strict: e.target.checked })} /> Stricter protection
        </label>
        <span class="muted small">Takes away what web apps do not need: most of the system, devices and home folders. Leave it off for programs that compile code while running, like Node.js or Java. Needs systemd.</span>
        <${FieldError} errors=${fieldErrors} name="strict" />` : null}

      ${step === 3 ? html`
        <div class="section-band"><h2>Review before you create</h2><span class="muted small">nothing has been created yet</span></div>
        <div class="review">
          ${reviewGroups(draft, serverName(servers, draft.server_id), managed).map((g) => html`
            <div class="review-group">
              <h3>${g.title}</h3>
              <table><tbody>
                ${g.rows.map(([label, value]) => html`<tr><th>${label}</th><td class="mono break">${value}</td></tr>`)}
              </tbody></table>
            </div>`)}
        </div>
        <${Callout} title="What happens when you create" notes=${createConsequences(draft.kind, draft.domain, { builds: usesBuilds(draft), proxy, web: managesWeb(draft) })} />
        ${preflightChecking
          ? html`<p class="muted small" role="status">Checking the draft against the server…</p>`
          : preflightWarnings.length > 0
          ? html`<div class="callout" role="note"><strong>Heads up</strong><ul>
              ${preflightWarnings.map((w) => html`<li>${w.detail}</li>`)}
            </ul></div>`
          : null}` : null}

      ${formError ? html`<p class="form-error" role="alert">${formError}</p>` : null}
      <div class="controls wizard-nav">
        <a class="btn ghost" href="#/apps" onClick=${() => drafts.delete(draftKey)}>Cancel</a>
        ${step > 0 ? html`<button type="button" class="btn ghost" disabled=${busy} onClick=${back}>Back</button>` : null}
        ${step < lastStep
          ? html`<button type="submit" class="btn">Next</button>`
          : html`<button type="submit" class="btn" disabled=${busy || preflightChecking}>${busy ? "Creating…" : preflightChecking ? "Checking…" : "Create app"}</button>`}
      </div>
    </form>`;
}

// The create wizard as its own route, so Back, refresh and links behave.
// `template` (a template slug) prefills the draft.
export function NewAppView({ servers, isOperator, role, template }) {
  const [defaults, setDefaults] = useState(template ? null : {});
  const [error, setError] = useState(null);
  // Both only adjust the form, so a failed request falls back to the defaults.
  const [stores, setStores] = useState(isOperator ? null : []);
  const [managed, setManaged] = useState([]);
  const [proxy, setProxy] = useState(null);

  useEffect(() => {
    let live = true;
    if (isOperator) {
      oapi("/build-stores").then((r) => {
        if (!live) return;
        setManaged(r.managed || []);
        setStores(r.stores || []);
      }).catch(() => live && setStores([]));
    }
    api("/health").then((r) => live && setProxy(r.proxy !== false)).catch(() => live && setProxy(true));
    return () => { live = false; };
  }, [isOperator]);

  useEffect(() => {
    if (!template) return undefined;
    let live = true;
    oapi("/catalog").then((c) => {
      if (!live) return;
      const t = (c.templates || []).find((x) => x.slug === template);
      if (!t) toast.error(`Unknown template “${template}”. Starting blank.`);
      setDefaults(t ? t.defaults || {} : {});
    }).catch((e) => { if (live && e.status !== 401) setError(e.message); });
    return () => { live = false; };
  }, [template]);

  return html`
    <section class="panel">
      <div class="panel-head"><div>
        <a href="#/apps" class="muted">← Applications</a>
        <h1>New application</h1>
      </div></div>
      ${!roleAtLeast(role, "admin")
        ? html`<p class="muted">Creating applications needs the admin role in this organization.</p>`
        : error
        ? html`<p class="muted">Could not load the template: ${error}</p>
          <div><a class="btn ghost" href="#/apps/new">Start blank</a></div>`
        : defaults === null || stores === null || proxy === null
        ? html`<${Skeleton} lines=${4} height=${28} />`
        : html`<${NewAppForm} servers=${servers} initial=${defaults} isOperator=${isOperator} stores=${stores} managed=${managed} proxy=${proxy}
            draftKey=${`${getOrg()}/${template || ""}`}
            onCreated=${(app) => replaceRoute(`#/apps/${app.id}/overview`)} />`}
    </section>`;
}
