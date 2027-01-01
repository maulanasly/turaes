//! Following app logs, on this host and on other servers.
//!
//! An agent cannot be reached from outside, so it keeps one `Logs` call open
//! to the control plane. The control plane asks for an app's log over it while
//! somebody is looking, and the agent sends lines until told to stop. Lines
//! only pass through: nothing is stored.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::FutureExt;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::mpsc;

use turaes_core::config::Config;

use crate::grpc::pb;

/// Longer lines are cut, so that an app which never ends its line cannot fill
/// the memory.
const MAX_LINE: usize = 8 * 1024;
/// Well below the 4 MB a gRPC message may have.
const MAX_BATCH: usize = 256 * 1024;
const MAX_VIEWS_PER_SERVER: usize = 20;
/// Lines held for a viewer that reads slower than the app writes.
const VIEW_BUFFER: usize = 1000;

const RECONNECT: Duration = Duration::from_secs(5);
/// A control plane without this call gets it only with an update.
const RECONNECT_OLD: Duration = Duration::from_secs(300);

/// Why there are no (more) lines. The dashboard has the words for each.
pub mod why {
    pub const OFFLINE: &str = "offline";
    pub const NOT_CONNECTED: &str = "not-connected";
    pub const BUSY: &str = "busy";
    pub const LOST: &str = "lost";
    pub const NOT_INSTALLED: &str = "not-installed";
    pub const ENDED: &str = "ended";
}

/// Program and arguments that follow the log of an app. `instances` are the
/// names it may run under: the app's own, or that of a deploy slot.
pub fn follow_argv(
    cfg: &Config,
    runtime: &str,
    name: &str,
    instances: &[String],
) -> (String, Vec<String>) {
    if runtime == "proc" {
        let mut args = ["-q", "-n", "50", "-f"].map(String::from).to_vec();
        args.extend(
            instances
                .iter()
                .map(|i| format!("{}/{name}/{i}.log", cfg.runtime.state_dir)),
        );
        return (turaes_runtime::tools::TAIL.into(), args);
    }
    let mut args: Vec<String> = instances
        .iter()
        .flat_map(|i| ["-u".to_string(), format!("{i}.service")])
        .collect();
    args.extend(["-f", "-n", "50", "--no-pager", "-o", "short-iso"].map(String::from));
    (turaes_runtime::tools::JOURNALCTL.into(), args)
}

/// A running `journalctl -f` or `tail -f`; dropping it ends the process.
pub struct Tail {
    _child: Child,
    out: BufReader<ChildStdout>,
    line: Vec<u8>,
}

impl Tail {
    pub fn start(program: &str, args: &[String]) -> std::io::Result<Self> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let out = child.stdout.take().expect("stdout is piped");
        Ok(Self {
            _child: child,
            out: BufReader::new(out),
            line: Vec::new(),
        })
    }

    /// The next line, or `None` at the end. Cancelling loses nothing: what was
    /// read so far stays in `line`.
    pub async fn next(&mut self) -> Option<String> {
        loop {
            let chunk = self.out.fill_buf().await.ok()?;
            if chunk.is_empty() {
                return (!self.line.is_empty()).then(|| self.take_line());
            }
            let end = chunk.iter().position(|b| *b == b'\n');
            let part = &chunk[..end.unwrap_or(chunk.len())];
            let room = MAX_LINE.saturating_sub(self.line.len());
            self.line.extend_from_slice(&part[..part.len().min(room)]);
            let used = part.len() + usize::from(end.is_some());
            self.out.consume(used);
            if end.is_some() {
                return Some(self.take_line());
            }
        }
    }

    fn take_line(&mut self) -> String {
        let line = std::mem::take(&mut self.line);
        String::from_utf8_lossy(&line).into_owned()
    }
}

type Line = Result<String, String>;

struct Agent {
    conn: u64,
    asks: mpsc::UnboundedSender<pb::LogAsk>,
}

struct View {
    conn: u64,
    lines: mpsc::Sender<Line>,
    skipped: usize,
}

#[derive(Default)]
struct Inner {
    last_id: u64,
    /// server id -> its open call
    agents: HashMap<String, Agent>,
    views: HashMap<u64, View>,
}

impl Inner {
    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }
}

/// Connects the people looking at logs with the agents that have them.
#[derive(Clone, Default)]
pub struct Hub(Arc<Mutex<Inner>>);

impl Hub {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An agent opened its call. A newer call replaces the one before.
    pub fn connect(&self, server_id: &str) -> (u64, mpsc::UnboundedReceiver<pb::LogAsk>) {
        let (asks, rx) = mpsc::unbounded_channel();
        let mut inner = self.lock();
        let conn = inner.next_id();
        let old = inner
            .agents
            .insert(server_id.to_string(), Agent { conn, asks });
        if let Some(old) = old {
            inner.views.retain(|_, v| v.conn != old.conn);
        }
        (conn, rx)
    }

    pub fn disconnect(&self, conn: u64) {
        let mut inner = self.lock();
        inner.agents.retain(|_, a| a.conn != conn);
        inner.views.retain(|_, v| v.conn != conn);
    }

    /// Ask the agent of `server_id` for an app's log.
    pub fn open(&self, server_id: &str, app_name: &str) -> Result<Viewing, &'static str> {
        let mut inner = self.lock();
        let (conn, asks) = match inner.agents.get(server_id) {
            Some(agent) => (agent.conn, agent.asks.clone()),
            None => return Err(why::NOT_CONNECTED),
        };
        if inner.views.values().filter(|v| v.conn == conn).count() >= MAX_VIEWS_PER_SERVER {
            return Err(why::BUSY);
        }
        let view = inner.next_id();
        asks.send(pb::LogAsk {
            view,
            app_name: app_name.to_string(),
            stop: false,
        })
        .map_err(|_| why::NOT_CONNECTED)?;
        let (lines, rx) = mpsc::channel(VIEW_BUFFER);
        inner.views.insert(
            view,
            View {
                conn,
                lines,
                skipped: 0,
            },
        );
        Ok(Viewing {
            view,
            asks,
            lines: rx,
            hub: self.clone(),
        })
    }

    /// Pass on what an agent sent, unless it is for a view of another server.
    pub fn deliver(&self, conn: u64, part: pb::LogPart) {
        let mut inner = self.lock();
        let Some(view) = inner.views.get_mut(&part.view).filter(|v| v.conn == conn) else {
            return;
        };
        for line in part.lines {
            if view.skipped > 0 {
                let note = format!("--- {} lines skipped ---", view.skipped);
                if view.lines.try_send(Ok(note)).is_ok() {
                    view.skipped = 0;
                }
            }
            // Never wait here: one slow viewer would hold up all others.
            if view.skipped > 0 || view.lines.try_send(Ok(line)).is_err() {
                view.skipped += 1;
            }
        }
        if !part.ended.is_empty() {
            let _ = view.lines.try_send(Err(part.ended));
            inner.views.remove(&part.view);
        }
    }
}

/// Somebody looking at a log on another server; dropping it stops the agent.
pub struct Viewing {
    view: u64,
    asks: mpsc::UnboundedSender<pb::LogAsk>,
    lines: mpsc::Receiver<Line>,
    hub: Hub,
}

impl Viewing {
    /// The next line, or why there are no more.
    pub async fn next(&mut self) -> Line {
        self.lines
            .recv()
            .await
            .unwrap_or_else(|| Err(why::LOST.into()))
    }
}

impl Drop for Viewing {
    fn drop(&mut self) {
        self.hub.lock().views.remove(&self.view);
        let _ = self.asks.send(pb::LogAsk {
            view: self.view,
            stop: true,
            ..Default::default()
        });
    }
}

/// The agent's side.
pub struct Source {
    pub cfg: Arc<Config>,
    pub client: crate::app_backup::Client,
    pub agent_token: String,
    pub server_id: String,
    /// Record of the apps installed on this node.
    pub installed: PathBuf,
}

impl Source {
    /// Keep the call open and answer what is asked over it.
    pub async fn run(self) {
        let source = Arc::new(self);
        loop {
            let pause = match source.clone().answer().await {
                Err(e) if e.code() == tonic::Code::Unimplemented => RECONNECT_OLD,
                Err(e) => {
                    tracing::debug!(error = %e.message(), "log connection ended");
                    RECONNECT
                }
                Ok(()) => RECONNECT,
            };
            tokio::time::sleep(pause).await;
        }
    }

    async fn answer(self: Arc<Self>) -> Result<(), tonic::Status> {
        let (parts, rx) = mpsc::channel::<pb::LogPart>(8);
        let hello = pb::LogPart {
            agent_token: self.agent_token.clone(),
            ..Default::default()
        };
        let _ = parts.send(hello).await;
        let outgoing = futures::stream::unfold(rx, |mut rx| async {
            let part = rx.recv().await?;
            Some((part, rx))
        });
        let mut asks = self.client.clone().logs(outgoing).await?.into_inner();
        // Dropping the set when the call ends stops every tail.
        let mut tails = tokio::task::JoinSet::new();
        let mut open: HashMap<u64, tokio::task::AbortHandle> = HashMap::new();
        while let Some(ask) = asks.message().await? {
            while tails.try_join_next().is_some() {}
            open.retain(|_, tail| !tail.is_finished());
            if ask.stop {
                if let Some(tail) = open.remove(&ask.view) {
                    tail.abort();
                }
                continue;
            }
            let (source, parts) = (self.clone(), parts.clone());
            let tail = tails.spawn(async move {
                let ended = source.follow(ask.view, &ask.app_name, &parts).await;
                let _ = parts
                    .send(pb::LogPart {
                        view: ask.view,
                        ended: ended.into(),
                        ..Default::default()
                    })
                    .await;
            });
            open.insert(ask.view, tail);
        }
        Ok(())
    }

    /// Send lines until the log ends, and say why it did.
    async fn follow(
        &self,
        view: u64,
        app: &str,
        parts: &mpsc::Sender<pb::LogPart>,
    ) -> &'static str {
        // Only apps turaes installed: the name becomes a path and a unit.
        let installed = crate::agent::Installed::load(&self.installed, &self.server_id).await;
        let Some(runtime) = installed.runtime_of(app) else {
            return why::NOT_INSTALLED;
        };
        let instances = [app.to_string()];
        let (program, args) = follow_argv(&self.cfg, runtime, app, &instances);
        let mut tail = match Tail::start(&program, &args) {
            Ok(tail) => tail,
            Err(e) => {
                tracing::warn!(%program, error = %e, "cannot read logs");
                return why::ENDED;
            }
        };
        while let Some(first) = tail.next().await {
            let mut size = first.len();
            let mut lines = vec![first];
            while size < MAX_BATCH {
                let Some(Some(line)) = tail.next().now_or_never() else {
                    break;
                };
                size += line.len();
                lines.push(line);
            }
            let part = pb::LogPart {
                view,
                lines,
                ..Default::default()
            };
            if parts.send(part).await.is_err() {
                break;
            }
        }
        why::ENDED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(view: u64, lines: &[&str]) -> pb::LogPart {
        pb::LogPart {
            view,
            lines: lines.iter().map(|l| l.to_string()).collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn lines_reach_only_the_view_of_their_server() {
        let hub = Hub::default();
        assert_eq!(hub.open("w1", "app").err(), Some(why::NOT_CONNECTED));
        let (w1, mut asks) = hub.connect("w1");
        let (w2, _asks2) = hub.connect("w2");
        let mut viewing = hub.open("w1", "app").unwrap();
        let ask = asks.recv().await.unwrap();
        assert_eq!((ask.app_name.as_str(), ask.stop), ("app", false));

        hub.deliver(w2, part(ask.view, &["forged"]));
        hub.deliver(w1, part(ask.view, &["real"]));
        assert_eq!(viewing.next().await, Ok("real".into()));

        drop(viewing);
        let stop = asks.recv().await.unwrap();
        assert_eq!((stop.view, stop.stop), (ask.view, true));
    }

    #[tokio::test]
    async fn a_view_ends_when_its_agent_goes_or_reconnects() {
        let hub = Hub::default();
        let (old, _asks) = hub.connect("w1");
        let mut viewing = hub.open("w1", "app").unwrap();
        let (new, _asks) = hub.connect("w1");
        assert_eq!(viewing.next().await, Err(why::LOST.into()));

        // The late goodbye of the old call leaves the new one alone.
        hub.disconnect(old);
        let mut viewing = hub.open("w1", "app").unwrap();
        hub.disconnect(new);
        assert_eq!(viewing.next().await, Err(why::LOST.into()));
        assert_eq!(hub.open("w1", "app").err(), Some(why::NOT_CONNECTED));
    }

    #[tokio::test]
    async fn a_slow_viewer_is_told_what_it_missed() {
        let hub = Hub::default();
        let (conn, _asks) = hub.connect("w1");
        let mut viewing = hub.open("w1", "app").unwrap();
        let view = viewing.view;
        hub.deliver(conn, part(view, &vec!["x"; VIEW_BUFFER + 7]));
        for _ in 0..VIEW_BUFFER {
            assert_eq!(viewing.next().await, Ok("x".into()));
        }
        hub.deliver(conn, part(view, &["after"]));
        assert_eq!(viewing.next().await, Ok("--- 7 lines skipped ---".into()));
        assert_eq!(viewing.next().await, Ok("after".into()));
    }

    #[test]
    fn the_number_of_views_is_limited() {
        let hub = Hub::default();
        let (_conn, _asks) = hub.connect("w1");
        let mut views: Vec<_> = (0..MAX_VIEWS_PER_SERVER)
            .map(|_| hub.open("w1", "app").unwrap())
            .collect();
        assert_eq!(hub.open("w1", "app").err(), Some(why::BUSY));
        views.pop();
        assert!(hub.open("w1", "app").is_ok());
    }

    #[tokio::test]
    async fn tail_cuts_long_lines_and_survives_bad_text() {
        let script = "head -c 20000 /dev/zero | tr '\\0' a; printf '\\nb\\377d\\n\\nlast'";
        let mut tail = Tail::start("/bin/sh", &["-c".into(), script.into()]).unwrap();
        assert_eq!(tail.next().await.unwrap().len(), MAX_LINE);
        assert_eq!(tail.next().await.unwrap(), "b\u{fffd}d");
        assert_eq!(tail.next().await.unwrap(), "");
        assert_eq!(tail.next().await.unwrap(), "last");
        assert_eq!(tail.next().await, None);
    }
}
