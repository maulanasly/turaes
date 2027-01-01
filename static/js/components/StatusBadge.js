import { html } from "../lib/html.js";

const LABELS = {
  running: "Running",
  stopped: "Stopped",
  unhealthy: "Unhealthy",
  failed: "Failed",
  deploying: "Deploying",
  unknown: "Unknown",
  queued: "Queued",
  installing: "Installing",
  starting: "Starting",
  rolled_back: "Rolled back",
  superseded: "Replaced",
};

const GLYPHS = {
  running: "●",
  stopped: "■",
  unhealthy: "▲",
  failed: "✕",
  deploying: "◐",
  unknown: "?",
  queued: "◌",
  installing: "◐",
  starting: "◐",
  rolled_back: "↶",
  superseded: "»",
};

export function statusLabel(status) {
  return LABELS[status] || status || "Unknown";
}

// `offline` marks a status last reported by a server that is now unreachable.
export function StatusBadge({ status, offline }) {
  if (offline) {
    return html`<span class="badge unknown" title=${`Last reported: ${statusLabel(status)}`}><span aria-hidden="true" class="badge-glyph">?</span>Server offline</span>`;
  }
  const key = LABELS[status] ? status : "unknown";
  return html`<span class=${"badge " + key}><span aria-hidden="true" class="badge-glyph">${GLYPHS[key]}</span>${statusLabel(status)}</span>`;
}
