# Release plan

What the next release holds and when it is due. How to release is in
[RELEASING.md](RELEASING.md). Nothing here runs by itself: someone starts the
release.

## 0.3.0

- **Target:** Wednesday 6 January 2027, 10:00 WIB
- **Status:** planned

A minor version, because it has a new setting and a database migration besides
the fixes.

### What is in it

| Change | PR |
|---|---|
| The dashboard stays responsive while builds arrive or are copied to R2 | #183 |
| The Logs tab explains a proxy that blocks live logs; logs of `proc` apps work | #182 |
| Stricter protection, a setting for each app, off by default | #179 |
| Old history is deleted without reading whole tables | #178 |
| Apps are checked side by side, so one that hangs does not delay the rest | #177 |

Anything merged to `main` before the release goes out with it. Add it here.

### Tell users

- Update worker agents before turning on stricter protection. Older agents
  ignore the setting.
- The first round after the update deletes `events` rows older than
  `retention_days` (30 by default). Export them first if you query that table.
- Migration 029 runs at the first start. An older turaes refuses the database
  afterwards, so keep a backup to go back.

### Before the release

- [ ] An app build has arrived on the Raspberry Pi with #183 installed, and the
      log shows fewer waits. Before the fix, one build on 1 January gave four
      `slow threshold` warnings of 2 to 3 seconds.
- [ ] `CHANGELOG.md` has lines for #177, #178 and #179.
- [ ] `main` has no unfinished work, and its CI is green.

### Release

- [ ] Version, changelog, checks and merge (RELEASING.md, steps 1 to 3)
- [ ] Publish to crates.io (step 4). This cannot be undone.
- [ ] Tag `v0.3.0`; the GitHub release has the binary, checksum and notes (step 5)
- [ ] `cargo install turaes --version 0.3.0` works in an empty directory
- [ ] Ansible settings point to 0.3.0 (step 6)

### Postpone it if

- the Pi log shows new errors or restarts since #183, or
- `make verify` or `make package-check` fails twice in a row.
