//! Deploys new builds of apps that follow a build store (see `builds.rs`).
//!
//! The control plane asks; nothing has to reach it. Each build gets one
//! attempt. If a worker reports that it does not come up, the build that ran
//! before is deployed again. A local app needs no such step: its old slot keeps
//! serving when a deploy fails.

use std::time::Duration;

use turaes_core::db::Pool;
use turaes_core::models::Application;
use turaes_core::{Error, Result};

use crate::audit;
use crate::builds::Build;
use crate::deploy::{queue_hash, Label};
use crate::state::AppState;
use crate::store_admin::Admin;

const INTERVAL: Duration = Duration::from_secs(60);
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long a worker may take to report. A worker that is offline deploys the
/// build when it is back, so silence is not a failure.
const REPORT_POLLS: u32 = 150;
const REPORT_EVERY: Duration = Duration::from_secs(2);

/// What an app follows and how the last check went.
#[derive(Debug, sqlx::FromRow, serde::Serialize)]
pub struct Follows {
    pub url: String,
    /// Newest build already handled, whether or not it worked.
    pub last_number: i64,
    pub last_result: Option<String>,
    pub checked_at: Option<String>,
}

/// `None` when the app does not follow a build store.
pub async fn status(pool: &Pool, app_id: &str) -> Result<Option<Follows>> {
    Ok(sqlx::query_as(
        "SELECT url, last_number, last_result, checked_at FROM build_sources \
         WHERE application_id = ?",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?)
}

/// Hash of the build in use: the newest that did not fail, or the newest at
/// all if every one did.
pub async fn deployed(pool: &Pool, app_id: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT artifact_hash FROM deployments \
         WHERE application_id = ? AND artifact_hash IS NOT NULL \
         ORDER BY status = 'failed', rowid DESC LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?)
}

/// Check every followed app about once a minute, forever.
pub async fn run(state: AppState) {
    loop {
        match apps(&state).await {
            Ok(ids) => {
                let state = &state;
                let checks = ids.iter().map(|id| async move {
                    if let Err(e) = check(state, id).await {
                        tracing::warn!(app = %id, error = %e, "checking for a new build failed");
                        note(state, id, &format!("check failed: {e}")).await;
                    }
                });
                futures::future::join_all(checks).await;
            }
            Err(e) => tracing::warn!(error = %e, "cannot list followed apps"),
        }
        tokio::time::sleep(INTERVAL).await;
    }
}

async fn apps(state: &AppState) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT application_id FROM build_sources")
            .fetch_all(&state.pool)
            .await?,
    )
}

async fn note(state: &AppState, app_id: &str, result: &str) {
    let saved = sqlx::query(
        "UPDATE build_sources SET last_result = ?, checked_at = datetime('now') \
         WHERE application_id = ?",
    )
    .bind(result)
    .bind(app_id)
    .execute(&state.pool)
    .await;
    if let Err(e) = saved {
        tracing::warn!(error = %e, "cannot record the build check");
    }
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        // The token is for this host only.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(failed)
}

/// Deploy the newest build of one app unless it was handled before.
pub async fn check(state: &AppState, app_id: &str) -> Result<()> {
    let (url, token, last): (String, String, i64) = sqlx::query_as(
        "SELECT url, token_enc, last_number FROM build_sources WHERE application_id = ?",
    )
    .bind(app_id)
    .fetch_one(&state.pool)
    .await?;
    let token = state.secrets.open(&token)?;
    let app = sqlx::query_as::<_, Application>("SELECT * FROM applications WHERE id = ?")
        .bind(app_id)
        .fetch_one(&state.pool)
        .await?;
    let current = deployed(&state.pool, app_id).await?;
    // A build must not start an app someone stopped. It waits for the start.
    if app.desired_state == "stopped" && current.is_some() {
        return Ok(());
    }

    let resp = client()?
        .get(format!("{url}/v1/{}/latest", app.name))
        .bearer_auth(&token)
        .timeout(CALL_TIMEOUT)
        .send()
        .await
        .map_err(failed)?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        note(state, app_id, "no builds yet").await;
        return Ok(());
    }
    let build: Build = resp
        .error_for_status()
        .map_err(failed)?
        .json()
        .await
        .map_err(failed)?;
    if build.number <= last {
        sqlx::query(
            "UPDATE build_sources SET checked_at = datetime('now') WHERE application_id = ?",
        )
        .bind(app_id)
        .execute(&state.pool)
        .await?;
        return Ok(());
    }

    if !state.artifacts.has(&build.sha256) {
        let file = format!("{url}/v1/{}/files/{}", app.name, build.sha256);
        let (artifacts, sha256) = (state.artifacts.clone(), build.sha256.clone());
        crate::quiet::run(move || async move {
            let mut resp = client()?
                .get(file)
                .bearer_auth(&token)
                .timeout(DOWNLOAD_TIMEOUT)
                .send()
                .await
                .map_err(failed)?
                .error_for_status()
                .map_err(failed)?;
            // Kept only if it hashes to the announced value.
            let mut pending = artifacts.begin_verified(&sha256).await?;
            while let Some(chunk) = resp.chunk().await.map_err(failed)? {
                pending.write(&chunk).await?;
            }
            pending.commit().await
        })
        .await?;
    }

    // Before deploying, so a build that breaks is not tried every minute.
    sqlx::query("UPDATE build_sources SET last_number = ? WHERE application_id = ?")
        .bind(build.number)
        .bind(app_id)
        .execute(&state.pool)
        .await?;
    let hash = format!("sha256:{}", build.sha256);
    let short = build.commit.get(..7).unwrap_or(&build.commit);
    let label = format!("build {} ({short})", build.number);
    if current.as_deref() == Some(hash.as_str()) {
        note(state, app_id, &format!("{label} is already deployed")).await;
        return Ok(());
    }
    tracing::info!(app = %app.name, build = build.number, commit = %build.commit, "deploying a new build");
    let status = match deploy(state, &app, &hash, Some(&label), "app.deploy").await {
        Ok(status) => status,
        Err(e) => {
            note(state, app_id, &format!("{label} failed: {e}")).await;
            return Ok(());
        }
    };
    let result = match (status.as_str(), &current) {
        ("failed", Some(previous)) if app.server_id != "local" => {
            tracing::warn!(app = %app.name, build = build.number, "build did not come up; rolling back");
            let back = deploy(state, &app, previous, None, "app.rollback").await?;
            format!("{label} did not come up; went back to the previous build ({back})")
        }
        (status, _) => format!("{label}: {status}"),
    };
    note(state, app_id, &result).await;
    Ok(())
}

fn failed(e: reqwest::Error) -> Error {
    Error::Internal(format!("build store: {e}"))
}

/// Deploy and wait for the outcome: `running`, `failed`, or `queued` while the
/// worker is silent.
async fn deploy(
    state: &AppState,
    app: &Application,
    hash: &str,
    label: Option<&str>,
    action: &str,
) -> Result<String> {
    if !crate::remote::ensure_local(state, hash).await? {
        return Err(Error::NotFound(format!("build {hash} is not in the store")));
    }
    let named = Label {
        version: label,
        ..Label::default()
    };
    let id = queue_hash(state, app, hash, named).await?;
    audit::record(
        state,
        Some(&app.org_id),
        None,
        Some(&app.id),
        action,
        Some("deployment"),
        Some(&id),
        Some(&serde_json::json!({"artifact": hash, "version": label, "via": "builds"}).to_string()),
    )
    .await?;
    if app.server_id == "local" {
        return match crate::reconcile::wait(state, &id).await {
            Ok(_) => Ok("running".into()),
            Err(Error::Conflict(_)) => Ok("replaced by a newer deploy".into()),
            Err(e) => Err(e),
        };
    }
    let mut status = String::new();
    for _ in 0..REPORT_POLLS {
        status = sqlx::query_scalar("SELECT status FROM deployments WHERE id = ?")
            .bind(&id)
            .fetch_one(&state.pool)
            .await?;
        if status != "queued" {
            break;
        }
        tokio::time::sleep(REPORT_EVERY).await;
    }
    Ok(status)
}

/// A build store to follow, as sent by the dashboard or the CLI.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Source {
    pub url: String,
    /// Read token. May be left out for a store another app already follows.
    pub token: Option<String>,
    /// Workflow the store should take builds from. May be left out when the
    /// store already knows the app.
    pub repo: Option<crate::builds::Source>,
    /// Admin key of the store. May be left out once it is saved.
    pub admin_token: Option<String>,
}

/// A checked [`Source`]: normalized URL and sealed token.
#[derive(Debug)]
pub struct Checked {
    pub url: String,
    token_enc: String,
    /// The workflow to allow at the store, unless it already is.
    allow: Option<crate::builds::Source>,
    /// A key the store accepted.
    admin: Option<Admin>,
}

impl Checked {
    /// Tell the store, before the app relies on it. Returns whether the store
    /// dropped the app's builds.
    pub async fn allow(&self, state: &AppState, app: &str) -> Result<bool> {
        let Some(admin) = &self.admin else {
            return Ok(false);
        };
        let reset = match &self.allow {
            Some(source) => admin.allow(app, source).await?,
            None => false,
        };
        admin.save(state).await?;
        Ok(reset)
    }

    pub fn repo(&self) -> Option<&crate::builds::Source> {
        self.allow.as_ref()
    }
}

/// Check a source for `app` before anything is written. A `new` app may not
/// take over a name the store already uses for another repository.
pub async fn resolve(state: &AppState, app: &str, source: &Source, new: bool) -> Result<Checked> {
    let refuse = |field: &str, detail: &str| Error::FieldValidation {
        field: field.into(),
        detail: detail.into(),
    };
    let url = source.url.trim().trim_end_matches('/');
    let plain = reqwest::Url::parse(url).is_ok_and(|u| {
        // Tests run their store on loopback.
        (u.scheme() == "https" || cfg!(test) && u.host_str() == Some("127.0.0.1"))
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none()
    });
    if !plain {
        return Err(refuse(
            "builds_url",
            "must be a plain https:// address of a build store",
        ));
    }
    let token = source.token.as_deref().map(str::trim).unwrap_or_default();
    let token_enc = if token.is_empty() {
        sqlx::query_scalar("SELECT token_enc FROM build_sources WHERE url = ? LIMIT 1")
            .bind(url)
            .fetch_optional(&state.pool)
            .await?
            .ok_or_else(|| {
                refuse(
                    "builds_token",
                    "is required, because no other app follows this store yet",
                )
            })?
    } else {
        state.secrets.seal(token)?
    };
    let given = source.admin_token.as_deref().map(str::trim);
    let admin = match given.filter(|t| !t.is_empty()) {
        Some(token) => Some(Admin::new(url, token)),
        None => Admin::saved(state, url).await?,
    };
    let repo = source.repo.as_ref().map(|r| r.checked()).transpose()?;
    let allow = match (repo, &admin) {
        (None, None) => None,
        (Some(_), None) => {
            return Err(refuse(
                "builds_admin_token",
                "is required the first time, to change who may upload",
            ))
        }
        (None, Some(admin)) => {
            if !admin.list().await?.contains_key(app) {
                return Err(refuse(
                    "builds_repo",
                    "is required, because the store does not know this app yet",
                ));
            }
            None
        }
        (Some(repo), Some(admin)) => {
            let known = admin.list().await?.remove(app);
            match known {
                // Nothing to change; a fixed entry could not be anyway.
                Some(known) if known.source == repo => None,
                Some(known) if new => {
                    return Err(refuse(
                        "builds_repo",
                        &format!(
                            "the store already takes builds of '{app}' from {}; choose another app name or that repository",
                            known.source.repo
                        ),
                    ))
                }
                _ => Some(repo),
            }
        }
    };
    Ok(Checked {
        url: url.to_string(),
        token_enc,
        allow,
        admin,
    })
}

/// Store a checked source. Another store starts over at its newest build.
pub async fn save(conn: &mut sqlx::SqliteConnection, app_id: &str, source: &Checked) -> Result<()> {
    sqlx::query(
        "INSERT INTO build_sources (application_id, url, token_enc) VALUES (?, ?, ?) \
         ON CONFLICT(application_id) DO UPDATE SET \
         last_number = CASE WHEN url = excluded.url THEN last_number ELSE 0 END, \
         url = excluded.url, token_enc = excluded.token_enc",
    )
    .bind(app_id)
    .bind(&source.url)
    .bind(&source.token_enc)
    .execute(conn)
    .await?;
    Ok(())
}

/// Make an app follow a build store, starting with its newest build.
pub async fn set(state: &AppState, app: &Application, source: &Source) -> Result<()> {
    if app.kind != "service" || app.command.is_some() {
        return Err(Error::BadRequest(
            "only web services that run a prebuilt binary can follow builds".into(),
        ));
    }
    let source = resolve(state, &app.name, source, false).await?;
    let reset = source.allow(state, &app.name).await?;
    save(&mut *state.pool.acquire().await?, &app.id, &source).await?;
    if reset {
        // The new workflow's builds start at 1 again.
        sqlx::query("UPDATE build_sources SET last_number = 0 WHERE application_id = ?")
            .bind(&app.id)
            .execute(&state.pool)
            .await?;
    }
    Ok(())
}

/// Stop following. The app keeps running the build it has.
pub async fn unset(state: &AppState, app_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM build_sources WHERE application_id = ?")
        .bind(app_id)
        .execute(&state.pool)
        .await?;
    Ok(())
}

/// Stores already in use, whose token need not be entered again.
pub async fn stores(pool: &Pool) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT DISTINCT url FROM build_sources ORDER BY url")
            .fetch_all(pool)
            .await?,
    )
}
