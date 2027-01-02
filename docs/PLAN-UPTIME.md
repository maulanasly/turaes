# Plan: uptime monitoring

Know when a site is down before its visitors say so.

Status: **proposed, not started.** Written 2027-01-02. The open decisions below
come first.

## The gap

- `app.unhealthy` only covers apps with `server_id = 'local'`
  (`rule_unhealthy_apps` in `src/alerts.rs`). An app on a worker that goes down
  raises no alert.
- No alert says that a server is offline.
- Health checks ask the app's port on its own server. They miss a broken nginx
  site, DNS record or certificate.
- Nothing notices when the control plane itself is down.
- Alerts leave turaes only through `TURAES_ALERT_WEBHOOK_URL`. Without it they
  are only visible in the dashboard.

## Open decisions

| # | Question | Options | Proposal |
|---|---|---|---|
| 1 | Where do alerts go? | Telegram bot, the Discord/Slack webhook that exists, dashboard only | Telegram |
| 2 | Who notices that the control plane is down? | an outside service that expects a regular signal, a worker, nobody | outside service |
| 3 | Are alerts for worker apps and offline servers a PR of their own, before phase 1? | yes, no | yes: small, and closes the largest gap |
| 4 | Who may add addresses? | operators, every developer | operators, because the control plane opens any address it is given |

## Phase 1: check the addresses

- The control plane opens each address once a minute, as a visitor would:
  DNS, certificate, web server and app.
- Each address has an expected answer, by default any 2xx or 3xx. Redirects are
  not followed. Behind a password, a 401 only proves that the web server answers.
- Down after 3 failures in a row, about 3 minutes. One message when it goes down
  and one when it is back, with the duration. Both use the `alerts` table and its
  outbox, with a new kind `site.down`.
- If every address fails at once, the control plane's own connection is the likely
  cause. It records "could not check" and no outages. This time does not count
  towards uptime. An install with a single address, or with all of them on one
  server, needs a second signal, for example an independent address.
- Storage: totals per address and day, and a row per outage. Not every check: 15
  addresses would add over 21,000 rows a day, too much for a small control plane.
- Dashboard: a page with state, response time, uptime over 24 hours, 7 days and 30
  days, and past outages. The 24 hour figure needs totals per hour for recent days.
- Telegram, if chosen: bot token and chat ID in the env file, never in the
  database, logs or dashboard. The existing webhook keeps working.

Needs a migration and an update of the control plane. Workers need no update.

## Phase 2: notice when the control plane is down

- The control plane calls one configured address every few minutes. An outside
  service sends the alert when the calls stop.
- It is called after a completed round of checks, so a monitor that hangs is
  noticed too.
- The service learns no site names. Off unless configured.

## Tests

- Three failures raise one alert, two raise none, recovery resolves it once.
- All addresses failing raises no outage and leaves uptime unchanged.
- An outage survives a restart of the control plane without a second message.
- A stalled address does not delay the others.
- Uptime figures across midnight and for an address added today.
- The Telegram token appears in no log and no API answer.

## Left out

- A public status page.
- Checks from several places in the world.
- Checks of page content.

## Rollout

1. Settle the open decisions.
2. Worker app and offline server alerts, if decided as a PR of their own.
3. Phase 1. Add two addresses, take a test app down, compare the alert with what
   happened. Then add the others.
4. Phase 2. Stop the control plane once and wait for the message.

To undo: remove the addresses, or install the previous version and restore the
database copy made before the migration.
