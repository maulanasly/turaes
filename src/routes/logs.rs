//! Live log streaming over WebSocket.
//!
//! Local apps stream `journalctl -f` (systemd) or `tail -f` (proc). For apps on
//! other servers the agent there does the same and sends the lines here.

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::response::Response;
use axum::Extension;
use futures::{SinkExt, StreamExt};

use turaes_core::config::Config;
use turaes_core::models::Application;
use turaes_core::{Error, Result};

use crate::authz::{self, CurrentUser, Role};
use crate::logs::{self, why, Tail, Viewing};
use crate::routes::apps::fetch_org_app;
use crate::state::AppState;

/// Program + args used to follow the log of an app on this host.
pub fn log_argv(cfg: &Config, app: &Application) -> (String, Vec<String>) {
    // Blue/green units are named `{name}-a` / `{name}-b`; the bare
    // `{name}.service` never exists, and journalctl matches nothing
    // for it (empty stream, no error). Tail the active slot, derived
    // from active_port the same way cutover does; before the first
    // deploy (active_port None) cover both slots plus the legacy
    // bare name: journalctl ignores units with no entries.
    let offset = cfg.runtime.slot_offset as i64;
    let slots: &[&str] = match app.active_port {
        Some(ap) if ap == app.port + offset => &["-b"],
        Some(_) => &["-a"],
        None => &["", "-a", "-b"],
    };
    let instances: Vec<String> = slots
        .iter()
        .map(|slot| format!("{}{slot}", app.name))
        .collect();
    logs::follow_argv(cfg, &app.runtime, &app.name, &instances)
}

/// Where the lines come from.
enum Source {
    Local(Box<Tail>),
    Remote(Viewing),
}

impl Source {
    async fn open(state: &AppState, app: &Application) -> std::result::Result<Self, &'static str> {
        if app.server_id == "local" {
            let (program, args) = log_argv(&state.cfg, app);
            return Tail::start(&program, &args)
                .map(|tail| Self::Local(Box::new(tail)))
                .map_err(|e| {
                    tracing::warn!(%program, error = %e, "cannot read logs");
                    why::ENDED
                });
        }
        let opened = state.logs.open(&app.server_id, &app.name);
        if opened.is_err() {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM servers WHERE id = ?")
                    .bind(&app.server_id)
                    .fetch_optional(&state.pool)
                    .await
                    .unwrap_or_default();
            if status.as_deref() == Some("offline") {
                return Err(why::OFFLINE);
            }
        }
        opened.map(Self::Remote)
    }

    async fn next(&mut self) -> std::result::Result<String, String> {
        match self {
            Self::Local(tail) => tail.next().await.ok_or_else(|| why::ENDED.into()),
            Self::Remote(viewing) => viewing.next().await,
        }
    }
}

/// `GET /api/v1/orgs/{org}/apps/{id}/logs` — upgrade to a WebSocket log stream.
pub async fn stream(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    // Browsers always send Origin on WS upgrades: reject cross-origin opens
    // (no CORS layer exists to grant them). Non-browser clients send none
    // and are unaffected.
    if let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        if !origin_allowed(origin, &state.cfg.auth.app_origin) {
            return Err(Error::Forbidden(
                "cross-origin log streams are not allowed".into(),
            ));
        }
    }
    let _ = crate::audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&app.id),
        "log.stream",
        Some("application"),
        Some(&app.id),
        None,
    )
    .await;
    Ok(ws.on_upgrade(move |socket| pump(state, app, socket)))
}

/// Whether a WS `Origin` value matches the dashboard origin (scheme, host,
/// and effective port). Absent origins are handled by the caller.
fn origin_allowed(origin: &str, app_origin: &str) -> bool {
    fn parts(uri: &str) -> Option<(String, String, u16)> {
        let uri: axum::http::Uri = uri.parse().ok()?;
        let scheme = uri.scheme_str()?.to_ascii_lowercase();
        let host = uri.host()?.to_ascii_lowercase();
        let port = uri
            .port_u16()
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        Some((scheme, host, port))
    }
    match (parts(origin), parts(app_origin)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

async fn pump(state: AppState, app: Application, socket: WebSocket) {
    /// Idle streams (no output, no client activity) close with a notice
    /// instead of holding a child process open forever.
    const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);
    /// Close code for "no more lines"; the reason is one of `logs::why`.
    const NO_LINES: u16 = 4000;
    let (mut sender, mut receiver) = socket.split();
    let close = |why: String| {
        Message::Close(Some(CloseFrame {
            code: NO_LINES,
            reason: why.into(),
        }))
    };

    let mut source = match Source::open(&state, &app).await {
        Ok(source) => source,
        Err(why) => {
            let _ = sender.send(close(why.into())).await;
            return;
        }
    };
    let mut idle = Box::pin(tokio::time::sleep(IDLE_TIMEOUT));
    let deadline = || tokio::time::Instant::now() + IDLE_TIMEOUT;
    loop {
        tokio::select! {
            incoming = receiver.next() => {
                if !matches!(incoming, Some(Ok(_))) { break; }
                idle.as_mut().reset(deadline());
            }
            line = source.next() => {
                match line {
                    Ok(text) => {
                        idle.as_mut().reset(deadline());
                        if sender.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(why) => {
                        let _ = sender.send(close(why)).await;
                        break;
                    }
                }
            }
            _ = &mut idle => {
                let _ = sender
                    .send(Message::Text(
                        "idle timeout (15m without output); reconnect to resume".into(),
                    ))
                    .await;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::log_argv;
    use turaes_core::config::Config;
    use turaes_core::models::Application;

    fn app(runtime: &str, name: &str, active_port: Option<i64>) -> Application {
        Application {
            id: "x".into(),
            name: name.into(),
            description: None,
            binary_path: "/bin/true".into(),
            args: None,
            port: 8000,
            active_port,
            health_path: "/health".into(),
            metrics_path: None,
            domain: None,
            server_id: "local".into(),
            org_id: "default".into(),
            mem_limit_mb: None,
            cpu_quota_pct: None,
            local_only: false,
            strict: false,
            kind: "service".into(),
            command: None,
            workdir: None,
            publish_dir: None,
            runtime: runtime.into(),
            auto_restart: true,
            status: "running".into(),
            desired_state: "running".into(),
            maintenance: false,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn systemd_tails_the_active_slot() {
        let cfg = Config::from_toml(include_str!("../../config/default.toml")).unwrap();
        // Slot A serves the base port.
        let (program, args) = log_argv(&cfg, &app("systemd", "beruang", Some(8000)));
        assert_eq!(program, turaes_runtime::tools::JOURNALCTL);
        assert!(args.contains(&"beruang-a.service".to_string()));
        assert!(!args.contains(&"beruang-b.service".to_string()));
        assert!(!args.contains(&"beruang.service".to_string()));
        assert!(args.contains(&"-f".to_string()));
        // Slot B serves base port + slot_offset.
        let b_port = 8000 + cfg.runtime.slot_offset as i64;
        let (program, args) = log_argv(&cfg, &app("systemd", "beruang", Some(b_port)));
        assert_eq!(program, turaes_runtime::tools::JOURNALCTL);
        assert!(args.contains(&"beruang-b.service".to_string()));
        assert!(!args.contains(&"beruang-a.service".to_string()));
    }

    #[test]
    fn systemd_covers_all_units_before_the_first_deploy() {
        // active_port None: tail both slots plus the legacy bare unit name —
        // journalctl skips units with no entries, so this is always safe.
        let cfg = Config::from_toml(include_str!("../../config/default.toml")).unwrap();
        let (program, args) = log_argv(&cfg, &app("systemd", "beruang", None));
        assert_eq!(program, turaes_runtime::tools::JOURNALCTL);
        assert!(args.contains(&"beruang.service".to_string()));
        assert!(args.contains(&"beruang-a.service".to_string()));
        assert!(args.contains(&"beruang-b.service".to_string()));
    }

    #[test]
    fn proc_uses_tail() {
        let cfg = Config::from_toml(include_str!("../../config/default.toml")).unwrap();
        let (program, args) = log_argv(&cfg, &app("proc", "demo", None));
        assert_eq!(program, turaes_runtime::tools::TAIL);
        assert!(args.iter().any(|a| a.ends_with("/demo/demo.log")));
        // A deployed app logs under the name of its slot.
        let (_, args) = log_argv(&cfg, &app("proc", "demo", Some(8000)));
        assert!(args.iter().any(|a| a.ends_with("/demo/demo-a.log")));
        assert!(!args.iter().any(|a| a.ends_with("/demo/demo.log")));
    }

    #[test]
    fn origin_must_match_dashboard() {
        use super::origin_allowed;
        let dash = "https://turaes.example.com";
        assert!(origin_allowed("https://turaes.example.com", dash));
        assert!(origin_allowed("https://TURAES.example.com:443", dash));
        assert!(!origin_allowed("https://evil.test", dash));
        assert!(!origin_allowed("http://turaes.example.com", dash));
        assert!(!origin_allowed(
            "https://turaes.example.com.evil.test",
            dash
        ));
        assert!(!origin_allowed("not-a-url", dash));
        assert!(!origin_allowed("https://turaes.example.com", "not-a-url"));
    }
}
