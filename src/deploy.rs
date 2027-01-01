//! Deploys and the lifecycle of installed apps: which blue/green slot runs,
//! cutting over between slots, draining, rollback, stop, start and restart.
//!
//! Deploys are queued here and carried out by the reconciler (`reconcile.rs`).

use std::collections::BTreeMap;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use turaes_core::config::Config;
use turaes_core::models::Application;
use turaes_core::{Error, Result};
use turaes_monitor::health;
use turaes_runtime::proc::ProcRuntime;
use turaes_runtime::systemd::SystemdRuntime;
use turaes_runtime::{AppSpec, DeployOutcome, Deployer, RunState, Runtime, Slot};

use crate::reconcile::{is_shutdown, Job};
use crate::routing::refresh_proxy_routes;
use crate::state::AppState;

/// Assemble the runtime spec for an app (unslotted).
pub fn spec_for(cfg: &Config, app: &Application) -> AppSpec {
    spec_for_slot(cfg, app, None, app.port as u16)
}

/// The slot `active_port` points at, if it names one of the app's own slots.
pub fn active_slot(cfg: &Config, app: &Application) -> Option<Slot> {
    let offset = cfg.runtime.slot_offset as i64;
    match app.active_port {
        Some(ap) if ap == app.port + offset => Some(Slot::B),
        Some(ap) if ap == app.port => Some(Slot::A),
        _ => None,
    }
}

/// The spec for the currently-active slot (for lifecycle: stop/start/restart).
pub fn active_spec(cfg: &Config, app: &Application) -> AppSpec {
    let offset = cfg.runtime.slot_offset as i64;
    let spec = match active_slot(cfg, app) {
        Some(Slot::B) => spec_for_slot(cfg, app, Some(Slot::B), (app.port + offset) as u16),
        Some(Slot::A) => spec_for_slot(cfg, app, Some(Slot::A), app.port as u16),
        // Stale or absent: never fabricate a slot identity from a foreign
        // port. Placement changes reset active_port, so this only meets
        // legacy rows — act on the unslotted unit instead of the wrong slot.
        None => spec_for(cfg, app),
    };
    with_legacy_install_fallback(cfg, spec)
}

/// A slot last deployed before slots had their own binaries still runs the
/// shared legacy file. systemd units keep that path in `ExecStart`, but the
/// proc runtime execs `installed_path` on every start, so point it at the
/// legacy file until the slot's next deploy installs its own.
fn with_legacy_install_fallback(cfg: &Config, mut spec: AppSpec) -> AppSpec {
    if spec.slot.is_some() && !std::path::Path::new(&spec.installed_path).exists() {
        let legacy = installed_path_for(cfg, &spec.name, None);
        if std::path::Path::new(&legacy).exists() {
            spec.installed_path = legacy;
        }
    }
    spec
}

/// Install path for one slot of an app, or the legacy shared path (`None`).
///
/// Each slot owns its file: if both shared one, deploying slot B would swap
/// the code under slot A, and A's next restart (crash, operator, rollback)
/// would come back on the new, possibly bad, build. The separator is a dot
/// because app names cannot contain one: `foo-a` would be the legacy path of an
/// app named `foo-a`, and deploying or deleting `foo` would clobber it.
pub fn installed_path_for(cfg: &Config, name: &str, slot: Option<Slot>) -> String {
    match slot {
        Some(s) => format!("{}/{}.{}", cfg.runtime.bin_dir, name, s.as_str()),
        None => format!("{}/{}", cfg.runtime.bin_dir, name),
    }
}

/// Every path an app may have installed to: both slots plus the legacy
/// unslotted path (pre-slot installs and units not yet redeployed).
pub fn installed_paths(cfg: &Config, name: &str) -> [String; 3] {
    [
        installed_path_for(cfg, name, Some(Slot::A)),
        installed_path_for(cfg, name, Some(Slot::B)),
        installed_path_for(cfg, name, None),
    ]
}

/// Drop a deleted local app's installed binaries (both slots and the legacy
/// path). Leaving one behind would make the create-time install-path guard
/// treat the name as foreign forever.
async fn remove_installed_binary(cfg: &Config, app: &Application) {
    if app.server_id != "local" {
        return;
    }
    for path in installed_paths(cfg, &app.name) {
        // Never delete the operator's source binary if it was pointed at bin_dir.
        if path != app.binary_path {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

/// Close builds installed by older releases, which every user could read.
pub(crate) async fn restrict_installed(state: &AppState) -> Result<()> {
    let apps: Vec<Application> = sqlx::query_as(
        "SELECT * FROM applications WHERE server_id = 'local' AND runtime = 'systemd'",
    )
    .fetch_all(&state.pool)
    .await?;
    for app in apps {
        let user = spec_for(&state.cfg, &app).user();
        for path in installed_paths(&state.cfg, &app.name) {
            if path == app.binary_path || !std::path::Path::new(&path).exists() {
                continue;
            }
            if let Err(e) = turaes_runtime::runtime::restrict_binary(&path, Some(&user)).await {
                tracing::warn!(app = %app.name, error = %e, "cannot close an installed build to other users");
            }
        }
    }
    Ok(())
}

/// Stop an app on this host and drop its units and binaries. Does nothing for
/// an app placed on a worker: its agent removes it there, and a unit of the
/// same name on this host belongs to something else.
pub async fn remove_local_install(cfg: &Config, app: &Application) {
    if app.server_id != "local" {
        return;
    }
    let runtime = runtime_for(cfg, &app.runtime);
    let offset = cfg.runtime.slot_offset as i64;
    let _ = runtime.remove(&spec_for(cfg, app)).await;
    for (slot, port) in [(Slot::A, app.port), (Slot::B, app.port + offset)] {
        let spec = spec_for_slot(cfg, app, Some(slot), port as u16);
        let _ = runtime.remove(&spec).await;
    }
    remove_installed_binary(cfg, app).await;
}

/// Assemble a slot-scoped runtime spec (blue/green).
pub fn spec_for_slot(cfg: &Config, app: &Application, slot: Option<Slot>, port: u16) -> AppSpec {
    let instance = match slot {
        Some(s) => format!("{}-{}", app.name, s.as_str()),
        None => app.name.clone(),
    };
    AppSpec {
        name: app.name.clone(),
        slot,
        binary_path: app.binary_path.clone(),
        installed_path: installed_path_for(cfg, &app.name, slot),
        args: app.args.clone(),
        port,
        state_dir: format!("{}/{}", cfg.runtime.state_dir, app.name),
        env_file: Some(format!("{}/{}.env", cfg.runtime.env_dir, instance)),
        user: None,
        mem_limit_mb: app.mem_limit_mb.map(|m| m as u64),
        cpu_quota_pct: app.cpu_quota_pct.map(|c| c as u32),
        local_only: app.local_only,
        strict: app.strict,
        kind: app.kind.clone(),
        command: app
            .command
            .as_deref()
            .and_then(|c| serde_json::from_str(c).ok()),
        workdir: app.workdir.clone(),
        publish_dir: app.publish_dir.clone(),
    }
}

/// Select a supervisor backend by name.
pub fn runtime_for(cfg: &Config, driver: &str) -> Arc<dyn Runtime> {
    match driver {
        "proc" => Arc::new(ProcRuntime::new(&cfg.runtime.state_dir)),
        _ => Arc::new(SystemdRuntime::new(
            &cfg.runtime.unit_dir,
            &cfg.runtime.bin_dir,
        )),
    }
}

pub(crate) async fn load_env(state: &AppState, app_id: &str) -> Result<BTreeMap<String, String>> {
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

/// Identity hash for command apps: `cmd:<sha256(argv JSON)>`. The code lives
/// wherever argv[0] resolves (venv, host interpreter); the hash names the
/// config generation, not bytes, so rollback means a fresh restart cutover.
pub(crate) fn command_identity_hash(app: &Application) -> Result<String> {
    let argv = app
        .command
        .as_deref()
        .ok_or_else(|| Error::Internal("command app is missing its argv".into()))?;
    let digest = Sha256::digest(argv.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(format!("cmd:{hex}"))
}

/// Which registry release a deploy pins, or how else its build is called.
#[derive(Debug, Default)]
pub struct Label<'a> {
    pub release_id: Option<&'a str>,
    pub version: Option<&'a str>,
}

/// Deploy an app as it is configured. Returns the queued deployment's id.
///
/// Stores the current binary in the artifact store first, then deploys the
/// stored (content-addressed) copy, so rollback and remote agents can reuse it.
pub async fn queue_app(state: &AppState, app: &Application) -> Result<String> {
    // Static apps sync directories, not files; remote agents only speak files.
    if app.kind == "static" {
        if app.server_id != "local" {
            return Err(Error::BadRequest(format!(
                "remote deploy of static app '{}' is not implemented yet (agent ships files, not trees)",
                app.name
            )));
        }
        crate::exec_policy::ensure_source_still_managed(
            &state.cfg.runtime,
            &app.name,
            static_source(app)?,
        )?;
        return enqueue(state, app, DEPLOY, None, Label::default()).await;
    }

    // Command apps execute in place; remote agents only speak files.
    if app.command.is_some() {
        let hash = command_identity_hash(app)?;
        if app.server_id == "local" {
            return enqueue(state, app, DEPLOY, Some(&hash), Label::default()).await;
        }
        return Err(Error::BadRequest(format!(
            "remote deploy of command app '{}' is not implemented yet (agent transport carries files, not argv)",
            app.name
        )));
    }

    // The registered binary is only where a followed app started from.
    // Deploying it would undo every build since.
    if crate::follow::status(&state.pool, &app.id).await?.is_some() {
        let hash = crate::follow::deployed(&state.pool, &app.id)
            .await?
            .ok_or_else(|| {
                Error::BadRequest(format!(
                    "'{}' follows a build store and has no build yet; the first one deploys by itself",
                    app.name
                ))
            })?;
        if !crate::remote::ensure_local(state, &hash).await? {
            return Err(Error::NotFound(format!(
                "build {hash} is no longer in the store"
            )));
        }
        return queue_hash(state, app, &hash, Label::default()).await;
    }

    crate::exec_policy::ensure_source_still_managed(
        &state.cfg.runtime,
        &app.name,
        &app.binary_path,
    )?;
    let hash = state
        .artifacts
        .put_file(std::path::Path::new(&app.binary_path))
        .await?;
    queue_hash(state, app, &hash, Label::default()).await
}

/// Deploy an already-stored content hash: a build just snapshotted, a registry
/// release or an earlier build. Callers must ensure the blob is in the store.
pub async fn queue_hash(
    state: &AppState,
    app: &Application,
    hash: &str,
    label: Label<'_>,
) -> Result<String> {
    enqueue(state, app, DEPLOY, Some(hash), label).await
}

/// Roll back a `static` app by cutting back to the slot whose public
/// directory still exists (the generic artifact store holds no file trees).
pub async fn queue_static_rollback(state: &AppState, app: &Application) -> Result<String> {
    previous_static_slot(&state.cfg, app).await?;
    enqueue(state, app, SWITCH_BACK, None, Label::default()).await
}

/// `deployments.action`: install a build into the inactive slot.
const DEPLOY: &str = "deploy";
/// `deployments.action`: run what the inactive slot still has.
const SWITCH_BACK: &str = "switch_back";

/// Add a deployment for the reconciler, or for the agent of the app's server.
async fn enqueue(
    state: &AppState,
    app: &Application,
    action: &str,
    hash: Option<&str>,
    label: Label<'_>,
) -> Result<String> {
    let dep_id = uuid::Uuid::new_v4().to_string();
    // The same build keeps its name when it is deployed again or rolled back to.
    sqlx::query(
        "INSERT INTO deployments \
         (id, application_id, status, action, artifact_hash, release_id, resolved_version, started_at) \
         VALUES (?1, ?2, 'queued', ?3, ?4, ?5, coalesce(?6, \
          (SELECT resolved_version FROM deployments \
           WHERE application_id = ?2 AND artifact_hash = ?4 AND resolved_version IS NOT NULL \
           ORDER BY rowid DESC LIMIT 1)), datetime('now'))",
    )
    .bind(&dep_id)
    .bind(&app.id)
    .bind(action)
    .bind(hash)
    .bind(label.release_id)
    .bind(label.version)
    .execute(&state.pool)
    .await?;
    if app.server_id == "local" {
        state.queue_changed.notify_one();
        return Ok(dep_id);
    }
    sqlx::query(
        "UPDATE applications SET status = 'deploying', desired_state = 'running', \
         updated_at = datetime('now') WHERE id = ?",
    )
    .bind(&app.id)
    .execute(&state.pool)
    .await?;
    tracing::info!(app = %app.name, server = %app.server_id, hash, "deploy queued for agent");
    Ok(dep_id)
}

fn static_source(app: &Application) -> Result<&str> {
    app.publish_dir
        .as_deref()
        .ok_or_else(|| Error::BadRequest("static app is missing publish_dir".into()))
}

/// Re-read an app row by id, under the per-app deploy lock: a row read before
/// the lock predates any deploy that held it, and its
/// stale `active_port` would pick the live slot as the "inactive" one.
async fn reload_app(state: &AppState, app_id: &str) -> Result<Application> {
    sqlx::query_as::<_, Application>("SELECT * FROM applications WHERE id = ?")
        .bind(app_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| Error::NotFound("application not found".into()))
}

/// `applications.drain_slot` for an install from before there were slots.
const LEGACY: &str = "legacy";

/// Pick the inactive blue/green slot for the next deploy.
/// Returns (target slot, target port, what to drain afterwards).
async fn pick_inactive_slot(
    state: &AppState,
    app: &Application,
    runtime: &Arc<dyn Runtime>,
) -> (Slot, i64, Option<&'static str>) {
    let port_a = app.port;
    let port_b = app.port + state.cfg.runtime.slot_offset as i64;
    match app.active_port {
        None => {
            // Migrate a running legacy (unslotted) unit to slot B without a
            // port clash; a never-deployed app starts on slot A.
            let legacy = spec_for(&state.cfg, app);
            let running = matches!(runtime.status(&legacy).await, Ok(RunState::Running));
            if running {
                (Slot::B, port_b, Some(LEGACY))
            } else {
                (Slot::A, port_a, None)
            }
        }
        Some(active) if active == port_b => (Slot::A, port_a, Some(Slot::B.as_str())),
        Some(_) => (Slot::B, port_b, Some(Slot::A.as_str())),
    }
}

/// Hash a publish directory (relative paths + bytes) for static deploy history.
/// Format: `dir:<hex>`. The files themselves live in the per-slot public
/// directories; the hash is the identity, not a retrieval key.
async fn dir_content_hash(publish_dir: &str) -> Result<String> {
    let root = std::path::Path::new(publish_dir);
    if !root.is_dir() {
        return Err(Error::BadRequest(format!(
            "publish_dir '{publish_dir}' is not a directory"
        )));
    }
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries = tokio::fs::read_dir(&dir)
            .await
            .map_err(|e| Error::Internal(format!("failed to read {}: {e}", dir.display())))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| Error::Internal(format!("failed to list {}: {e}", dir.display())))?
        {
            let path = entry.path();
            let ftype = entry
                .file_type()
                .await
                .map_err(|e| Error::Internal(format!("failed to stat {}: {e}", path.display())))?;
            if ftype.is_dir() {
                stack.push(path);
            } else if ftype.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut hasher = Sha256::new();
    let mut empty = true;
    for path in files {
        empty = false;
        let rel = path.strip_prefix(root).unwrap_or(&path);
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update([0u8]);
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| Error::Internal(format!("failed to read {}: {e}", path.display())))?;
        hasher.update(&bytes);
    }
    if empty {
        tracing::warn!(dir = publish_dir, "deploying an empty publish directory");
    }
    let mut hex = String::with_capacity(64);
    for b in hasher.finalize() {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(format!("dir:{hex}"))
}

/// A slot that is up and ready to take over.
struct Ready {
    port: i64,
    artifact_hash: String,
    log: String,
    replaces: Option<&'static str>,
}

/// Carry out a claimed deployment and record how it ended. Needs the app's
/// deploy lock. An error means it could not be recorded.
pub(crate) async fn carry_out(state: &AppState, app_id: &str, job: &Job) -> Result<()> {
    let app = reload_app(state, app_id).await?;
    match bring_up(state, &app, job).await {
        Ok(ready) => cut_over(state, &app, job, ready).await,
        Err(e) if is_shutdown(state).await => Err(e),
        Err(e) => {
            tracing::warn!(app = %app.name, deployment = %job.id, error = %e, "deploy failed");
            fail_deployment(state, &app, &job.id, e).await
        }
    }
}

/// Start the inactive slot and health-gate it. The live slot is not touched,
/// so this can be repeated after an interruption.
async fn bring_up(state: &AppState, app: &Application, job: &Job) -> Result<Ready> {
    let env = load_env(state, &app.id).await?;
    let runtime = runtime_for(&state.cfg, &app.runtime);
    if job.action == SWITCH_BACK {
        previous_static_slot(&state.cfg, app).await?;
    }
    let (slot, port, replaces) = pick_inactive_slot(state, app, &runtime).await;
    let mut spec = spec_for_slot(&state.cfg, app, Some(slot), port as u16);

    let started = async {
        let deployer = Deployer::new(runtime.clone());
        if job.action == SWITCH_BACK {
            runtime.start(&spec).await?;
            return Ok(DeployOutcome {
                artifact_hash: dir_content_hash(&spec.public_dir()).await?,
                state: RunState::Running,
                log: "cut back to previous static slot".into(),
            });
        }
        if app.kind == "static" {
            let source = static_source(app)?;
            crate::exec_policy::ensure_source_still_managed(&state.cfg.runtime, &app.name, source)?;
            let hash = dir_content_hash(source).await?;
            let mut out = deployer.deploy_static(&spec, &env).await?;
            out.log = format!("static {hash}\nsynced {source}\n{}", out.log);
            out.artifact_hash = hash;
            return Ok(out);
        }
        // Argv identities execute in place (argv[0] may be a bare `PATH` name,
        // never stored); files deploy from the stored copy.
        if app.command.is_some() {
            return deployer
                .deploy_with_hash(&spec, &env, command_identity_hash(app)?)
                .await;
        }
        let hash = job
            .artifact_hash
            .as_deref()
            .ok_or_else(|| Error::Internal("the deployment names no build".into()))?;
        spec.binary_path = state
            .artifacts
            .path_for(hash)?
            .to_string_lossy()
            .into_owned();
        deployer.deploy(&spec, &env).await
    }
    .await;
    let out = match started {
        Ok(out) => out,
        Err(e) => {
            let _ = runtime.stop(&spec).await;
            return Err(e);
        }
    };

    // Zero-downtime only if the new slot is up. Workers bind nothing: a clean
    // start is success.
    if app.kind != "worker" {
        if let Err(why) = health_gate(state, app, &runtime, &spec).await {
            let _ = runtime.stop(&spec).await;
            return Err(Error::Internal(format!("{why}; previous slot kept")));
        }
    }
    Ok(Ready {
        port,
        artifact_hash: out.artifact_hash,
        log: out.log,
        replaces,
    })
}

/// Point the app at its new slot and schedule the stop of the old one, which
/// keeps running until the proxy has moved on. One transaction, so that an
/// interruption leaves the deploy either undone or done.
async fn cut_over(state: &AppState, app: &Application, job: &Job, ready: Ready) -> Result<()> {
    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "UPDATE applications SET active_port = ?1, status = 'running', desired_state = 'running', \
         drain_slot = ?2, drain_at = iif(?2 IS NULL, NULL, datetime('now', ?3)), \
         updated_at = datetime('now') WHERE id = ?4",
    )
    .bind(ready.port)
    .bind(ready.replaces)
    .bind(format!("+{} seconds", state.cfg.runtime.drain_secs))
    .bind(&app.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE deployments SET status = ?, artifact_hash = ?, log = ?, \
         finished_at = datetime('now') WHERE id = ?",
    )
    .bind(if job.action == SWITCH_BACK {
        "rolled_back"
    } else {
        "running"
    })
    .bind(&ready.artifact_hash)
    .bind(&ready.log)
    .bind(&job.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let _ = refresh_proxy_routes(state).await;
    Ok(())
}

/// Stop the slot the last deploy replaced, if its time has come. Needs the
/// app's deploy lock.
pub(crate) async fn drain(state: &AppState, app_id: &str) -> Result<()> {
    let due: Option<String> = sqlx::query_scalar(
        "SELECT drain_slot FROM applications \
         WHERE id = ? AND server_id = 'local' AND drain_at <= datetime('now')",
    )
    .bind(app_id)
    .fetch_optional(&state.pool)
    .await?
    .flatten();
    let Some(slot) = due else {
        return Ok(());
    };
    let app = reload_app(state, app_id).await?;
    let runtime = runtime_for(&state.cfg, &app.runtime);
    let stopped = if slot == LEGACY {
        // The unslotted unit never becomes active again: deploys only start
        // slotted ones.
        runtime.remove(&spec_for(&state.cfg, &app)).await
    } else if let Some(spec) =
        inactive_slot_spec(&state.cfg, &app).filter(|s| s.slot.is_some_and(|s| s.as_str() == slot))
    {
        runtime.stop(&spec).await
    } else {
        Ok(())
    };
    if let Err(e) = stopped {
        if is_shutdown(state).await {
            return Err(e);
        }
        tracing::warn!(app = %app.name, %slot, error = %e, "cannot stop the replaced slot; the next start of turaes tries again");
    }
    sqlx::query("UPDATE applications SET drain_slot = NULL, drain_at = NULL WHERE id = ?")
        .bind(app_id)
        .execute(&state.pool)
        .await?;
    Ok(())
}

/// Give up on a deploy that was cut off: stop what it may have started. Needs
/// the app's deploy lock.
pub(crate) async fn abandon(state: &AppState, app_id: &str, dep_id: &str) -> Result<()> {
    let app = reload_app(state, app_id).await?;
    let runtime = runtime_for(&state.cfg, &app.runtime);
    let (slot, port, _) = pick_inactive_slot(state, &app, &runtime).await;
    let _ = runtime
        .stop(&spec_for_slot(&state.cfg, &app, Some(slot), port as u16))
        .await;
    fail_deployment(
        state,
        &app,
        dep_id,
        Error::Internal("interrupted twice; previous slot kept".into()),
    )
    .await
}

/// What the supervisor says about the live slot.
pub(crate) async fn observed(state: &AppState, app_id: &str) -> Result<RunState> {
    let app = reload_app(state, app_id).await?;
    Ok(runtime_for(&state.cfg, &app.runtime)
        .status(&active_spec(&state.cfg, &app))
        .await
        .unwrap_or(RunState::Unknown))
}

/// Refuse a static rollback that has nothing to go back to.
async fn previous_static_slot(cfg: &Config, app: &Application) -> Result<()> {
    if app.active_port.is_none() {
        return Err(Error::BadRequest(
            "static app was never deployed; nothing to roll back to".into(),
        ));
    }
    let survives = match inactive_slot_spec(cfg, app) {
        Some(spec) => tokio::fs::metadata(spec.public_dir()).await.is_ok(),
        None => false,
    };
    if !survives {
        return Err(Error::BadRequest(
            "no previous static slot survives to roll back to".into(),
        ));
    }
    Ok(())
}

/// Poll the app's health endpoint until healthy (bounded), or say why not.
async fn health_gate(
    state: &AppState,
    app: &Application,
    runtime: &Arc<dyn Runtime>,
    spec: &AppSpec,
) -> std::result::Result<(), String> {
    let url = format!("http://127.0.0.1:{}{}", spec.port, app.health_path);
    for _ in 0..20 {
        if health::probe(&state.http, &url, std::time::Duration::from_secs(2))
            .await
            .is_healthy()
            && !runtime.port_taken(spec).await
        {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    Err(if runtime.port_taken(spec).await {
        port_taken_message(spec.port)
    } else {
        "deploy failed health check".into()
    })
}

pub(crate) fn port_taken_message(port: u16) -> String {
    format!("another program on the server uses port {port}")
}

async fn fail_deployment(
    state: &AppState,
    app: &Application,
    dep_id: &str,
    error: Error,
) -> Result<()> {
    // The waiter rebuilds the error from the row, possibly in another process.
    let refused = matches!(error, Error::BadRequest(_) | Error::FieldValidation { .. });
    let reason = detail(error);
    // A failed replacement changes nothing about the previous slot: it still
    // serves, or is still stopped.
    let app_status = match app.status.as_str() {
        status @ ("running" | "stopped") if app.active_port.is_some() => status,
        _ => "failed",
    };
    // The hash goes: rollback must not pick a build that never took over.
    sqlx::query(
        "UPDATE deployments SET status = 'failed', log = ?, refused = ?, artifact_hash = NULL, \
         finished_at = datetime('now') WHERE id = ?",
    )
    .bind(reason)
    .bind(refused)
    .bind(dep_id)
    .execute(&state.pool)
    .await?;
    sqlx::query("UPDATE applications SET status = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(app_status)
        .bind(&app.id)
        .execute(&state.pool)
        .await?;
    Ok(())
}

/// Pick the most recent deployment hash that differs from the current one.
pub(crate) fn select_previous_artifact(hashes: &[String]) -> Option<String> {
    let current = hashes.first()?;
    hashes.iter().find(|h| *h != current).cloned()
}

/// Ask a worker's agent to stop, start or restart an app. It acts at its next
/// poll and reports the resulting status.
async fn queue_lifecycle(state: &AppState, app: &Application, action: &str) -> Result<()> {
    let deployed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deployments WHERE application_id = ? AND artifact_hash IS NOT NULL",
    )
    .bind(&app.id)
    .fetch_one(&state.pool)
    .await?;
    if deployed == 0 {
        return Err(Error::BadRequest(
            "this app has never been deployed; deploy it first".into(),
        ));
    }
    // Starting an app that should already be running (it failed, say) needs a
    // restart request, or the agent would see nothing new to do.
    sqlx::query(match action {
        "stop" => "UPDATE applications SET desired_state = 'stopped' WHERE id = ?",
        "start" => {
            "UPDATE applications SET restart_seq = restart_seq + \
             (desired_state = 'running' AND status != 'running'), \
             desired_state = 'running' WHERE id = ?"
        }
        _ => {
            "UPDATE applications SET restart_seq = restart_seq + 1, \
             desired_state = 'running' WHERE id = ?"
        }
    })
    .bind(&app.id)
    .execute(&state.pool)
    .await?;
    Ok(())
}

/// Restart an app the monitor found down. Returns false, leaving it alone, if
/// it was stopped on purpose or is being deployed: the monitor's row is from
/// the start of its pass and may name a slot that was drained since.
pub(crate) async fn auto_restart(state: &AppState, app_id: &str) -> Result<bool> {
    let Some(_guard) = state.try_deploy_lock(app_id).await else {
        return Ok(false);
    };
    let app = reload_app(state, app_id).await?;
    if app.desired_state == "stopped" || app.server_id != "local" {
        return Ok(false);
    }
    runtime_for(&state.cfg, &app.runtime)
        .restart(&active_spec(&state.cfg, &app))
        .await?;
    Ok(true)
}

/// Stop slots that should not be running, unless a drain is about to. Older
/// versions lost drains and left units enabled, so a reboot starts both slots.
/// For a worker that means the old build works alongside the new one.
pub async fn stop_inactive_slots(state: &AppState) -> Result<()> {
    // systemd only: a `proc` pid file may name an unrelated process by now.
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM applications WHERE server_id = 'local' AND runtime = 'systemd' \
         AND active_port IS NOT NULL AND drain_at IS NULL",
    )
    .fetch_all(&state.pool)
    .await?;
    for id in ids {
        let _guard = state.deploy_lock(&id).await;
        let Ok(app) = reload_app(state, &id).await else {
            continue; // deleted meanwhile
        };
        let Some(spec) = inactive_slot_spec(&state.cfg, &app) else {
            continue;
        };
        let unit = std::path::Path::new(&state.cfg.runtime.unit_dir).join(spec.unit_name());
        if !unit.exists() {
            continue;
        }
        if let Err(e) = runtime_for(&state.cfg, &app.runtime).stop(&spec).await {
            tracing::warn!(app = %app.name, instance = %spec.instance(), error = %e, "cannot stop the inactive slot");
        }
    }
    Ok(())
}

/// The slot `active_port` does not point at; `None` if it names no slot.
fn inactive_slot_spec(cfg: &Config, app: &Application) -> Option<AppSpec> {
    let (slot, port) = match active_slot(cfg, app)? {
        Slot::A => (Slot::B, app.port + cfg.runtime.slot_offset as i64),
        Slot::B => (Slot::A, app.port),
    };
    Some(spec_for_slot(cfg, app, Some(slot), port as u16))
}

/// Ask for a `stop`, `start`, `restart` or `remove` of an app on this host and
/// return the request's number, or ask the agent of its server (`None`).
pub(crate) async fn request_action(
    state: &AppState,
    app: &Application,
    action: &str,
) -> Result<Option<i64>> {
    if app.server_id != "local" {
        queue_lifecycle(state, app, action).await?;
        return Ok(None);
    }
    // Asking twice for the same thing is one request.
    let seq = sqlx::query_scalar(
        "UPDATE applications SET action = ?2, \
         action_seq = action_seq + (action IS NOT ?2), action_error = NULL, \
         action_after = (SELECT coalesce(max(rowid), 0) FROM deployments WHERE application_id = ?1) \
         WHERE id = ?1 AND (action IS NOT 'remove' OR ?2 = 'remove') RETURNING action_seq",
    )
    .bind(&app.id)
    .bind(action)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| Error::Conflict("the app is being removed".into()))?;
    state.queue_changed.notify_one();
    Ok(Some(seq))
}

/// Carry out the action asked for, if it is its turn. Needs the app's deploy
/// lock. Repeating one that was cut off does no harm.
pub(crate) async fn act(state: &AppState, app_id: &str) -> Result<()> {
    // A deploy asked for earlier goes first, unless a newer one replaces it.
    let asked: Option<(String, i64)> = sqlx::query_as(
        "SELECT action, action_seq FROM applications \
         WHERE id = ?1 AND server_id = 'local' AND action IS NOT NULL \
           AND (action = 'remove' OR coalesce((SELECT max(rowid) FROM deployments \
                WHERE application_id = ?1 AND status = 'queued') > action_after, 1))",
    )
    .bind(app_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((action, seq)) = asked else {
        return Ok(());
    };
    let app = reload_app(state, app_id).await?;
    if action == "remove" {
        remove_local_install(&state.cfg, &app).await;
        sqlx::query("DELETE FROM applications WHERE id = ?")
            .bind(app_id)
            .execute(&state.pool)
            .await?;
        let _ = refresh_proxy_routes(state).await;
        return Ok(());
    }
    let spec = active_spec(&state.cfg, &app);
    let runtime = runtime_for(&state.cfg, &app.runtime);
    let done = match action.as_str() {
        "stop" => runtime.stop(&spec).await,
        "start" => runtime.start(&spec).await,
        _ => runtime.restart(&spec).await,
    };
    if let Err(e) = done {
        if is_shutdown(state).await {
            return Err(e);
        }
        tracing::warn!(app = %app.name, %action, error = %e, "action failed");
        finish_action(state, app_id, seq, Some(&detail(e))).await?;
        return Ok(());
    }
    let observed = runtime.status(&spec).await.unwrap_or(RunState::Unknown);
    // systemd calls a unit failed when it exits non-zero on SIGTERM, but an
    // app that ends after a stop has done what it was asked.
    let (desired, st) = match (action.as_str(), observed) {
        ("stop", RunState::Failed) => ("stopped", RunState::Stopped),
        ("stop", other) => ("stopped", other),
        (_, other) => ("running", other),
    };
    sqlx::query(
        "UPDATE applications SET status = ?, desired_state = ?, updated_at = datetime('now') \
         WHERE id = ?",
    )
    .bind(st.as_status())
    .bind(desired)
    .bind(app_id)
    .execute(&state.pool)
    .await?;
    finish_action(state, app_id, seq, None).await?;
    // Republish so stop parks the hostnames (maintenance page) and start
    // restores them. Change-detected: restarts are a no-op publish.
    let _ = refresh_proxy_routes(state).await;
    Ok(())
}

/// Clear the action, unless another was asked for meanwhile.
async fn finish_action(
    state: &AppState,
    app_id: &str,
    seq: i64,
    error: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE applications SET action = NULL, action_error = ? WHERE id = ? AND action_seq = ?",
    )
    .bind(error)
    .bind(app_id)
    .bind(seq)
    .execute(&state.pool)
    .await?;
    Ok(())
}

/// The message without its kind, which the response adds again.
fn detail(error: Error) -> String {
    match error {
        Error::BadRequest(detail)
        | Error::FieldValidation { detail, .. }
        | Error::Internal(detail) => detail,
        other => other.to_string(),
    }
}

/// Queue a deploy and wait for it, as the handlers and the CLI do.
#[cfg(test)]
pub async fn deploy_app(state: &AppState, app: &Application) -> Result<(String, DeployOutcome)> {
    let id = queue_app(state, app).await?;
    let out = crate::reconcile::wait(state, &id).await?;
    Ok((id, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_app(port: i64, active_port: Option<i64>) -> Application {
        Application {
            id: "x".into(),
            name: "phantom".into(),
            description: None,
            binary_path: "/bin/true".into(),
            args: None,
            port,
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
            runtime: "systemd".into(),
            auto_restart: true,
            status: "running".into(),
            desired_state: "running".into(),
            maintenance: false,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn inactive_slot_is_never_the_live_one() {
        let cfg = Config::from_toml(include_str!("../config/default.toml")).unwrap();
        let offset = cfg.runtime.slot_offset as i64;
        let instance =
            |active| inactive_slot_spec(&cfg, &spec_app(8000, active)).map(|s| s.instance());
        let name = spec_app(8000, None).name;
        assert_eq!(instance(Some(8000)), Some(format!("{name}-b")));
        assert_eq!(instance(Some(8000 + offset)), Some(format!("{name}-a")));
        // No slot, or a port from an earlier placement: nothing to stop.
        assert_eq!(instance(None), None);
        assert_eq!(instance(Some(1234)), None);
    }

    #[test]
    fn picks_previous_distinct_artifact() {
        let hs = vec!["sha256:aa".into(), "sha256:aa".into(), "sha256:bb".into()];
        assert_eq!(select_previous_artifact(&hs).as_deref(), Some("sha256:bb"));
        assert_eq!(select_previous_artifact(&["sha256:aa".into()]), None);
        assert_eq!(select_previous_artifact(&[]), None);
    }

    #[test]
    fn active_spec_never_fabricates_a_slot() {
        let cfg = Config::from_toml(include_str!("../config/default.toml")).unwrap();
        // Slot A and B resolve by exact port match (offset 10000 in defaults).
        assert_eq!(
            active_spec(&cfg, &spec_app(8000, Some(8000))).instance(),
            "phantom-a"
        );
        assert_eq!(
            active_spec(&cfg, &spec_app(8000, Some(18000))).instance(),
            "phantom-b"
        );
        // Stale ports fall back to the unslotted unit instead of a wrong slot.
        assert_eq!(
            active_spec(&cfg, &spec_app(9000, Some(18000))).instance(),
            "phantom"
        );
        assert_eq!(
            active_spec(&cfg, &spec_app(9000, None)).instance(),
            "phantom"
        );
    }

    #[test]
    fn each_slot_installs_its_own_binary() {
        let mut cfg = Config::from_toml(include_str!("../config/default.toml")).unwrap();
        cfg.runtime.bin_dir = "/opt/bin".into();
        let app = spec_app(8000, None);
        let a = super::spec_for_slot(&cfg, &app, Some(turaes_runtime::Slot::A), 8000);
        let b = super::spec_for_slot(&cfg, &app, Some(turaes_runtime::Slot::B), 18000);
        assert_eq!(a.installed_path, "/opt/bin/phantom.a");
        assert_eq!(b.installed_path, "/opt/bin/phantom.b");
        // Unslotted specs (legacy units, remote agents) keep the old path.
        assert_eq!(
            super::spec_for(&cfg, &app).installed_path,
            "/opt/bin/phantom"
        );
    }

    #[test]
    fn active_spec_falls_back_to_the_legacy_binary_until_redeployed() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::from_toml(include_str!("../config/default.toml")).unwrap();
        cfg.runtime.bin_dir = dir.path().to_string_lossy().into_owned();
        let app = spec_app(8000, Some(8000));
        let legacy = dir.path().join("phantom");
        let own = dir.path().join("phantom.a");

        // Nothing installed: the slot's own path, never a phantom fallback.
        assert_eq!(
            active_spec(&cfg, &app).installed_path,
            own.to_string_lossy()
        );
        std::fs::write(&legacy, "old").unwrap();
        assert_eq!(
            active_spec(&cfg, &app).installed_path,
            legacy.to_string_lossy()
        );
        std::fs::write(&own, "new").unwrap();
        assert_eq!(
            active_spec(&cfg, &app).installed_path,
            own.to_string_lossy()
        );
    }
}
