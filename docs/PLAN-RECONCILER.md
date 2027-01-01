# Plan: reconcile local apps

Make the control plane's own host work the way workers already do: the database
says what should run, and one loop makes it so.

Status: **done**.

## Why

This is how it was before step 1. Workers converge: `turaes agent` polls the wanted state and repeats until the
node matches it. Local apps do not. A request handler or the CLI runs the steps
itself and holds the progress in memory, so:

- **An interrupted deploy is never finished.** `deploy_artifact` runs inside
  the HTTP request. If the client disconnects or the control plane restarts, the
  row stays `installing` and the new slot may keep running until the next start
  of the control plane.
- **A CLI deploy loses its drain.** `cutover` spawns the drain and `turaes app
  deploy` exits before it runs. Until the control plane restarts, both builds
  run. For a worker app that means both do work.
- **The CLI and the server do not share a lock.** `deploy_lock` lives in one
  process, so both can pick the same slot.
- **`status` meant two things** (fixed by step 1). `stopped` was an instruction,
  every other value an observation.

## Decisions

| Question | Choice |
|---|---|
| Where intent lives | `applications.desired_state` for local apps too; `status` becomes observation only |
| What a deploy is | A `deployments` row, `queued` first, as remote deploys already are |
| Who carries it out | One reconciler per database, whichever process holds its file lock |
| Interrupted deploy | Back to `queued` once, then `failed`. Installing into the inactive slot can be repeated safely |
| Drain | A due time in the database instead of a sleeping task |
| API | Unchanged. The handler waits for the row to finish and returns the same body |

**Lock.** The reconciler holds an exclusive `flock` next to the database. The
server normally has it. The CLI queues its row and waits for it. If the lock is
free (a fresh host, or the server is down) the CLI takes it, runs the same
loop until its row and drain are done, and exits. Deploying without a running
server keeps working. The kernel frees the lock if the holder dies.

## Steps

Each step is one PR and leaves `main` working.

**1. Record local intent (done).** Stop, start, restart and deploy write
`desired_state` for local apps. The monitor, `follow.rs` and the proxy read it
instead of `status = 'stopped'`. New apps start as `stopped`. Migration 024 takes
the intent of existing apps from their status. Before the monitor was fixed, a
worker app that died could be recorded as `stopped` too; it needs one Start.

**2. Move deploys out of the handlers (done).** Slot choice, install, health
gate, cutover, drain and rollback moved from `src/routes/apps.rs` to
`src/deploy.rs`, and publishing the route table to `src/routing.rs`. No change in
behaviour. This comes before the rewrite so that one is reviewable.

**3. Queue and run (done).** Migration 025: `deployments.attempts`, and on
`applications` `drain_slot` and `drain_at`. Handlers, CLI and `follow.rs` insert a
`queued` row and wait. The loop in `src/reconcile.rs`, woken by a notification and
by a timer, does per app:

1. put `installing` rows nobody is working on back to `queued`, or fail them on
   the second attempt
2. run the newest `queued` row and mark older ones `superseded`
3. stop `drain_slot` once `drain_at` has passed and it is still inactive

Apps run in parallel, one job per app. A deploy that fails or is superseded
loses its `artifact_hash`, so that rollback never picks a build that did not run.

**4. Move stop, start, restart and remove into the loop (done).** Migration 027:
handlers and CLI note the request on the app, the loop carries it out. An
interrupted one is done after the restart. They run in the order asked relative
to deploys.

Kept, unlike first planned:

- `deploy_lock` and `auto_restart`. Within the server, the lock keeps the
  monitor and edits of an app apart from the loop, and that is all they need.
- `stop_inactive_slots`, which cleans up once after each start.

## Verification

- Kill the control plane during the health gate: after the restart the row ends
  as `running` or `failed`, and one slot runs.
- Drop the HTTP connection during a deploy: it finishes.
- CLI deploy with the server up, and with it down: the old slot is stopped
  both times.
- CLI and API deploy of one app at once: one slot runs, the newest row wins.
- Stop an app and reboot a VM: it stays stopped. Deploy twice and reboot: one
  slot runs. Use a VM, never a privileged container (see `AGENTS.md`).
- Roll back a release: an older binary refuses a newer schema, so this means
  restoring the snapshot taken before the migration. Jobs queued since are lost.

## Not included

- **The edge.** It serves no alias certificates, does not know maintenance mode
  or stopped apps, and refreshes routes every 10s against a 10s drain. This
  needs its own change. Step 3 helps, because a stored `drain_at` can wait until
  the edge has confirmed the new routes.
- **Blue/green on workers.** The agent still restarts in place.
- **`proc` apps after a reboot.** The monitor's restart brings them back, and
  only with `auto_restart`. Enabled systemd units start by themselves.
