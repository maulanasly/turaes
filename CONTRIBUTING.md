# Contributing to turaes

Thank you for helping. For anything larger than a small fix, please open an
issue first, so that we agree on the direction before you spend time on it.

## Setup

You need Rust 1.94 or newer, Node.js (only to run the frontend tests), `make`,
`sqlite3` and `openssl`. There is no frontend build step and no npm install.

```bash
git clone https://github.com/maulanasly/turaes
cd turaes
make dev      # http://localhost:8787, without sign-in
make verify   # every check that a pull request must pass
```

To work on the proxy you also need Linux with `clang`, `cmake`, `perl`,
`pkg-config` and `libssl-dev`. Check it with `make proxy-check`.

## Pull requests

1. Branch off `main`, for example `fix/restart-status`.
2. Add tests with the change. Tests of the HTTP API are in `src/tests.rs`, those
   of the dashboard in `tests/frontend`.
3. Run `make verify`.
4. Use [Conventional Commits](https://www.conventionalcommits.org/) for the
   messages, such as `fix: keep the status after a restart`.
5. Add a line under "Unreleased" in [CHANGELOG.md](./CHANGELOG.md) if users will
   notice the change.

## Ground rules

- turaes never adds a container runtime. Apps run as native processes.
- Only the `Runtime` trait starts and stops processes.
- A migration that was merged is never edited. Add a new one in `migrations/`.
- Never log secrets, and never store data that identifies a visitor.

[AGENTS.md](./AGENTS.md) has the full list of conventions, also for AI tools, and
[docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md) explains how the parts fit
together.

Contributions are licensed under the [MIT License](./LICENSE).
