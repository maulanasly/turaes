import { html } from "../lib/html.js";
import { alertCounts, alertSummary, leadAlert } from "../lib/status.js";

// One line on every page: how many alerts fire, the worst one, and the way to
// the full list. Lives at module level so polls update it in place instead of
// remounting it and making screen readers announce it again.
export function AlertBanner({ alerts }) {
  const lead = leadAlert(alerts);
  if (!lead) return null;
  const tone = alertCounts(alerts).critical > 0 ? "critical" : "warning";
  return html`
    <section class=${`alert-banner notice-${tone}`} role="status" aria-label="Firing alerts">
      <strong>${alertSummary(alerts)}</strong>
      <span class="alert-lead">${lead.application_id
        ? html`<a href=${`#/apps/${lead.application_id}/overview`}>${lead.subject}</a>`
        : lead.subject}</span>
      <a class="alert-all" href="#/alerts">View alerts</a>
    </section>`;
}
