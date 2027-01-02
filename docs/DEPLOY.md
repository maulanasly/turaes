# Deploying turaes

turaes targets a single Linux VPS (Ubuntu 22.04+/Debian 12+) and runs the apps
it manages as **native processes**. Nothing about the managed apps uses Docker;
turaes itself is a single binary with an embedded UI.

> **Dev note (macOS):** the API, runtime (`proc`) and monitor primitives build and
> run on macOS, but the Pingora data plane is Linux tier-1. Run the proxy inside
> OrbStack/a Linux VM. See [ARCHITECTURE.md](./ARCHITECTURE.md).

## At a glance

The examples use `turaes.example.com` for the dashboard and an app called
`beruang`. After following this guide, a server looks like this:

| | |
|---|---|
| Dashboard | `https://turaes.example.com` (Pingora on :80/:443, certbot TLS) |
| API (localhost) | `http://127.0.0.1:8787` (keep 8787 closed to the internet) |
| Binary | `/usr/local/bin/turaes` |
| Config | `/etc/turaes/turaes.env` (mode 0600) |
| Data | `/var/lib/turaes/turaes.db` |
| Certificate | `/etc/letsencrypt/live/turaes.example.com/` (the proxy reloads it after a renewal) |
| App | `beruang.service`, loopback `:8000` |

```bash
sudo systemctl status turaes beruang
turaes app list
turaes app show beruang        # status + cpu/mem/visitors/health
curl -sI https://turaes.example.com/health
```

**Deploy or update turaes from your fork with GitHub Actions:**

```bash
gh workflow run release.yml -f deploy=true     # CI builds --features proxy + deploys
```

**GitHub OAuth:** store the credentials as repository secrets
(`TURAES_GITHUB_CLIENT_ID`, `TURAES_GITHUB_CLIENT_SECRET`,
`TURAES_ALLOWED_GITHUB_IDS`). The `Configure` workflow
(`.github/workflows/configure.yml`) writes them to `/etc/turaes/turaes.env`:

```bash
gh workflow run configure.yml      # writes env from secrets + restarts turaes
```

(The workflow also accepts the legacy aliases `SECRET` and
`ALLOWED_GITHUB_IDS`; prefer the `TURAES_*` names for new setups, or run
`printf '%s' "$SECRET" | sudo bash deploy/set-github-oauth.sh --client-id … --client-secret-stdin --allowed-ids …`
directly on the box. The secret is read from stdin or `TURAES_GITHUB_CLIENT_SECRET`;
passing it as `--client-secret <value>` is refused because argv is visible in `ps`.)

The OAuth App's **Authorization callback URL must be exactly**
`https://turaes.example.com/auth/callback`. Allowed ids are numeric GitHub
user ids (`gh api user -q .id`). Set `TURAES_APP_ORIGIN` to the dashboard
origin **before** signing in — the callback URL is derived from it, and
session cookies are bound to it (mismatches fail boot in release, or silently
drop cookies).

After editing `/etc/turaes/turaes.env`, run `sudo systemctl restart turaes`.

## 1. Build (in GitHub Actions)

The binary is built by CI — the server does **not** need a Rust toolchain.

```bash
gh workflow run release.yml -f deploy=true   # build with --features proxy + deploy
gh run watch
```

`.github/workflows/release.yml` builds `turaes` on Ubuntu with `clang perl
pkg-config libssl-dev cmake`, uploads the `turaes-linux-x86_64` artifact,
attaches it to a GitHub Release on tags, and (when `deploy: true`) installs it
on the VPS over SSH and restarts the service. Required secrets:
`DEPLOY_HOST`, `DEPLOY_USER`, `DEPLOY_SSH_KEY`. The deploy job only runs for
the `production` environment. Its post-deploy gate checks
`http://127.0.0.1:8787/health` only — confirm the proxy route and app health
separately (see §5).

Local build (optional, Linux; needs the same deps):

```bash
cargo build --release --features proxy      # or: make proxy-build
```

## 2. Install

> **Automated option:** `deploy/ansible/` provisions a fresh VPS end-to-end
> (base hardening + UFW/SSH, binary install, env seed, systemd units/timers,
> certbot TLS, optional first app). See `deploy/ansible/README.md` — manual
> prerequisites are DNS pointing at the host, a GitHub OAuth app, and a tagged
> release with the `turaes-linux-x86_64` asset. Run with `make ansible-provision`.

Prefer `deploy/install.sh` — it installs the binary, generates the JWT secret,
seeds the env file, and enables the service **and** the backup/GC timers:

```bash
sudo bash deploy/install.sh            # from the repo root (builds if needed)
```

Manual equivalent (the script does all of this, plus the timers):

```bash
sudo install -m 0755 target/release/turaes /usr/local/bin/turaes
sudo mkdir -p /etc/turaes /var/lib/turaes
sudo install -m 0644 deploy/turaes.service /etc/systemd/system/turaes.service
sudo install -m 0600 deploy/turaes.env.example /etc/turaes/turaes.env
sudo $EDITOR /etc/turaes/turaes.env      # set secrets (below)
sudo systemctl daemon-reload
sudo systemctl enable --now turaes
```

`install.sh` does not cover OAuth, DNS or TLS — continue below. Never copy
the example env verbatim in production: its placeholder secret fails the
release boot gates (the script generates a real one).

## 3. Configuration

Layering, lowest → highest precedence: embedded defaults → file
(`--config` / `TURAES_CONFIG` when set; no path is probed by default, so pass
one explicitly or rely on env) → `TURAES_*` env vars. In production the env
file (`/etc/turaes/turaes.env`, loaded via the unit's `EnvironmentFile`) is
the configuration.

### Required secrets (`/etc/turaes/turaes.env`)

```bash
TURAES_JWT_SECRET=$(openssl rand -hex 32)
TURAES_GITHUB_CLIENT_ID=...
TURAES_GITHUB_CLIENT_SECRET=...
TURAES_ALLOWED_GITHUB_IDS=12345678     # numeric ids, comma-separated
TURAES_APP_ORIGIN=https://turaes.example.com
TURAES_DATABASE_URL=sqlite:///var/lib/turaes/turaes.db?mode=rwc
```

Register the GitHub OAuth app with callback
`https://<your-host>/auth/callback` (GitHub allows several callback URLs, so
also add `http://localhost:8787/auth/callback` for dev). Find your numeric id
with `gh api user -q .id`.

### Proxy

```bash
TURAES_PROXY_ENABLED=true
TURAES_PROXY_HTTP_PORT=80
TURAES_PROXY_HTTPS_PORT=443
TURAES_CERT_DIR=/etc/letsencrypt/live
```

Pingora owns 80/443. If nginx already holds those ports, retire the app vhosts
there, because turaes replaces them, or put nginx in front.

#### nginx in front of turaes

Live logs use a WebSocket. Without the two `Upgrade` and `Connection` headers
the Logs tab never connects, while everything else works:

```nginx
map $http_upgrade $turaes_connection { default upgrade; "" ""; }

server {
    listen 443 ssl;
    server_name turaes.example.com;
    ssl_certificate     /etc/letsencrypt/live/turaes.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/turaes.example.com/privkey.pem;

    client_max_body_size 256m;
    location / {
        proxy_pass http://127.0.0.1:8787;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $turaes_connection;
        # Logs and large uploads must stream.
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_read_timeout 1800s;
    }
}
```

### Runtime

```bash
TURAES_RUNTIME_DRIVER=systemd      # or proc
TURAES_UNIT_DIR=/etc/systemd/system
TURAES_BIN_DIR=/var/lib/turaes/bin  # app binaries; never a PATH dir
TURAES_STATE_DIR=/var/lib
TURAES_ENV_DIR=/etc
```

Use `proc` to run turaes as a non-root user (no systemd unit generation).

App binaries install to `{TURAES_BIN_DIR}/{app}`. Keep that directory off
`PATH`: the control plane runs as root, so an app named after a system tool
(or `turaes` itself) installed into `/usr/local/bin` would shadow it.
`turaes doctor` fails `bin.off_path` when it is. Each app runs as a system
account named after it, created with `--home-dir {STATE_DIR}/{app}` and the
comment `turaes app {app}`; a deploy refuses to reuse any other existing
account (`service user '<name>' already exists and is not managed by
turaes`). To adopt an account you created by hand, set its comment:
`sudo usermod -c "turaes app <app>" <user>`.

### Fleet channel (gRPC, multi-node)

```bash
TURAES_GRPC_ENABLED=true
TURAES_GRPC_PORT=9443
TURAES_AGENT_JOIN_TOKEN=$(openssl rand -hex 32)   # agents: Register
TURAES_EDGE_TOKEN=$(openssl rand -hex 32)         # edges: EdgeRoutes/EdgeCerts
```

The two secrets are deliberately separate. Every worker holds the join token,
and the edge RPCs return every TLS private key, so the join token is never
accepted for them. An empty `TURAES_EDGE_TOKEN`, or one equal to the join
token, disables the edge RPCs. Set the same `TURAES_EDGE_TOKEN` in the edge's
`/etc/turaes/edge.env`.

An edge learns of deploys, stops and maintenance mode within about a second and
shows the same maintenance page as the built-in proxy. `--interval` is the
longest it goes without asking, which also bounds how soon it has a new or
renewed certificate. Both the edge and the control plane need a version that
supports this. With an older one on either side, the edge asks once per interval
and ignores stops and maintenance mode. Keep `--interval` below
`TURAES_DRAIN_SECS` then, or deploys cause errors.

The join token only admits *new* nodes. A server name that already has an
agent re-registers only with that agent's current token, which the agent keeps
in `/var/lib/turaes/agent.token` (`TURAES_AGENT_TOKEN_FILE`).
`turaes server bootstrap` resets the binding for you; after reinstalling a
node by hand run `turaes server reset-agent <name>` first. An agent whose token
is rejected exits, and systemd restarts it to register again.

An agent records the apps it installed in `agent.apps.json` next to the token.
When an app is deleted or moved to another server, the agent stops it and
removes its unit, binary and env file at the next poll; the app's state
directory stays. An agent that registers as a new server, for example after the
control plane was rebuilt, leaves earlier apps running and no longer manages
them.

After a restart or an update, the agent leaves an app alone if nothing about it
changed and it answers its health check. Otherwise it installs the app again.
New settings that an update adds to an app's service file therefore apply at the
app's next deploy. The file is from before this rule on the first update to a
version with it, so that update still restarts every app once.

Deploy, rollback, stop, start and restart reach a worker the same way: the
control plane stores what it wants and the agent acts at its next poll, so the
dashboard shows the result a little later. A stopped app stays stopped when the
worker reboots, as it does on the control plane's own host. Changed variables and resource limits apply at the next deploy,
which may be of the same build. Update agents together with the control plane:
an older agent ignores stop, start and restart, and sends no logs.

The Logs tab also works for apps on workers. The agent keeps a connection open
to the control plane and sends an app's lines over it only while somebody has
the tab open. The control plane passes them on and stores nothing.

#### Transport security

gRPC binds `0.0.0.0` by default so existing fleets keep working, but it then
carries the join/edge tokens, decrypted app env and every TLS private key in
plaintext. Either bind it to the private (VPC) interface only
(`TURAES_GRPC_HOST=10.0.0.2`, with the security group scoped to the VPC), or
serve it over TLS:

```bash
TURAES_GRPC_TLS_CERT=/etc/turaes/grpc/fullchain.pem
TURAES_GRPC_TLS_KEY=/etc/turaes/grpc/privkey.pem
```

With TLS on, agents and edges dial `https://<control>:9443`
(`TURAES_CONTROL_URL`) and `turaes server bootstrap` writes `https://` into
`agent.env`. A certificate from a public CA works as-is; for a private or
self-signed CA set `TURAES_CONTROL_CA=/etc/turaes/control-ca.pem` on the
agent/edge (bootstrap does not distribute the CA yet, so add it to
`agent.env` after bootstrapping). turaes logs a `SECURITY` warning at startup
and `turaes doctor` reports `check.grpc.tls` with a warning whenever gRPC is
plaintext on a non-loopback address.

## 4. TLS with certbot

turaes does **not** do ACME itself; it loads certs issued by certbot into the
standard layout `{CERT_DIR}/{domain}/{fullchain.pem,privkey.pem}`.

Order matters, because the proxy is **off** by default (`TURAES_PROXY_ENABLED`
ships `false`): point DNS at the host first, then enable the proxy and restart
turaes, *then* issue the cert — the challenge path only exists once the proxy
serves it.

Use the **webroot** plugin — the proxy serves
`/.well-known/acme-challenge/<token>` from `proxy.acme_webroot`
(`TURAES_ACME_WEBROOT`, default `/var/lib/turaes/acme`), so no port needs to be
freed:

```bash
sudo mkdir -p /var/lib/turaes/acme
sudo certbot certonly --webroot -w /var/lib/turaes/acme \
  -d turaes.example.com --agree-tos -m <ops-email> --non-interactive
```

Renewal (`systemctl enable --now certbot.timer`) rewrites the files; the proxy
reloads a certificate automatically when its file mtime changes, and the edge
pulls updated certs from the control plane — **no restart and no downtime**.
(For multiple hosts, add a `[[webroot_map]]` entry per domain or pass `-d` per
cert.)

### Automatic issuance for app domains

`install.sh` enables the `turaes-certs.timer` (weekly), which runs
`deploy/ensure-app-certs.sh`: it reads every hostname from the turaes database
(`applications.domain` + the `domains` table) and issues any missing cert via
the same webroot flow. Existing valid certs are skipped; renewals stay with
`certbot.timer`. Set the contact address once in `/etc/turaes/turaes.env`
(otherwise new domains fail loudly instead of issuing):

```bash
TURAES_CERT_EMAIL=ops@example.com
```

Manual run (also useful with `DRY_RUN=1` to validate against staging first):

```bash
sudo /usr/local/bin/ensure-app-certs.sh
sudo DRY_RUN=1 /usr/local/bin/ensure-app-certs.sh   # staging only, issues nothing
```

## 5. First app: beruang

```bash
# 1) build the app (on the server or upload the artifact)
cd /srv/beruang && cargo build --release
```

Pick one of three ways to register and deploy. **No OAuth needed:** the CLI talks
to the local database directly (fastest for bootstrap):

```bash
turaes app add --name beruang \
  --binary /srv/beruang/target/release/beruang-gateway \
  --port 8000 --domain beruang.turaes.example.com
turaes app deploy beruang
```

Or declaratively from a file (see [MANIFEST.md](./MANIFEST.md) — any language,
plus static sites and workers):

```bash
turaes apply -f turaes.yaml
turaes app deploy beruang
```

**Via the API** (session cookie or API token required). Sign in to the
dashboard once in a browser first — the first user to sign in becomes `owner`
of the seeded `default` organization. Then either export the session cookie
from your browser's devtools as `$SESSION`, or mint a token headlessly:

```bash
# headless auth: mint a deploy-scoped token (paste a session cookie once,
# or do this in the Tokens dashboard page and skip the cookie entirely)
curl -X POST https://turaes.example.com/api/v1/orgs/default/tokens \
  -H 'content-type: application/json' --cookie "$SESSION" \
  -d '{"name":"bootstrap","scopes":"deploy"}'
# → { "plaintext": "turaes_…" } — shown once, store it as $TOKEN
```

```bash
curl -X POST https://turaes.example.com/api/v1/orgs/default/apps \
  -H 'content-type: application/json' -H "Authorization: Bearer $TOKEN" \
  -d '{"name":"beruang",
       "binary_path":"/srv/beruang/target/release/beruang-gateway",
       "port":8000,"domain":"beruang.turaes.example.com",
       "health_path":"/health","metrics_path":"/metrics"}'

curl -X POST https://turaes.example.com/api/v1/orgs/default/apps/<id>/deploy \
  -H "Authorization: Bearer $TOKEN"
```

Notes:

- Loopback ports are host-global: a port (or its blue/green pair) claimed by
  any app yields `409`. Point the domain's DNS at this host *before* adding
  it, or the proxy returns `404` for unknown hosts.
- Optional fields: `server_id` (default `local`), `runtime` (`systemd` default,
  `proc` fallback), `mem_limit_mb` / `cpu_quota_pct` (systemd only), `args`,
  `description`, `auto_restart`.
- **No internet access** (`local_only`, systemd only) is for a helper that only
  other programs on its server need. systemd drops all its traffic except
  loopback, in both directions, so it also cannot be reached from another
  server. Name lookups through a resolver on the server itself still work. It
  takes effect on the next deploy. A manifest does not set it, and applying one
  keeps it. Agents from before this setting ignore it, so update them first.
- **Stricter protection** (`strict`, systemd only) limits what a broken-into app
  can reach: no home folders or devices, no changes to kernel settings, only the
  system calls an ordinary service makes, and new files readable only by the app.
  Programs that compile code while running (Node.js, Java) do not start with it,
  and neither does a command or working directory under `/home`. It follows the
  same rules as the setting above. If an app does not come up with it, turn it
  off and deploy again.
- Deploys are blue/green with a health gate: the new slot must answer its
  health path before traffic cuts over.

Verify:

```bash
systemctl status beruang-a beruang-b   # slots; one is active
turaes app show beruang                # status + cpu/mem/visitors/health
curl -s 127.0.0.1:8000/health         # base port (slot A when active)
curl -sk https://beruang.turaes.example.com/health
turaes doctor                           # disk reserve, cert expiry, timer activation
```

`doctor` checks free space (512 MiB reserve) on the DB, backup and artifact
filesystems, expiry for every live certbot `fullchain.pem` (30-day warning in
the detail; expired or malformed certs fail), and activation of the backup,
cert and GC timers on Linux/systemd. Timer checks report activation only, not
the last service-run result.

The generated unit matches the fleet's hardened shape (`ProtectSystem=strict`,
`NoNewPrivileges`, `Restart=always`, `ReadWritePaths=/var/lib/beruang`).

## 6. Operations

```bash
systemctl status turaes
journalctl -u turaes -f          # dashboard/API logs
journalctl -u beruang -f         # an app's logs (systemd runtime)
turaes doctor                    # resolved config + capability report (exits non-zero on failure)
turaes doctor --json             # same report as JSON (for monitoring/scripts)
turaes migrate                   # apply migrations (also runs on boot)
```

Local app commands talk to the database directly (no OAuth) and take `--org`
to scope by organization (default `default`; names stay globally unique):

```bash
turaes app list [--org acme] [--json]
turaes app show beruang [--json]
turaes app remove beruang        # stops its units, then deletes it
```

### Backup

Snapshots are automatic: `turaes-backup.timer` takes a nightly snapshot, and
every boot takes a `pre-migration-*.db` snapshot *before* migrations run (boot
aborts if the snapshot fails). Only the newest `TURAES_BACKUP_RETAIN` (default
14) snapshots are kept, in `TURAES_BACKUP_DIR` (default
`/var/lib/turaes/backups`):

```bash
turaes backup                    # snapshot now (+ prune)
turaes doctor                    # shows newest snapshot + age
tar czf /var/backups/turaes-state-$(date +%F).tgz /var/lib/turaes  # state root
```

Copy snapshots off the box for real DR (a host loss still takes everything
with it); [R2](#cloudflare-r2-off-server-copies) does this for you. To restore:

```bash
systemctl stop turaes
turaes restore /var/lib/turaes/backups/turaes-<timestamp>.db --force
systemctl start turaes
```

### Cloudflare R2 (off-server copies)

Optional. Keeps a copy of every deployed or released artifact and of the nightly
snapshots in a Cloudflare R2 bucket.

1. Create a **private** bucket, then an R2 API token with *Object Read & Write*
   limited to that bucket.
2. Add to `/etc/turaes/turaes.env` and restart turaes:

   ```bash
   TURAES_R2_ENDPOINT=https://<account id>.r2.cloudflarestorage.com
   TURAES_R2_BUCKET=<bucket>
   TURAES_R2_ACCESS_KEY_ID=...
   TURAES_R2_SECRET_ACCESS_KEY=...
   ```

3. Check it: `turaes doctor` lists, writes and deletes a test object (`check.r2`).

How it behaves:

- **Uploads run in the background**, about once a minute. Pushes and deploys do
  not wait for R2. Existing artifacts are uploaded after the first start.
  Repeated failures raise the `r2.sync` alert.
- **Local copies unused for `TURAES_R2_CACHE_DAYS`** (default 30, `0` = never)
  are deleted once R2 confirms it has them. A later deploy or rollback downloads
  the build again and verifies its hash. If R2 is down at that moment, that one
  deploy fails; running apps are not affected.
- **Agents still download through turaes**, so worker nodes need no R2 keys.
- **`turaes gc`** also deletes unreferenced artifacts from R2.
- **Backups**: the newest `TURAES_R2_BACKUP_RETAIN` (default 14) nightly and
  manual snapshots. Pre-migration snapshots stay local.
- **One prefix per install.** Two installs sharing `TURAES_R2_PREFIX` would
  delete each other's files.

Restore after losing the server (install turaes, set the same env file, then):

```bash
systemctl stop turaes
turaes backup --list-remote
turaes restore r2:latest --force      # or r2:turaes-<timestamp>.db
systemctl start turaes
```

Keep `TURAES_JWT_SECRET` somewhere outside the server **and** outside the
bucket. Snapshots hold app variables encrypted with it, and they cannot be read
without it.

### Build store (deploy on every merge)

For a control plane that CI cannot reach. `turaes builds` runs on any public
host, CI uploads to it, and the control plane asks it for new builds once a
minute.

1. On the public host: put the turaes binary in `/usr/local/bin`, fill in
   `/etc/turaes/builds.env` from `deploy/builds.env.example`, install
   `deploy/turaes-builds.service`, and put `deploy/nginx-builds.conf` in front.
2. In the dashboard, create the app with **Builds from GitHub**, or turn that on
   under Settings, Builds for an existing app. The store's read token is asked for once.
   The same on the command line: `turaes app follow <app> --url https://builds.example.com
   --token-file <file>`. Without options it shows the last result; `--off` stops.
3. In the app's repository, a workflow with `permissions: id-token: write`:

   ```bash
   token=$(curl -fsS -H "Authorization: bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \
     "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=https://builds.example.com" | jq -r .value)
   curl -fsS -T ./myapp -H "Authorization: Bearer $token" \
     -H "x-sha256: $(sha256sum myapp | cut -d' ' -f1)" https://builds.example.com/v1/myapp
   ```

CI stores no secret: GitHub signs who is asking, and only the configured
repository, branch and workflow file are accepted. The store keeps the newest 20
builds per app and cannot deploy anything itself.

Workers fetch these builds straight from the store, so a control plane on a slow
or distant line does not hold up a deploy. At every poll the control plane gives
them a pass for the one build they need. It can start a download for 15 minutes.
If the store cannot be reached for 10 seconds, goes silent for 30, or no longer
has the build, the worker asks the control plane, as it does for every other app.
The control plane keeps its own copy of each build. This needs the new version on
the control plane, the store (restart `turaes-builds`) and the workers; until
then, builds go through the control plane.

The hash in `TURAES_BUILDS_READ_TOKEN_SHA256` also signs these passes. Treat it
as a secret and keep `builds.env` readable by root only.

A worker on the same server as the store fetches over loopback, so builds do not
compete with its sites for the internet line. It recognises the store when the
store's name points to its own `TURAES_AGENT_PUBLIC_ADDRESS`, and looks that up
at every download. Downloads by others are limited to about 1.5 MB per second in
`deploy/nginx-builds.conf`; adjust that to the server's line.

**Moving the store** to another server, keeping its name. Meanwhile apps keep
running and can be deployed from the control plane's copies, but uploads fail and
their workflows have to be run again.

1. New server: install the binary, `/etc/turaes/builds.env` (copied from the old
   one, owned by root, mode 0600) and `deploy/turaes-builds.service`. Do not
   start it yet.
2. Old server: `systemctl disable --now turaes-builds`, so that no upload is lost
   after the copy.
3. Copy `/var/lib/private/turaes-builds` to the same path on the new server, and
   start the service there.
4. Point the DNS record to the new server. When it has taken effect, get the
   certificate and put `deploy/nginx-builds.conf` in front.
5. Check that `curl https://builds.example.com/health` answers, run one deploy
   workflow, and look for `artifact fetched` with `from="build store"` in the
   worker's log.
6. Old server: remove the nginx site, the certificate (`certbot delete`), and,
   once you no longer need them, `builds.env` and the builds.

Workers and the control plane need no change, as long as the name stays the same.

With an admin key, the dashboard sets which repository uploads each app. Put the
key's hash in `TURAES_BUILDS_ADMIN_TOKEN_SHA256` on the store, restart it, and
enter the key once in the form, or run `turaes app follow <app>
--admin-token-file <file>` for an app that already follows the store.

- The list is kept in `sources.json` in the store's data directory. Entries in
  `TURAES_BUILDS_SOURCES` win and can only be changed on the host.
- Removing an app, or stopping its builds, ends its uploads and deletes its
  builds from the store. So does choosing another workflow, because GitHub
  numbers the runs of each workflow separately.
- Whoever has the key can choose what gets deployed to every app in the store.
  turaes keeps it encrypted and only operators can use it.

For an app that follows a store, **Deploy** (and `turaes app deploy`) repeats the
build in use with the current variables and limits. To run another build, choose
it on the Deployments tab.

Each build gets one attempt. If a worker reports that it does not answer its
health check, the previous build is deployed again. Database changes a build
made are not undone. Builds do not start an app that was stopped; the newest one
is deployed after it is started again.

### Backups of an app's database

For an app with a SQLite database on a server with an agent: turn it on under
Settings, Backups. The agent copies the database while the app runs
(`VACUUM INTO`, as the app's own user), checks the copy and compresses it.

- **When:** on a schedule (simple choices, or up to 4 cron lines in a time zone
  of your choice), with **Back up now**, and before each new build. If that last
  copy fails, the build is not deployed and the running one stays.
- **The agent keeps the time.** Copies go on while the control plane is away. If
  the server was off, one copy makes up for all missed runs.
- **On the server:** `app-backups/<app>` next to the agent's token file (usually
  `/var/lib/turaes/app-backups/<app>`), readable by root only.
- **In R2:** the control plane uploads them to `apps/<app>/`. The server has no
  R2 key, and the control plane takes only copies newer than those it has, so a
  broken-into server cannot delete or replace earlier ones.
- **Encryption** of the R2 copies is optional and off. Make a key pair with
  `age-keygen -o backup-key.txt`, enter the public key under Advanced, and keep
  the file away from the servers. Without it the copies cannot be opened. The
  copies on the server are not encrypted.
- Only the database is copied, not other files of the app.
- An overdue backup, or copies that do not reach R2 for 6 hours, raise an alert.
- Deleting the app, or stopping its backups, deletes no copies.

#### Restore an app's database

1. Get a copy. On the app's server they are in the directory above. From R2, on
   the control plane with its settings loaded:

   ```bash
   set -a; . /etc/turaes/turaes.env; set +a
   turaes app backups myapp                                  # list
   turaes app backups myapp --get latest --to /root/copy.gz  # or a name
   ```

   If the name ends in `.age`, decrypt it where the private key is:
   `age -d -i backup-key.txt -o copy.gz copy.gz.age`.
2. Stop the app in the dashboard.
3. On the app's server, keep the current files and put the copy in place:

   ```bash
   cd /var/lib/myapp
   mkdir -m 700 before-restore && mv data.db* before-restore/
   gunzip -c /root/copy.gz > data.db
   chown myapp:myapp data.db && chmod 600 data.db
   ```

   Moving the `-wal` and `-shm` files too is essential: left behind, they would
   damage the restored database.
4. Start the app, check it, then delete `before-restore`.

### Web addresses on workers (nginx + certbot)

For an app on a server with an agent, turaes can set up the site itself: tick
**Set up nginx and HTTPS for this domain** when creating the app, or turn it on
under Settings, Web address. The server needs nginx (with `sites-enabled`) and
certbot; its certbot timer renews the certificates.

Once the app is healthy, the agent checks that the domain reaches the server,
gets the certificate and writes `/etc/nginx/sites-enabled/turaes-app-<name>.conf`.

- It only writes that file. A domain that another site already uses is refused,
  and a configuration nginx does not accept is rolled back.
- A file edited by hand is left alone until someone presses
  **Restore**.
- After a failed certificate the agent waits 15 minutes, then 1 hour, then 6.
- Set `TURAES_AGENT_PUBLIC_ADDRESS` in `/etc/turaes/agent.env` (ansible:
  `turaes_public_address`, by default the address it connects to) so the dashboard can name the DNS record a new
  domain needs.
- The server's page lists every nginx site on it, also those set up by hand
  (names, ports and certificate dates only). A certificate with less than 14
  days left raises an alert, because certbot should have renewed it by then.
- To go back to an agent without this feature, just replace the binary. The
  sites and their renewals keep working.

### Rotate the platform secret

`TURAES_JWT_SECRET` signs sessions *and* derives the at-rest sealing key
(HKDF-SHA256, domain-separated). Rotate it without losing stored env vars:

```bash
# 1. Set the new secret, keep the old one for decryption.
#    In /etc/turaes/turaes.env:
#      TURAES_JWT_SECRET=<new openssl rand -hex 32>
#      TURAES_SECRET_PREVIOUS=<old secret>
systemctl restart turaes
# 2. Re-seal everything with the new primary (migrates legacy blobs too).
turaes secrets reseal
# 3. Verify: deploy an app, confirm env-dependent behavior, check
#    `turaes doctor` no longer reports a staged rotation.
# 4. Remove TURAES_SECRET_PREVIOUS from the env file and restart.
```

All sessions invalidate on rotation (users sign in again) — that is expected.

### Artifact garbage collection

Every deploy stores the binary in the content-addressed store, so it grows
forever without collection. `turaes-gc.timer` runs monthly; anything not
named by a deployment row is unreachable (rollback can never address it) and
is deleted, along with stale crashed uploads. Files younger than an hour are
always spared (a deploy stores the blob before writing its row):

```bash
turaes gc --dry-run   # report reclaimable blobs without deleting
turaes gc             # collect (audited as `artifacts.gc`)
turaes doctor          # shows store file count + size
```

### Perimeter

The control plane binds loopback by default (`server.host`, override with
`TURAES_HOST=0.0.0.0` only behind other access controls) and is exposed through
the proxy's dashboard route. Every response carries `nosniff` / `DENY` /
same-origin-referrer headers (+HSTS on https origins); cookie-authed mutations
require a JSON content type (CSRF); `/auth/*` is capped at 60 req/min and
mutating `/api/*` at 600 req/min globally (`429` + `Retry-After`); handlers
time out at 120s. The systemd unit confines writes to `/var/lib` (state,
artifacts, app binaries) and `/etc` (units, env files, and the passwd/shadow
files `useradd` rewrites) with device/namespace lockdown; `/usr/local/bin` is
read-only to it. Extend `ReadWritePaths` if the `[runtime]` dirs move.

### Upgrade

```bash
sudo install -m 0755 target/release/turaes /usr/local/bin/turaes
sudo systemctl restart turaes      # migrations run on boot
```

Hosts whose env file still sets `TURAES_BIN_DIR=/usr/local/bin` must move it
(`install.sh` and the Ansible role rewrite that exact value): the unit no
longer lets turaes write `/usr/local/bin`, so deploys there fail with EROFS.
Set `TURAES_BIN_DIR=/var/lib/turaes/bin`, restart turaes, then redeploy each
app so its unit points at the new path. The old copies in `/usr/local/bin`
are not removed automatically; delete them once every app is redeployed.

### Rollback an app

```bash
turaes app rollback beruang                    # previous build
curl -X POST https://turaes.example.com/api/v1/orgs/default/apps/<id>/rollback \
  -H "Authorization: Bearer $TOKEN"            # previous build
curl -X POST https://turaes.example.com/api/v1/orgs/default/apps/<id>/rollback \
  -H 'content-type: application/json' -H "Authorization: Bearer $TOKEN" \
  -d '{"artifact_hash":"sha256:<hex>"}'        # a specific build (see Deployments tab)
```

Rollback replays the stored artifact through the same blue/green,
health-gated path as a deploy. It needs at least two distinct builds in
history, otherwise it answers `422`.

## 7. Troubleshooting

| Symptom | Check |
|---|---|
| Dashboard 401 | GitHub id missing from the allowlist, or `APP_ORIGIN`/callback mismatch |
| Refuses to boot: placeholder secret | release builds reject the shipped default — set a real `TURAES_JWT_SECRET` (`openssl rand -hex 32`) |
| Refuses to boot: empty allowlist | release builds require `TURAES_ALLOWED_GITHUB_IDS`, or explicitly opt into open sign-in with `TURAES_ALLOW_OPEN_SIGNIN=true` |
| Cookies not set | https origin required unless `TURAES_ALLOW_INSECURE_COOKIES=true`; `TURAES_APP_ORIGIN` must match the URL in the browser |
| Proxy not listening | built without `--features proxy` (`turaes doctor` shows `proxy.pingora`); proxy off by default — set `TURAES_PROXY_ENABLED=true` and restart before certbot |
| App won't start | `journalctl -u <app>`; verify `ExecStart` path and `PORT` |
| API `409` on create | port (or its blue/green pair) already claimed by another app; pick a free loopback port |
| API `422` on rollback | needs at least two distinct builds in history |
| Visitors all `unknown` | proxy not forwarding a CDN country header |
| `database is locked` | another process holds the DB; SQLite WAL expects a single writer |
| Config change ignored | unparseable `TURAES_*` values are only a startup warning, never fatal — check `journalctl -u turaes` for `ignoring unparseable` |
