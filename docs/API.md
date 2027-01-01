# turaes HTTP API

Base path: `/` on the configured port (default `8787`). All `/api/*` routes
require a session cookie except `/health` and the OAuth handshake. Errors are
JSON `{"detail": "...", "code": "..."}` — switch on the stable `code`
(`config`, `not_found`, `unauthorized`, `forbidden`, `bad_request`,
`conflict`, `db`, `io`, `internal`), never on the human `detail` text. App
validation/conflict responses include `field` when the issue maps to one input
(for example, a reserved port); non-field errors omit it. The preflight
endpoint below additionally returns an `errors` array of
`{field, code, detail}` objects describing every problem at once, plus
`warnings` (`{field?, detail}`) and per-check `pass`/`fail`/`unknown`
outcomes — use it to validate a draft before writing anything.

Status codes: `200` ok · `201` created · `204` no content · `401` unauthenticated ·
`403` not on allowlist · `404` unknown id · `409` resource conflict · `422` bad input ·
`500` internal.

Conventions: every list endpoint accepts `?limit` (client cap, clamped to
1..=200; absent returns everything). Timestamps are UTC text
(`YYYY-MM-DD HH:MM:SS`, from SQLite `datetime('now')`); the dashboard parses
them as UTC.

## Authentication

GitHub OAuth (authorization code) with an allowlist of numeric GitHub user ids.
The session is an HttpOnly, SameSite=Lax JWT cookie.

| Method | Path | Description |
|---|---|---|
| `GET` | `/auth/login` | Redirects to GitHub (or to `/` if already signed in); sets a short-lived CSRF `state` cookie |
| `GET` | `/auth/callback?code=&state=` | Exchanges the code, enforces the allowlist, sets the session cookie, redirects to `/`; failures redirect to `/?login_error=<msg>` |
| `GET` | `/auth/me` | Current user (`401` if not signed in) |
| `POST` | `/auth/logout` | Clears the session cookie (`204`) |

`GET /auth/me` →

```json
{ "id": 12345678, "login": "maulanasly", "name": "Maulana" }
```

> Debug builds honor `AUTH_DISABLED=1` (never in release): every request runs as
> `{ "id": 0, "login": "dev", "name": "Dev mode" }`.

## Health

| Method | Path | Auth | Description |
|---|---|---|---|
| `GET` | `/health` | no | Liveness + capabilities |

```json
{ "status": "ok", "version": "0.2.0", "runtime": "systemd", "proxy": false }
```

## Identity

| Method | Path | Description |
|---|---|---|
| `GET` | `/api/v1/me` | Resolved tenant principal: user, organizations and roles |

`GET /api/v1/me` →

```json
{
  "id": "c3b2a1d0-…",
  "github_id": 5284227,
  "login": "maulanasly",
  "name": "Maulana",
  "orgs": [{ "org_id": "default", "slug": "default", "name": "Default", "role": "owner" }],
  "is_operator": true
}
```

Roles, weakest first: `viewer` (read) › `developer` (deploy, lifecycle, env,
domains) › `admin` (apps, tokens) › `owner` (members, org). The first
user to sign in becomes `owner` of the `default` organization; later users
start as `viewer`.

A **platform operator** is a user whose role in the `default` organization is
`admin` or `owner` (`is_operator` above). Roles in any other organization never
make someone an operator, even in an org they created. Operator-only surfaces
answer `403` to everyone else:

- servers (list, register, delete, validate, bootstrap)
- creating organizations
- setting quotas (`PUT /quota`)
- platform alerts (those with no org): listing and resolving
- the `proc` runtime on app create/update, including when it is the configured
  default driver; it runs unconfined as the control-plane user
- `binary_path` / `publish_dir` outside the app's own state directory (see
  [Applications](#applications))
- on `proc` apps: env var changes, pinned deploys and rollbacks

An API token only carries its own org, so an `admin`-scope token minted in
`default` by a default admin is an operator; no other token is.

## API tokens

Programmatic/CI access without SSH or a browser. Send
`Authorization: Bearer <token>` instead of the session cookie; a bearer token
always wins when both are present. Tokens are bound to one organization with
one hierarchical scope — `read` (viewer floor), `deploy` (developer floor) or
`admin` (admin floor) — and can never reach `owner`. The effective role is
capped by the creator's *current* membership, so demoting the creator
attenuates the token. Only the SHA-256 hash is stored; the plaintext (returned
exactly once) looks like `turaes_…`.

| Method | Path | Role | Description |
|---|---|---|---|
| `GET` | `/api/v1/orgs/{org}/tokens` | admin | List live tokens (hashes never included) |
| `POST` | `/api/v1/orgs/{org}/tokens` | admin | Mint a token (`201` returns `{token, plaintext}`) |
| `DELETE` | `/api/v1/orgs/{org}/tokens/{id}` | admin | Revoke a token (`204`) |

```bash
curl -X POST localhost:8787/api/v1/orgs/default/tokens \
  -H 'content-type: application/json' \
  -d '{"name": "ci-deploy", "scopes": "deploy"}'
# → { "token": { "id": "…", "scopes": "deploy", … }, "plaintext": "turaes_…" }

curl localhost:8787/api/v1/orgs/default/apps \
  -H 'Authorization: Bearer turaes_…'
```

## Organizations

Platform operators create organizations and become their `owner`.
Managing members requires `owner`; the member roster is visible to `viewer`
and up. The last owner can neither be demoted nor removed. Invites accept a
GitHub login (resolved via the public GitHub users API) or a raw numeric
GitHub id.

| Method | Path | Role | Description |
|---|---|---|---|
| `GET` | `/api/v1/orgs` | any | The caller's organizations, with roles |
| `POST` | `/api/v1/orgs` | operator | Create an organization (`201`; caller becomes `owner`) |
| `GET` | `/api/v1/orgs/{org}/members` | viewer | Roster with roles |
| `POST` | `/api/v1/orgs/{org}/members` | owner | Invite (`{login}` or `{github_id}`, optional `{role}`) |
| `PATCH` | `/api/v1/orgs/{org}/members/{user_id}` | owner | Change a member's role |
| `DELETE` | `/api/v1/orgs/{org}/members/{user_id}` | owner | Remove a member |

## Applications

All app routes are nested under `/api/v1/orgs/{org}/…`, where `{org}` is an
organization id or slug. Unknown orgs yield `404`; apps outside the caller's
org yield `404` (never `403`, so tenants cannot probe each other); insufficient
roles yield `403`.

| Method | Path | Role | Description |
|---|---|---|---|
| `GET` | `/api/v1/orgs/{org}/apps` | viewer | List the org's applications |
| `POST` | `/api/v1/orgs/{org}/apps` | admin | Create an application (`201`). `env` (`{"NAME":"value"}`) is stored with it. `builds` (`{url, token?, repo?, admin_token?}`, operators only) replaces `binary_path` and makes it follow a build store. `web` (`{max_body_mb?}`, operators only) lets the server's agent set up nginx and HTTPS for `domain` |
| `GET` | `/api/v1/orgs/{org}/build-stores` | operator | Build stores in use; their `token` can be left out. `managed` lists those with a saved admin key |
| `PUT` | `/api/v1/orgs/{org}/apps/{id}/builds` | operator | Follow a build store: `{url, token?, repo?, admin_token?}`. `repo` (`{repo, branch, workflow}`) tells the store who may upload; it needs the store's admin key, which is kept after the first use |
| `DELETE` | `/api/v1/orgs/{org}/apps/{id}/builds` | operator | Stop following; the app keeps its current build. A managed store then refuses its uploads; `note` says so if that failed |
| `GET` | `/api/v1/orgs/{org}/apps/{id}/backups` | operator | Backup settings, next runs, and the copies and errors the agent reported |
| `PUT` | `/api/v1/orgs/{org}/apps/{id}/backups` | operator | Turn on or change: `{schedules, time_zone, database, keep_hours, keep_days, offsite, offsite_days, offsite_months, recipient, before_deploy, late_minutes}`, all optional; what is left out gets its default |
| `DELETE` | `/api/v1/orgs/{org}/apps/{id}/backups` | operator | Stop backups (`204`); copies stay |
| `POST` | `/api/v1/orgs/{org}/apps/{id}/backups/run` | operator | Back up now |
| `GET` | `/api/v1/orgs/{org}/apps/{id}/backups/offsite` | operator | Copies in R2, newest first |
| `POST` | `/api/v1/orgs/{org}/backups/preview` | operator | `{schedules, time_zone}` to the next 3 runs, or `422` with the reason |
| `GET` | `/api/v1/orgs/{org}/apps/{id}/builds/source` | operator | Repository, branch and workflow the store accepts for the app; `null` when unknown. `fixed` means it is set on the store's server |
| `PUT` | `/api/v1/orgs/{org}/apps/{id}/web` | operator | Let the server's agent set up nginx and a certificate for the app's domains: `{max_body_mb?}` (default 10) |
| `DELETE` | `/api/v1/orgs/{org}/apps/{id}/web` | operator | Stop that; the agent removes its nginx file and certificate |
| `POST` | `/api/v1/orgs/{org}/apps/{id}/web/retry` | operator | Try again now, and replace an nginx file that was edited by hand |
| `POST` | `/api/v1/orgs/{org}/apps/preflight` | admin | Validate a draft without writing (`200` always; `ok:false` when `errors` is non-empty; pass `app_id` to preview an edit) |
| `GET` | `/api/v1/orgs/{org}/apps/{id}` | viewer | Fetch one |
| `PATCH` | `/api/v1/orgs/{org}/apps/{id}` | admin | Edit fields + placement; port/server/runtime changes reset the slot pointer and answer a redeploy note |
| `DELETE` | `/api/v1/orgs/{org}/apps/{id}` | admin | Remove app + stop it (`204`) |
| `POST` | `/api/v1/orgs/{org}/apps/{id}/deploy` | developer | Apply a workload version (binary, static files, or worker) using slots |
| `POST` | `/api/v1/orgs/{org}/apps/{id}/rollback` | developer | Roll back a binary build or previous static slot; command apps do not retain prior argv for rollback; yanked builds refuse unless `{"force":true}` as admin |
| `POST` | `/api/v1/orgs/{org}/apps/{id}/{stop,start,restart}` | developer | Lifecycle (local apps) |
| `POST` | `/api/v1/orgs/{org}/apps/{id}/maintenance` | developer | Toggle maintenance page (`{"enabled":bool}`); units keep running |
| `GET/POST` | `/api/v1/orgs/{org}/apps/{id}/domains` | viewer / developer | List / add domain aliases |
| `DELETE` | `/api/v1/orgs/{org}/apps/{id}/domains/{domain}` | developer | Remove an alias |
| `GET` | `/api/v1/orgs/{org}/apps/{id}/stats?hours=1` | viewer | CPU/memory samples (max 720h) |
| `GET` | `/api/v1/orgs/{org}/apps/{id}/visitors?hours=24` | viewer | Visitor rows per region (max 720h) |
| `GET` | `/api/v1/orgs/{org}/apps/{id}/deployments?limit=20` | viewer | Recent deployments (log truncated to 2000 chars) |
| `GET` | `/api/v1/orgs/{org}/deployments/{id}` | viewer | Full deployment record incl. log |
| `GET` | `/api/v1/orgs/{org}/audit?app=&action=&limit=50` | viewer | Newest-first audit timeline (actor login resolved; `system` actions have none) |
| `GET` | `/api/v1/orgs/{org}/apps/{id}/logs` | developer | **WebSocket** live logs (`journalctl -f` / `tail -f`). For an app on another server its agent sends the lines. Closes with code `4000` and a reason when there are none: `offline`, `not-connected`, `busy`, `lost`, `not-installed`, `ended` |
| `GET` | `/api/v1/orgs/{org}/apps/{id}/env` | developer | List env var **keys** (values are never returned) |
| `PUT` | `/api/v1/orgs/{org}/apps/{id}/env/{key}` | developer | Create (`201`) or replace (`204`) an env var (AES-256-GCM sealed) |
| `DELETE` | `/api/v1/orgs/{org}/apps/{id}/env/{key}` | developer | Remove an env var |
| `GET` | `/api/v1/artifacts/{hash}` | developer | Download a stored artifact by `sha256:<hex>` — only when the hash backs a deployment of an app in one of the caller's orgs (`404` otherwise) |

Loopback ports are a host-global resource: creating or re-porting an app to a
port (or its blue/green pair) already claimed by *any* application yields
`409`. App names stay globally unique because they become systemd unit names.

Deploys first store the binary in the content-addressed artifact store
(`{artifact_dir}/sha256/{hex}`, mode preserved) and install from that copy, so
rollback and (later) remote agents can reuse it. `POST .../rollback` redeploys
the most recent **different** artifact; `422` if there is no previous one.

`server_id` (see [Servers](#servers)) places the app on a node; it defaults to
`local`. Deploy to a non-local server is rejected until N1.

### Create

```bash
curl -X POST localhost:8787/api/v1/orgs/default/apps \
  -H 'content-type: application/json' \
  -d '{
    "name": "beruang",
    "binary_path": "/srv/beruang/target/release/beruang-gateway",
    "port": 8000,
    "domain": "kalkulator.example.com",
    "health_path": "/health",
    "metrics_path": "/metrics",
    "runtime": "systemd",
    "auto_restart": true
  }'
```

| Field | Required | Notes |
|---|---|---|
| `name` | yes | lowercase slug `a-z0-9-`, ≤ 64 chars; becomes the unit + install name |
| `binary_path` | service/binary | absolute path to a prebuilt binary on the server (server uses `command[0]` / `publish_dir` when those are set) |
| `command` | service+command / worker | exec argv array, e.g. `["/opt/venv/bin/python", "worker.py"]` (mutually exclusive with `args`; no shell); `command[0]` must not start with a systemd prefix (`+ ! - @ : \|`) |
| `workdir` | no | `WorkingDirectory` override (defaults to the state dir); must not end with `\` |
| `publish_dir` | static only | source directory synced per deploy |
| `kind` | no | `service` (default), `static`, or `worker`; immutable after create |
| `port` | service/static | loopback port the process binds (workers pass `0` or omit) |
| `description` | no | free text |
| `args` | no | extra `ExecStart` arguments in systemd command-line syntax; no lone `;` token (use `\;`), must not end with `\` |
| `health_path` | no | default `/health` |
| `metrics_path` | no | default `/metrics` (service only) |
| `domain` | no | primary hostname routed by the proxy (service/static) |
| `runtime` | no | `systemd` (default) or `proc` (operators only; omitted means the configured driver) |
| `auto_restart` | no | default `true` |
| `mem_limit_mb` | no | memory ceiling 16–65536 (`systemd` only; takes effect on next deploy/restart) |
| `cpu_quota_pct` | no | CPU ceiling 1–6400 (% of one core; `systemd` only) |
| `local_only` | no | `true`: no network beyond the server itself, in or out (`systemd` only, default `false`) |
| `strict` | no | `true`: stricter systemd sandbox, see DEPLOY.md (`systemd` only, default `false`) |

`PATCH` accepts the same optional fields; `mem_limit_mb`/`cpu_quota_pct` and
`command`/`workdir`/`publish_dir` are tri-state (absent keeps, `null` clears,
a value sets). `kind` is immutable after create. Limits with the `proc`
runtime are rejected (`422`) rather than silently ignored.

Fields written into the generated systemd unit (`args`, every `command`
element, `workdir`, `binary_path`, `publish_dir`, `metrics_path`,
`health_path`) reject control characters (newline, carriage return, tab, NUL)
with `422` on that field, on create, `PATCH` and preflight. A `%` is written
to the unit as `%%` (a literal percent, not a systemd specifier);
`$VAR`/`${VAR}` in arguments is left for systemd to expand. Env var values
(`PUT .../env/{key}`) may span lines (they are double-quoted in the env file)
but reject NUL with `422` on `value`.

Deploy reads `binary_path` (and syncs `publish_dir`) as the control-plane
user, so non-operators may only point them inside the app's own state
directory (`{runtime.state_dir}/{name}`). Paths are normalized, so `..` cannot
escape, and symlinks that resolve outside are refused both on save and again
at deploy. The shared artifact store is never a tenant source (registry
deploys resolve their hash directly and never read `binary_path`). On create,
the state directory must not already exist: the default `state_dir` is
`/var/lib`, so an app named after a host directory (`postgresql`, `turaes`)
would otherwise expose it. Anything else is `403`. Operators may use any host
path. The check applies on create, when `PATCH` sets `publish_dir`, and when
`PATCH` clears `command` (the old `command[0]` becomes the copied binary).
`command[0]` itself is not restricted: command apps exec in place as the
app's own systemd user and are never copied.

An app whose effective runtime is `proc` runs as the control-plane user, so
everything that changes what it executes is operator-only: any `PATCH`, env
var `PUT`/`DELETE` (`LD_PRELOAD`, `PATH`), pinned (`version`/`channel`)
deploys and rollbacks. Plain redeploy, start, stop and restart stay at
`developer`.

Primary domains and aliases share one namespace: claiming a domain already
used as another app's primary or alias yields `409` on the `domain` field,
as does aliasing an app's own primary. Hostnames are normalized to lowercase
before comparison. The dashboard exposes the full launch model — prebuilt
binary, explicit argv `command` (one argument per line, no shell), and
`workdir` — in both the create wizard (Advanced launch) and Settings, with
the same tri-state semantics as `PATCH`.

## Quotas

Per-organization budgets. Quota accounting sums explicit limits only —
unlimited apps count toward `max_apps` but not the memory/CPU budgets.

| Method | Path | Role | Description |
|---|---|---|---|
| `GET` | `/api/v1/orgs/{org}/quota` | viewer | Ceilings plus current usage |
| `PUT` | `/api/v1/orgs/{org}/quota` | operator | Replace ceilings (omitted fields keep); works on any org, member or not |

Exceeding a budget on create/update/domain-claim yields `409`.

## Alerts

The monitor evaluates alert rules every tick (unhealthy apps, recent failed
deploys, stale backups) and notifies a webhook once on fire and once on
resolve. With no webhook configured, alerts are still recorded for the
dashboard banner. Deduplication is by key — one firing row per key, ever.

| Method | Path | Role | Description |
|---|---|---|---|
| `GET` | `/api/v1/orgs/{org}/alerts?status=firing&limit=50` | viewer | Newest-first timeline (platform alerts included for operators only) |
| `POST` | `/api/v1/orgs/{org}/alerts/{id}/resolve` | developer | Manually resolve (platform alerts: operators only, `404` for others) |

Set `TURAES_ALERT_WEBHOOK_URL` to a generic JSON receiver (Discord/Slack
incoming webhooks both accept the `text`/`content` payload).

Response (`201`):

```json
{
  "application": {
    "id": "5cffb37d-…",
    "name": "beruang",
    "binary_path": "/srv/beruang/target/release/beruang-gateway",
    "port": 8000,
    "health_path": "/health",
    "metrics_path": "/metrics",
    "domain": "kalkulator.example.com",
    "runtime": "systemd",
    "auto_restart": true,
    "status": "stopped",
    "desired_state": "stopped",
    "created_at": "2026-10-01 15:54:24",
    "updated_at": "2026-10-01 15:54:24"
  }
}
```

### Deploy

```bash
curl -X POST localhost:8787/api/v1/orgs/default/apps/5cffb37d-…/deploy
```

```json
{
  "deployment_id": "…",
  "state": "running",
  "artifact_hash": "sha256:…",
  "log": "artifact sha256:…\napplied runtime config\nstarted service\nstate: running\n"
}
```

The deploy is idempotent. On failure the app is marked `failed` and the error is
`{"detail": ...}`; the deployment row keeps the log.

The request waits for the deploy, but the deploy does not depend on it: it
finishes if the client disconnects, and is tried once more if turaes restarts
meanwhile. Deploys of one app run one after another. If several are waiting,
only the newest runs; the others end as `superseded` and answer `409`.

Stop, start, restart and delete of an app on the control plane's host work the
same way, in the order asked. One that is replaced before it ran answers `409`.

Deployment statuses: `queued`, `installing`, `running`, `failed`, `rolled_back`,
`superseded`.

### Stats / visitors

`GET /api/v1/orgs/{org}/apps/{id}/stats?hours=1` →

```json
{ "metrics": [ { "id": "…", "application_id": "…", "cpu_pct": 12.4, "mem_bytes": 15728640, "recorded_at": "…" } ] }
```

`GET /api/v1/orgs/{org}/apps/{id}/visitors?hours=24` →

```json
{ "visitors": [ { "id": "…", "application_id": "…", "region": "ID", "visits": 128, "uniques": 41, "recorded_at": "…" } ] }
```

> Stats/visitors are populated by the monitoring loop (M3); in M0 the arrays are
> empty until that loop lands.

## Catalog

Curated starter templates for one-click app creation, plus the serving
platform version. Templates are platform-global (identical for every org);
the route is org-scoped only so membership is enforced like every other
read. Per-app release roll-ups join this response in P1.

| Method | Path | Role | Description |
|---|---|---|---|
| `GET` | `/api/v1/orgs/{org}/catalog` | viewer | `{templates: [...], platform: {version}}` |

Each template carries `slug`, `name`, `description`, `kind` and a `defaults`
object whose keys map onto wizard draft fields (`#/apps?template=<slug>`
opens the create form prefilled). Unknown keys are ignored.

## Registry

Versioned binary distribution for CI pushes. A push carries **bytes +
provenance only** — the app record stays the sole authority for runtime
config (port, health, domain, env): runtime-flavored push fields are ignored
and reported back as `ignored_hints`, never applied. Deploys resolve
`version`/`channel` to an immutable content hash and join the existing
deploy path there. Two package shapes: a single ELF binary (raw bytes), or
a gzip tarball with a top-level `manifest.json` (allowlisted keys `name`,
`version`, `arch`, `commit`, `files`; query fields win, conflicts are `422`).

| Method | Path | Role | Description |
|---|---|---|---|
| `POST` | `/api/v1/orgs/{org}/registry/links` | admin | Link a CI repo (`{application_id, repo: owner/name}`) |
| `DELETE` | `/api/v1/orgs/{org}/registry/links?application_id=&repo=` | admin | Unlink a CI repo |
| `GET` | `/api/v1/orgs/{org}/registry/{app}/links` | viewer | Linked CI repos |
| `POST` | `/api/v1/orgs/{org}/registry/artifacts?app=&repo=&version=&commit_sha=&sha256=&arch=&build_url=&notes=` | admin | Push bytes (raw body, 256 MiB cap); `version` creates a release (promote separately to move channels); `sha256` pins the expected digest |
| `POST` | `/api/v1/orgs/{org}/registry/releases` | admin | Pin a stored hash (`{application_id, version, artifact_hash, …}`) — hash must already belong to the org |
| `POST` | `/api/v1/orgs/{org}/registry/releases/{id}/promote` | admin | Move a channel pointer (`{channel}`) |
| `POST` | `/api/v1/orgs/{org}/registry/releases/{id}/yank` | admin | Hide a release from every channel (bytes kept) |
| `GET` | `/api/v1/orgs/{org}/registry/{app}/releases` | viewer | `{releases: [...], channels: [...]}` |
| `GET` | `/api/v1/orgs/{org}/registry/{app}/resolve?version=&channel=` | viewer | Preview the pinned hash without deploying |
| `DELETE` | `/api/v1/orgs/{org}/registry/artifacts/{hash}` | admin | Delete an unreferenced blob + metadata (`409` while any deployment or release pins it) |
| `POST` | `/api/v1/orgs/{org}/apps/{id}/deploy` | developer | Now accepts `{version}` or `{channel}` (exactly one); no body is the classic redeploy |

Pushes require the repo to be linked (`403` otherwise); versions are strict
semver and immutable per app (`409` on reuse); yanked releases resolve to
`404`. Uploads are audited as `artifact.push` / `release.push`, channel
moves as `release.promote` / `release.yank`. Example CI push:

```bash
curl -X POST 'https://turaes.example.com/api/v1/orgs/default/registry/artifacts?app=kalkulator&repo=maulanasly/kalkulator&version=1.0.0' \
  -H "Authorization: Bearer $TURAES_TOKEN" \
  --data-binary @target/release/kalkulator
```

## Servers

Nodes are platform-global infrastructure, so these routes stay outside the org
nest and require a platform operator (`admin` or above in the `default`
organization; see [Identity](#identity)).

| Method | Path | Description |
|---|---|---|
| `GET` | `/api/v1/servers` | List nodes (local first); each carries a `capacity` sample or `null` |
| `POST` | `/api/v1/servers` | Register a node (`name`, `address`, optional `ssh_*`) |
| `GET` | `/api/v1/servers/{id}` | Fetch one |
| `GET` | `/api/v1/servers/{id}/stats?hours=` | Host CPU/memory history (minutes; default 24h, max 720h) |
| `GET` | `/api/v1/servers/{id}/sites` | operator | nginx sites on the server as its agent reported them: domain, file, port, certificate date, app, and whether turaes manages it |
| `DELETE` | `/api/v1/servers/{id}` | Remove a node (not `local`; refuses if apps are placed) |
| `POST` | `/api/v1/servers/{id}/validate` | Reachability (TCP to SSH for remote) |
| `POST` | `/api/v1/servers/{id}/bootstrap` | SSH: install + start the turaes agent on the node |

SSH keys are sealed at rest and never returned. Capacity is the control plane
sampling its own host (`cpu_pct` normalised 0–100, `mem_bytes`/`mem_total_bytes`);
workers push the same sample through their agent. It is `null` until a node has
reported once.
See [PLAN-MULTINODE.md](./PLAN-MULTINODE.md).

## Conventions

- Timestamps are RFC3339-ish UTC text (`datetime('now')`).
- Booleans in JSON are real booleans; in SQLite they are `0/1`.
- The API never returns decrypted environment variables.
