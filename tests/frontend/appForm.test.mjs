import { test } from "node:test";
import assert from "node:assert/strict";
import {
  KINDS, STEPS, FIELD_STEPS, emptyDraft, applyTemplate, kindInfo, stepError, stepErrors, buildPayload, reviewGroups,
  buildsSummary, buildsPayload, managesStore, repoErrors, managesWeb, webSummary, parseEnvLines, usesBuilds, unfollowConsequences, workflowExample, createConsequences, deployConsequences, restartConsequences, stopConsequences,
  startConsequences, rollbackConsequences, mapIssuesToFields,
  validateCommandLines, parseCommandArgv, textPatch, argvPatch,
} from "../../static/js/lib/appForm.js";

test("kinds cover the three workload shapes", () => {
  assert.deepEqual(KINDS.map((k) => k.id), ["service", "static", "worker"]);
  assert.equal(kindInfo("bogus").id, "service");
  for (const k of KINDS) {
    assert.ok(k.label);
    assert.ok(k.blurb);
    assert.ok(k.constraints.length >= 2);
  }
  assert.match(kindInfo("service").constraints.join(" "), /turaes\.yaml/);
  assert.match(kindInfo("worker").constraints.join(" "), /Advanced launch/);
  assert.deepEqual(STEPS, ["Workload", "Process", "Placement", "Review"]);
});

test("emptyDraft defaults to a local service", () => {
  const d = emptyDraft();
  assert.equal(d.kind, "service");
  assert.equal(d.server_id, "local");
  assert.equal(d.runtime, "systemd");
  assert.equal(d.auto_restart, true);
  assert.equal(emptyDraft("s9").server_id, "s9");
});

test("stepError enforces name and per-kind required fields", () => {
  const d = emptyDraft();
  assert.equal(stepError(d, 0), null);
  assert.match(stepError(d, 1), /Name/);

  d.name = "Beruang";
  assert.match(stepError(d, 1), /lowercase letters/);
  d.name = "beruang";
  assert.match(stepError(d, 1), /binary path/);

  d.binary_path = "/srv/beruang/app";
  assert.match(stepError(d, 1), /port/);
  d.port = "8000";
  assert.equal(stepError(d, 1), null);

  // Static needs a directory, not a binary.
  const s = { ...emptyDraft(), kind: "static", name: "docs", port: "8080" };
  assert.match(stepError(s, 1), /source directory/);
  s.publish_dir = "/srv/docs/dist";
  assert.equal(stepError(s, 1), null);

  // Workers need no port.
  const w = { ...emptyDraft(), kind: "worker", name: "jobs", binary_path: "/srv/jobs/run" };
  assert.equal(stepError(w, 1), null);
});

test("placement validation points to invalid limits and runtime combinations", () => {
  const d = {
    ...emptyDraft(),
    mem_limit_mb: "8",
    cpu_quota_pct: "6401",
  };
  assert.match(stepErrors(d, 2).mem_limit_mb, /16 to 65536/);
  assert.match(stepErrors(d, 2).cpu_quota_pct, /1 to 6400/);

  d.mem_limit_mb = "256";
  d.cpu_quota_pct = "50";
  d.runtime = "proc";
  assert.match(stepErrors(d, 2).runtime, /require systemd/);

  d.runtime = "systemd";
  assert.deepEqual(stepErrors(d, 2), {});
});

test("buildPayload sends only kind-relevant fields", () => {
  const service = buildPayload({ ...emptyDraft(), name: "app", binary_path: "/bin/app", port: "8000", domain: "a.example", args: " --x ", health_path: "/healthz" });
  assert.deepEqual(service, {
    kind: "service", name: "app", binary_path: "/bin/app", args: "--x",
    port: 8000, health_path: "/healthz", domain: "a.example",
    server_id: "local", runtime: "systemd", auto_restart: true,
  });

  const worker = buildPayload({ ...emptyDraft(), kind: "worker", name: "jobs", binary_path: "/bin/jobs", port: "9999", domain: "x.example" });
  assert.equal(worker.port, undefined);
  assert.equal(worker.domain, undefined);
  assert.equal(worker.binary_path, "/bin/jobs");

  const staticSite = buildPayload({ ...emptyDraft(), kind: "static", name: "docs", publish_dir: "/srv/docs", port: "8080", binary_path: "/ignored" });
  assert.equal(staticSite.publish_dir, "/srv/docs");
  assert.equal(staticSite.binary_path, undefined);

  const limited = buildPayload({ ...emptyDraft(), name: "l", binary_path: "/bin/l", port: "1", mem_limit_mb: "256", cpu_quota_pct: "50" });
  assert.equal(limited.mem_limit_mb, 256);
  assert.equal(limited.cpu_quota_pct, 50);
  assert.equal("local_only" in limited, false);
  assert.equal("strict" in limited, false);

  const closed = { ...emptyDraft(), name: "l", binary_path: "/bin/l", port: "1", local_only: true, strict: true };
  assert.equal(buildPayload(closed).local_only, true);
  assert.equal(buildPayload(closed).strict, true);
  assert.match(JSON.stringify(reviewGroups(closed, "w")), /"Internet access","none"/);
});

test("reviewGroups summarises identity, process and placement", () => {
  const d = { ...emptyDraft(), name: "app", binary_path: "/bin/app", port: "8000", domain: "a.example", auto_restart: false };
  const groups = reviewGroups(d, "worker-1");
  const titles = groups.map((g) => g.title);
  assert.deepEqual(titles, ["Workload", "Identity", "Process", "Placement"]);
  const placement = groups[3].rows;
  assert.deepEqual(placement[0], ["Server", "worker-1"]);
  assert.deepEqual(placement.find(([l]) => l === "Restart when unhealthy"), ["Restart when unhealthy", "no"]);

  // Workers hide port/domain rows.
  const w = { ...emptyDraft(), kind: "worker", name: "jobs", binary_path: "/bin/jobs" };
  const wg = reviewGroups(w, "local");
  assert.ok(!wg[2].rows.some(([l]) => l === "Port"));
  assert.ok(!wg[3].rows.some(([l]) => l === "Domain"));
});

test("explicit argv commands validate like the API", () => {
  assert.deepEqual(validateCommandLines(""), { lines: [], error: "Enter the executable path, one argument per line." });
  assert.match(validateCommandLines("/opt/my prog\n--x").error, /cannot contain spaces/);
  assert.deepEqual(validateCommandLines("/opt/venv/bin/python\nworker.py --queue default"), {
    lines: ["/opt/venv/bin/python", "worker.py --queue default"],
    error: null,
  });

  // Command mode requires argv and forbids flat args; binary mode is untouched.
  const cmd = { ...emptyDraft(), name: "jobs", launchMode: "command", command: "", port: "8000" };
  assert.match(stepErrors(cmd, 1).command, /executable path/);
  cmd.command = "/bin/sleep\n60";
  cmd.args = "--x";
  assert.match(stepErrors(cmd, 1).args, /cannot be combined/);
  cmd.args = "";
  assert.deepEqual(stepErrors(cmd, 1), {});

  const payload = buildPayload({ ...cmd, workdir: "/srv/jobs " });
  assert.deepEqual(payload.command, ["/bin/sleep", "60"]);
  assert.equal(payload.binary_path, undefined);
  assert.equal(payload.args, undefined);
  assert.equal(payload.workdir, "/srv/jobs");
  assert.equal(payload.port, 8000);
});

test("field issues map to steps with the earliest problem first", () => {
  assert.equal(FIELD_STEPS.port, 1);
  assert.equal(FIELD_STEPS.mem_limit_mb, 2);
  const mapped = mapIssuesToFields([
    { field: "domain", code: "conflict", detail: "taken" },
    { field: "port", code: "conflict", detail: "claimed" },
    { field: "mystery", code: "bad_request", detail: "?" },
  ]);
  assert.deepEqual(mapped.fieldErrors, { domain: "taken", port: "claimed", mystery: "?" });
  assert.equal(mapped.firstField, "domain");
  assert.equal(mapped.step, 1);
  assert.deepEqual(mapIssuesToFields([]), { fieldErrors: {}, firstField: null, step: 3 });
  assert.deepEqual(mapIssuesToFields(null), { fieldErrors: {}, firstField: null, step: 3 });
});

test("tri-state patches distinguish unchanged, cleared and set values", () => {
  assert.deepEqual(textPatch("/srv/a", "/srv/a"), { present: false });
  assert.deepEqual(textPatch(null, ""), { present: false });
  assert.deepEqual(textPatch("/srv/a", ""), { present: true, value: null });
  assert.deepEqual(textPatch(null, "/srv/b"), { present: true, value: "/srv/b" });
  assert.deepEqual(argvPatch(null, []), { present: false });
  assert.deepEqual(argvPatch(["a"], ["a"]), { present: false });
  assert.deepEqual(argvPatch(["a"], []), { present: true, value: null });
  assert.deepEqual(argvPatch(null, ["a"]), { present: true, value: ["a"] });
  assert.deepEqual(parseCommandArgv(null), null);
  assert.deepEqual(parseCommandArgv('["/bin/sleep","60"]'), ["/bin/sleep", "60"]);
  assert.equal(parseCommandArgv("nope"), null);
});

test("review reflects the launch mode actually submitted", () => {
  const d = { ...emptyDraft(), name: "jobs", launchMode: "command", command: "/bin/sleep\n60", workdir: "/srv/jobs" };
  const process = reviewGroups(d, "local")[2].rows;
  assert.deepEqual(process[0], ["Launch", "Explicit argv command"]);
  assert.deepEqual(process[1], ["Command", "/bin/sleep 60"]);
  assert.deepEqual(process.find(([l]) => l === "Working directory"), ["Working directory", "/srv/jobs"]);
  assert.ok(!process.some(([l]) => l === "Binary"));
});

test("lifecycle consequences are always explained", () => {
  assert.ok(createConsequences("service").length >= 2);
  assert.match(createConsequences("service").join(" "), /no public domain route/);
  assert.match(createConsequences("worker").join(" "), /no port or route/);
  assert.ok(deployConsequences({ kind: "service", domain: "a.example" }).join(" ").includes("health check"));
  assert.match(deployConsequences({ kind: "static" }).join(" "), /source directory/);
  assert.match(deployConsequences({ kind: "worker" }).join(" "), /no HTTP port or health check/);
  assert.ok(restartConsequences().join(" ").includes("interruption"));
  assert.ok(stopConsequences().join(" ").includes("route remains"));
  assert.ok(startConsequences().join(" ").includes("listening"));
  assert.ok(rollbackConsequences({ kind: "service" }).join(" ").includes("previous build"));
  assert.ok(rollbackConsequences({ kind: "service" }, "deadbeef").join(" ").includes("deadbeef"));
  assert.match(rollbackConsequences({ kind: "worker" }).join(" "), /no HTTP health check/);
});

test("an app that follows builds says so", () => {
  const builds = { url: "https://builds.example.com", last_result: "build 4 (abc1234): running", checked_at: "2026-01-01 00:00:00" };
  assert.equal(buildsSummary(builds),
    "New builds from builds.example.com deploy by themselves. Last result: build 4 (abc1234): running.");
  assert.match(buildsSummary({ ...builds, checked_at: null }), /Not checked yet/);
  assert.match(deployConsequences({ kind: "service" }, builds).join(" "), /still deploy by themselves/);
});

test("applyTemplate overlays known draft fields and validates kind", () => {
  const d = emptyDraft("s1");
  const applied = applyTemplate(d, { kind: "static", port: 8001, description: "Docs", bogus: 1 });
  assert.equal(d.kind, "static");
  assert.equal(d.port, 8001);
  assert.equal(d.description, "Docs");
  assert.equal(d.server_id, "s1");
  assert.ok(!("bogus" in d));
  assert.ok(applied.includes("kind") && applied.includes("port"));
});

test("applyTemplate ignores bad kinds and non-objects", () => {
  const d = emptyDraft();
  assert.deepEqual(applyTemplate(d, { kind: "bogus" }), []);
  assert.equal(d.kind, "service");
  assert.deepEqual(applyTemplate(d, null), []);
  assert.deepEqual(applyTemplate(d, "x"), []);
  const d2 = emptyDraft();
  applyTemplate(d2, { server_id: "elsewhere", port: "8000" });
  assert.equal(d2.server_id, "local");
  assert.equal(d2.port, "8000");
});

test("placement changes are detected, other edits are not", async () => {
  const { placementChanged } = await import("../../static/js/lib/appForm.js");
  const app = { kind: "service", port: 8000, server_id: "local", runtime: "systemd" };
  const same = { port: 8000, server_id: "local", runtime: "systemd", domain: "new.test" };
  assert.equal(placementChanged(app, same), false);
  assert.equal(placementChanged(app, { ...same, port: 8001 }), true);
  assert.equal(placementChanged(app, { ...same, server_id: "w1" }), true);
  assert.equal(placementChanged(app, { ...same, runtime: "proc" }), true);
  // Workers have no port field, so the form submits 0 for it.
  assert.equal(placementChanged({ ...app, kind: "worker", port: 1 }, { ...same, port: 0 }), false);
});

test("an app can take builds from GitHub instead of a binary", () => {
  const d = {
    ...emptyDraft("w1"), name: "shop", launchMode: "builds", port: "8000", args: "serve",
    builds_url: " https://builds.example.com ", env: "A=1\n# note\n\nB=x=y # kept",
  };
  assert.deepEqual(stepErrors(d, 1), {});
  assert.deepEqual(stepErrors(d, 2), {});
  const payload = buildPayload(d);
  assert.deepEqual(payload.builds, { url: "https://builds.example.com" });
  assert.deepEqual(payload.env, { A: "1", B: "x=y # kept" });
  assert.equal(payload.args, "serve");
  assert.equal("binary_path" in payload, false);
  assert.equal(buildPayload({ ...d, builds_token: "t" }).builds.token, "t");
  assert.match(stepErrors({ ...d, builds_url: "http://x" }, 1).builds_url, /https/);

  // The review names variables without their values.
  const review = JSON.stringify(reviewGroups(d, "w1"));
  assert.match(review, /Builds from GitHub/);
  assert.match(review, /A, B/);
  assert.doesNotMatch(review, /x=y/);

  // Only web services can, whatever the draft remembers.
  assert.equal(usesBuilds({ ...d, kind: "worker" }), false);
  assert.match(createConsequences("service", "", { builds: true }).join(" "), /within about a minute/);
  assert.match(workflowExample("shop", d.builds_url), /STORE: https:\/\/builds\.example\.com\n/);
  assert.match(unfollowConsequences({ binary_path: "/srv/shop" }).join(" "), /\/srv\/shop/);
});

test("variable lines report the line, never its content", () => {
  assert.equal(parseEnvLines("OK=1\nhunter2").error, "Line 2 must look like NAME=value.");
  assert.match(parseEnvLines("A=1\nA=2").error, /set twice/);
  assert.deepEqual(parseEnvLines("EMPTY=").vars, { EMPTY: "" });
});

test("static sites and commands are refused on other servers before submitting", () => {
  const site = { ...emptyDraft("w1"), kind: "static", publish_dir: "/srv/x" };
  assert.match(stepErrors(site, 2).server_id, /own server/);
  assert.match(stepErrors({ ...emptyDraft("w1"), launchMode: "command" }, 2).server_id, /own server/);
  assert.deepEqual(stepErrors({ ...site, server_id: "local" }, 2), {});
});

test("without the web proxy no route is promised", () => {
  assert.doesNotMatch(createConsequences("service", "a.example", { proxy: false }).join(" "), /routes this domain/);
  assert.match(createConsequences("service", "a.example").join(" "), /routes this domain/);
});

test("a domain on a server with an agent gets nginx and HTTPS", () => {
  const d = { ...emptyDraft("w1"), name: "shop", binary_path: "/b", port: "8000", domain: "shop.example.com" };
  assert.deepEqual(buildPayload(d).web, {});
  assert.match(JSON.stringify(reviewGroups(d, "w1")), /set up by turaes/);
  for (const off of [{ web: false }, { domain: " " }, { server_id: "local" }, { kind: "worker" }]) {
    assert.equal(managesWeb({ ...d, ...off }), false);
    assert.equal("web" in buildPayload({ ...d, ...off }), false);
  }
  assert.match(createConsequences("service", d.domain, { proxy: false, web: true }).join(" "), /certificate for shop\.example\.com/);
  assert.match(webSummary({ state: "waiting", checked_at: null }).text, /update/);
  assert.equal(webSummary({ state: "live", checked_at: "x", message: "" }).problem, false);
  assert.equal(webSummary({ state: "dns", checked_at: "x", message: "Add" }).text, "Add");
});

test("a store turaes can manage asks for the repository", () => {
  const store = "https://builds.example.com";
  const d = { ...emptyDraft("w1"), name: "shop", launchMode: "builds", port: "8000", builds_url: `${store}/` };
  assert.equal(managesStore(d, []), false);
  assert.equal(managesStore(d, [store]), true);
  assert.equal(managesStore({ ...d, builds_admin_token: "k" }, []), true);
  assert.deepEqual(stepErrors(d, 1), {});
  assert.match(stepErrors(d, 1, [store]).builds_repo, /owner\/repository/);
  const full = { ...d, builds_repo: "https://github.com/me/shop", builds_workflow: "ship.yaml" };
  assert.deepEqual(stepErrors(full, 1, [store]), {});
  assert.deepEqual(Object.keys(repoErrors({ ...full, builds_repo: "shop", builds_branch: "", builds_workflow: "a.sh" })),
    ["builds_repo", "builds_branch", "builds_workflow"]);
  assert.deepEqual(buildPayload(full, [store]).builds.repo, { repo: full.builds_repo, branch: "main", workflow: "ship.yaml" });
  assert.equal("repo" in buildPayload(full).builds, false);
  assert.equal(buildsPayload({ ...full, builds_admin_token: " k " }, true).admin_token, "k");
  // The key never shows up in the review.
  const review = JSON.stringify(reviewGroups({ ...full, builds_admin_token: "hunter2" }, "w1", [store]));
  assert.match(review, /me\/shop, branch main, ship\.yaml/);
  assert.doesNotMatch(review, /hunter2/);
  const yaml = workflowExample("shop", store, "dev", "ship.yaml");
  assert.match(yaml, /workflows\/ship\.yaml/);
  assert.match(yaml, /branches: \[dev\][\s\S]*refs\/heads\/dev'/);
});
