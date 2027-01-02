//! gRPC control plane (N1b): agent registration + heartbeat.
//!
//! Agents dial out to this server, exchange a join token for a server-bound
//! agent token, then heartbeat. Desired-state delivery (`Poll`/bidi) and the
//! separate edge role land in N1c/N3.

// tonic::Status is a large error type and the `Control` trait fixes the
// signature, so `result_large_err` cannot be avoided here.
#![allow(clippy::result_large_err)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use prost::Message;
use sha2::{Digest, Sha256};
use tonic::{Request, Response, Status};

use turaes_core::crypto::{random_token, secrets_equal, token_hash};
use turaes_core::models::Server;
use turaes_proxy::ParkedReason;

use crate::routing::refresh_proxy_routes;
use crate::state::AppState;

/// Generated protobuf/tonic types (`turaes.v1`).
pub mod pb {
    #![allow(clippy::result_large_err)] // generated tonic stubs return large Status
    tonic::include_proto!("turaes.v1");
}

use pb::control_server::{Control, ControlServer};
use pb::{
    DesiredApp, EdgeCert, EdgeCertsRequest, EdgeCertsResponse, EdgeParked, EdgeRoute,
    EdgeRoutesRequest, EdgeRoutesResponse, HeartbeatRequest, HeartbeatResponse, MetricsRequest,
    MetricsResponse, PollRequest, PollResponse, RegisterRequest, RegisterResponse, ReportRequest,
    ReportResponse,
};

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

/// tonic service wrapping the register/heartbeat logic.
#[derive(Clone)]
pub struct ControlService {
    state: AppState,
}

impl ControlService {
    /// Build the service over shared state.
    pub fn new(state: AppState) -> Self {
        Self { state }
    }
}

#[tonic::async_trait]
impl Control for ControlService {
    type LogsStream = futures::stream::BoxStream<'static, Result<pb::LogAsk, Status>>;

    async fn logs(
        &self,
        req: Request<tonic::Streaming<pb::LogPart>>,
    ) -> Result<Response<Self::LogsStream>, Status> {
        let mut parts = req.into_inner();
        let first = parts
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("nothing was sent"))?;
        let server = authenticate(&self.state, &first.agent_token).await?;
        let hub = self.state.logs.clone();
        let (conn, asks) = hub.connect(&server.id);
        tokio::spawn(async move {
            while let Ok(Some(part)) = parts.message().await {
                hub.deliver(conn, part);
            }
            hub.disconnect(conn);
        });
        let asks = futures::stream::unfold(asks, |mut asks| async {
            let ask = asks.recv().await?;
            Some((Ok(ask), asks))
        });
        Ok(Response::new(Box::pin(asks)))
    }

    async fn register(
        &self,
        req: Request<RegisterRequest>,
    ) -> Result<Response<RegisterResponse>, Status> {
        Ok(Response::new(
            register(&self.state, req.into_inner()).await?,
        ))
    }

    async fn heartbeat(
        &self,
        req: Request<HeartbeatRequest>,
    ) -> Result<Response<HeartbeatResponse>, Status> {
        Ok(Response::new(
            heartbeat(&self.state, req.into_inner()).await?,
        ))
    }

    async fn poll(&self, req: Request<PollRequest>) -> Result<Response<PollResponse>, Status> {
        Ok(Response::new(poll(&self.state, req.into_inner()).await?))
    }

    async fn report(
        &self,
        req: Request<ReportRequest>,
    ) -> Result<Response<ReportResponse>, Status> {
        Ok(Response::new(report(&self.state, req.into_inner()).await?))
    }

    async fn report_web(
        &self,
        req: Request<pb::WebReport>,
    ) -> Result<Response<ReportResponse>, Status> {
        let req = req.into_inner();
        let server = authenticate(&self.state, &req.agent_token).await?;
        let ok = crate::routes::web::record(&self.state.pool, &server.id, req)
            .await
            .map_err(|e| match e {
                turaes_core::Error::BadRequest(m) => Status::invalid_argument(m),
                other => internal(other),
            })?;
        Ok(Response::new(ReportResponse { ok }))
    }

    async fn report_sites(
        &self,
        req: Request<pb::SitesReport>,
    ) -> Result<Response<ReportResponse>, Status> {
        let req = req.into_inner();
        let server = authenticate(&self.state, &req.agent_token).await?;
        crate::routes::sites::record(&self.state.pool, &server.id, req)
            .await
            .map_err(internal)?;
        Ok(Response::new(ReportResponse { ok: true }))
    }

    async fn report_backups(
        &self,
        req: Request<pb::BackupReport>,
    ) -> Result<Response<ReportResponse>, Status> {
        let req = req.into_inner();
        let server = authenticate(&self.state, &req.agent_token).await?;
        let ok = crate::routes::backups::record(&self.state.pool, &server.id, req)
            .await
            .map_err(internal)?;
        Ok(Response::new(ReportResponse { ok }))
    }

    async fn store_backup(
        &self,
        req: Request<tonic::Streaming<pb::BackupPart>>,
    ) -> Result<Response<ReportResponse>, Status> {
        let mut parts = req.into_inner();
        let first = parts
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("nothing was sent"))?;
        let server = authenticate(&self.state, &first.agent_token).await?;
        crate::routes::backups::store(&self.state, &server.id, first, parts).await?;
        Ok(Response::new(ReportResponse { ok: true }))
    }

    async fn push_metrics(
        &self,
        req: Request<MetricsRequest>,
    ) -> Result<Response<MetricsResponse>, Status> {
        Ok(Response::new(
            push_metrics(&self.state, req.into_inner()).await?,
        ))
    }

    async fn edge_routes(
        &self,
        req: Request<EdgeRoutesRequest>,
    ) -> Result<Response<EdgeRoutesResponse>, Status> {
        Ok(Response::new(
            edge_routes(&self.state, req.into_inner()).await?,
        ))
    }

    async fn edge_certs(
        &self,
        req: Request<EdgeCertsRequest>,
    ) -> Result<Response<EdgeCertsResponse>, Status> {
        Ok(Response::new(
            edge_certs(&self.state, req.into_inner()).await?,
        ))
    }
}

/// Edge RPCs return every TLS private key, so they take their own secret:
/// the join token is held by every worker node and must not unlock them.
fn authenticate_edge(state: &AppState, token: &str) -> Result<(), Status> {
    let expected = &state.cfg.agent.edge_token;
    if expected.is_empty() {
        return Err(Status::permission_denied(
            "edge RPCs are disabled: set TURAES_EDGE_TOKEN on the control plane and the edge",
        ));
    }
    // Reusing the join token would hand every worker the TLS keys again.
    if secrets_equal(expected, &state.cfg.agent.join_token) {
        return Err(Status::permission_denied(
            "edge RPCs are disabled: TURAES_EDGE_TOKEN must differ from the agent join token",
        ));
    }
    if !secrets_equal(token, expected) {
        return Err(Status::unauthenticated("invalid edge token"));
    }
    Ok(())
}

/// Return certificate material (PEM) for app, alias and dashboard hosts the control
/// plane has on disk (certbot layout), for an edge to install locally.
pub async fn edge_certs(
    state: &AppState,
    req: EdgeCertsRequest,
) -> Result<EdgeCertsResponse, Status> {
    authenticate_edge(state, &req.token)?;

    let mut hosts: Vec<String> = sqlx::query_scalar(
        "SELECT lower(domain) FROM applications WHERE domain IS NOT NULL AND domain != '' \
         UNION SELECT lower(domain) FROM domains",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    if let Some(dashboard) = state.cfg.dashboard_host() {
        hosts.push(dashboard);
    }

    let root = std::path::Path::new(&state.cfg.proxy.cert_dir);
    let mut certs = Vec::new();
    for host in hosts {
        let host = host.to_lowercase();
        let dir = root.join(&host);
        let fullchain = dir.join("fullchain.pem");
        let privkey = dir.join("privkey.pem");
        match (
            tokio::fs::read(&fullchain).await,
            tokio::fs::read(&privkey).await,
        ) {
            (Ok(fc), Ok(pk)) => certs.push(EdgeCert {
                host,
                fullchain_pem: fc,
                privkey_pem: pk,
            }),
            _ => tracing::debug!(host = %host, "no cert material on control plane"),
        }
    }
    Ok(EdgeCertsResponse { certs })
}

/// How often a waiting edge's routes are compared. Not a notification, since a
/// CLI command may change them from another process.
const EDGE_RECHECK: Duration = Duration::from_secs(1);
const EDGE_MAX_WAIT: Duration = Duration::from_secs(60);

/// Return the route table for the edge role (host to backend address), waiting
/// for a change if the edge has the current one. A deploy stops the old version
/// after a short drain, so an edge has to learn of the new one before that.
pub async fn edge_routes(
    state: &AppState,
    req: EdgeRoutesRequest,
) -> Result<EdgeRoutesResponse, Status> {
    authenticate_edge(state, &req.token)?;
    let wait = Duration::from_secs(req.wait_seconds.into()).min(EDGE_MAX_WAIT);
    let deadline = Instant::now() + wait;
    loop {
        let table = edge_table(state).await.map_err(internal)?;
        if table.version != req.known_version || Instant::now() >= deadline {
            return Ok(table);
        }
        tokio::time::sleep(EDGE_RECHECK).await;
    }
}

async fn edge_table(state: &AppState) -> turaes_core::Result<EdgeRoutesResponse> {
    let mut routes = Vec::new();
    for host in crate::routing::host_routes(&state.pool).await? {
        let (parked, app) = match host.parked {
            None => (EdgeParked::None, String::new()),
            Some(p) => (
                match p.reason {
                    ParkedReason::Stopped => EdgeParked::Stopped,
                    ParkedReason::Unhealthy => EdgeParked::Unhealthy,
                    ParkedReason::Maintenance => EdgeParked::Maintenance,
                },
                p.app,
            ),
        };
        // One per backend.
        routes.extend(host.upstreams.into_iter().map(|u| EdgeRoute {
            host: host.host.clone(),
            address: u.host,
            port: u.port.into(),
            tls: u.tls,
            parked: parked.into(),
            app: app.clone(),
        }));
    }
    if !state.cfg.proxy.control_address.is_empty() {
        if let Some(dashboard) = state.cfg.dashboard_host() {
            let dashboard = dashboard.to_lowercase();
            routes.retain(|r| r.host != dashboard);
            routes.push(EdgeRoute {
                host: dashboard,
                address: state.cfg.proxy.control_address.clone(),
                port: state.cfg.server.port as u32,
                ..Default::default()
            });
        }
    }
    let mut table = EdgeRoutesResponse {
        routes,
        version: String::new(),
    };
    table.version = Sha256::digest(table.encode_to_vec())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(table)
}

/// Store agent-pushed app metrics into the same 1-minute rollups as the local
/// monitor (visits accumulate; CPU/memory overwrite within the minute).
pub async fn push_metrics(
    state: &AppState,
    req: MetricsRequest,
) -> Result<MetricsResponse, Status> {
    let server = authenticate(state, &req.agent_token).await?;
    let minute = chrono::Utc::now().format("%Y-%m-%d %H:%M:00").to_string();

    if let Some(host) = req.host {
        if let Err(e) = crate::monitor::upsert_host_metrics(
            &state.pool,
            &server.id,
            host.cpu_pct,
            host.mem_bytes as i64,
            host.mem_total_bytes as i64,
            &minute,
        )
        .await
        {
            tracing::warn!(error = %e, "agent server_metrics upsert failed");
        }
    }

    for m in req.apps {
        let app_id: Option<String> =
            sqlx::query_scalar("SELECT id FROM applications WHERE name = ? AND server_id = ?")
                .bind(&m.app_name)
                .bind(&server.id)
                .fetch_optional(&state.pool)
                .await
                .map_err(internal)?;
        let Some(app_id) = app_id else {
            continue;
        };

        if let Err(e) = sqlx::query(
            "INSERT INTO app_metrics (id, application_id, cpu_pct, mem_bytes, recorded_at) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT(application_id, recorded_at) DO UPDATE SET \
               cpu_pct = excluded.cpu_pct, mem_bytes = excluded.mem_bytes",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&app_id)
        .bind(m.cpu_pct)
        .bind(m.mem_bytes as i64)
        .bind(&minute)
        .execute(&state.pool)
        .await
        {
            tracing::warn!(error = %e, "agent app_metrics upsert failed");
        }

        for v in m.visits {
            if let Err(e) = sqlx::query(
                "INSERT INTO visit_metrics (id, application_id, region, visits, uniques, recorded_at) \
                 VALUES (?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(application_id, region, recorded_at) DO UPDATE SET \
                   visits = visit_metrics.visits + excluded.visits, \
                   uniques = excluded.uniques",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&app_id)
            .bind(&v.region)
            .bind(v.visits)
            .bind(v.uniques)
            .bind(&minute)
            .execute(&state.pool)
            .await
            {
                tracing::warn!(error = %e, "agent visit_metrics upsert failed");
            }
        }
    }
    Ok(MetricsResponse { ok: true })
}

/// Resolve the server for an agent token, or fail unauthenticated.
async fn authenticate(state: &AppState, token: &str) -> Result<Server, Status> {
    if token.is_empty() {
        return Err(Status::unauthenticated("missing agent token"));
    }
    let hash = token_hash(token);
    sqlx::query_as::<_, Server>("SELECT * FROM servers WHERE agent_token_hash = ?")
        .bind(&hash)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?
        .ok_or_else(|| Status::unauthenticated("unknown agent token"))
}

/// Where a node can fetch the app's build without going through here, which is
/// slow when this is a home server. The store may have dropped the build; the
/// node then asks here.
fn direct_download(
    state: &AppState,
    row: &sqlx::sqlite::SqliteRow,
) -> Result<Option<pb::Download>, Status> {
    use sqlx::Row;

    let text = |column| row.try_get::<Option<String>, _>(column).map_err(internal);
    let (Some(url), Some(sealed), Some(hash)) = (
        text("store_url")?,
        text("store_token")?,
        text("artifact_hash")?,
    ) else {
        return Ok(None);
    };
    let Some(sha256) = hash.strip_prefix("sha256:") else {
        return Ok(None);
    };
    let name: String = row.try_get("name").map_err(internal)?;
    // Not worth failing the poll for: it carries every other app too.
    let token = match state.secrets.open(&sealed) {
        Ok(token) => token,
        Err(e) => {
            tracing::warn!(app = %name, error = %e, "cannot read the build store's token");
            return Ok(None);
        }
    };
    let now = chrono::Utc::now().timestamp();
    Ok(Some(pb::Download {
        token: crate::builds::issue_pass(&token, &name, sha256, now),
        url: format!("{url}/v1/{name}/files/{sha256}"),
    }))
}

/// Desired apps for the calling agent's node.
pub async fn poll(state: &AppState, req: PollRequest) -> Result<PollResponse, Status> {
    use sqlx::Row;

    let server = authenticate(state, &req.agent_token).await?;
    let rows = sqlx::query(
        "SELECT a.id, a.name, a.args, p.port AS port, a.runtime, a.health_path, a.metrics_path, \
         a.desired_state, a.restart_seq, a.mem_limit_mb, a.cpu_quota_pct, a.local_only, a.strict, \
         d.id AS deployment_id, d.artifact_hash AS artifact_hash, \
         b.url AS store_url, b.token_enc AS store_token \
         FROM applications a JOIN app_servers p ON p.application_id = a.id \
         LEFT JOIN deployments d ON d.rowid = \
          (SELECT max(rowid) FROM deployments \
           WHERE application_id = a.id AND artifact_hash IS NOT NULL) \
         LEFT JOIN build_sources b ON b.application_id = a.id \
         WHERE p.server_id = ?",
    )
    .bind(&server.id)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;

    let mut apps = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.try_get("id").map_err(internal)?;
        let env = load_env(state, &id).await.map_err(internal)?;
        let web = crate::routes::web::wanted(&state.pool, &id, &server.id)
            .await
            .map_err(internal)?;
        let backup = crate::routes::backups::wanted(&state.pool, &id, &server.id)
            .await
            .map_err(internal)?;
        apps.push(DesiredApp {
            download: direct_download(state, &row)?,
            web,
            backup,
            name: row.try_get("name").map_err(internal)?,
            artifact_hash: row
                .try_get::<Option<String>, _>("artifact_hash")
                .map_err(internal)?
                .unwrap_or_default(),
            args: row
                .try_get::<Option<String>, _>("args")
                .map_err(internal)?
                .unwrap_or_default(),
            port: row.try_get::<i64, _>("port").map_err(internal)? as u32,
            runtime: row.try_get("runtime").map_err(internal)?,
            health_path: row.try_get("health_path").map_err(internal)?,
            metrics_path: row
                .try_get::<Option<String>, _>("metrics_path")
                .map_err(internal)?
                .unwrap_or_default(),
            env: env.into_iter().collect(),
            deployment_id: row
                .try_get::<Option<String>, _>("deployment_id")
                .map_err(internal)?
                .unwrap_or_default(),
            stopped: row
                .try_get::<String, _>("desired_state")
                .map_err(internal)?
                == "stopped",
            restart_seq: row.try_get::<i64, _>("restart_seq").map_err(internal)? as u64,
            mem_limit_mb: row
                .try_get::<Option<i64>, _>("mem_limit_mb")
                .map_err(internal)?
                .unwrap_or_default() as u64,
            cpu_quota_pct: row
                .try_get::<Option<i64>, _>("cpu_quota_pct")
                .map_err(internal)?
                .unwrap_or_default() as u32,
            local_only: row.try_get("local_only").map_err(internal)?,
            strict: row.try_get("strict").map_err(internal)?,
        });
    }
    Ok(PollResponse { apps })
}

async fn load_env(state: &AppState, app_id: &str) -> turaes_core::Result<BTreeMap<String, String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value_enc FROM env_vars WHERE application_id = ?")
            .bind(app_id)
            .fetch_all(&state.pool)
            .await?;
    let mut env = BTreeMap::new();
    for (key, sealed) in rows {
        env.insert(key, state.secrets.open(&sealed)?);
    }
    Ok(env)
}

/// Record an apply result from an agent.
pub async fn report(state: &AppState, req: ReportRequest) -> Result<ReportResponse, Status> {
    let server = authenticate(state, &req.agent_token).await?;
    if req.app_name.is_empty() {
        return Err(Status::invalid_argument("app_name is required"));
    }
    let app: Option<String> =
        sqlx::query_scalar("SELECT id FROM applications WHERE name = ? AND server_id = ?")
            .bind(&req.app_name)
            .bind(&server.id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal)?;
    let Some(app_id) = app else {
        return Err(Status::not_found("no such app on this server"));
    };

    sqlx::query("UPDATE applications SET status = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(&req.status)
        .bind(&app_id)
        .execute(&state.pool)
        .await
        .map_err(internal)?;

    // Health and stop/start reports carry no build and leave the deployment
    // history alone. Older agents name the build but not the deployment.
    if !req.deployment_id.is_empty() || !req.artifact_hash.is_empty() {
        sqlx::query(
            "UPDATE deployments SET status = ?, log = ?, finished_at = datetime('now') \
             WHERE application_id = ? AND id = coalesce(nullif(?, ''), \
              (SELECT id FROM deployments WHERE application_id = ? ORDER BY rowid DESC LIMIT 1))",
        )
        .bind(&req.status)
        .bind(&req.message)
        .bind(&app_id)
        .bind(&req.deployment_id)
        .bind(&app_id)
        .execute(&state.pool)
        .await
        .map_err(internal)?;
    }

    tracing::info!(server = %server.name, app = %req.app_name, status = %req.status, "agent reported");
    // A reported status flips routability (stopped/failed park the host);
    // republish so the proxy follows without waiting for another trigger.
    let _ = refresh_proxy_routes(state).await;
    Ok(ReportResponse { ok: true })
}

/// Validate the join token and issue (or rotate) an agent token.
///
/// The join token is shared by every node, so it must not be enough to take
/// over a name that already has an agent: a bound server only re-registers
/// when the caller presents its current agent token. Unbound rows (created by
/// an operator and not yet joined, or reset by a re-bootstrap) accept the
/// first agent that joins.
pub async fn register(state: &AppState, req: RegisterRequest) -> Result<RegisterResponse, Status> {
    let expected = &state.cfg.agent.join_token;
    if expected.is_empty() {
        return Err(Status::failed_precondition(
            "agent registration is disabled (no join token configured)",
        ));
    }
    if !secrets_equal(&req.join_token, expected) {
        return Err(Status::unauthenticated("invalid join token"));
    }
    if req.name.trim().is_empty() {
        return Err(Status::invalid_argument("name is required"));
    }
    // The address is served to edges as a route backend and used for SSH, so
    // an agent may not write arbitrary text into it.
    if !req.address.is_empty() {
        crate::bootstrap::validate_host("address", &req.address)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
    }

    let token = random_token(32);
    let hash = token_hash(&token);
    let enc = state.secrets.seal(&token).map_err(internal)?;

    let existing: Option<(String, bool, Option<String>)> =
        sqlx::query_as("SELECT id, is_local, agent_token_hash FROM servers WHERE name = ?")
            .bind(&req.name)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal)?;

    let id = if let Some((server_id, is_local, bound_hash)) = existing {
        if is_local {
            return Err(Status::invalid_argument(
                "cannot register an agent as the local server",
            ));
        }
        let rotating = match bound_hash.as_deref() {
            None | Some("") => false,
            Some(bound) => {
                let owns = !req.agent_token.is_empty()
                    && secrets_equal(&token_hash(&req.agent_token), bound);
                if !owns {
                    let _ = crate::audit::record(
                        state,
                        None,
                        None,
                        None,
                        "agent.rebind_refused",
                        Some("server"),
                        Some(&server_id),
                        Some(
                            &serde_json::json!({"name": req.name, "address": req.address})
                                .to_string(),
                        ),
                    )
                    .await;
                    tracing::warn!(server = %req.name, "refused agent registration for an already-bound server");
                    return Err(Status::already_exists(format!(
                        "server '{}' already has a registered agent; re-bootstrap it \
                         (turaes server bootstrap) or run `turaes server reset-agent {}` \
                         to allow a new agent to join",
                        req.name, req.name
                    )));
                }
                true
            }
        };
        // An agent that omits its address keeps the one already on record.
        sqlx::query(
            "UPDATE servers SET address = COALESCE(NULLIF(?, ''), address), status = 'online', \
             last_seen_at = datetime('now'), agent_version = ?, agent_token_hash = ?, \
             agent_token_enc = ? WHERE id = ?",
        )
        .bind(&req.address)
        .bind(&req.version)
        .bind(&hash)
        .bind(&enc)
        .bind(&server_id)
        .execute(&state.pool)
        .await
        .map_err(internal)?;
        let _ = crate::audit::record(
            state,
            None,
            None,
            None,
            if rotating {
                "agent.rotate"
            } else {
                "agent.bind"
            },
            Some("server"),
            Some(&server_id),
            Some(&serde_json::json!({"name": req.name, "address": req.address}).to_string()),
        )
        .await;
        server_id
    } else {
        crate::bootstrap::validate_server_name(&req.name)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO servers \
             (id, name, address, is_local, status, last_seen_at, agent_version, \
              agent_token_hash, agent_token_enc) \
             VALUES (?, ?, ?, 0, 'online', datetime('now'), ?, ?, ?)",
        )
        .bind(&id)
        .bind(&req.name)
        .bind(&req.address)
        .bind(&req.version)
        .bind(&hash)
        .bind(&enc)
        .execute(&state.pool)
        .await
        .map_err(internal)?;
        id
    };

    tracing::info!(server = %req.name, address = %req.address, "agent registered");
    Ok(RegisterResponse {
        server_id: id,
        agent_token: token,
    })
}

/// Drop a server's agent binding so the next `Register` for its name is
/// accepted. Used when an operator re-provisions a node.
pub async fn reset_agent_binding(
    pool: &sqlx::SqlitePool,
    server_id: &str,
) -> turaes_core::Result<bool> {
    let affected = sqlx::query(
        "UPDATE servers SET agent_token_hash = NULL, agent_token_enc = NULL \
         WHERE id = ? AND is_local = 0",
    )
    .bind(server_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected > 0)
}

/// Authenticate a heartbeat by hashed token and refresh last-seen.
pub async fn heartbeat(
    state: &AppState,
    req: HeartbeatRequest,
) -> Result<HeartbeatResponse, Status> {
    if req.agent_token.is_empty() {
        return Err(Status::unauthenticated("missing agent token"));
    }
    let hash = token_hash(&req.agent_token);
    let server: Option<Server> =
        sqlx::query_as::<_, Server>("SELECT * FROM servers WHERE agent_token_hash = ?")
            .bind(&hash)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal)?;
    let Some(server) = server else {
        return Err(Status::unauthenticated("unknown agent token"));
    };
    sqlx::query(
        "UPDATE servers SET status = 'online', last_seen_at = datetime('now') WHERE id = ?",
    )
    .bind(&server.id)
    .execute(&state.pool)
    .await
    .map_err(internal)?;
    Ok(HeartbeatResponse {
        ok: true,
        server_id: server.id,
    })
}

/// Notice a peer that vanished without closing the connection. The wait is long
/// because a backup on a slow line can hold up the answer.
const KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(30);
const KEEPALIVE_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Run the gRPC control server until the process exits.
pub async fn serve(state: AppState) -> turaes_core::Result<()> {
    let grpc = &state.cfg.grpc;
    let addr = format!("{}:{}", grpc.host, grpc.port);
    let socket = addr
        .parse()
        .map_err(|e| turaes_core::Error::Config(format!("invalid gRPC address {addr}: {e}")))?;
    let tls = grpc.tls_enabled();
    // Load TLS material before binding: a bad cert must stop the listener,
    // never fall back to plaintext.
    let tls_cfg = if tls {
        Some(crate::grpc_tls::server_config(
            &grpc.tls_cert,
            &grpc.tls_key,
        )?)
    } else {
        if let Some(warning) = grpc.plaintext_exposure() {
            tracing::warn!("SECURITY: {warning}");
        }
        None
    };
    let router = tonic::transport::Server::builder()
        .http2_keepalive_interval(Some(KEEPALIVE))
        .http2_keepalive_timeout(Some(KEEPALIVE_WAIT))
        .add_service(ControlServer::new(ControlService::new(state)));
    tracing::info!(%addr, tls, "gRPC control listening");
    let result = match tls_cfg {
        Some(cfg) => {
            let listener = tokio::net::TcpListener::bind(socket)
                .await
                .map_err(|e| turaes_core::Error::Config(format!("gRPC bind {addr}: {e}")))?;
            router
                .serve_with_incoming(crate::grpc_tls::incoming(listener, cfg))
                .await
        }
        None => router.serve(socket).await,
    };
    result.map_err(|e| turaes_core::Error::Internal(format!("gRPC server: {e}")))
}

/// Dial the control plane. `https://` endpoints use TLS, trusting the public
/// web PKI plus `ca_path` (a PEM bundle, for a private or self-signed CA).
pub async fn connect(
    url: &str,
    ca_path: Option<&str>,
) -> turaes_core::Result<pb::control_client::ControlClient<tonic::transport::Channel>> {
    use tonic::transport::Endpoint;

    let fail = |e: &dyn std::fmt::Display| {
        turaes_core::Error::Internal(format!("failed to connect to {url}: {e}"))
    };
    let endpoint = Endpoint::from_shared(url.to_string())
        .map_err(|e| fail(&e))?
        .http2_keep_alive_interval(KEEPALIVE)
        .keep_alive_timeout(KEEPALIVE_WAIT);
    let ca_path = ca_path.filter(|p| !p.is_empty());
    let channel = if url.starts_with("https://") {
        let cfg = crate::grpc_tls::client_config(ca_path)?;
        endpoint
            .connect_with_connector(crate::grpc_tls::connector(cfg))
            .await
            .map_err(|e| fail(&e))?
    } else {
        if ca_path.is_some() {
            tracing::warn!(%url, "TURAES_CONTROL_CA is set but the control URL is not https://; ignoring it");
        }
        endpoint.connect().await.map_err(|e| fail(&e))?
    };
    Ok(pb::control_client::ControlClient::new(channel))
}
