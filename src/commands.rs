//! One-shot CLI operations that act directly on the local database.
//!
//! These exist so an operator can bootstrap and deploy apps on a fresh server
//! without configuring GitHub OAuth first. Conventions match the HTTP API.

use turaes_core::db::Pool;
use turaes_core::models::{Application, Server, ServerMetric};
use turaes_core::{Error, Result};

use crate::audit;
use crate::cli::{AppCommand, SecretsCommand, ServerCommand};
use crate::routes::apps;
use crate::routes::quotas;
use crate::state::AppState;

/// Resolve an `--org` reference (id or slug) to an organization id.
pub(crate) async fn resolve_org(pool: &Pool, org: Option<&str>) -> Result<String> {
    let org_ref = org.unwrap_or("default");
    sqlx::query_scalar::<_, String>("SELECT id FROM organizations WHERE id = ? OR slug = ?")
        .bind(org_ref)
        .bind(org_ref)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| {
            Error::NotFound(format!(
                "unknown organization '{org_ref}' (create it on the Organization page)"
            ))
        })
}

/// Dispatch a `turaes app ...` subcommand.
pub async fn run(state: &AppState, cmd: AppCommand, org: Option<&str>, json: bool) -> Result<()> {
    let org_id = resolve_org(&state.pool, org).await?;
    match cmd {
        AppCommand::Add {
            name,
            binary,
            command,
            workdir,
            publish_dir,
            kind,
            port,
            domain,
            health,
            metrics,
            runtime,
            args,
        } => {
            add(
                state,
                &org_id,
                &name,
                binary,
                command,
                workdir,
                publish_dir,
                &kind,
                port,
                domain,
                &health,
                &metrics,
                &runtime,
                args.as_deref(),
            )
            .await
        }
        AppCommand::Deploy { name } => deploy(state, &org_id, &name).await,
        AppCommand::Rollback { name } => rollback(state, &org_id, &name).await,
        AppCommand::Backups { name, get, to } => {
            apps::validate_name(&name)?;
            if let Some(copy) = get {
                let to = crate::routes::backups::fetch(state, &name, &copy, to.as_deref()).await?;
                println!("{}", to.display());
                return Ok(());
            }
            for copy in crate::routes::backups::names(state, &name).await? {
                println!("{copy}");
            }
            Ok(())
        }
        AppCommand::Follow {
            name,
            url,
            token_file,
            admin_token_file,
            off,
        } => match admin_token_file {
            Some(file) => save_admin_token(state, &org_id, &name, &file).await,
            None => follow(state, &org_id, &name, url.zip(token_file), off).await,
        },
        AppCommand::Remove { name } => remove(state, &org_id, &name).await,
        AppCommand::List => list(&state.pool, &org_id, json).await,
        AppCommand::Show { name } => show(state, &org_id, &name, json).await,
    }
}

/// Dispatch a `turaes secrets ...` subcommand.
pub async fn run_secrets(state: &AppState, cmd: SecretsCommand, org: Option<&str>) -> Result<()> {
    if let SecretsCommand::Reseal = cmd {
        let (env_up, env_total, ssh_up, ssh_total) = crate::secrets::reseal(state).await?;
        println!(
            "env_vars resealed {env_up}/{env_total}; server keys resealed {ssh_up}/{ssh_total}"
        );
        if !state.cfg.auth.secret_previous.is_empty() {
            println!(
                "rotation staged: verify apps still deploy, then unset TURAES_SECRET_PREVIOUS"
            );
        }
        return Ok(());
    }
    let org_id = resolve_org(&state.pool, org).await?;
    match cmd {
        SecretsCommand::Set { app, key, value } => {
            secrets_set(state, &org_id, &app, &key, value).await
        }
        SecretsCommand::Unset { app, key } => secrets_unset(state, &org_id, &app, &key).await,
        SecretsCommand::List { app } => secrets_list(state, &org_id, &app).await,
        SecretsCommand::Reseal => unreachable!("handled above"),
    }
}

async fn secrets_app(state: &AppState, org_id: &str, name: &str) -> Result<Application> {
    sqlx::query_as::<_, Application>("SELECT * FROM applications WHERE name = ? AND org_id = ?")
        .bind(name)
        .bind(org_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| scoped_not_found(name, org_id))
}

/// Resolve a secret value: explicit arg, then `$KEY` from the environment,
/// then stdin when piped. Refuses to hang on an interactive terminal.
fn secrets_value(key: &str, value: Option<String>) -> Result<String> {
    if let Some(v) = value {
        return Ok(v);
    }
    if let Ok(v) = std::env::var(key) {
        if !v.is_empty() {
            return Ok(v);
        }
    }
    use std::io::{IsTerminal, Read};
    if std::io::stdin().is_terminal() {
        return Err(Error::BadRequest(format!(
            "no value for '{key}': pass it, export ${key}, or pipe stdin"
        )));
    }
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(Error::Io)?;
    let value = buf.trim_end_matches(['\r', '\n']).to_string();
    if value.is_empty() {
        return Err(Error::BadRequest(format!(
            "no value for '{key}': stdin was empty"
        )));
    }
    Ok(value)
}

async fn secrets_set(
    state: &AppState,
    org_id: &str,
    app_name: &str,
    key: &str,
    value: Option<String>,
) -> Result<()> {
    crate::routes::env::validate_key(key)?;
    let app = secrets_app(state, org_id, app_name).await?;
    let value = secrets_value(key, value)?;
    turaes_core::unitsafe::check_env_value(key, &value)?;
    let sealed = state.secrets.seal(&value)?;
    let existed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM env_vars WHERE application_id = ? AND key = ?)",
    )
    .bind(&app.id)
    .bind(key)
    .fetch_one(&state.pool)
    .await?;
    sqlx::query(
        "INSERT INTO env_vars (id, application_id, key, value_enc) VALUES (?, ?, ?, ?) \
         ON CONFLICT(application_id, key) DO UPDATE SET value_enc = excluded.value_enc",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&app.id)
    .bind(key)
    .bind(&sealed)
    .execute(&state.pool)
    .await?;
    audit::record(
        state,
        Some(org_id),
        None,
        Some(&app.id),
        "env.set",
        Some("env_var"),
        None,
        Some(&serde_json::json!({"key": key, "via": "cli"}).to_string()),
    )
    .await?;
    println!(
        "{} secret '{key}' for {}",
        if existed { "replaced" } else { "stored" },
        app.name
    );
    Ok(())
}

async fn secrets_unset(state: &AppState, org_id: &str, app_name: &str, key: &str) -> Result<()> {
    let app = secrets_app(state, org_id, app_name).await?;
    let affected = sqlx::query("DELETE FROM env_vars WHERE application_id = ? AND key = ?")
        .bind(&app.id)
        .bind(key)
        .execute(&state.pool)
        .await?
        .rows_affected();
    if affected == 0 {
        return Err(Error::NotFound(format!(
            "no secret '{key}' on {}",
            app.name
        )));
    }
    audit::record(
        state,
        Some(org_id),
        None,
        Some(&app.id),
        "env.unset",
        Some("env_var"),
        None,
        Some(&serde_json::json!({"key": key, "via": "cli"}).to_string()),
    )
    .await?;
    println!("removed secret '{key}' from {}", app.name);
    Ok(())
}

async fn secrets_list(state: &AppState, org_id: &str, app_name: &str) -> Result<()> {
    let app = secrets_app(state, org_id, app_name).await?;
    let keys: Vec<String> =
        sqlx::query_scalar("SELECT key FROM env_vars WHERE application_id = ? ORDER BY key ASC")
            .bind(&app.id)
            .fetch_all(&state.pool)
            .await?;
    if keys.is_empty() {
        println!("no secrets on {}", app.name);
        return Ok(());
    }
    for key in keys {
        println!("{key}");
    }
    Ok(())
}

/// Dispatch a `turaes server ...` subcommand (nodes are platform-global).
pub async fn run_server(state: &AppState, cmd: ServerCommand, json: bool) -> Result<()> {
    match cmd {
        ServerCommand::Add {
            name,
            address,
            ssh_host,
            ssh_port,
            ssh_user,
            ssh_key_file,
        } => {
            server_add(
                state,
                &name,
                &address,
                ssh_host,
                ssh_port,
                ssh_user,
                ssh_key_file,
            )
            .await
        }
        ServerCommand::List => server_list(&state.pool, json).await,
        ServerCommand::Remove { id } => server_remove(state, &id).await,
        ServerCommand::Bootstrap { id } => {
            let output = crate::routes::servers::run_bootstrap(state, &id).await?;
            println!("{output}");
            Ok(())
        }
        ServerCommand::ResetAgent { id } => {
            let server =
                sqlx::query_as::<_, Server>("SELECT * FROM servers WHERE id = ? OR name = ?")
                    .bind(&id)
                    .bind(&id)
                    .fetch_optional(&state.pool)
                    .await?
                    .ok_or_else(|| Error::NotFound(format!("server '{id}'")))?;
            if !crate::grpc::reset_agent_binding(&state.pool, &server.id).await? {
                return Err(Error::BadRequest(
                    "the local server has no agent binding".into(),
                ));
            }
            crate::audit::record(
                state,
                None,
                None,
                None,
                "agent.reset",
                Some("server"),
                Some(&server.id),
                None,
            )
            .await?;
            println!(
                "reset agent binding for {}; the next agent to register as '{}' will be accepted",
                server.name, server.name
            );
            Ok(())
        }
    }
}

async fn server_add(
    state: &AppState,
    name: &str,
    address: &str,
    ssh_host: Option<String>,
    ssh_port: Option<i64>,
    ssh_user: Option<String>,
    ssh_key_file: Option<String>,
) -> Result<()> {
    if name.trim().is_empty() || address.trim().is_empty() {
        return Err(Error::BadRequest(
            "server --name and --address are required".into(),
        ));
    }
    crate::bootstrap::validate_server_input(
        name,
        address,
        ssh_host.as_deref(),
        ssh_user.as_deref(),
        ssh_port,
    )?;
    let ssh_key_enc = match ssh_key_file {
        Some(path) => {
            let key = tokio::fs::read_to_string(&path)
                .await
                .map_err(|e| Error::BadRequest(format!("cannot read ssh key '{path}': {e}")))?;
            Some(state.secrets.seal(&key)?)
        }
        None => None,
    };
    let id = uuid::Uuid::new_v4().to_string();
    let server = sqlx::query_as::<_, Server>(
        "INSERT INTO servers \
         (id, name, address, ssh_host, ssh_port, ssh_user, ssh_key_enc, is_local, status) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 0, 'unknown') RETURNING *",
    )
    .bind(&id)
    .bind(name)
    .bind(address)
    .bind(&ssh_host)
    .bind(ssh_port)
    .bind(&ssh_user)
    .bind(&ssh_key_enc)
    .fetch_one(&state.pool)
    .await
    .map_err(|e| {
        if let sqlx::Error::Database(db) = &e {
            if db.message().contains("UNIQUE") {
                return Error::Conflict(format!("server '{name}' already exists"));
            }
        }
        Error::Db(e)
    })?;
    println!(
        "created server {} ({}) at {}",
        server.name, server.id, server.address
    );
    Ok(())
}

/// Human memory size for the CLI capacity column (`512M`, `1.5G`).
fn fmt_mem(bytes: i64) -> String {
    let mib = bytes.max(0) as f64 / (1024.0 * 1024.0);
    if mib >= 1024.0 {
        format!("{:.1}G", mib / 1024.0)
    } else {
        format!("{mib:.0}M")
    }
}

async fn server_list(pool: &Pool, json: bool) -> Result<()> {
    let servers =
        sqlx::query_as::<_, Server>("SELECT * FROM servers ORDER BY is_local DESC, name ASC")
            .fetch_all(pool)
            .await?;
    let capacity = sqlx::query_as::<_, ServerMetric>(
        "SELECT sm.* FROM server_metrics sm \
         JOIN (SELECT server_id, MAX(recorded_at) AS recorded_at \
               FROM server_metrics GROUP BY server_id) latest \
           ON sm.server_id = latest.server_id AND sm.recorded_at = latest.recorded_at",
    )
    .fetch_all(pool)
    .await?;
    let cap_for = |id: &str| capacity.iter().find(|m| m.server_id == id);
    if json {
        let items: Vec<serde_json::Value> = servers
            .iter()
            .map(|s| {
                let mut v = serde_json::to_value(s).unwrap_or(serde_json::Value::Null);
                v["capacity"] = match cap_for(&s.id) {
                    Some(c) => serde_json::to_value(c).unwrap_or(serde_json::Value::Null),
                    None => serde_json::Value::Null,
                };
                v
            })
            .collect();
        println!("{}", serde_json::json!({ "servers": items }));
        return Ok(());
    }
    println!(
        "NAME             STATUS     CPU     MEM            ADDRESS                  LOCAL  ID"
    );
    for s in &servers {
        let (cpu, mem) = match cap_for(&s.id) {
            Some(c) => (
                format!("{:.1}%", c.cpu_pct.clamp(0.0, 100.0)),
                format!("{}/{}", fmt_mem(c.mem_bytes), fmt_mem(c.mem_total_bytes)),
            ),
            None => ("—".to_string(), "—".to_string()),
        };
        println!(
            "{:<16} {:<10} {:<7} {:<14} {:<24} {:<6} {}",
            s.name,
            s.status,
            cpu,
            mem,
            s.address,
            if s.is_local { "yes" } else { "no" },
            s.id
        );
    }
    Ok(())
}

async fn server_remove(state: &AppState, id: &str) -> Result<()> {
    let server = sqlx::query_as::<_, Server>("SELECT * FROM servers WHERE id = ? OR name = ?")
        .bind(id)
        .bind(id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("server '{id}'")))?;
    if server.is_local {
        return Err(Error::BadRequest(
            "the local server cannot be removed (it represents this host)".into(),
        ));
    }
    let in_use: i64 = sqlx::query_scalar("SELECT count(*) FROM applications WHERE server_id = ?")
        .bind(&server.id)
        .fetch_one(&state.pool)
        .await?;
    if in_use > 0 {
        return Err(Error::Conflict(format!(
            "{in_use} application(s) are still placed on this server"
        )));
    }
    sqlx::query("DELETE FROM servers WHERE id = ?")
        .bind(&server.id)
        .execute(&state.pool)
        .await?;
    println!("removed server {}", server.name);
    Ok(())
}

fn scoped_not_found(name: &str, org_id: &str) -> Error {
    Error::NotFound(format!(
        "no application named '{name}' in organization '{org_id}'"
    ))
}

#[allow(clippy::too_many_arguments)]
async fn add(
    state: &AppState,
    org_id: &str,
    name: &str,
    binary: Option<String>,
    command: Option<Vec<String>>,
    workdir: Option<String>,
    publish_dir: Option<String>,
    kind: &str,
    port: Option<u16>,
    domain: Option<String>,
    health: &str,
    metrics: &str,
    runtime: &str,
    args: Option<&str>,
) -> Result<()> {
    apps::validate_name(name)?;
    crate::routes::app_validation::ensure_name_installable(state, name, "local", true).await?;
    if !matches!(runtime, "systemd" | "proc") {
        return Err(Error::BadRequest(
            "runtime must be 'systemd' or 'proc'".into(),
        ));
    }
    // Reuse the API's kind/shape rules so CLI and dashboard agree. Workers
    // expose nothing to scrape, so the CLI default metrics path is dropped.
    let shape = apps::CreateApp {
        name: name.to_string(),
        description: None,
        binary_path: binary,
        args: args.map(str::to_string),
        command,
        workdir,
        publish_dir,
        kind: Some(kind.to_string()),
        port,
        health_path: Some(health.to_string()),
        metrics_path: if kind == "worker" {
            None
        } else {
            Some(metrics.to_string())
        },
        domain: domain.clone(),
        server_id: None,
        runtime: Some(runtime.to_string()),
        auto_restart: None,
        mem_limit_mb: None,
        cpu_quota_pct: None,
        local_only: None,
        strict: None,
        env: None,
        builds: None,
        web: None,
    };
    let (kind, port, binary_path) = apps::resolve_kind_shape(&shape).await?;
    if port != 0 {
        apps::ensure_port_free(&state.pool, port, state.cfg.runtime.slot_offset as i64, "").await?;
    }
    quotas::ensure_capacity(&state.pool, org_id, "", None, None).await?;
    if domain.as_ref().is_some_and(|d| !d.is_empty()) {
        quotas::ensure_domain_capacity(&state.pool, org_id).await?;
    }
    let command_json = shape
        .command
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| Error::BadRequest(format!("invalid command argv: {e}")))?;
    let id = uuid::Uuid::new_v4().to_string();
    let app = sqlx::query_as::<_, Application>(
        "INSERT INTO applications \
         (id, org_id, name, binary_path, args, port, health_path, metrics_path, domain, runtime, \
          auto_restart, kind, command, workdir, publish_dir, status, desired_state) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, 'stopped', 'stopped') RETURNING *",
    )
    .bind(&id)
    .bind(org_id)
    .bind(name)
    .bind(&binary_path)
    .bind(args)
    .bind(port)
    .bind(health)
    .bind(metrics)
    .bind(&domain)
    .bind(runtime)
    .bind(&kind)
    .bind(&command_json)
    .bind(&shape.workdir)
    .bind(&shape.publish_dir)
    .fetch_one(&state.pool)
    .await
    .map_err(|e| {
        if let sqlx::Error::Database(db) = &e {
            if db.message().contains("UNIQUE") {
                return Error::Conflict(format!("application '{name}' already exists"));
            }
        }
        Error::Db(e)
    })?;
    // Seed the first placement, mirroring the API.
    sqlx::query(
        "INSERT OR IGNORE INTO app_servers (id, application_id, server_id, port) \
         VALUES (?, ?, 'local', ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&app.id)
    .bind(app.port)
    .execute(&state.pool)
    .await?;
    audit::record(
        state,
        Some(org_id),
        None,
        Some(&app.id),
        "app.create",
        Some("application"),
        Some(&app.id),
        Some(&serde_json::json!({"name": app.name, "port": app.port, "via": "cli"}).to_string()),
    )
    .await?;
    println!("created {} ({})", app.name, app.id);
    Ok(())
}

async fn deploy(state: &AppState, org_id: &str, name: &str) -> Result<()> {
    let app = sqlx::query_as::<_, Application>(
        "SELECT * FROM applications WHERE name = ? AND org_id = ?",
    )
    .bind(name)
    .bind(org_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| scoped_not_found(name, org_id))?;
    let dep_id = crate::deploy::queue_app(state, &app).await?;
    let out = finish_deploy(state, &dep_id).await?;
    audit::record(
        state,
        Some(org_id),
        None,
        Some(&app.id),
        "app.deploy",
        Some("deployment"),
        Some(&dep_id),
        Some(&serde_json::json!({"artifact": out.artifact_hash, "via": "cli"}).to_string()),
    )
    .await?;
    println!(
        "deployed {} -> {} ({})",
        app.name,
        out.state.as_status(),
        out.artifact_hash
    );
    Ok(())
}

/// Wait for a queued deploy. Without a running server this process does the
/// work, and must not exit before the replaced version is stopped.
async fn finish_deploy(state: &AppState, dep_id: &str) -> Result<turaes_runtime::DeployOutcome> {
    let out = crate::reconcile::wait(state, dep_id).await;
    if out.is_ok() && crate::reconcile::is_draining(state, dep_id).await? {
        eprintln!("the new version is up; stopping the previous one");
    }
    crate::reconcile::finish(state).await;
    out
}

async fn rollback(state: &AppState, org_id: &str, name: &str) -> Result<()> {
    let app = sqlx::query_as::<_, Application>(
        "SELECT * FROM applications WHERE name = ? AND org_id = ?",
    )
    .bind(name)
    .bind(org_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| scoped_not_found(name, org_id))?;
    // Static trees roll back by cutting to the surviving slot.
    if app.kind == "static" {
        let dep_id = crate::deploy::queue_static_rollback(state, &app).await?;
        let out = finish_deploy(state, &dep_id).await?;
        audit::record(
            state,
            Some(org_id),
            None,
            Some(&app.id),
            "app.rollback",
            Some("deployment"),
            Some(&dep_id),
            Some(&serde_json::json!({"via": "cli"}).to_string()),
        )
        .await?;
        println!("rolled back {} ({})", app.name, out.state.as_status());
        return Ok(());
    }
    // Command apps version config, not bytes: redeploy the current argv.
    if app.command.is_some() {
        let dep_id = crate::deploy::queue_app(state, &app).await?;
        let out = finish_deploy(state, &dep_id).await?;
        audit::record(
            state,
            Some(org_id),
            None,
            Some(&app.id),
            "app.rollback",
            Some("deployment"),
            Some(&dep_id),
            Some(
                &serde_json::json!({"rolled_back_to": out.artifact_hash, "via": "cli"}).to_string(),
            ),
        )
        .await?;
        println!(
            "rolled back {} -> {} ({})",
            app.name,
            out.artifact_hash,
            out.state.as_status()
        );
        return Ok(());
    }
    let hashes: Vec<String> = sqlx::query_scalar(
        "SELECT artifact_hash FROM deployments \
         WHERE application_id = ? AND artifact_hash IS NOT NULL ORDER BY rowid DESC",
    )
    .bind(&app.id)
    .fetch_all(&state.pool)
    .await?;
    let previous = crate::deploy::select_previous_artifact(&hashes).ok_or_else(|| {
        Error::BadRequest("no previous build to roll back to (deploy at least twice first)".into())
    })?;
    if !crate::remote::ensure_local(state, &previous).await? {
        return Err(Error::NotFound(format!(
            "build {previous} is no longer in the store"
        )));
    }
    let dep_id = crate::deploy::queue_hash(state, &app, &previous, Default::default()).await?;
    let out = finish_deploy(state, &dep_id).await?;
    audit::record(
        state,
        Some(org_id),
        None,
        Some(&app.id),
        "app.rollback",
        Some("deployment"),
        Some(&dep_id),
        Some(&serde_json::json!({"rolled_back_to": previous, "via": "cli"}).to_string()),
    )
    .await?;
    println!(
        "rolled back {} -> {} ({})",
        app.name,
        previous,
        out.state.as_status()
    );
    Ok(())
}

/// Save the admin key of the store an app follows, once the store accepts it.
async fn save_admin_token(
    state: &AppState,
    org_id: &str,
    name: &str,
    file: &std::path::Path,
) -> Result<()> {
    let app = secrets_app(state, org_id, name).await?;
    let follows = crate::follow::status(&state.pool, &app.id)
        .await?
        .ok_or_else(|| Error::BadRequest(format!("'{name}' does not follow a build store")))?;
    let token = tokio::fs::read_to_string(file)
        .await
        .map_err(|e| Error::BadRequest(format!("cannot read {}: {e}", file.display())))?;
    let admin = crate::store_admin::Admin::new(&follows.url, &token);
    let known = admin.list().await?;
    admin.save(state).await?;
    println!(
        "{} can be managed from the dashboard ({} apps allowed)",
        follows.url,
        known.len()
    );
    Ok(())
}

async fn follow(
    state: &AppState,
    org_id: &str,
    name: &str,
    source: Option<(String, std::path::PathBuf)>,
    off: bool,
) -> Result<()> {
    let app = secrets_app(state, org_id, name).await?;
    let changed = match (&source, off) {
        (Some((url, token_file)), _) => {
            let token = tokio::fs::read_to_string(token_file).await?;
            let source = crate::follow::Source {
                url: url.clone(),
                token: Some(token),
                repo: None,
                admin_token: None,
            };
            crate::follow::set(state, &app, &source).await?;
            Some(serde_json::json!({"url": url, "via": "cli"}))
        }
        (None, true) => {
            crate::follow::unset(state, &app.id).await?;
            Some(serde_json::json!({"off": true, "via": "cli"}))
        }
        (None, false) => None,
    };
    if let Some(meta) = changed {
        audit::record(
            state,
            Some(org_id),
            None,
            Some(&app.id),
            "app.follow",
            Some("application"),
            Some(&app.id),
            Some(&meta.to_string()),
        )
        .await?;
    }
    match crate::follow::status(&state.pool, &app.id).await? {
        None => println!("{name} does not follow any builds"),
        Some(f) => {
            println!("{name} follows {}", f.url);
            println!("  newest build handled: {}", f.last_number);
            println!(
                "  last result: {}",
                f.last_result.as_deref().unwrap_or("none yet")
            );
            println!(
                "  last check (UTC): {}",
                f.checked_at.as_deref().unwrap_or("never")
            );
        }
    }
    Ok(())
}

/// Remove an application: stop its runtime units (legacy + both slots) and
/// delete it. Placements and deployments cascade in the database.
async fn remove(state: &AppState, org_id: &str, name: &str) -> Result<()> {
    let app = sqlx::query_as::<_, Application>(
        "SELECT * FROM applications WHERE name = ? AND org_id = ?",
    )
    .bind(name)
    .bind(org_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| scoped_not_found(name, org_id))?;
    audit::record(
        state,
        Some(org_id),
        None,
        Some(&app.id),
        "app.delete",
        Some("application"),
        Some(&app.id),
        Some(&serde_json::json!({"name": app.name, "via": "cli"}).to_string()),
    )
    .await?;
    let removed = crate::routes::apps::remove_app(state, &app).await;
    crate::reconcile::finish(state).await;
    removed?;
    println!("removed {}", app.name);
    Ok(())
}

async fn list(pool: &Pool, org_id: &str, json: bool) -> Result<()> {
    let apps = sqlx::query_as::<_, Application>(
        "SELECT * FROM applications WHERE org_id = ? ORDER BY created_at DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    if json {
        println!("{}", serde_json::json!({ "applications": apps }));
        return Ok(());
    }
    if apps.is_empty() {
        println!("no applications");
        return Ok(());
    }
    println!("NAME             STATUS     PORT    DOMAIN                   BINARY");
    for a in apps {
        println!(
            "{:<16} {:<10} {:<7} {:<24} {}",
            a.name,
            a.status,
            a.port,
            a.domain.unwrap_or_else(|| "-".into()),
            a.binary_path
        );
    }
    Ok(())
}

async fn show(state: &AppState, org_id: &str, name: &str, json: bool) -> Result<()> {
    use sqlx::Row;

    let app = sqlx::query_as::<_, Application>(
        "SELECT * FROM applications WHERE name = ? AND org_id = ?",
    )
    .bind(name)
    .bind(org_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| scoped_not_found(name, org_id))?;
    if json {
        println!("{}", serde_json::json!({ "application": app }));
        return Ok(());
    }

    println!("app        {}", app.name);
    println!("status     {}", app.status);
    println!("runtime    {}", app.runtime);
    println!("port       {}", app.port);
    println!(
        "domain     {}",
        app.domain.clone().unwrap_or_else(|| "-".into())
    );
    println!("binary     {}", app.binary_path);

    let metric = sqlx::query(
        "SELECT cpu_pct, mem_bytes, recorded_at FROM app_metrics \
         WHERE application_id = ? ORDER BY recorded_at DESC LIMIT 1",
    )
    .bind(&app.id)
    .fetch_optional(&state.pool)
    .await?;
    match metric {
        Some(row) => {
            let cpu: f64 = row.try_get("cpu_pct").unwrap_or(0.0);
            let mem: i64 = row.try_get("mem_bytes").unwrap_or(0);
            let at: String = row.try_get("recorded_at").unwrap_or_default();
            println!("cpu        {cpu:.1}%");
            println!("memory     {:.1} MB", mem as f64 / 1_048_576.0);
            println!("sampled_at {at}");
        }
        None => println!("cpu        (no samples yet)"),
    }

    let (visits, uniques) = visits_24h(&state.pool, &app.id).await?;
    println!("visits_24h {visits}");
    println!("unique_24h {uniques}");

    let health = sqlx::query(
        "SELECT status, status_code, response_time_ms, checked_at FROM health_results \
         WHERE application_id = ? ORDER BY checked_at DESC LIMIT 1",
    )
    .bind(&app.id)
    .fetch_optional(&state.pool)
    .await?;
    if let Some(row) = health {
        let status: String = row.try_get("status").unwrap_or_default();
        let code: Option<i64> = row.try_get("status_code").ok();
        let ms: Option<i64> = row.try_get("response_time_ms").ok();
        let at: String = row.try_get("checked_at").unwrap_or_default();
        println!(
            "health     {status} ({} {}) at {at}",
            code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
            ms.map(|m| format!("{m}ms")).unwrap_or_else(|| "-".into())
        );
    }
    Ok(())
}

/// Visits of the last day, and the unique visitors of the largest region. Those
/// are estimates that cannot be added up, so each region counts with its latest.
pub(crate) async fn visits_24h(pool: &turaes_core::db::Pool, app_id: &str) -> Result<(i64, i64)> {
    // SQLite takes `uniques` from the row that has the max() time.
    Ok(sqlx::query_as(
        "SELECT COALESCE(SUM(v), 0), COALESCE(MAX(uniques), 0) FROM ( \
           SELECT SUM(visits) AS v, uniques, MAX(recorded_at) FROM visit_metrics \
           WHERE application_id = ? AND recorded_at >= datetime('now', '-24 hours') \
           GROUP BY region)",
    )
    .bind(app_id)
    .fetch_one(pool)
    .await?)
}
