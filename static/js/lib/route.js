// Monitoring time ranges for the Overview charts. Single selector drives
// CPU, memory and visitor series together so KPIs share one window.
// Backend clamps `?hours=` to 1..720 (30d retention); presets stay inside it.
export const RANGES = ["1h", "6h", "24h", "7d", "30d"];
export const DEFAULT_RANGE = "24h";
export const RANGE_HOURS = { "1h": 1, "6h": 6, "24h": 24, "7d": 168, "30d": 720 };

// Pure route parsing (no framework imports, so it is unit-testable in Node).
export const APP_TABS = ["overview", "deployments", "activity", "environment", "logs", "settings"];

// Sections of the Settings tab, in order. The first one needs no path segment.
export const SETTINGS_SECTIONS = ["general", "web", "builds", "backups", "delete"];

export function normalizeRange(v) {
  return RANGES.includes(v) ? v : DEFAULT_RANGE;
}

export function rangeToHours(range) {
  return RANGE_HOURS[normalizeRange(range)] ?? 24;
}

function parseRangeParam(query) {
  try {
    const params = new URLSearchParams(query || "");
    const r = params.get("range");
    if (!r) return undefined;
    const norm = normalizeRange(r);
    // Absence means DEFAULT_RANGE, so an explicit default (and any unknown
    // value that normalizes to it) is treated as no override.
    return norm === DEFAULT_RANGE ? undefined : norm;
  } catch {
    return undefined;
  }
}

function templateParam(query) {
  return new URLSearchParams(query || "").get("template") || "";
}

// The name comes first, so browser tabs and history stay tellable apart.
export function pageTitle(name, section) {
  return [name, section, "turaes"].filter(Boolean).join(" · ");
}

export function parseRoute(hash) {
  const raw = String(hash || "").replace(/^#/, "");
  const qIndex = raw.indexOf("?");
  const path = (qIndex >= 0 ? raw.slice(0, qIndex) : raw).split("?")[0];
  const query = qIndex >= 0 ? raw.slice(qIndex + 1) : "";
  const parts = path.split("/").filter(Boolean);
  if (parts.length === 0 || (parts[0] === "apps" && !parts[1])) {
    // `#/apps?template=` is the pre-wizard-route template link; keep it working.
    const template = templateParam(query);
    return template ? { view: "newapp", template } : { view: "apps" };
  }
  // App ids are UUIDs, so "new" can never shadow a real app.
  if (parts[0] === "apps" && parts[1] === "new") {
    const template = templateParam(query);
    return template ? { view: "newapp", template } : { view: "newapp" };
  }
  if (parts[0] === "alerts") {
    return { view: "alerts" };
  }
  if (parts[0] === "servers") {
    return parts[1] ? { view: "server", id: parts[1] } : { view: "servers" };
  }
  // The Catalog page is gone: its templates are the choices of the wizard.
  if (parts[0] === "catalog") {
    return { view: "newapp" };
  }
  if (parts[0] === "tokens") {
    return { view: "tokens" };
  }
  if (parts[0] === "org") {
    return { view: "org" };
  }
  if (parts[0] === "about") {
    return { view: "about" };
  }
  if (parts[0] === "apps" && parts[1]) {
    // Unknown tabs pass through raw; the detail view names them instead of
    // silently showing the wrong tab. `?range=` is preserved for the overview
    // time filter so chart windows are deep-linkable and back-button safe.
    const tab = parts[2] || "overview";
    if (tab === "settings" && SETTINGS_SECTIONS.indexOf(parts[3]) > 0) {
      return { view: "app", id: parts[1], tab, section: parts[3] };
    }
    const range = parseRangeParam(query);
    return range ? { view: "app", id: parts[1], tab, range } : { view: "app", id: parts[1], tab };
  }
  return { view: "notfound", path: `/${parts.join("/")}` };
}

export function pathFor(route) {
  if (!route || route.view === "apps") return "#/apps";
  if (route.view === "newapp") {
    return `#/apps/new${route.template ? `?template=${encodeURIComponent(route.template)}` : ""}`;
  }
  if (route.view === "alerts") return "#/alerts";
  if (route.view === "servers") return "#/servers";
  if (route.view === "server") return `#/servers/${route.id}`;
  if (route.view === "tokens") return "#/tokens";
  if (route.view === "org") return "#/org";
  if (route.view === "about") return "#/about";
  if (route.view === "app") {
    const base = `#/apps/${route.id}/${route.tab || "overview"}`;
    if (route.tab === "settings" && SETTINGS_SECTIONS.indexOf(route.section) > 0) return `${base}/${route.section}`;
    // Only non-default ranges are serialized to keep URLs clean; absence
    // means DEFAULT_RANGE on parse.
    if (route.range && route.range !== DEFAULT_RANGE && RANGES.includes(route.range)) {
      return `${base}?range=${route.range}`;
    }
    return base;
  }
  return "#/apps";
}
