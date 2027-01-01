//! Web address of an app: the node's agent sets up nginx and a certificate
//! for its domains (see `web.rs` for the node side).
//!
//! Operators only: it publishes a site on a shared server.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use turaes_core::db::Pool;
use turaes_core::models::Application;
use turaes_core::{Error, Result};

use crate::audit;
use crate::authz::{self, CurrentUser, Role};
use crate::grpc::pb;
use crate::routes::apps::fetch_org_app;
use crate::state::AppState;

const DEFAULT_BODY_MB: i64 = 10;
/// A site file is about 2 KiB; the rest is room for long alias lists.
const MAX_CONFIG: usize = 64 * 1024;

/// Settings of a managed web address.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Settings {
    /// Largest upload in MiB (default 10).
    pub max_body_mb: Option<i64>,
}

/// A managed web address as the dashboard shows it.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct WebAddress {
    pub max_body_mb: i64,
    pub state: String,
    pub message: String,
    pub cert_expires_at: Option<String>,
    pub config: Option<String>,
    /// `None` until the agent reports for the first time.
    pub checked_at: Option<String>,
}

fn refuse(field: &str, detail: &str) -> Error {
    Error::FieldValidation {
        field: field.into(),
        detail: detail.into(),
    }
}

pub(crate) fn require_operator(user: &CurrentUser) -> Result<()> {
    if user.is_operator() {
        return Ok(());
    }
    Err(Error::Forbidden(
        "web addresses set up by turaes are restricted to platform operators".into(),
    ))
}

/// Whether turaes can set up an address for such an app; returns the limit.
pub(crate) fn check(
    settings: &Settings,
    kind: &str,
    server_id: &str,
    domain: Option<&str>,
) -> Result<i64> {
    if kind == "worker" {
        return Err(refuse("web", "background workers have no web address"));
    }
    if server_id == "local" {
        return Err(refuse(
            "web",
            "only works for apps on a server with an agent, not on turaes' own server",
        ));
    }
    let domain = domain.map(str::trim).unwrap_or_default();
    if domain.is_empty() {
        return Err(refuse("domain", "is required to set up a web address"));
    }
    if domain.contains('_') {
        return Err(refuse("domain", "cannot contain '_' in a certificate"));
    }
    let max_body_mb = settings.max_body_mb.unwrap_or(DEFAULT_BODY_MB);
    if !(1..=1024).contains(&max_body_mb) {
        return Err(refuse("max_body_mb", "must be from 1 to 1024"));
    }
    Ok(max_body_mb)
}

pub(crate) async fn save(
    conn: &mut sqlx::SqliteConnection,
    app_id: &str,
    max_body_mb: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO web_addresses (application_id, max_body_mb) VALUES (?, ?) \
         ON CONFLICT(application_id) DO UPDATE SET max_body_mb = excluded.max_body_mb",
    )
    .bind(app_id)
    .bind(max_body_mb)
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) async fn status(pool: &Pool, app_id: &str) -> Result<Option<WebAddress>> {
    Ok(sqlx::query_as(
        "SELECT max_body_mb, state, message, cert_expires_at, config, checked_at \
         FROM web_addresses WHERE application_id = ?",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?)
}

/// The domains of a managed app decide what its server publishes, so only an
/// operator may change them. Returns whether the app is managed.
pub(crate) async fn guard_domains(pool: &Pool, user: &CurrentUser, app_id: &str) -> Result<bool> {
    let managed = status(pool, app_id).await?.is_some();
    if managed {
        require_operator(user)?;
    }
    Ok(managed)
}

/// Checks for an edit of a managed app.
pub(crate) async fn guard_update(
    pool: &Pool,
    user: &CurrentUser,
    app: &Application,
    server_id: &str,
    domain: Option<&str>,
) -> Result<()> {
    let clean = |d: Option<&str>| d.map(str::trim).unwrap_or_default().to_string();
    let same_domain = clean(domain) == clean(app.domain.as_deref());
    if same_domain && server_id == app.server_id {
        return Ok(());
    }
    if status(pool, &app.id).await?.is_none() {
        return Ok(());
    }
    if server_id != app.server_id {
        return Err(refuse(
            "server_id",
            "turaes manages this app's web address here; turn that off under Web address before moving it",
        ));
    }
    require_operator(user)?;
    if clean(domain).is_empty() {
        return Err(refuse(
            "domain",
            "turaes manages this web address; turn that off under Web address first",
        ));
    }
    check(&Settings::default(), &app.kind, server_id, domain)?;
    Ok(())
}

/// The old report no longer describes what is wanted.
pub(crate) async fn mark_changed(pool: &Pool, app_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE web_addresses SET state = 'working', message = 'The server picks up the change.' \
         WHERE application_id = ?",
    )
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// What the agent of `server_id` should serve for an app, if anything.
pub(crate) async fn wanted(
    pool: &Pool,
    app_id: &str,
    server_id: &str,
) -> Result<Option<pb::WebAddress>> {
    let row: Option<(Option<String>, i64, i64)> = sqlx::query_as(
        "SELECT a.domain, w.max_body_mb, w.attempt FROM web_addresses w \
         JOIN applications a ON a.id = w.application_id WHERE a.id = ? AND a.server_id = ?",
    )
    .bind(app_id)
    .bind(server_id)
    .fetch_optional(pool)
    .await?;
    let Some((domain, max_body_mb, attempt)) = row else {
        return Ok(None);
    };
    let aliases: Vec<String> =
        sqlx::query_scalar("SELECT domain FROM domains WHERE application_id = ? ORDER BY domain")
            .bind(app_id)
            .fetch_all(pool)
            .await?;
    Ok(Some(pb::WebAddress {
        domains: domain
            .into_iter()
            .filter(|d| !d.is_empty())
            .chain(aliases)
            .collect(),
        max_body_mb: max_body_mb as u32,
        attempt: attempt as u64,
    }))
}

/// Store an agent's report. Returns false when the app is not managed (any
/// more), which is normal right after turning it off.
pub(crate) async fn record(pool: &Pool, server_id: &str, report: pb::WebReport) -> Result<bool> {
    const STATES: [&str; 6] = ["waiting", "dns", "working", "live", "failed", "changed"];
    if !STATES.contains(&report.state.as_str()) || report.config.len() > MAX_CONFIG {
        return Err(Error::BadRequest("invalid web address report".into()));
    }
    let message: String = report.message.chars().take(1000).collect();
    let rows = sqlx::query(
        "UPDATE web_addresses SET state = ?, message = ?, cert_expires_at = nullif(?, ''), \
         config = nullif(?, ''), checked_at = datetime('now') WHERE application_id = \
         (SELECT id FROM applications WHERE name = ? AND server_id = ?)",
    )
    .bind(&report.state)
    .bind(message)
    .bind(&report.cert_expires_at)
    .bind(&report.config)
    .bind(&report.app_name)
    .bind(server_id)
    .execute(pool)
    .await?;
    Ok(rows.rows_affected() > 0)
}

/// `PUT /api/v1/orgs/{org}/apps/{id}/web`: let turaes manage the address.
pub async fn put(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    Json(settings): Json<Settings>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    let limit = check(&settings, &app.kind, &app.server_id, app.domain.as_deref())?;
    save(&mut *state.pool.acquire().await?, &id, limit).await?;
    let meta = serde_json::json!({ "domain": app.domain, "max_body_mb": limit });
    audited(&state, &org_id, &user, &id, "web.enable", Some(meta)).await?;
    Ok(Json(
        serde_json::json!({ "web": status(&state.pool, &id).await? }),
    ))
}

/// `DELETE /api/v1/orgs/{org}/apps/{id}/web`: the agent removes its nginx file
/// and certificate.
pub async fn delete(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    sqlx::query("DELETE FROM web_addresses WHERE application_id = ?")
        .bind(&id)
        .execute(&state.pool)
        .await?;
    let meta = serde_json::json!({ "domain": app.domain });
    audited(&state, &org_id, &user, &id, "web.disable", Some(meta)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/orgs/{org}/apps/{id}/web/retry`: try now, and replace a file
/// that was edited by hand.
pub async fn retry(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    let rows =
        sqlx::query("UPDATE web_addresses SET attempt = attempt + 1 WHERE application_id = ?")
            .bind(&id)
            .execute(&state.pool)
            .await?;
    if rows.rows_affected() == 0 {
        return Err(Error::NotFound(
            "turaes does not manage this web address".into(),
        ));
    }
    mark_changed(&state.pool, &id).await?;
    audited(&state, &org_id, &user, &id, "web.retry", None).await?;
    Ok(Json(
        serde_json::json!({ "web": status(&state.pool, &id).await? }),
    ))
}

async fn audited(
    state: &AppState,
    org_id: &str,
    user: &CurrentUser,
    app_id: &str,
    action: &str,
    meta: Option<serde_json::Value>,
) -> Result<()> {
    audit::record(
        state,
        Some(org_id),
        Some(user),
        Some(app_id),
        action,
        Some("application"),
        Some(app_id),
        meta.map(|m| m.to_string()).as_deref(),
    )
    .await
}
