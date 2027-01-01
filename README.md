# turaes

[![CI](https://github.com/maulanasly/turaes/actions/workflows/ci.yml/badge.svg)](https://github.com/maulanasly/turaes/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)

A self-hosted deployment platform that runs your apps as native processes, with
no Docker. Point it at a binary, a script or a folder of static files, and it
handles deploys, HTTPS, health checks, logs, metrics and backups from one
dashboard.

![An app in the turaes dashboard, with its status, actions, and CPU and memory charts](https://raw.githubusercontent.com/maulanasly/turaes/main/docs/images/app-overview.png)

turaes is one Rust binary with the dashboard built in, and SQLite is its only
database. The control plane is small enough for a Raspberry Pi.

## Features

- **Any language.** Compiled binaries, interpreted apps, background workers and
  static sites. Each app runs as its own hardened systemd service.
- **Safe deploys.** On the control plane's own server, a new version takes over
  only after it passes its health check. Roll back to an earlier build at any time.
- **Builds from CI.** Your CI uploads builds to a store, and turaes deploys new
  ones by itself. Nothing is compiled on your servers.
- **Several servers.** An agent on each server connects out to the control
  plane, so a worker needs no open port for it.
- **Domains and HTTPS.** An in-process [Pingora](https://github.com/cloudflare/pingora)
  proxy with certbot certificates, or nginx set up for you on workers.
- **Monitoring.** CPU, memory, health and live logs for every app, visitor
  counts from Prometheus metrics, and alerts to a webhook.
- **Backups.** Snapshots of turaes itself and of your apps' SQLite databases,
  with optional copies in Cloudflare R2.
- **Teams.** Sign in with GitHub, organizations with four roles, scoped API
  tokens and an audit log. App secrets are encrypted at rest.

## Status

turaes is before 1.0. It runs real apps, but settings, the API and the
`turaes-*` libraries can still change between minor versions. Read the
[changelog](./CHANGELOG.md) before you update.

## Requirements

- Linux with systemd to run it in production (Debian 12+ or Ubuntu 22.04+)
- macOS or Linux for development
- Rust 1.94 or newer to build it
- For the built-in proxy: `clang`, `cmake`, `perl`, `pkg-config` and the OpenSSL
  headers (`libssl-dev`)

## Install

From [crates.io](https://crates.io/crates/turaes), starting with version 0.2.0:

```bash
cargo install turaes --locked --features proxy
```

Leave out `--features proxy` if another web server handles your domains.

You can also download a Linux x86_64 binary from the
[releases](https://github.com/maulanasly/turaes/releases), or install the latest
development version:

```bash
cargo install --git https://github.com/maulanasly/turaes --locked --features proxy
```

These give you the program only. To set up a server with its service, sign-in,
HTTPS and backups, follow the [deployment guide](./docs/DEPLOY.md).

## Try it locally

This needs no root and no GitHub sign-in. It keeps everything in `.turaes-dev`.

```bash
git clone https://github.com/maulanasly/turaes
cd turaes

export TURAES_DATABASE_URL="sqlite://$PWD/.turaes-dev/turaes.db?mode=rwc"
export TURAES_STATE_DIR="$PWD/.turaes-dev/state"
export TURAES_BIN_DIR="$PWD/.turaes-dev/bin"
export TURAES_ENV_DIR="$PWD/.turaes-dev/env"
export TURAES_ARTIFACT_DIR="$PWD/.turaes-dev/artifacts"
export TURAES_BACKUP_DIR="$PWD/.turaes-dev/backups"
mkdir -p .turaes-dev/site
echo '<h1>Hello from turaes</h1>' > .turaes-dev/site/index.html

cargo run -- app add --name hello --kind static --port 8001 \
  --publish-dir "$PWD/.turaes-dev/site" --runtime proc
cargo run -- app deploy hello
curl http://127.0.0.1:8001/
```

Then start the dashboard and open <http://localhost:8787>:

```bash
make dev
```

`make dev` turns sign-in off. It only works in debug builds and is never safe on
a server. `cargo run -- app remove hello` stops the app again.

## Describe an app in a file

```yaml
# turaes.yaml
name: api
binary: /srv/api/api
port: 8000
domain: api.example.com
health:
  path: /health
resources:
  memory_mb: 512
```

```bash
turaes apply            # create or update the app
turaes app deploy api   # put it live
```

All settings are in the [manifest reference](./docs/MANIFEST.md).

## How it works

```
Internet ──▶ Pingora (80/443) ──▶ 127.0.0.1:<app port>
                  │
      turaes control plane ◀── agent on each worker
      ├── API and dashboard       └── systemd services
      ├── SQLite
      └── systemd services
```

| Crate | Purpose |
|---|---|
| `turaes` | The program: CLI, API, dashboard, agent and edge |
| `turaes-core` | Configuration, database, models and encryption |
| `turaes-runtime` | Runs apps through systemd or an embedded supervisor |
| `turaes-proxy` | Routes hostnames through Pingora |
| `turaes-monitor` | Health checks, metrics and resource readings |

## Documentation

- [Deployment guide](./docs/DEPLOY.md): install, configure and operate turaes
- [Manifest reference](./docs/MANIFEST.md): `turaes.yaml`
- [HTTP API](./docs/API.md)
- [Architecture](./docs/ARCHITECTURE.md)
- [Roadmap](./docs/ROADMAP.md)
- [Changelog](./CHANGELOG.md)

`turaes --help` lists every command, and `turaes doctor` checks an installation.

## Contributing

Bug reports and pull requests are welcome. [CONTRIBUTING.md](./CONTRIBUTING.md)
explains the setup and the checks. Please report security problems privately, as
described in [SECURITY.md](./SECURITY.md).

## Credits

turaes is inspired by [Ployer](https://github.com/nusendra/ployer) and
[Coolify](https://coolify.io). The dashboard uses
[Preact](https://preactjs.com) and [HTM](https://github.com/developit/htm),
whose licenses are in [`static/js/vendor`](./static/js/vendor).

## License

[MIT](./LICENSE)
