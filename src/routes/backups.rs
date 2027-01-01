//! Backups of an app's database: settings, what its agent reports, and the
//! copies in R2 (see `app_backup.rs` for the node side).
//!
//! Operators only: a backup holds everything the app knows.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tonic::Status;

use turaes_core::db::Pool;
use turaes_core::{Error, Result};

use crate::app_backup::{recipient, taken_at, Receiver};
use crate::audit;
use crate::authz::{self, CurrentUser, Role};
use crate::grpc::pb;
use crate::r2::R2;
use crate::routes::apps::fetch_org_app;
use crate::schedule::{self, Keep, Schedule};
use crate::state::AppState;

/// Largest accepted copy, compressed.
const MAX_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_COPIES: usize = 2000;
/// A copy should be in R2 by then.
const UPLOAD_LATE: i64 = 6 * 3600;

fn refuse(field: &str, detail: &str) -> Error {
    Error::FieldValidation {
        field: field.into(),
        detail: detail.into(),
    }
}

fn require_operator(user: &CurrentUser) -> Result<()> {
    if user.is_operator() {
        return Ok(());
    }
    Err(Error::Forbidden(
        "app backups are restricted to platform operators".into(),
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub database: String,
    pub schedules: Vec<String>,
    pub time_zone: String,
    pub keep_hours: i64,
    pub keep_days: i64,
    pub offsite: bool,
    pub offsite_days: i64,
    pub offsite_months: i64,
    pub recipient: String,
    pub before_deploy: bool,
    pub late_minutes: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            database: String::new(),
            schedules: vec!["30 2 * * *".into()],
            time_zone: "Asia/Jakarta".into(),
            keep_hours: 24,
            keep_days: 14,
            offsite: true,
            offsite_days: 30,
            offsite_months: 12,
            recipient: String::new(),
            before_deploy: true,
            late_minutes: 60,
        }
    }
}

impl Settings {
    fn checked(mut self, r2: bool) -> Result<Self> {
        for text in self.schedules.iter_mut().chain([
            &mut self.database,
            &mut self.time_zone,
            &mut self.recipient,
        ]) {
            *text = text.trim().to_string();
        }
        self.schedules.retain(|l| !l.is_empty());
        Schedule::parse(&self.schedules, &self.time_zone)?.check(Utc::now())?;
        let name = &self.database;
        if name.len() > 200
            || name.starts_with(['/', '-'])
            || name.contains(['\\', '\0', '\n'])
            || (!name.is_empty() && name.split('/').any(|p| matches!(p, "" | "." | "..")))
        {
            return Err(refuse(
                "database",
                "must be a file inside the app's directory, like data.db",
            ));
        }
        for (field, value, most) in [
            ("keep_hours", self.keep_hours, 24 * 14),
            ("keep_days", self.keep_days, 366),
            ("offsite_days", self.offsite_days, 366),
            ("offsite_months", self.offsite_months, 120),
        ] {
            if !(0..=most).contains(&value) {
                return Err(refuse(field, &format!("must be from 0 to {most}")));
            }
        }
        if !(15..=7 * 24 * 60).contains(&self.late_minutes) {
            return Err(refuse("late_minutes", "must be from 15 to 10080"));
        }
        if self.offsite && !r2 {
            return Err(refuse("offsite", "needs R2, which is not set up on turaes"));
        }
        if !self.recipient.is_empty() && recipient(&self.recipient).is_err() {
            return Err(refuse(
                "recipient",
                if self
                    .recipient
                    .to_ascii_uppercase()
                    .starts_with("AGE-SECRET-KEY")
                {
                    "is the private key; keep that one yourself and enter the public key, which starts with age1"
                } else {
                    "must be an age public key, which starts with age1"
                },
            ));
        }
        Ok(self)
    }
}

#[derive(Debug, sqlx::FromRow)]
struct Row {
    database: String,
    schedules: String,
    time_zone: String,
    keep_hours: i64,
    keep_days: i64,
    offsite: bool,
    offsite_days: i64,
    offsite_months: i64,
    recipient: String,
    before_deploy: bool,
    late_minutes: i64,
    attempt: i64,
    updated_at: i64,
    report: Option<String>,
    reported_at: Option<String>,
}

impl Row {
    fn settings(&self) -> Settings {
        Settings {
            database: self.database.clone(),
            schedules: serde_json::from_str(&self.schedules).unwrap_or_default(),
            time_zone: self.time_zone.clone(),
            keep_hours: self.keep_hours,
            keep_days: self.keep_days,
            offsite: self.offsite,
            offsite_days: self.offsite_days,
            offsite_months: self.offsite_months,
            recipient: self.recipient.clone(),
            before_deploy: self.before_deploy,
            late_minutes: self.late_minutes,
        }
    }

    fn report(&self) -> Report {
        self.report
            .as_deref()
            .and_then(|r| serde_json::from_str(r).ok())
            .unwrap_or_default()
    }
}

const COLUMNS: &str = "database, schedules, time_zone, keep_hours, keep_days, offsite, \
     offsite_days, offsite_months, recipient, before_deploy, late_minutes, attempt, updated_at, \
     report, reported_at";

async fn plan(pool: &Pool, app_id: &str) -> Result<Option<Row>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM backup_plans WHERE application_id = ?"
    )))
    .bind(app_id)
    .fetch_optional(pool)
    .await?)
}

/// What the agent said last.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Report {
    copies: Vec<Copy>,
    last_ok_at: i64,
    error: String,
    error_at: i64,
    upload_error: String,
    attempt: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Copy {
    name: String,
    taken_at: i64,
    reason: String,
    size: u64,
    sent: bool,
    skipped: bool,
}

/// What the agent of `server_id` should back up for an app, if anything.
pub(crate) async fn wanted(
    pool: &Pool,
    app_id: &str,
    server_id: &str,
) -> Result<Option<pb::BackupPlan>> {
    let here: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM applications WHERE id = ? AND server_id = ?")
            .bind(app_id)
            .bind(server_id)
            .fetch_optional(pool)
            .await?;
    let Some(row) = plan(pool, app_id).await?.filter(|_| here.is_some()) else {
        return Ok(None);
    };
    let s = row.settings();
    Ok(Some(pb::BackupPlan {
        database: s.database,
        schedules: s.schedules,
        time_zone: s.time_zone,
        keep_hours: s.keep_hours as u32,
        keep_days: s.keep_days as u32,
        offsite: s.offsite,
        recipient: s.recipient,
        before_deploy: s.before_deploy,
        attempt: row.attempt as u64,
    }))
}

/// Store an agent's report. Returns false when backups are off (by now).
pub(crate) async fn record(pool: &Pool, server_id: &str, report: pb::BackupReport) -> Result<bool> {
    if report.copies.len() > MAX_COPIES {
        return Err(Error::BadRequest("too many copies in one report".into()));
    }
    let short = |text: String| -> String { text.chars().take(1000).collect() };
    let body = Report {
        copies: report
            .copies
            .into_iter()
            .filter(|c| taken_at(&c.name).is_some())
            .map(|c| Copy {
                name: c.name,
                taken_at: c.taken_at,
                reason: short(c.reason),
                size: c.size,
                sent: c.sent,
                skipped: c.skipped,
            })
            .collect(),
        last_ok_at: report.last_ok_at,
        error: short(report.error),
        error_at: report.error_at,
        upload_error: short(report.upload_error),
        attempt: report.attempt,
    };
    let body =
        serde_json::to_string(&body).map_err(|e| Error::Internal(format!("backup report: {e}")))?;
    let rows = sqlx::query(
        "UPDATE backup_plans SET report = ?, reported_at = datetime('now') \
         WHERE application_id = (SELECT id FROM applications WHERE name = ? AND server_id = ?)",
    )
    .bind(body)
    .bind(&report.app_name)
    .bind(server_id)
    .execute(pool)
    .await?;
    Ok(rows.rows_affected() > 0)
}

fn folder(app: &str) -> String {
    format!("apps/{app}/")
}

/// Copies of an app in R2, oldest first.
async fn stored(r2: &R2, app: &str) -> Result<Vec<String>> {
    let mut names = r2.list(&folder(app)).await?;
    names.retain(|n| taken_at(n).is_some());
    names.sort_by_key(|n| taken_at(n));
    Ok(names)
}

/// Deletes a received file, whatever happened to it.
struct Incoming(std::path::PathBuf);

impl Drop for Incoming {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

/// Take one copy from an agent and put it in R2.
///
/// The node may be compromised, so it can only add copies that are newer than
/// all the ones R2 has. It can neither replace nor push out an earlier one.
pub(crate) async fn store(
    state: &AppState,
    server_id: &str,
    first: pb::BackupPart,
    mut parts: tonic::Streaming<pb::BackupPart>,
) -> std::result::Result<(), Status> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT id FROM applications WHERE name = ? AND server_id = ?")
            .bind(&first.app_name)
            .bind(server_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal)?;
    let settings = match row {
        Some((id,)) => plan(&state.pool, &id).await.map_err(internal)?,
        None => None,
    };
    let Some(settings) = settings.map(|r| r.settings()).filter(|s| s.offsite) else {
        return Err(Status::not_found("copies of this app do not go to R2"));
    };
    let r2 = state
        .r2
        .as_ref()
        .ok_or_else(|| Status::unavailable("R2 is not set up on turaes"))?;
    let taken = taken_at(&first.name).ok_or_else(|| Status::invalid_argument("bad copy name"))?;
    if first.name.ends_with(".age") == settings.recipient.is_empty() {
        return Err(Status::unavailable("the encryption setting just changed"));
    }
    if first.size == 0 || first.size > MAX_BYTES {
        return Err(Status::invalid_argument("copies can be up to 1 GiB"));
    }
    if taken > Utc::now() + chrono::Duration::minutes(10) {
        return Err(Status::invalid_argument(
            "the copy is from the future; check the server's clock",
        ));
    }

    // One at a time per app, so the check below holds until the upload ends.
    let _guard = state
        .deploy_lock(&format!("backup:{}", first.app_name))
        .await;
    let key = format!("{}{}", folder(&first.app_name), first.name);
    let names = stored(r2, &first.app_name).await.map_err(internal)?;
    if names.contains(&first.name) {
        // Sent before, but the answer got lost.
        return match r2.size(&key).await.map_err(internal)? {
            Some(size) if size == first.size => Ok(()),
            _ => Err(Status::failed_precondition("another copy has this name")),
        };
    }
    if names.iter().any(|n| taken_at(n) >= Some(taken)) {
        return Err(Status::failed_precondition("R2 already has newer copies"));
    }

    let dir = std::path::Path::new(&state.cfg.backup.dir);
    tokio::fs::create_dir_all(dir).await.map_err(internal)?;
    let file = Incoming(dir.join(format!("incoming-{}", uuid::Uuid::new_v4())));
    let mut out = Receiver::create(&file.0).await.map_err(internal)?;
    while let Some(part) = parts.message().await? {
        if out.write(&part.data).await.map_err(internal)? > first.size {
            return Err(Status::invalid_argument(
                "the copy is larger than announced",
            ));
        }
    }
    let (size, hash) = out.finish().await.map_err(internal)?;
    if size != first.size || hash != first.sha256 {
        return Err(Status::invalid_argument("the copy arrived incomplete"));
    }
    r2.put_file(&key, &file.0, &hash).await.map_err(internal)?;
    tracing::info!(app = %first.app_name, name = %first.name, size, "app backup stored in R2");

    // The copy is safe; a failed cleanup is repeated with the next one.
    if let Err(e) = prune(r2, &first.app_name, &settings).await {
        tracing::warn!(app = %first.app_name, error = %e, "old app backups stay in R2 for now");
    }
    Ok(())
}

async fn prune(r2: &R2, app: &str, settings: &Settings) -> Result<()> {
    let names = stored(r2, app).await?;
    let times: Vec<DateTime<Utc>> = names.iter().filter_map(|n| taken_at(n)).collect();
    let keep = Keep {
        hours: 0,
        days: settings.offsite_days,
        months: settings.offsite_months,
    };
    let tz = schedule::time_zone(&settings.time_zone)?;
    let stays = schedule::keep(&times, Utc::now(), &tz, keep);
    for (name, _) in names.iter().zip(stays).filter(|(_, stays)| !stays) {
        r2.delete(&format!("{}{name}", folder(app))).await?;
    }
    Ok(())
}

/// Download a copy from R2 (`latest` or a name). Returns where it went.
pub(crate) async fn fetch(
    state: &AppState,
    app: &str,
    name: &str,
    to: Option<&std::path::Path>,
) -> Result<std::path::PathBuf> {
    let r2 = configured(state)?;
    let names = stored(r2, app).await?;
    let name = match name {
        "latest" => names.last(),
        name => names.iter().find(|n| *n == name),
    }
    .ok_or_else(|| Error::NotFound(format!("no such copy of '{app}' in R2")))?;
    let to = to.map_or_else(|| name.into(), std::path::Path::to_path_buf);
    if to.exists() {
        return Err(Error::Conflict(format!("{} already exists", to.display())));
    }
    let resp = r2
        .get(&format!("{}{name}", folder(app)))
        .await?
        .ok_or_else(|| Error::NotFound(format!("{name} is not in R2")))?;
    crate::r2::save(resp, &to).await?;
    Ok(to)
}

fn configured(state: &AppState) -> Result<&R2> {
    state
        .r2
        .as_deref()
        .ok_or_else(|| Error::BadRequest("R2 is not set up on turaes".into()))
}

pub(crate) async fn names(state: &AppState, app: &str) -> Result<Vec<String>> {
    stored(configured(state)?, app).await
}

/// Something is wrong with an app's backups.
pub(crate) struct Problem {
    pub app_id: String,
    pub kind: &'static str,
    pub subject: String,
    pub detail: String,
}

/// Apps without a copy when there should be one, and copies stuck on a server.
pub(crate) async fn problems(pool: &Pool, now: DateTime<Utc>) -> Result<Vec<Problem>> {
    let apps: Vec<(String, String)> = sqlx::query_as(
        "SELECT a.id, a.name FROM applications a JOIN backup_plans b ON b.application_id = a.id",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for (app_id, name) in apps {
        let Some(row) = plan(pool, &app_id).await? else {
            continue;
        };
        let (settings, report) = (row.settings(), row.report());
        let since = report.last_ok_at.max(row.updated_at);
        let expected = Schedule::parse(&settings.schedules, &settings.time_zone)
            .ok()
            .and_then(|s| s.next(DateTime::from_timestamp(since, 0)?));
        if let Some(expected) = expected {
            if now - expected > chrono::Duration::minutes(settings.late_minutes) {
                let why = if report.error.is_empty() {
                    "the server did not report one; check that it is online".to_string()
                } else {
                    report.error.clone()
                };
                out.push(Problem {
                    app_id: app_id.clone(),
                    kind: "backup.late",
                    subject: format!("no backup of {name} since the one expected"),
                    detail: why,
                });
            }
        }
        let stuck = report
            .copies
            .iter()
            .any(|c| !c.sent && !c.skipped && now.timestamp() - c.taken_at > UPLOAD_LATE);
        if settings.offsite && stuck && since < now.timestamp() {
            out.push(Problem {
                app_id,
                kind: "backup.offsite",
                subject: format!("backups of {name} do not reach R2"),
                detail: if report.upload_error.is_empty() {
                    "copies are only on the app's server".into()
                } else {
                    report.upload_error.clone()
                },
            });
        }
    }
    Ok(out)
}

fn next_runs(settings: &Settings) -> Vec<i64> {
    Schedule::parse(&settings.schedules, &settings.time_zone)
        .map(|s| s.upcoming(Utc::now(), 3))
        .unwrap_or_default()
        .iter()
        .map(DateTime::timestamp)
        .collect()
}

async fn shown(state: &AppState, app_id: &str) -> Result<serde_json::Value> {
    let r2 = state.r2.is_some();
    let row = plan(&state.pool, app_id).await?;
    let settings = row.as_ref().map_or_else(
        || Settings {
            offsite: r2,
            ..Settings::default()
        },
        Row::settings,
    );
    let pending = row
        .as_ref()
        .is_some_and(|r| r.report().attempt < r.attempt as u64);
    Ok(serde_json::json!({
        "on": row.is_some(),
        "settings": settings,
        "next_runs": next_runs(&settings),
        "report": row.as_ref().filter(|r| r.report.is_some()).map(Row::report),
        "reported_at": row.as_ref().and_then(|r| r.reported_at.clone()),
        "pending": pending,
        "r2": r2,
    }))
}

/// `GET /api/v1/orgs/{org}/apps/{id}/backups`
pub async fn get(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    Ok(Json(shown(&state, &id).await?))
}

/// `PUT /api/v1/orgs/{org}/apps/{id}/backups`: turn on, or change settings.
pub async fn put(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    Json(settings): Json<Settings>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    if app.server_id == "local" || app.kind == "static" {
        return Err(Error::BadRequest(
            "backups only work for apps on a server with an agent".into(),
        ));
    }
    let s = settings.checked(state.r2.is_some())?;
    sqlx::query(
        "INSERT INTO backup_plans (application_id, database, schedules, time_zone, keep_hours, \
         keep_days, offsite, offsite_days, offsite_months, recipient, before_deploy, \
         late_minutes, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, unixepoch()) \
         ON CONFLICT(application_id) DO UPDATE SET database = excluded.database, \
         schedules = excluded.schedules, time_zone = excluded.time_zone, \
         keep_hours = excluded.keep_hours, keep_days = excluded.keep_days, \
         offsite = excluded.offsite, offsite_days = excluded.offsite_days, \
         offsite_months = excluded.offsite_months, recipient = excluded.recipient, \
         before_deploy = excluded.before_deploy, late_minutes = excluded.late_minutes, \
         updated_at = excluded.updated_at",
    )
    .bind(&id)
    .bind(&s.database)
    .bind(serde_json::json!(s.schedules).to_string())
    .bind(&s.time_zone)
    .bind(s.keep_hours)
    .bind(s.keep_days)
    .bind(s.offsite)
    .bind(s.offsite_days)
    .bind(s.offsite_months)
    .bind(&s.recipient)
    .bind(s.before_deploy)
    .bind(s.late_minutes)
    .execute(&state.pool)
    .await?;
    let meta = serde_json::json!(s);
    audited(&state, &org_id, &user, &id, "backup.settings", Some(meta)).await?;
    Ok(Json(shown(&state, &id).await?))
}

/// `DELETE /api/v1/orgs/{org}/apps/{id}/backups`: stop. Copies stay.
pub async fn delete(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    sqlx::query("DELETE FROM backup_plans WHERE application_id = ?")
        .bind(&id)
        .execute(&state.pool)
        .await?;
    audited(&state, &org_id, &user, &id, "backup.off", None).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/orgs/{org}/apps/{id}/backups/run`: back up now.
pub async fn run(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    let rows =
        sqlx::query("UPDATE backup_plans SET attempt = attempt + 1 WHERE application_id = ?")
            .bind(&id)
            .execute(&state.pool)
            .await?;
    if rows.rows_affected() == 0 {
        return Err(Error::NotFound("backups are off for this app".into()));
    }
    audited(&state, &org_id, &user, &id, "backup.run", None).await?;
    Ok(Json(shown(&state, &id).await?))
}

/// `GET /api/v1/orgs/{org}/apps/{id}/backups/offsite`: names of the copies in
/// R2, newest first.
pub async fn offsite(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    let mut names = names(&state, &app.name).await?;
    names.reverse();
    let copies: Vec<_> = names
        .iter()
        .map(|n| serde_json::json!({ "name": n, "taken_at": taken_at(n).map(|t| t.timestamp()) }))
        .collect();
    Ok(Json(serde_json::json!({ "copies": copies })))
}

#[derive(Debug, Deserialize)]
pub struct Preview {
    schedules: Vec<String>,
    time_zone: String,
}

/// `POST /api/v1/orgs/{org}/backups/preview`: the next runs of a schedule.
pub async fn preview(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(org): Path<String>,
    Json(preview): Json<Preview>,
) -> Result<Json<serde_json::Value>> {
    authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    let settings = Settings {
        schedules: preview.schedules,
        time_zone: preview.time_zone,
        offsite: false,
        ..Settings::default()
    }
    .checked(false)?;
    Ok(Json(
        serde_json::json!({ "next_runs": next_runs(&settings) }),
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
