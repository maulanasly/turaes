//! Deploys and the lifecycle of installed apps: which blue/green slot runs,
//! cutting over between slots, draining, rollback, stop, start and restart.
//!
//! Shared by the HTTP handlers, the CLI, the monitor and the build follower.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use sha2::{Digest, Sha256};

use turaes_core::config::Config;
use turaes_core::models::Application;
use turaes_core::{Error, Result};
use turaes_monitor::health;
use turaes_runtime::proc::ProcRuntime;
use turaes_runtime::systemd::SystemdRuntime;
use turaes_runtime::{AppSpec, DeployOutcome, Deployer, RunState, Runtime, Slot};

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

/// What gets installed: a stored file, or an argv identity (command apps
/// execute in place — argv[0] may be a bare `PATH` name, never stored).
enum Artifact {
    File(String),
    Command(String),
}

/// Install + restart an app, persisting the deployment record.
///
/// Stores the current binary in the artifact store first, then deploys from the
/// stored (content-addressed) copy — so rollback and remote agents can reuse it.
/// Shared by the HTTP handler and the `turaes app deploy` CLI command.
pub async fn deploy_app(state: &AppState, app: &Application) -> Result<(String, DeployOutcome)> {
    // Static apps sync directories, not files; remote agents only speak files.
    if app.kind == "static" {
        if app.server_id != "local" {
            return Err(Error::BadRequest(format!(
                "remote deploy of static app '{}' is not implemented yet (agent ships files, not trees)",
                app.name
            )));
        }
        return deploy_static(state, app).await;
    }

    // Command apps execute in place; remote agents only speak files.
    if app.command.is_some() {
        let hash = command_identity_hash(app)?;
        if app.server_id == "local" {
            return deploy_artifact(state, app, Artifact::Command(hash)).await;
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
        return deploy_app_hash(state, app, &hash).await;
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

    deploy_app_hash(state, app, &hash).await
}

/// Deploy an already-stored content hash, sharing the local/remote branch
/// between classic redeploys (hash just snapshotted) and registry version
/// pins (hash resolved from a release). Callers must ensure the blob is in
/// the store.
pub async fn deploy_app_hash(
    state: &AppState,
    app: &Application,
    hash: &str,
) -> Result<(String, DeployOutcome)> {
    let (id, out) = deploy_hash(state, app, hash).await?;
    // The same build keeps its name when it is deployed again or rolled back to.
    sqlx::query(
        "UPDATE deployments SET resolved_version = (SELECT resolved_version FROM deployments \
          WHERE application_id = ?1 AND artifact_hash = ?2 AND resolved_version IS NOT NULL \
          ORDER BY rowid DESC LIMIT 1) \
         WHERE id = ?3 AND resolved_version IS NULL",
    )
    .bind(&app.id)
    .bind(hash)
    .bind(&id)
    .execute(&state.pool)
    .await?;
    Ok((id, out))
}

async fn deploy_hash(
    state: &AppState,
    app: &Application,
    hash: &str,
) -> Result<(String, DeployOutcome)> {
    if app.server_id == "local" {
        let source = state
            .artifacts
            .path_for(hash)?
            .to_string_lossy()
            .to_string();
        return deploy_app_source(state, app, source).await;
    }

    // Remote: queue the artifact for the node's agent to reconcile.
    let dep_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash, started_at) \
         VALUES (?, ?, 'queued', ?, datetime('now'))",
    )
    .bind(&dep_id)
    .bind(&app.id)
    .bind(hash)
    .execute(&state.pool)
    .await?;
    sqlx::query(
        "UPDATE applications SET status = 'deploying', desired_state = 'running', \
         updated_at = datetime('now') WHERE id = ?",
    )
    .bind(&app.id)
    .execute(&state.pool)
    .await?;
    tracing::info!(app = %app.name, server = %app.server_id, hash = %hash, "deploy queued for agent");
    Ok((
        dep_id,
        DeployOutcome {
            artifact_hash: hash.to_string(),
            state: RunState::Unknown,
            log: "queued for agent".into(),
        },
    ))
}

/// Re-read an app row by id. Deploy paths call this under the per-app deploy
/// lock: a row read before the lock predates any deploy that held it, and its
/// stale `active_port` would pick the live slot as the "inactive" one.
async fn reload_app(state: &AppState, app_id: &str) -> Result<Application> {
    sqlx::query_as::<_, Application>("SELECT * FROM applications WHERE id = ?")
        .bind(app_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| Error::NotFound("application not found".into()))
}

/// Pick the inactive blue/green slot for the next deploy.
/// Returns (target slot, target port, previous spec, previous is legacy).
async fn pick_inactive_slot(
    state: &AppState,
    app: &Application,
    runtime: &Arc<dyn Runtime>,
) -> (Slot, i64, Option<AppSpec>, bool) {
    let offset = state.cfg.runtime.slot_offset as i64;
    let port_a = app.port;
    let port_b = app.port + offset;
    match app.active_port {
        None => {
            // Migrate a running legacy (unslotted) unit to slot B without a
            // port clash; a never-deployed app starts on slot A.
            let legacy = spec_for(&state.cfg, app);
            let running = matches!(runtime.status(&legacy).await, Ok(RunState::Running));
            if running {
                (Slot::B, port_b, Some(legacy), true)
            } else {
                (Slot::A, port_a, None, false)
            }
        }
        Some(active) if active == port_b => (
            Slot::A,
            port_a,
            Some(spec_for_slot(&state.cfg, app, Some(Slot::B), port_b as u16)),
            false,
        ),
        Some(_) => (
            Slot::B,
            port_b,
            Some(spec_for_slot(&state.cfg, app, Some(Slot::A), port_a as u16)),
            false,
        ),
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

/// Finish a successful slot deploy: cut `active_port` over, record history,
/// refresh the proxy, then drain the previous slot.
#[allow(clippy::too_many_arguments)]
async fn cutover(
    state: &AppState,
    app: &Application,
    dep_id: &str,
    port: i64,
    artifact_hash: &str,
    log: &str,
    previous: Option<AppSpec>,
    prev_legacy: bool,
) -> Result<()> {
    sqlx::query(
        "UPDATE applications SET active_port = ?, status = 'running', desired_state = 'running', \
         updated_at = datetime('now') \
         WHERE id = ?",
    )
    .bind(port)
    .bind(&app.id)
    .execute(&state.pool)
    .await?;
    sqlx::query(
        "UPDATE deployments SET status = 'running', artifact_hash = ?, log = ?, \
         finished_at = datetime('now') WHERE id = ?",
    )
    .bind(artifact_hash)
    .bind(log)
    .bind(dep_id)
    .execute(&state.pool)
    .await?;
    let _ = refresh_proxy_routes(state).await;

    // Drain/replace the previous instance after a short window, off the
    // request path: holding the deploy response (or a client disconnect
    // cancelling it) must never strand both slots running.
    if let Some(prev) = previous {
        let runtime = runtime_for(&state.cfg, &app.runtime);
        tokio::spawn(drain_previous(
            state.clone(),
            app.id.clone(),
            runtime,
            prev,
            prev_legacy,
        ));
    }
    Ok(())
}

/// Stop the slot a deploy replaced, once `drain_secs` have passed.
///
/// The sleep runs outside the deploy lock so a deploy queued behind it is
/// never held up by the window. The stop runs inside it, after re-reading the
/// app: a later deploy may have cut traffic back over to this very slot, and
/// stopping it then would take the live slot down.
async fn drain_previous(
    state: AppState,
    app_id: String,
    runtime: Arc<dyn Runtime>,
    prev: AppSpec,
    prev_legacy: bool,
) {
    tokio::time::sleep(std::time::Duration::from_secs(state.cfg.runtime.drain_secs)).await;
    let _guard = state.deploy_lock(&app_id).await;
    let Ok(current) = reload_app(&state, &app_id).await else {
        // Deleted meanwhile; delete already removed every unit.
        return;
    };
    if prev_legacy {
        // The unslotted unit is superseded by the slots and never becomes
        // active again (deploys only start slotted units).
        let _ = runtime.remove(&prev).await;
    } else if active_slot(&state.cfg, &current) == prev.slot {
        tracing::info!(
            app = %current.name,
            instance = %prev.instance(),
            "drain skipped: a later deploy made this slot active again"
        );
    } else {
        let _ = runtime.stop(&prev).await;
    }
}

/// Deploy a `static` app: sync the publish dir into the inactive slot's public
/// directory, serve it, gate on the always-200 health endpoint, then cut over.
pub async fn deploy_static(state: &AppState, app: &Application) -> Result<(String, DeployOutcome)> {
    // Same per-app serialization as binary deploys (see deploy_artifact).
    let _guard = state.deploy_lock(&app.id).await;
    let app = &reload_app(state, &app.id).await?;
    let publish_dir = app
        .publish_dir
        .as_deref()
        .ok_or_else(|| Error::BadRequest("static app is missing publish_dir".into()))?;
    crate::exec_policy::ensure_source_still_managed(&state.cfg.runtime, &app.name, publish_dir)?;
    let hash = dir_content_hash(publish_dir).await?;
    let env = load_env(state, &app.id).await?;
    let runtime = runtime_for(&state.cfg, &app.runtime);
    let (slot, port, previous, prev_legacy) = pick_inactive_slot(state, app, &runtime).await;
    let spec = spec_for_slot(&state.cfg, app, Some(slot), port as u16);
    let dep_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, started_at) \
         VALUES (?, ?, 'installing', datetime('now'))",
    )
    .bind(&dep_id)
    .bind(&app.id)
    .execute(&state.pool)
    .await?;

    let outcome = Deployer::new(runtime.clone())
        .deploy_static(&spec, &env)
        .await;
    let out = match outcome {
        Ok(out) => out,
        Err(e) => {
            let _ = runtime.stop(&spec).await;
            fail_deployment(state, app, &dep_id, &format!("start failed: {e}")).await?;
            return Err(e);
        }
    };

    // The file server always answers 200; the gate still proves it serves.
    if !health_gate(state, app, port).await {
        let _ = runtime.stop(&spec).await;
        fail_deployment(state, app, &dep_id, "new slot failed health check").await?;
        return Err(Error::Internal(
            "deploy failed health check; previous slot kept".into(),
        ));
    }

    let log = format!("static {hash}\nsynced {publish_dir}\n{}", out.log);
    cutover(
        state,
        app,
        &dep_id,
        port,
        &hash,
        &log,
        previous,
        prev_legacy,
    )
    .await?;
    Ok((
        dep_id,
        DeployOutcome {
            artifact_hash: hash,
            state: RunState::Running,
            log,
        },
    ))
}

/// Roll back a `static` app by cutting back to the slot whose public
/// directory still exists (the generic artifact store holds no file trees).
pub async fn rollback_static(
    state: &AppState,
    app: &Application,
) -> Result<(String, DeployOutcome)> {
    // Picks the slot to cut back to from active_port: serialize with deploys
    // and drains, and read it fresh.
    let _guard = state.deploy_lock(&app.id).await;
    let app = &reload_app(state, &app.id).await?;
    let offset = state.cfg.runtime.slot_offset as i64;
    let other = match app.active_port {
        Some(ap) if ap == app.port + offset => (Slot::A, app.port),
        Some(_) => (Slot::B, app.port + offset),
        None => {
            return Err(Error::BadRequest(
                "static app was never deployed; nothing to roll back to".into(),
            ));
        }
    };
    let spec = spec_for_slot(&state.cfg, app, Some(other.0), other.1 as u16);
    if tokio::fs::metadata(spec.public_dir()).await.is_err() {
        return Err(Error::BadRequest(
            "no previous static slot survives to roll back to".into(),
        ));
    }
    let runtime = runtime_for(&state.cfg, &app.runtime);
    runtime.start(&spec).await?;
    if !health_gate(state, app, other.1).await {
        let _ = runtime.stop(&spec).await;
        return Err(Error::Internal(
            "previous static slot failed health check".into(),
        ));
    }
    let dep_id = uuid::Uuid::new_v4().to_string();
    let hash = dir_content_hash(app.publish_dir.as_deref().unwrap_or_default())
        .await
        .unwrap_or_else(|_| "dir:unknown".into());
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash, log, started_at, finished_at) \
         VALUES (?, ?, 'rolled_back', ?, 'cut back to previous static slot', datetime('now'), datetime('now'))",
    )
    .bind(&dep_id)
    .bind(&app.id)
    .bind(&hash)
    .execute(&state.pool)
    .await?;
    cutover_no_drain(state, app, other.1).await?;
    Ok((
        dep_id,
        DeployOutcome {
            artifact_hash: hash,
            state: RunState::Running,
            log: "cut back to previous static slot".into(),
        },
    ))
}

/// Cut `active_port` over without draining (rollback already runs the target).
async fn cutover_no_drain(state: &AppState, app: &Application, port: i64) -> Result<()> {
    sqlx::query(
        "UPDATE applications SET active_port = ?, status = 'running', desired_state = 'running', \
         updated_at = datetime('now') \
         WHERE id = ?",
    )
    .bind(port)
    .bind(&app.id)
    .execute(&state.pool)
    .await?;
    let _ = refresh_proxy_routes(state).await;
    Ok(())
}

/// Deploy an app from an explicit on-disk artifact `source`, using blue/green
/// slots: start the inactive slot, health-gate it, then cut the route over and
/// drain the previous slot. The previous slot is left installed for rollback.
///
/// Workers skip the health gate (nothing listens): a clean start is success.
pub async fn deploy_app_source(
    state: &AppState,
    app: &Application,
    source: String,
) -> Result<(String, DeployOutcome)> {
    deploy_artifact(state, app, Artifact::File(source)).await
}

/// Shared slot-deploy body for stored files and argv identities.
async fn deploy_artifact(
    state: &AppState,
    app: &Application,
    artifact: Artifact,
) -> Result<(String, DeployOutcome)> {
    // Serialize with concurrent deploys of the same app: without this, two
    // deploys can pick the same inactive slot and restart the live one.
    // The caller's row predates the lock, so the slot pick reads it again.
    let _guard = state.deploy_lock(&app.id).await;
    let app = &reload_app(state, &app.id).await?;
    let env = load_env(state, &app.id).await?;

    // Target the inactive slot; remember the previous slot to drain on success.
    let runtime = runtime_for(&state.cfg, &app.runtime);

    // (target slot, target port, previous spec, previous is legacy-unslotted)
    let (slot, port, previous, prev_legacy) = pick_inactive_slot(state, app, &runtime).await;

    let mut spec = spec_for_slot(&state.cfg, app, Some(slot), port as u16);
    // Files deploy from the stored copy; argv identities keep executing the
    // command in place (runtimes skip the install for `command` specs).
    let precomputed_hash = match artifact {
        Artifact::File(source) => {
            spec.binary_path = source;
            None
        }
        Artifact::Command(hash) => Some(hash),
    };
    let dep_id = uuid::Uuid::new_v4().to_string();

    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, started_at) \
         VALUES (?, ?, 'installing', datetime('now'))",
    )
    .bind(&dep_id)
    .bind(&app.id)
    .execute(&state.pool)
    .await?;

    let deployer = Deployer::new(runtime.clone());
    let outcome = match precomputed_hash {
        Some(hash) => deployer.deploy_with_hash(&spec, &env, hash).await,
        None => deployer.deploy(&spec, &env).await,
    };
    let out = match outcome {
        Ok(out) => out,
        Err(e) => {
            let _ = runtime.stop(&spec).await;
            fail_deployment(state, app, &dep_id, &format!("start failed: {e}")).await?;
            return Err(e);
        }
    };

    // Health-gate the new slot before cutting over (zero-downtime only if it
    // is up). Workers bind nothing: a clean start is success.
    if app.kind != "worker" && !health_gate(state, app, port).await {
        let _ = runtime.stop(&spec).await;
        fail_deployment(state, app, &dep_id, "new slot failed health check").await?;
        return Err(Error::Internal(
            "deploy failed health check; previous slot kept".into(),
        ));
    }

    cutover(
        state,
        app,
        &dep_id,
        port,
        &out.artifact_hash,
        &out.log,
        previous,
        prev_legacy,
    )
    .await?;

    Ok((dep_id, out))
}

/// Poll the app's health endpoint on `port` until healthy (bounded).
async fn health_gate(state: &AppState, app: &Application, port: i64) -> bool {
    let url = format!("http://127.0.0.1:{}{}", port, app.health_path);
    for _ in 0..20 {
        if health::probe(&state.http, &url, std::time::Duration::from_secs(2))
            .await
            .is_healthy()
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    false
}

async fn fail_deployment(
    state: &AppState,
    app: &Application,
    dep_id: &str,
    reason: &str,
) -> Result<()> {
    // A failed replacement changes nothing about the previous slot: it still
    // serves, or is still stopped.
    let app_status = match app.status.as_str() {
        status @ ("running" | "stopped") if app.active_port.is_some() => status,
        _ => "failed",
    };
    sqlx::query(
        "UPDATE deployments SET status = 'failed', log = ?, finished_at = datetime('now') WHERE id = ?",
    )
    .bind(reason)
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
/// poll and reports the resulting status, so the state here is `unknown`.
async fn queue_lifecycle(
    state: &AppState,
    app: &Application,
    action: &str,
) -> Result<Json<serde_json::Value>> {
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
    Ok(Json(serde_json::json!({ "state": RunState::Unknown })))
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

/// Stop slots that should not be running. A drain is lost when its process
/// exits first (a CLI deploy, a control-plane restart), and units deployed by
/// older versions stay enabled after a drain, so a reboot starts both slots.
/// For a worker that means the old build works alongside the new one.
pub async fn stop_inactive_slots(state: &AppState) -> Result<()> {
    // systemd only: a `proc` pid file may name an unrelated process by now.
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM applications WHERE server_id = 'local' AND runtime = 'systemd' \
         AND active_port IS NOT NULL",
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

/// Run a lifecycle action (`stop`/`start`/`restart`) and persist the state.
pub(crate) async fn lifecycle(
    state: &AppState,
    app: &Application,
    action: &str,
) -> Result<Json<serde_json::Value>> {
    if app.server_id != "local" {
        return queue_lifecycle(state, app, action).await;
    }
    // A deploy or drain may be switching slots: act on the slot that is live
    // once it is done, and keep the monitor from restarting it in between.
    let _guard = state.deploy_lock(&app.id).await;
    let app = &reload_app(state, &app.id).await?;
    let spec = active_spec(&state.cfg, app);
    let runtime = runtime_for(&state.cfg, &app.runtime);
    match action {
        "stop" => runtime.stop(&spec).await?,
        "start" => runtime.start(&spec).await?,
        _ => runtime.restart(&spec).await?,
    }
    let observed = runtime.status(&spec).await.unwrap_or(RunState::Unknown);
    // systemd calls a unit failed when it exits non-zero on SIGTERM, but an
    // app that ends after a stop has done what it was asked.
    let (desired, st) = match (action, observed) {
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
    .bind(&app.id)
    .execute(&state.pool)
    .await?;
    // Republish so stop parks the hostnames (maintenance page) and start
    // restores them. Change-detected: restarts are a no-op publish.
    let _ = refresh_proxy_routes(state).await;
    Ok(Json(serde_json::json!({ "state": st })))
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
