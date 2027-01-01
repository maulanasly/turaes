//! The nginx sites of a server, as its agent reports them (see `sites.rs`).

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use turaes_core::db::Pool;
use turaes_core::{Error, Result};

use crate::authz::{self, CurrentUser};
use crate::grpc::pb;
use crate::routes::servers::fetch_server;
use crate::state::AppState;

const MAX_SITES: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Site {
    pub domain: String,
    pub file: String,
    /// `None` for redirects and plain files.
    pub port: Option<u32>,
    pub https: bool,
    pub cert_expires_at: Option<String>,
}

/// An app on the server that a site belongs to.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
struct App {
    id: String,
    name: String,
    #[serde(skip)]
    port: i64,
    /// State of its web address when turaes manages it.
    #[serde(skip)]
    web: Option<String>,
}

pub(crate) async fn record(pool: &Pool, server_id: &str, report: pb::SitesReport) -> Result<()> {
    if report.sites.len() > MAX_SITES {
        return Err(Error::BadRequest("too many sites".into()));
    }
    let short = |text: String| -> String { text.chars().take(500).collect() };
    let sites: Vec<Site> = report
        .sites
        .into_iter()
        .map(|s| Site {
            domain: short(s.domain),
            file: short(s.file),
            port: Some(s.port).filter(|p| *p > 0),
            https: s.https,
            cert_expires_at: Some(short(s.cert_expires_at)).filter(|d| !d.is_empty()),
        })
        .collect();
    let list =
        serde_json::to_string(&sites).map_err(|e| Error::Internal(format!("site list: {e}")))?;
    let error = short(report.error);
    // A broken nginx keeps serving what it loaded last, so that list stays.
    sqlx::query(
        "INSERT INTO server_sites (server_id, sites, error) VALUES (?, ?, ?) \
         ON CONFLICT(server_id) DO UPDATE SET error = excluded.error, \
         sites = CASE WHEN excluded.error = '' THEN excluded.sites ELSE sites END, \
         checked_at = datetime('now')",
    )
    .bind(server_id)
    .bind(list)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// `GET /api/v1/servers/{id}/sites`
pub async fn list(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    authz::require_operator(&user)?;
    fetch_server(&state, &id).await?;
    let row: Option<(String, String, String)> =
        sqlx::query_as("SELECT sites, error, checked_at FROM server_sites WHERE server_id = ?")
            .bind(&id)
            .fetch_optional(&state.pool)
            .await?;
    let Some((sites, error, checked_at)) = row else {
        return Ok(Json(
            serde_json::json!({ "sites": [], "error": "", "checked_at": null }),
        ));
    };
    let sites: Vec<Site> = serde_json::from_str(&sites).unwrap_or_default();
    let apps: Vec<App> = sqlx::query_as(
        "SELECT a.id, a.name, a.port, w.state AS web FROM applications a \
         LEFT JOIN web_addresses w ON w.application_id = a.id WHERE a.server_id = ?",
    )
    .bind(&id)
    .fetch_all(&state.pool)
    .await?;
    let by_file: HashMap<String, &App> = apps
        .iter()
        .filter(|a| a.web.is_some())
        .map(|a| (format!("turaes-app-{}.conf", a.name), a))
        .collect();
    let rows: Vec<serde_json::Value> = sites
        .iter()
        .map(|site| {
            let file = site.file.rsplit('/').next().unwrap_or_default();
            let owner = by_file.get(file).copied();
            let app = owner.or_else(|| {
                let port = i64::from(site.port?);
                apps.iter().find(|a| a.port == port)
            });
            serde_json::json!({
                "domain": site.domain,
                "file": site.file,
                "port": site.port,
                "https": site.https,
                "cert_expires_at": site.cert_expires_at,
                "app": app,
                "managed": owner.is_some(),
                "changed": owner.is_some_and(|a| a.web.as_deref() == Some("changed")),
            })
        })
        .collect();
    Ok(Json(
        serde_json::json!({ "sites": rows, "error": error, "checked_at": checked_at }),
    ))
}

/// Certificates that end within `days`: server id, server name, domain, date.
pub(crate) async fn expiring(
    pool: &Pool,
    days: i64,
) -> Result<Vec<(String, String, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT s.id, s.name, json_extract(j.value, '$.domain') AS domain, \
         json_extract(j.value, '$.cert_expires_at') AS ends \
         FROM server_sites r JOIN servers s ON s.id = r.server_id, json_each(r.sites) j \
         WHERE ends IS NOT NULL AND ends < datetime('now', ?) ORDER BY ends, domain",
    )
    .bind(format!("+{days} days"))
    .fetch_all(pool)
    .await?)
}
