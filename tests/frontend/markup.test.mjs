import { test } from "node:test";
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../static/js/", import.meta.url));

function jsFiles(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    if (entry.isDirectory() && entry.name === "vendor") return [];
    const path = `${dir}/${entry.name}`;
    if (entry.isDirectory()) return jsFiles(path);
    return entry.isFile() && entry.name.endsWith(".js") ? [path] : [];
  });
}

test("frontend templates do not contain literal non-breaking-space entities", () => {
  const entity = "&" + "nbsp;";
  for (const path of jsFiles(root)) {
    assert.ok(!readFileSync(path, "utf8").includes(entity), `${path} contains a literal ${entity}`);
  }
});

test("error-wired inputs carry names so errors can focus them", () => {
  // Every control that renders aria-invalid for a field error must be
  // reachable through form.elements.namedItem(name).
  for (const file of ["views/NewAppView.js", "views/AppDetailView.js"]) {
    const src = readFileSync(new URL(`../../static/js/${file}`, import.meta.url), "utf8");
    for (const match of src.matchAll(/<(input|select|textarea)\b([^>]*?)>/g)) {
      const [tag, attrs] = [match[1], match[2]];
      if (!/aria-invalid/.test(attrs)) continue;
      assert.ok(
        /\bname="/.test(attrs),
        `${file} has an error-wired but nameless <${tag}>: ${match[0].slice(0, 80)}`
      );
    }
  }
});

test("topbar uses a flat primary nav with the account section in an avatar menu", () => {
  const src = readFileSync(new URL("../../static/js/app.js", import.meta.url), "utf8");
  // No grouped clusters: primary nav is Applications + Servers + Alerts.
  assert.ok(src.includes('class="nav-list"'), "primary nav renders a flat nav-list");
  assert.ok(!src.includes("nav-group"), "grouped nav clusters are gone");
  assert.ok(!src.includes("nav-label"), "nav section labels are gone");
  assert.ok(!src.includes("brand-tag"), "header descriptor is out of the topbar");
  // Infrequent destinations live in the account menu, not the primary nav.
  assert.ok(src.includes('class="avatar-menu"'), "account menu exists");
  assert.ok(src.includes('href="#/org"'), "Organization lives in the account menu");
  assert.ok(src.includes('href="#/tokens"') || src.includes("#/tokens"), "Tokens stays reachable");
  assert.ok(src.includes('href="#/about"'), "About lives in the account menu");
  // Single status signal: API reachability wins over fleet counts.
  assert.ok(src.includes("API unreachable"), "API-down has a distinct status");
  assert.ok(!src.includes("${health ? \"Healthy\""), "separate Healthy/Unreachable text is gone");
  // Triage aid: firing alerts badge on the Alerts entry it counts.
  assert.ok(/view="alerts" label="Alerts" badge=/.test(src), "Alerts carries the badge");
  // Disclosures stay accessible.
  assert.ok(src.includes('aria-haspopup="menu"'), "avatar button exposes the menu");
  assert.ok(src.includes('aria-expanded=${userMenuOpen}'), "avatar menu reports expanded state");
});

test("app detail exposes the maintenance toggle and parked hint", () => {
  const src = readFileSync(new URL("../../static/js/views/AppDetailView.js", import.meta.url), "utf8");
  assert.ok(/"maintenance", \{ enabled: on \}/.test(src), "detail view calls the maintenance endpoint");
  assert.ok(src.includes("Maintenance on") && src.includes("Maintenance off"), "toggle labels both states");
  assert.ok(src.includes("Visitors see the maintenance page"), "parked hint explains visitor impact");
});

test("expired sessions never render as empty data", () => {
  for (const file of ["views/AppsView.js", "views/ServersView.js"]) {
    const src = readFileSync(new URL(`../../static/js/${file}`, import.meta.url), "utf8");
    assert.ok(!src.includes("setApps([]); setError(null)"), `${file} must not fake empty data on 401`);
    assert.ok(!src.includes("setServers([]); setError(null)"), `${file} must not fake empty data on 401`);
  }
  const app = readFileSync(new URL("../../static/js/app.js", import.meta.url), "utf8");
  assert.ok(app.includes("onUnauthorized"), "Shell subscribes to session expiry");
});

test("detail loaders drop stale responses and flag stale metrics", () => {
  const src = readFileSync(new URL("../../static/js/views/AppDetailView.js", import.meta.url), "utf8");
  assert.ok(src.includes("routeIdRef"), "loaders guard against route changes");
  assert.ok(src.includes("metricsError"), "metrics failures surface instead of blanking");
  assert.ok(src.includes("· stale"), "stale metrics are labeled");
  const logViewer = readFileSync(new URL("../../static/js/components/LogViewer.js", import.meta.url), "utf8");
  assert.ok(logViewer.includes("setLines([])"), "log viewer clears lines on app change");
});

test("no em dashes in UI copy (R-02)", () => {
  const root = new URL("../../static/js/", import.meta.url);
  const offenders = [];
  const scan = (url, rel) => {
    for (const entry of readdirSync(url, { withFileTypes: true })) {
      const path = `${url.pathname}/${entry.name}`;
      const name = rel ? `${rel}/${entry.name}` : entry.name;
      if (entry.isDirectory()) {
        if (entry.name === "vendor") continue;
        scan(new URL(`./${entry.name}/`, url), name);
        continue;
      }
      if (!entry.isFile() || !entry.name.endsWith(".js")) continue;
      const lines = readFileSync(path, "utf8").split("\n");
      lines.forEach((line, i) => {
        const code = line.replace(/\/\/.*$/, "");
        if (code.includes("—")) offenders.push(`${name}:${i + 1}`);
      });
    }
  };
  scan(root, "");
  assert.deepEqual(offenders, [], `em dash in UI copy: ${offenders.join(", ")}`);
});

test("app overview passes and receives the metrics error prop", () => {
  const src = readFileSync(new URL("../../static/js/views/AppDetailView.js", import.meta.url), "utf8");
  assert.match(
    src,
    /function Overview\(\{[\s\S]*?metricsError \}\)/,
    "Overview must destructure metricsError"
  );
  assert.match(
    src,
    /metricsError=\$\{metricsError\}/,
    "the Overview call site must pass metricsError"
  );
});

test("views render inside an error boundary so nav survives a crash", () => {
  const src = readFileSync(new URL("../../static/js/app.js", import.meta.url), "utf8");
  assert.ok(src.includes('from "./components/ErrorBoundary.js"'), "app imports the boundary");
  assert.ok(src.includes("<${ErrorBoundary}"), "main content is wrapped in the boundary");
  const boundary = readFileSync(
    new URL("../../static/js/components/ErrorBoundary.js", import.meta.url),
    "utf8"
  );
  assert.ok(boundary.includes("getDerivedStateFromError"), "boundary catches render errors");
});

test("settings inputs are uncontrolled so polls cannot undo edits", () => {
  // Preact writes `value`/`checked` back to the DOM on every render.
  const src = readFileSync(new URL("../../static/js/views/AppDetailView.js", import.meta.url), "utf8");
  const form = src.slice(src.indexOf("function EditForm("), src.indexOf("function Settings("));
  assert.doesNotMatch(form, /<input[^>]*? (?:value|checked)=\$\{/);
  assert.match(form, /name="port"[^>]*defaultValue=/);
});

test("a failed refresh never replaces a loaded page", () => {
  const detail = readFileSync(new URL("../../static/js/views/AppDetailView.js", import.meta.url), "utf8");
  assert.ok(detail.includes("if (error && !app)"), "app detail keeps the last data");
  const server = readFileSync(new URL("../../static/js/views/ServerDetailView.js", import.meta.url), "utf8");
  assert.ok(server.includes("if (error && !server)"), "server detail keeps the last data");
});

test("lists poll so status does not go stale", () => {
  for (const file of ["AppsView", "ServersView", "ServerDetailView", "AlertsView"]) {
    const src = readFileSync(new URL(`../../static/js/views/${file}.js`, import.meta.url), "utf8");
    assert.match(src, /setInterval\(/, `${file} polls`);
  }
});

test("app sections are links, not half-implemented ARIA tabs", () => {
  const src = readFileSync(new URL("../../static/js/views/AppDetailView.js", import.meta.url), "utf8");
  assert.doesNotMatch(src, /role="tab(?:list|panel)?"/);
  assert.match(src, /<nav class="tabs" aria-label="Application sections">/);
});

test("every form on an app's page is guarded against losing edits", () => {
  for (const file of ["views/AppDetailView.js", "components/Backups.js", "components/Builds.js", "components/WebAddress.js"]) {
    const src = readFileSync(new URL(`../../static/js/${file}`, import.meta.url), "utf8");
    const forms = src.match(/<form\b[^>]*/g);
    assert.ok(forms.length > 0, file);
    for (const form of forms) assert.match(form, /data-unsaved/, `${file}: ${form}`);
    // Without this a saved form still counts as edited.
    assert.ok(src.includes("markSaved("), `${file} never marks its form as saved`);
  }
});

test("the log viewer has words for every reason the server gives", () => {
  const rust = readFileSync(new URL("../../src/logs.rs", import.meta.url), "utf8");
  const reasons = [...rust.matchAll(/pub const \w+: &str = "([\w-]+)";/g)].map((m) => m[1]);
  assert.ok(reasons.length >= 6);
  const viewer = readFileSync(new URL("../../static/js/components/LogViewer.js", import.meta.url), "utf8");
  for (const reason of reasons) assert.match(viewer, new RegExp(`^  "?${reason}"?: \\(`, "m"), reason);
});
