// Pure status rules shared by the app list, app detail and alerts.

import { parseTs } from "./format.js";

// A queued deploy normally lands within a check-in or two of the worker.
const DEPLOY_STUCK_MS = 10 * 60 * 1000;

// A deploy in progress is routine; one that never lands is not.
export function needsAttention(app, now = Date.now()) {
  if (app.status === "deploying") return now - parseTs(app.updated_at) > DEPLOY_STUCK_MS;
  return ["unhealthy", "failed", "unknown"].includes(app.status);
}

// Ids of the deployments worth rolling back to: builds that ran, except the
// one in use. `deployments` is newest first. When the newest one failed or is
// still pending, the last good build stays on offer as the way back.
export function rollbackTargets(deployments) {
  const ran = (d) => !!d.artifact_hash && (d.status === "running" || d.status === "rolled_back");
  const list = deployments || [];
  const inUse = list[0] && ran(list[0]) ? list[0].artifact_hash : null;
  return new Set(list.filter((d) => ran(d) && d.artifact_hash !== inUse).map((d) => d.id));
}

// True when the app is placed on a server known to be offline, so its last
// reported status can no longer be trusted. `unknown` servers do not count.
export function hostOffline(servers, app) {
  const host = (servers || []).find((s) => s.id === app.server_id);
  return !!host && host.status === "offline";
}

// Which lifecycle buttons make sense. `primary` renders inline next to Deploy,
// `more` goes into the overflow menu. `deployed` is false only when the app is
// known to have no deployments.
export function lifecycleActions(app, deployed = true) {
  const rollback = app.command ? [] : ["rollback"];
  if (!deployed && app.status === "stopped") return { primary: [], more: ["maintenance"] };
  if (app.status === "stopped") return { primary: ["start"], more: [...rollback, "maintenance"] };
  // A failed deploy can leave a process behind, so stop stays reachable.
  if (app.status === "failed") {
    return { primary: ["start"], more: ["restart", "stop", ...rollback, "maintenance"] };
  }
  if (app.status === "running") return { primary: ["restart", "stop"], more: [...rollback, "maintenance"] };
  return { primary: ["restart", "stop"], more: ["start", ...rollback, "maintenance"] };
}

// Timeline dot colour for an audit action. Deploys and restarts are routine;
// only actions that take something away read as a caution.
export function activityTone(action) {
  const a = String(action || "");
  if (/fail|unhealthy|error/i.test(a)) return "bad";
  if (/stop|delete|remove|unset|rollback|maintenance/i.test(a)) return "warn";
  return "ok";
}

export function alertCounts(alerts) {
  const critical = (alerts || []).filter((a) => a.severity === "critical").length;
  return { critical, warning: (alerts || []).length - critical };
}

// "2 critical, 1 warning"
export function alertSummary(alerts) {
  const { critical, warning } = alertCounts(alerts);
  const parts = [];
  if (critical) parts.push(`${critical} critical`);
  if (warning) parts.push(`${warning} warning${warning === 1 ? "" : "s"}`);
  return parts.join(", ");
}

// The banner names one alert: the first critical, else the newest.
export function leadAlert(alerts) {
  const list = alerts || [];
  return list.find((a) => a.severity === "critical") || list[0] || null;
}
