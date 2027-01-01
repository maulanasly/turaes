import { html } from "../lib/html.js";
import { useEffect, useRef, useState } from "preact/hooks";
import { orgPath } from "../lib/api.js";

const RETRY_MIN_MS = 2000;
const RETRY_MAX_MS = 30000;
// A connection that lasted this long was healthy, so the next retry is quick.
const STABLE_MS = 10000;

const MAX_LINES = 500;

// `remoteServer` names the server of a non-local app. The control plane cannot
// stream those yet, so explain where to look instead of reconnecting forever.
export function LogViewer({ appId, remoteServer, height = 300 }) {
  const [lines, setLines] = useState([]);
  const [status, setStatus] = useState("connecting…");
  const [autoscroll, setAutoscroll] = useState(true);
  const preRef = useRef(null);

  useEffect(() => {
    if (remoteServer) return undefined;
    let closed = false;
    let ws;
    let retry;
    let delay = RETRY_MIN_MS;
    let connectedBefore = false;
    let openedAt = 0;

    // Fresh app, fresh lines: never flash the previous app's logs.
    setLines([]);

    const connect = () => {
      const proto = location.protocol === "https:" ? "wss" : "ws";
      ws = new WebSocket(`${proto}://${location.host}${orgPath(`/apps/${encodeURIComponent(appId)}/logs`)}`);
      setStatus("connecting…");
      ws.onopen = () => {
        setStatus("live");
        // The server replays its last 50 lines on every connect; mark the seam
        // so the repeat does not read as the app logging twice.
        if (connectedBefore) setLines((prev) => prev.concat("--- reconnected, recent lines repeat below ---"));
        connectedBefore = true;
        openedAt = Date.now();
      };
      ws.onmessage = (ev) => {
        setLines((prev) => {
          const next = prev.concat(String(ev.data).split("\n"));
          return next.length > MAX_LINES ? next.slice(next.length - MAX_LINES) : next;
        });
      };
      ws.onerror = () => setStatus("error");
      ws.onclose = () => {
        if (closed) return;
        setStatus("reconnecting…");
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

  if (remoteServer) {
    return html`
      <div class="callout" role="note">
        <strong>Logs are not available here for apps on other servers</strong>
        <p class="muted small">This app runs on <span class="mono">${remoteServer}</span>. Read its logs on that server with <span class="mono">journalctl</span>.</p>
      </div>`;
  }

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
      <pre class="log" style=${`max-height:${height}px`} ref=${preRef}>${lines.join("\n")}</pre>
    </div>`;
}
