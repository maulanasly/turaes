import { test } from "node:test";
import assert from "node:assert/strict";
import { activityTone, alertSummary, hostOffline, leadAlert, lifecycleActions, needsAttention, rollbackTargets } from "../../static/js/lib/status.js";
import { canSeeTab, roleAtLeast } from "../../static/js/lib/access.js";
import { serverOptions } from "../../static/js/lib/format.js";

test("lifecycle actions match the app state", () => {
  assert.deepEqual(lifecycleActions({ status: "running" }).primary, ["restart", "stop"]);
  assert.ok(!lifecycleActions({ status: "running" }).more.includes("start"));
  assert.deepEqual(lifecycleActions({ status: "stopped" }).primary, ["start"]);
  assert.ok(!lifecycleActions({ status: "stopped" }).more.includes("stop"));
  // A failed deploy may leave a process running, so stop stays reachable.
  assert.ok(lifecycleActions({ status: "failed" }).more.includes("stop"));
  assert.deepEqual(lifecycleActions({ status: "unhealthy" }).primary, ["restart", "stop"]);
});

test("a never-deployed app offers neither start nor rollback", () => {
  assert.deepEqual(lifecycleActions({ status: "stopped" }, false), { primary: [], more: ["maintenance"] });
});

test("command apps have no rollback", () => {
  for (const status of ["running", "stopped", "failed", "unknown"]) {
    const { primary, more } = lifecycleActions({ status, command: "[]" });
    assert.ok(![...primary, ...more].includes("rollback"), status);
  }
});

test("only a known-offline host marks an app's status as untrusted", () => {
  const servers = [{ id: "a", status: "offline" }, { id: "b", status: "unknown" }];
  assert.equal(hostOffline(servers, { server_id: "a" }), true);
  assert.equal(hostOffline(servers, { server_id: "b" }), false);
  assert.equal(hostOffline([], { server_id: "a" }), false);
});

test("routine deploys are not coloured as cautions", () => {
  assert.equal(activityTone("app.deploy"), "ok");
  assert.equal(activityTone("app.restart"), "ok");
  assert.equal(activityTone("app.stop"), "warn");
  assert.equal(activityTone("env.unset"), "warn");
  assert.equal(activityTone("deploy.failed"), "bad");
});

test("alert banner summarises and leads with the worst alert", () => {
  const alerts = [{ id: 1, severity: "warning" }, { id: 2, severity: "critical" }, { id: 3, severity: "warning" }];
  assert.equal(alertSummary(alerts), "1 critical, 2 warnings");
  assert.equal(alertSummary([alerts[0]]), "1 warning");
  assert.equal(leadAlert(alerts).id, 2);
  assert.equal(leadAlert([]), null);
});

test("roles gate controls but an unresolved role hides nothing", () => {
  assert.equal(roleAtLeast("viewer", "developer"), false);
  assert.equal(roleAtLeast("admin", "developer"), true);
  assert.equal(roleAtLeast(undefined, "owner"), true);
  assert.equal(canSeeTab("viewer", "logs"), false);
  assert.equal(canSeeTab("viewer", "overview"), true);
  assert.equal(canSeeTab("developer", "settings"), true);
});

test("server picker always contains the current placement", () => {
  // Non-operators cannot list the fleet; the select must still submit.
  assert.deepEqual(serverOptions([], "w1"), [{ id: "w1", name: "w1" }]);
  const servers = [{ id: "w1", name: "worker-1" }];
  assert.equal(serverOptions(servers, "w1"), servers);
});

test("a deploy needs attention only once it is stuck", () => {
  const app = { status: "deploying", updated_at: "2027-01-01 10:00:00" };
  const at = (time) => Date.parse(`2027-01-01T${time}Z`);
  assert.equal(needsAttention(app, at("10:05:00")), false);
  assert.equal(needsAttention(app, at("10:11:00")), true);
  for (const status of ["unhealthy", "failed", "unknown"]) assert.equal(needsAttention({ status }), true, status);
  for (const status of ["running", "stopped"]) assert.equal(needsAttention({ status }), false, status);
});

test("roll back is offered only for builds that ran and are not in use", () => {
  const d = (id, status, artifact_hash) => ({ id, status, artifact_hash });
  const ids = (list) => [...rollbackTargets(list)];
  // "c" redeployed the build in use, so it is no target either.
  assert.deepEqual(ids([d("a", "running", "h3"), d("b", "failed", "h2"), d("c", "running", "h3"), d("e", "running", "h1")]), ["e"]);
  // After a failed or pending deploy the last good build is the way back.
  assert.deepEqual(ids([d("a", "failed", "h3"), d("b", "running", "h2"), d("c", "running", "h1")]), ["b", "c"]);
  assert.deepEqual(ids([d("a", "queued", "h3"), d("b", "running", "h2")]), ["b"]);
  assert.deepEqual(ids([d("a", "running", null)]), []);
  assert.deepEqual(ids(null), []);
});
