# Changelog

Notable changes to turaes, in the format of
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, a minor version may
contain breaking changes.

## [Unreleased]

### Added

- Stricter protection, a setting for each app that runs it in a tighter systemd
  sandbox. Off by default, and it takes effect on the next deploy. Node.js and
  Java apps cannot start with it. Update worker agents first: older ones ignore
  the setting.

### Changed

- Workers fetch builds straight from the build store instead of through the
  control plane, which remains the fallback. Update the control plane, the store
  and the workers, in any order, and restart `turaes-builds`. The hash of the
  store's read token now has to be kept secret.
- A worker on the same server as the build store fetches builds over loopback
  instead of its internet line. The example nginx site for the store limits other
  downloads to 1.5 MB per second.
- Restarting or updating a worker agent no longer restarts its apps, unless one
  changed or does not answer. The update to this version still does, once.
- Apps are checked side by side, up to 16 at a time, so one that hangs no longer
  delays the others.
- Old history is deleted without reading whole tables. This now includes the
  `events` table: rows older than `retention_days` (30 by default) are deleted
  soon after the update.
- The Logs tab says what to check when a proxy in front of turaes blocks live
  logs, and the deployment guide has the nginx settings for it.

### Fixed

- On small servers the dashboard no longer stalls while turaes fetches a new
  build or copies one to R2. That work now runs at the lowest priority.
- Deploying a large build no longer loads all of it into memory or blocks other
  requests while it is checked.
- Logs of deployed apps that use the `proc` runtime.
- The browser tab icon no longer has a white border.
- Unique visitors show the latest estimate instead of the highest one in the
  selected period.

## [0.2.0] - 2027-01-01

The first version on crates.io.

### Added

- Builds from CI: a build store (`turaes builds`), apps that follow it and
  deploy new builds by themselves, and a versioned artifact registry.
- Workers: stop, start, restart, roll back, live logs, CPU and memory, and
  joining over WireGuard.
- nginx and HTTPS for an app's domains, set up by the agent on a worker.
- Scheduled backups of an app's SQLite database, and copies of artifacts and
  backups in Cloudflare R2.
- A queue for deploys, stops, starts and restarts, so that restarting turaes
  does not lose them.
- Per-app settings for maintenance mode and for blocking internet access.
- A guided form for new apps that checks the input before anything is created.
- Edges follow stopped apps, maintenance mode and extra domains.
- Optional TLS for the channel between control plane and agents.
- `turaes doctor` also checks disk space, certificates and timers.

### Changed

- New dashboard design for phones and desktop. Settings are split into sections,
  and unsaved edits are no longer lost without asking.
- App binaries are installed in `/var/lib/turaes/bin` instead of
  `/usr/local/bin`. `deploy/install.sh` updates the old default.
- Edges need their own secret, `TURAES_EDGE_TOKEN`. The join token is no longer
  accepted for them.

### Security

- Changes are rate limited per user, and sign-in per address.
- Apps on one server are kept further apart: they cannot read each other's
  builds or process arguments, and a deploy stops if another app holds its port.
- Files that hold secrets are readable by their owner only.

### Upgrading

- The database is migrated on the first start and a snapshot is taken before.
  Version 0.1.0 cannot open it afterwards.
- Update agents together with the control plane. An agent deploys its apps again
  when it starts, so each of them restarts once.

## [0.1.0] - 2026-10-04

First release: deploys through systemd, the Pingora proxy with certbot
certificates, monitoring, GitHub sign-in and the dashboard.

[Unreleased]: https://github.com/maulanasly/turaes/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/maulanasly/turaes/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/maulanasly/turaes/releases/tag/v0.1.0
