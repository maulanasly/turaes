import { html } from "../lib/html.js";
import { useEffect, useRef, useState } from "preact/hooks";
import { orgPath } from "../lib/api.js";

const RETRY_MIN_MS = 2000;
const RETRY_MAX_MS = 30000;
// A connection that lasted this long was healthy, so the next retry is quick.
const STABLE_MS = 10000;

const MAX_LINES = 500;

// Why turaes closed the connection (src/logs.rs, `why`).
const NO_LINES = 4000;
const NOTES = {
  offline: (server) => `${server} is offline. Its logs appear here when it is back.`,
  "not-connected": (server) => `${server} is not sending logs. If this stays, update turaes on that server.`,
  busy: (server) => `Too many people are reading logs from ${server} right now.`,
  lost: (server) => `The connection to ${server} was lost.`,
  "not-installed": (server) => `This app is not installed on ${server} yet. Deploy it first.`,
  ended: () => "The log cannot be read right now.",
};

// The browser does not say why a connection never opened. After this many tries
// in a row, name the usual reason.
const BLOCKED_AFTER = 2;
const BLOCKED = "The live connection cannot be opened. If nginx or another proxy is in front of turaes, it must let WebSocket connections through.";

// `remoteServer` names the server of an app that runs elsewhere.
export function LogViewer({ appId, remoteServer, height = 300 }) {
  const [lines, setLines] = useState([]);
  const [note, setNote] = useState("");
  const [status, setStatus] = useState("connecting…");
  const [autoscroll, setAutoscroll] = useState(true);
  const preRef = useRef(null);

  useEffect(() => {
    let closed = false;
    let ws;
    let retry;
    let settle;
    const live = () => {
      clearTimeout(settle);
      setStatus("live");
      setNote("");
    };
    let delay = RETRY_MIN_MS;
    let seam = false;
    let openedAt = 0;
    let blocked = 0;

    // Fresh app, fresh lines: never flash the previous app's logs.
    setLines([]);
    setNote("");

    const connect = () => {
      const proto = location.protocol === "https:" ? "wss" : "ws";
      ws = new WebSocket(`${proto}://${location.host}${orgPath(`/apps/${encodeURIComponent(appId)}/logs`)}`);
      ws.onopen = () => {
        // A refusal follows at once; waiting for it keeps the note steady.
        settle = setTimeout(live, 500);
        openedAt = Date.now();
        blocked = 0;
      };
      let received = false;
      ws.onmessage = (ev) => {
        // The server replays its last 50 lines on every connect; mark the seam
        // so the repeat does not read as the app logging twice.
        const mark = seam && !received ? ["--- reconnected, recent lines repeat below ---"] : [];
        if (!received) live();
        received = true;
        seam = true;
        setLines((prev) => {
          const next = prev.concat(mark, String(ev.data).split("\n"));
          return next.length > MAX_LINES ? next.slice(next.length - MAX_LINES) : next;
        });
      };
      ws.onerror = () => setStatus("error");
      ws.onclose = (ev) => {
        clearTimeout(settle);
        if (closed) return;
        const say = ev.code === NO_LINES && NOTES[ev.reason];
        if (!openedAt) blocked += 1;
        setNote(say ? say(remoteServer || "This server") : blocked >= BLOCKED_AFTER ? BLOCKED : "");
        setStatus(say ? "waiting" : "reconnecting…");
        if (openedAt && Date.now() - openedAt > STABLE_MS) delay = RETRY_MIN_MS;
        openedAt = 0;
        retry = setTimeout(connect, delay);
        delay = Math.min(delay * 2, RETRY_MAX_MS);
      };
    };
    connect();

    return () => {
      closed = true;
      clearTimeout(retry);
      clearTimeout(settle);
      if (ws) ws.close();
    };
  }, [appId, remoteServer]);

  useEffect(() => {
    if (autoscroll && preRef.current) preRef.current.scrollTop = preRef.current.scrollHeight;
  }, [lines, autoscroll]);

  const download = () => {
    const blob = new Blob([lines.join("\n")], { type: "text/plain" });
    const a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = `${appId}.log`;
    a.click();
    URL.revokeObjectURL(a.href);
  };

  return html`
    <div>
      <div class="panel-head">
        <h2>Logs <span class="muted" role="status">· ${status}</span></h2>
        <div class="controls">
          <label class="inline"><input type="checkbox" checked=${autoscroll}
            onChange=${(e) => setAutoscroll(e.target.checked)} /> autoscroll</label>
          <button class="btn small ghost" onClick=${() => setLines([])}>Clear</button>
          <button class="btn small ghost" onClick=${download}>Download</button>
        </div>
      </div>
      ${note && html`<div class="callout" role="status">${note} <span class="muted">turaes keeps trying.</span></div>`}
      ${status === "live" && !lines.length && html`<p class="muted">No lines yet.</p>`}
      ${lines.length > 0 && html`<pre class="log" style=${`max-height:${height}px`} ref=${preRef}>${lines.join("\n")}</pre>`}
    </div>`;
}
