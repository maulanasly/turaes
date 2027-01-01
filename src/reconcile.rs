//! Carries out what was asked of the apps on this host: queued deploys, due
//! drains, and stop, start, restart and remove.
//!
//! Whoever wants a deploy adds a `queued` row and waits for it; the other
//! actions are noted on the app. One process per
//! database does the work: the one holding an exclusive lock on a file next to
//! the database. That is normally the server. When nobody holds it, the waiting
//! process takes it, so `turaes app deploy` works without a server. The kernel
//! releases the lock when the holder dies, and the next holder finishes what
//! was interrupted.

use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::task::JoinSet;

use turaes_core::config::Config;
use turaes_core::{Error, Result};
use turaes_runtime::{DeployOutcome, RunState};

use crate::deploy;
use crate::state::AppState;

/// How soon a job queued by another process, or a due drain, is noticed.
const INTERVAL: Duration = Duration::from_secs(1);
const WAIT_POLL: Duration = Duration::from_millis(100);
/// An interrupted deploy is tried again once. One that is cut off every time
/// may be what takes turaes down.
const MAX_ATTEMPTS: i64 = 2;

/// Take the lock, or `None` while another process (or task) has it.
fn try_lock(cfg: &Config) -> Result<Option<File>> {
    let mut path = crate::backup::db_path(&cfg.database.url)?.into_os_string();
    path.push(".reconcile.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    // Another user who can open the file can also lock it, and stop all deploys.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Do the work for as long as the server runs.
pub async fn run(state: AppState) {
    let _lock = loop {
        match try_lock(&state.cfg) {
            Ok(Some(lock)) => break lock,
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "cannot lock the deploy queue"),
        }
        tokio::time::sleep(INTERVAL).await;
    };
    if let Err(e) = state.artifacts.private_dir().await {
        tracing::warn!(error = %e, "cannot close the artifact store to other users");
    }
    if let Err(e) = deploy::restrict_installed(&state).await {
        tracing::warn!(error = %e, "cannot close installed builds to other users");
    }
    // Only now: before, an unfinished deploy could be another process's.
    recover(&state, None).await;
    if let Err(e) = deploy::stop_inactive_slots(&state).await {
        tracing::warn!(error = %e, "stopping inactive slots failed");
    }
    work(&state, None).await;
}

/// What a process working only for itself waits for.
#[derive(Clone)]
enum Goal {
    /// This deployment is finished and the slot it replaced is stopped.
    Deployment(String),
    /// Nothing is asked of this app any more.
    Action(String),
}

/// Run jobs, one at a time per app, until the goal is reached if there is one.
async fn work(state: &AppState, until: Option<Goal>) {
    let mut jobs: JoinSet<Result<()>> = JoinSet::new();
    let mut busy: HashMap<tokio::task::Id, String> = HashMap::new();
    loop {
        let leaving = match &until {
            Some(goal) => reached(state, goal).await.unwrap_or_else(|e| {
                tracing::warn!(error = %e, "cannot read the deploy queue");
                false
            }),
            None => false,
        };
        if leaving && jobs.is_empty() {
            return;
        }
        if !leaving {
            match due(state).await {
                Ok(ids) => {
                    for id in ids {
                        if busy.values().any(|b| *b == id) {
                            continue;
                        }
                        let (state, app_id) = (state.clone(), id.clone());
                        let task = jobs.spawn(async move { step(&state, &app_id).await });
                        busy.insert(task.id(), id);
                    }
                }
                Err(e) => tracing::warn!(error = %e, "cannot read the deploy queue"),
            }
        }
        tokio::select! {
            Some(ended) = jobs.join_next_with_id() => {
                let (task, error) = match ended {
                    Ok((task, Ok(()))) => (task, None),
                    Ok((task, Err(e))) => (task, Some(e.to_string())),
                    Err(e) => (e.id(), Some(e.to_string())),
                };
                if error.is_some() && state.cut_off.load(Ordering::Relaxed) {
                    // Left for the next start; its app stays busy until then.
                    continue;
                }
                let app_id = busy.remove(&task);
                if let (Some(app_id), Some(error)) = (app_id, error) {
                    tracing::error!(app = %app_id, %error, "deploy job broke off");
                    recover(state, Some(&app_id)).await;
                    // Whatever broke it may need a moment.
                    tokio::time::sleep(INTERVAL).await;
                }
            }
            () = state.queue_changed.notified() => {}
            () = tokio::time::sleep(INTERVAL) => {}
        }
    }
}

/// Local apps with something to do now.
async fn due(state: &AppState) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT a.id FROM applications a WHERE a.server_id = 'local' \
         AND (a.drain_at <= datetime('now') OR a.action IS NOT NULL OR EXISTS \
              (SELECT 1 FROM deployments d WHERE d.application_id = a.id AND d.status = 'queued'))",
    )
    .fetch_all(&state.pool)
    .await?)
}

async fn reached(state: &AppState, goal: &Goal) -> Result<bool> {
    match goal {
        Goal::Deployment(id) => settled(state, id).await,
        Goal::Action(app_id) => {
            let open: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM applications \
                 WHERE id = ? AND server_id = 'local' AND action IS NOT NULL",
            )
            .bind(app_id)
            .fetch_one(&state.pool)
            .await?;
            Ok(open == 0)
        }
    }
}

async fn settled(state: &AppState, dep_id: &str) -> Result<bool> {
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deployments d JOIN applications a ON a.id = d.application_id \
         WHERE d.id = ? AND a.server_id = 'local' \
           AND (d.status IN ('queued', 'installing') OR a.drain_at IS NOT NULL)",
    )
    .bind(dep_id)
    .fetch_one(&state.pool)
    .await?;
    Ok(open == 0)
}

async fn step(state: &AppState, app_id: &str) -> Result<()> {
    // Editing an app and the monitor's restarts act on the same slots.
    let _guard = state.deploy_lock(app_id).await;
    deploy::act(state, app_id).await?;
    if let Some(job) = claim(state, app_id).await? {
        deploy::carry_out(state, app_id, &job).await?;
    }
    deploy::drain(state, app_id).await
}

/// Whether an error only means that turaes is being shut down. systemd signals
/// the whole service, so the commands a job runs die too, possibly before this
/// process has handled its own signal. The caller then records nothing and
/// returns the error.
pub(crate) async fn is_shutdown(state: &AppState) -> bool {
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stopping = state.stopping.load(Ordering::Relaxed);
    if stopping {
        state.cut_off.store(true, Ordering::Relaxed);
    }
    stopping
}

/// Requests must not hold up a shutdown for a job that waits for the next start.
fn refuse_if_cut_off(state: &AppState) -> Result<()> {
    if state.cut_off.load(Ordering::Relaxed) {
        return Err(Error::Internal(
            "turaes is restarting and finishes this afterwards".into(),
        ));
    }
    Ok(())
}

/// A deployment to carry out.
#[derive(Debug, sqlx::FromRow)]
pub struct Job {
    pub id: String,
    pub action: String,
    pub artifact_hash: Option<String>,
}

/// Take the newest queued deploy. Older ones are not worth running: their
/// build would be replaced right away.
async fn claim(state: &AppState, app_id: &str) -> Result<Option<Job>> {
    let mut tx = state.pool.begin().await?;
    let job: Option<Job> = sqlx::query_as(
        "UPDATE deployments SET status = 'installing', attempts = attempts + 1 \
         WHERE rowid = (SELECT max(d.rowid) FROM deployments d \
                        JOIN applications a ON a.id = d.application_id \
                        WHERE d.application_id = ? AND d.status = 'queued' \
                          AND a.server_id = 'local') \
         RETURNING id, action, artifact_hash",
    )
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await?;
    if job.is_some() {
        // Without the hash, like a failed one: it never ran, so it is no build
        // to go back to.
        sqlx::query(
            "UPDATE deployments SET status = 'superseded', artifact_hash = NULL, \
             log = 'replaced by a newer deploy', finished_at = datetime('now') \
             WHERE application_id = ? AND status = 'queued'",
        )
        .bind(app_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(job)
}

/// Queue deploys nobody is working on any more, or give up on them. Only for
/// the lock holder, and only for apps it has no job for.
async fn recover(state: &AppState, app_id: Option<&str>) {
    let result: Result<()> = async {
        let cut_off: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT d.id, d.application_id, d.attempts FROM deployments d \
             JOIN applications a ON a.id = d.application_id \
             WHERE d.status = 'installing' AND a.server_id = 'local' \
               AND (?1 IS NULL OR a.id = ?1)",
        )
        .bind(app_id)
        .fetch_all(&state.pool)
        .await?;
        for (id, app_id, attempts) in cut_off {
            if attempts >= MAX_ATTEMPTS {
                tracing::warn!(app = %app_id, deployment = %id, "deploy interrupted again; giving up");
                let _guard = state.deploy_lock(&app_id).await;
                deploy::abandon(state, &app_id, &id).await?;
            } else {
                tracing::info!(app = %app_id, deployment = %id, "deploy was interrupted; trying again");
                sqlx::query("UPDATE deployments SET status = 'queued' WHERE id = ?")
                    .bind(&id)
                    .execute(&state.pool)
                    .await?;
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::error!(error = %e, "cannot recover interrupted deploys");
    }
}

/// Wait for a queued deploy, doing the work here if no process does. A deploy
/// for a worker server returns at once: its agent reports later.
///
/// Dropping the future does not stop the deploy.
pub async fn wait(state: &AppState, dep_id: &str) -> Result<DeployOutcome> {
    loop {
        if let Some(outcome) = outcome(state, dep_id).await? {
            return outcome;
        }
        refuse_if_cut_off(state)?;
        help(state, Goal::Deployment(dep_id.to_string()))?;
        tokio::time::sleep(WAIT_POLL).await;
    }
}

/// Wait for what [`deploy::request_action`] asked for, and return the app's
/// state. Dropping the future does not stop the action.
pub async fn wait_for_action(
    state: &AppState,
    app_id: &str,
    request: Option<i64>,
) -> Result<RunState> {
    let Some(seq) = request else {
        return Ok(RunState::Unknown);
    };
    loop {
        type Row = (Option<String>, i64, Option<String>);
        let row: Option<Row> = sqlx::query_as(
            "SELECT action, action_seq, action_error FROM applications WHERE id = ?",
        )
        .bind(app_id)
        .fetch_optional(&state.pool)
        .await?;
        match row {
            // Removed, which may be what was asked for.
            None => return Ok(RunState::Stopped),
            Some((_, latest, _)) if latest != seq => {
                return Err(Error::Conflict("replaced by a newer request".into()))
            }
            Some((None, _, Some(error))) => return Err(Error::Internal(error)),
            Some((None, _, None)) => return deploy::observed(state, app_id).await,
            Some((Some(_), ..)) => {}
        }
        refuse_if_cut_off(state)?;
        help(state, Goal::Action(app_id.to_string()))?;
        tokio::time::sleep(WAIT_POLL).await;
    }
}

/// Start doing the work here if no process does.
fn help(state: &AppState, goal: Goal) -> Result<()> {
    if let Ok(working) = state.reconciling.clone().try_lock_owned() {
        if let Some(lock) = try_lock(&state.cfg)? {
            let state = state.clone();
            tokio::spawn(async move {
                let _held = (working, lock);
                recover(&state, None).await;
                work(&state, Some(goal)).await;
            });
        }
    }
    Ok(())
}

/// Whether this process still has to stop what the deployment replaced.
pub async fn is_draining(state: &AppState, dep_id: &str) -> Result<bool> {
    Ok(state.reconciling.try_lock().is_err() && !settled(state, dep_id).await?)
}

/// Let that work end, including the drain. For one-shot commands, which would
/// otherwise exit before the replaced slot is stopped.
pub async fn finish(state: &AppState) {
    let _ = state.reconciling.lock().await;
}

/// How a deployment ended; `None` while it is under way.
async fn outcome(state: &AppState, dep_id: &str) -> Result<Option<Result<DeployOutcome>>> {
    type Row = (String, String, Option<String>, Option<String>, bool, String);
    let row: Option<Row> = sqlx::query_as(
        "SELECT d.application_id, d.status, d.artifact_hash, d.log, d.refused, a.server_id \
         FROM deployments d JOIN applications a ON a.id = d.application_id WHERE d.id = ?",
    )
    .bind(dep_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((app_id, status, hash, log, refused, server_id)) = row else {
        return Err(Error::NotFound("the app was deleted meanwhile".into()));
    };
    let artifact_hash = hash.unwrap_or_default();
    let log = log.unwrap_or_default();
    if server_id != "local" {
        return Ok(Some(Ok(DeployOutcome {
            artifact_hash,
            state: RunState::Unknown,
            log: "queued for agent".into(),
        })));
    }
    Ok(match status.as_str() {
        "queued" | "installing" => None,
        "superseded" => Some(Err(Error::Conflict(log))),
        "failed" if refused => Some(Err(Error::BadRequest(log))),
        "failed" => Some(Err(Error::Internal(log))),
        _ => Some(Ok(DeployOutcome {
            artifact_hash,
            state: deploy::observed(state, &app_id).await?,
            log,
        })),
    })
}
