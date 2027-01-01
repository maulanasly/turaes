//! Application CRUD, deploy, and per-app metric/visitor reads.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::{Deserialize, Deserializer};

use turaes_core::config::Config;
use turaes_core::db::Pool;
use turaes_core::models::{Application, Deployment};
use turaes_core::{Error, Result};
use turaes_runtime::Slot;

use crate::audit;
use crate::authz::{self, CurrentUser, Role};
use crate::deploy::{
    queue_app, queue_hash, queue_static_rollback, remove_local_install, request_action,
    runtime_for, select_previous_artifact, spec_for, spec_for_slot, Label,
};
use crate::extract::OptionalJson;
use crate::reconcile;
use crate::routes::app_validation::{self, CheckedDraft, PreflightReport};
use crate::routes::registry::{self, DeployBody};
use crate::routes::{quotas, web};
use crate::routing::refresh_proxy_routes;
use crate::state::AppState;
use turaes_core::FieldIssue;

/// Body for creating an application.
#[derive(Debug, Deserialize)]
pub struct CreateApp {
    /// Slug (lowercase letters, digits, dashes).
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Absolute path to the prebuilt binary (required unless `command` is set,
    /// in which case the server uses `command[0]`; ignored for `static`).
    pub binary_path: Option<String>,
    /// Optional arguments.
    pub args: Option<String>,
    /// Exec argv for interpreted apps (mutually exclusive with meaningful
    /// `args`; the binary runs `command`, not `binary_path + args`).
    pub command: Option<Vec<String>>,
    /// Working directory override.
    pub workdir: Option<String>,
    /// Source directory synced for `static` apps.
    pub publish_dir: Option<String>,
    /// `service` (default), `static`, or `worker`.
    pub kind: Option<String>,
    /// Loopback port (`service`/`static` require one; `worker` passes 0/omit).
    pub port: Option<u16>,
    /// Health path (defaults to `/health`).
    pub health_path: Option<String>,
    /// Metrics path (defaults to `/metrics`).
    pub metrics_path: Option<String>,
    /// Primary hostname.
    pub domain: Option<String>,
    /// Node to place the app on (defaults to `local`).
    pub server_id: Option<String>,
    /// `systemd` (default) or `proc`.
    pub runtime: Option<String>,
    /// Restart on unhealthy (defaults to true).
    pub auto_restart: Option<bool>,
    /// Resident memory ceiling in MiB (systemd only).
    pub mem_limit_mb: Option<i64>,
    /// CPU ceiling in percent of one core (systemd only).
    pub cpu_quota_pct: Option<i64>,
    /// No network beyond the server itself (systemd only, default false).
    pub local_only: Option<bool>,
    /// Stricter systemd sandbox (systemd only, default false).
    pub strict: Option<bool>,
    /// Variables, stored together with the app so that a build cannot start
    /// without them.
    pub env: Option<BTreeMap<String, String>>,
    /// Build store to follow instead of a binary on this host.
    pub builds: Option<crate::follow::Source>,
    /// Let the server's agent set up nginx and a certificate for `domain`.
    pub web: Option<web::Settings>,
}

impl CreateApp {
    /// The upload limit of the web address to set up, if one was asked for.
    fn check_web(&self, user: &CurrentUser) -> Result<Option<i64>> {
        let Some(settings) = &self.web else {
            return Ok(None);
        };
        web::require_operator(user)?;
        web::check(
            settings,
            self.kind.as_deref().unwrap_or("service"),
            self.server_id.as_deref().unwrap_or("local"),
            self.domain.as_deref(),
        )
        .map(Some)
    }

    /// An app that follows builds never reads its binary path, but the column
    /// is required.
    fn fill_binary_path(&mut self, cfg: &Config) {
        let missing = self
            .binary_path
            .as_deref()
            .is_none_or(|b| b.trim().is_empty());
        if self.builds.is_some() && missing {
            self.binary_path = Some(format!("{}/{}", cfg.runtime.bin_dir, self.name));
        }
    }

    /// Check the parts only creation has: variables and build store.
    async fn check_extras(
        &self,
        state: &AppState,
        user: &CurrentUser,
    ) -> Vec<Result<Option<crate::follow::Checked>>> {
        let mut results = Vec::new();
        if let Some(env) = &self.env {
            results.push(crate::routes::env::check_all(env).map(|()| None));
        }
        if let Some(source) = &self.builds {
            let kind = self.kind.as_deref().unwrap_or("service");
            results.push(
                if let Err(e) = crate::routes::builds::require_operator(user) {
                    Err(e)
                } else if kind != "service" || self.command.is_some() {
                    Err(Error::FieldValidation {
                        field: "builds_url".into(),
                        detail: "only web services without an explicit command can follow builds"
                            .into(),
                    })
                } else {
                    crate::follow::resolve(state, &self.name, source, true)
                        .await
                        .map(Some)
                },
            );
        }
        results
    }
}

/// Query for historical stats.
#[derive(Debug, Deserialize)]
pub struct StatsQuery {
    /// Look-back window in hours (default 1, max 720).
    pub hours: Option<i64>,
}

/// Query for deployment history.
#[derive(Debug, Deserialize)]
pub struct DeploymentsQuery {
    /// Max rows (default 20, max 200).
    pub limit: Option<i64>,
}

/// Body for the explicit maintenance toggle.
#[derive(Debug, Deserialize)]
pub struct MaintenanceToggle {
    /// Park hostnames (503 page) when true; restore routes when false.
    pub enabled: bool,
}

/// Body for editing an application (all fields optional).
#[derive(Debug, Deserialize)]
pub struct UpdateApp {
    /// Description.
    pub description: Option<String>,
    /// ExecStart arguments.
    pub args: Option<String>,
    /// Loopback port.
    pub port: Option<u16>,
    /// Health path.
    pub health_path: Option<String>,
    /// Metrics path.
    pub metrics_path: Option<String>,
    /// Primary hostname.
    pub domain: Option<String>,
    /// `systemd` or `proc`.
    pub runtime: Option<String>,
    /// Restart on unhealthy.
    pub auto_restart: Option<bool>,
    /// Node placement.
    pub server_id: Option<String>,
    /// Resident memory ceiling in MiB (systemd only). Absent keeps, `null`
    /// clears, a number sets.
    #[serde(default, deserialize_with = "deserialize_patch_value")]
    pub mem_limit_mb: PatchValue<i64>,
    /// CPU ceiling in percent of one core (systemd only). Same tri-state.
    #[serde(default, deserialize_with = "deserialize_patch_value")]
    pub cpu_quota_pct: PatchValue<i64>,
    /// No network beyond the server itself (systemd only).
    pub local_only: Option<bool>,
    /// Stricter systemd sandbox (systemd only, default false).
    pub strict: Option<bool>,
    /// Exec argv for interpreted apps (absent keeps, `null` clears).
    #[serde(default, deserialize_with = "deserialize_patch_value")]
    pub command: PatchValue<Vec<String>>,
    /// Working directory override (absent keeps, `null` clears).
    #[serde(default, deserialize_with = "deserialize_patch_value")]
    pub workdir: PatchValue<String>,
    /// Source directory synced for `static` apps (absent keeps, `null` clears).
    #[serde(default, deserialize_with = "deserialize_patch_value")]
    pub publish_dir: PatchValue<String>,
}

/// Tri-state PATCH value: omitted preserves, JSON null clears, a value replaces.
#[derive(Debug, Default, PartialEq, Clone)]
pub enum PatchValue<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}

impl<T> PatchValue<T> {
    pub(crate) fn apply(self, current: Option<T>) -> Option<T> {
        match self {
            Self::Missing => current,
            Self::Null => None,
            Self::Value(value) => Some(value),
        }
    }
}

fn deserialize_patch_value<'de, D, T>(
    deserializer: D,
) -> std::result::Result<PatchValue<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(match Option::<T>::deserialize(deserializer)? {
        Some(value) => PatchValue::Value(value),
        None => PatchValue::Null,
    })
}

fn at_field(error: Error, field: &str) -> Error {
    match error {
        Error::BadRequest(detail) => Error::FieldValidation {
            field: field.into(),
            detail,
        },
        Error::Conflict(detail) => Error::FieldConflict {
            field: field.into(),
            detail,
        },
        other => other,
    }
}

fn quota_field(error: Error) -> Error {
    match error {
        Error::Conflict(detail) if detail.starts_with("memory quota") => {
            at_field(Error::Conflict(detail), "mem_limit_mb")
        }
        Error::Conflict(detail) if detail.starts_with("CPU quota") => {
            at_field(Error::Conflict(detail), "cpu_quota_pct")
        }
        other => other,
    }
}

/// Build the effective draft for a create request.
fn draft_from_create(
    state: &AppState,
    org_id: &str,
    input: &CreateApp,
    operator: bool,
) -> CheckedDraft {
    let command = input.command.clone();
    let args = if command.is_some() {
        None
    } else {
        input.args.clone()
    };
    let binary_path = command
        .as_ref()
        .and_then(|argv| argv.first().cloned())
        .or_else(|| input.binary_path.clone());
    CheckedDraft {
        name: input.name.clone(),
        kind: input.kind.clone().unwrap_or_else(|| "service".into()),
        binary_path,
        args,
        command,
        publish_dir: input.publish_dir.clone(),
        workdir: input.workdir.clone(),
        port: input.port.map(|p| p as i64).unwrap_or(0),
        domain: input.domain.clone(),
        server_id: input.server_id.clone().unwrap_or_else(|| "local".into()),
        runtime: input
            .runtime
            .clone()
            .unwrap_or_else(|| state.cfg.runtime.driver.clone()),
        mem_limit_mb: input.mem_limit_mb,
        cpu_quota_pct: input.cpu_quota_pct,
        local_only: input.local_only.unwrap_or(false),
        strict: input.strict.unwrap_or(false),
        metrics_path: input.metrics_path.clone(),
        follows_builds: input.builds.is_some(),
        web_managed: input.web.is_some(),
        except_app_id: String::new(),
        operator,
        is_create: true,
        check_domain_budget: input
            .domain
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty()),
        org_id: org_id.to_string(),
    }
}

/// Build the effective draft for an update request, mirroring the PATCH
/// tri-state resolution in `update()`.
fn draft_from_update(app: &Application, org_id: &str, input: &UpdateApp) -> CheckedDraft {
    let command = match &input.command {
        PatchValue::Null => None,
        PatchValue::Value(argv) => Some(argv.clone()),
        PatchValue::Missing => app
            .command
            .as_deref()
            .and_then(|c| serde_json::from_str(c).ok()),
    };
    let command_was_set = matches!(&input.command, PatchValue::Value(_));
    let args = if command_was_set {
        None
    } else {
        input.args.clone().or(app.args.clone())
    };
    let binary_path = command
        .as_ref()
        .and_then(|argv| argv.first().cloned())
        .or_else(|| Some(app.binary_path.clone()));
    // Normalized input domain for the budget check, mirroring `update()`:
    // only a changed, valid domain consumes budget.
    let norm_input_domain: Option<String> = input
        .domain
        .as_deref()
        .filter(|d| !d.trim().is_empty())
        .and_then(|d| crate::routes::domains::validate_domain(d).ok());
    CheckedDraft {
        name: app.name.clone(),
        kind: app.kind.clone(),
        binary_path,
        args,
        command,
        publish_dir: input.publish_dir.clone().apply(app.publish_dir.clone()),
        workdir: input.workdir.clone().apply(app.workdir.clone()),
        port: input.port.map(|p| p as i64).unwrap_or(app.port),
        domain: input.domain.clone().or(app.domain.clone()),
        server_id: input
            .server_id
            .clone()
            .unwrap_or_else(|| app.server_id.clone()),
        runtime: input.runtime.clone().unwrap_or_else(|| app.runtime.clone()),
        mem_limit_mb: input.mem_limit_mb.clone().apply(app.mem_limit_mb),
        cpu_quota_pct: input.cpu_quota_pct.clone().apply(app.cpu_quota_pct),
        local_only: input.local_only.unwrap_or(app.local_only),
        strict: input.strict.unwrap_or(app.strict),
        metrics_path: input.metrics_path.clone().or(app.metrics_path.clone()),
        follows_builds: false,
        web_managed: false,
        except_app_id: app.id.clone(),
        // Create-only checks read this; updates never consult it.
        operator: false,
        is_create: false,
        check_domain_budget: norm_input_domain.is_some() && norm_input_domain != app.domain,
        org_id: org_id.to_string(),
    }
}

/// Body for rollback (optional explicit target).
#[derive(Debug, Deserialize, Default)]
pub struct RollbackBody {
    /// Artifact hash to roll back to (defaults to the previous build).
    pub artifact_hash: Option<String>,
    /// Redeploy even a yanked release (Admin only).
    pub force: Option<bool>,
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if valid {
        Ok(())
    } else {
        Err(Error::BadRequest(
            "name must be a lowercase slug of a-z, 0-9 and '-'".into(),
        ))
    }
}

/// The `proc` runtime cannot confine, so the setting would promise a protection
/// that is not there.
pub(crate) fn validate_strict(strict: bool, runtime: &str) -> Result<()> {
    if strict && runtime == "proc" {
        return Err(Error::FieldValidation {
            field: "strict".into(),
            detail: "requires systemd; choose systemd or turn off stricter protection".into(),
        });
    }
    Ok(())
}

/// As [`validate_strict`], for the network.
pub(crate) fn validate_local_only(local_only: bool, runtime: &str) -> Result<()> {
    if local_only && runtime == "proc" {
        return Err(Error::FieldValidation {
            field: "local_only".into(),
            detail: "requires systemd; choose systemd or allow internet access".into(),
        });
    }
    Ok(())
}

/// Fetch an app scoped to an organization. Cross-org ids yield `NotFound` so
/// one tenant can never probe another tenant's applications.
/// Validate per-app resource limits. The `proc` runtime cannot confine, so
/// limits with it are rejected instead of silently ignored.
pub(crate) fn validate_limits(
    mem_mb: Option<i64>,
    cpu_pct: Option<i64>,
    runtime: &str,
) -> Result<()> {
    if let Some(m) = mem_mb {
        if !(16..=65536).contains(&m) {
            return Err(Error::FieldValidation {
                field: "mem_limit_mb".into(),
                detail: "must be between 16 and 65536 MiB".into(),
            });
        }
    }
    if let Some(c) = cpu_pct {
        if !(1..=6400).contains(&c) {
            return Err(Error::FieldValidation {
                field: "cpu_quota_pct".into(),
                detail: "must be between 1 and 6400 percent".into(),
            });
        }
    }
    if (mem_mb.is_some() || cpu_pct.is_some()) && runtime == "proc" {
        return Err(Error::FieldValidation {
            field: "runtime".into(),
            detail: "resource limits require systemd; choose systemd or clear both limits".into(),
        });
    }
    Ok(())
}

pub(crate) async fn fetch_org_app(pool: &Pool, org_id: &str, id: &str) -> Result<Application> {
    sqlx::query_as::<_, Application>("SELECT * FROM applications WHERE id = ? AND org_id = ?")
        .bind(id)
        .bind(org_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("application {id}")))
}

/// Reject a loopback port (and its blue/green slot pair) already claimed by
/// another application. Ports are a host-global resource shared by all orgs.
pub(crate) async fn ensure_port_free(
    pool: &Pool,
    port: i64,
    offset: i64,
    except_id: &str,
) -> Result<()> {
    // The blue/green pair must fit the 16-bit range: without this, slot B
    // truncates on `as u16` and the proxy dials a phantom port.
    if port <= 0 || port > 65535 || port + offset > 65535 {
        return Err(Error::FieldValidation {
            field: "port".into(),
            detail: format!(
                "port {port} (or its blue/green pair at {}) is outside 1-65535",
                port + offset
            ),
        });
    }
    let paired = port + offset;
    let clash: Option<String> = sqlx::query_scalar(
        "SELECT name FROM applications \
         WHERE kind != 'worker' AND id != ? \
         AND (port = ? OR port = ? OR port + ? = ? OR port + ? = ?) \
         LIMIT 1",
    )
    .bind(except_id)
    .bind(port)
    .bind(paired)
    .bind(offset)
    .bind(port)
    .bind(offset)
    .bind(paired)
    .fetch_optional(pool)
    .await?;
    if let Some(name) = clash {
        return Err(Error::Conflict(format!(
            "port {port} (or its blue/green pair) is already claimed by '{name}'"
        )));
    }
    Ok(())
}

/// `GET /api/v1/orgs/{org}/apps`
pub async fn list(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(org): Path<String>,
    Query(q): Query<super::LimitQuery>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Viewer).await?;
    let apps = sqlx::query_as::<_, Application>(
        "SELECT * FROM applications WHERE org_id = ? ORDER BY created_at DESC LIMIT ?",
    )
    .bind(&org_id)
    .bind(super::LimitQuery::effective(q.limit))
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(serde_json::json!({ "applications": apps })))
}

/// Validate kind/shape fields, mirroring `AppManifest::validate`. Returns the
/// effective (db_port, binary_path): workers bind nothing (port 0), command
/// apps execute argv[0] (which becomes their binary path), static apps sync
/// their publish dir.
pub(crate) async fn resolve_kind_shape(input: &CreateApp) -> Result<(String, i64, String)> {
    let kind = input.kind.clone().unwrap_or_else(|| "service".into());
    if !matches!(kind.as_str(), "service" | "static" | "worker") {
        return Err(Error::FieldValidation {
            field: "kind".into(),
            detail: "choose service, static or worker".into(),
        });
    }
    if input.args.is_some() && input.command.is_some() {
        return Err(Error::FieldValidation {
            field: "args".into(),
            detail: "cannot be combined with command; command already contains its arguments"
                .into(),
        });
    }
    if input
        .binary_path
        .as_deref()
        .is_some_and(|b| !b.trim().is_empty())
        && input.command.is_some()
    {
        return Err(Error::FieldValidation {
            field: "binary_path".into(),
            detail: "cannot be combined with command; command[0] is the executable".into(),
        });
    }
    if let Some(argv) = &input.command {
        if argv.is_empty() || argv.iter().any(|a| a.trim().is_empty()) {
            return Err(Error::FieldValidation {
                field: "command".into(),
                detail: "must contain a non-empty executable and arguments".into(),
            });
        }
        if argv[0].contains(' ') {
            return Err(Error::FieldValidation {
                field: "command".into(),
                detail: "the executable path cannot contain spaces; no shell is used".into(),
            });
        }
        if tokio::fs::metadata(&argv[0]).await.is_err() {
            return Err(Error::FieldValidation {
                field: "command".into(),
                detail: format!("executable '{}' does not exist or is not readable", argv[0]),
            });
        }
    }
    let binary_path = if let Some(argv) = &input.command {
        argv[0].clone()
    } else if kind == "static" {
        match input.publish_dir.as_deref() {
            Some(d) if !d.trim().is_empty() => d.to_string(),
            _ => {
                return Err(Error::FieldValidation {
                    field: "publish_dir".into(),
                    detail: "is required for a static site".into(),
                });
            }
        }
    } else {
        match input.binary_path.as_deref() {
            Some(b) if !b.trim().is_empty() => b.to_string(),
            _ => {
                return Err(Error::FieldValidation {
                    field: "binary_path".into(),
                    detail: "is required for this workload".into(),
                })
            }
        }
    };
    if kind == "static" && (input.binary_path.is_some() || input.command.is_some()) {
        return Err(Error::FieldValidation {
            field: "kind".into(),
            detail: "static sites use a source directory, not a binary or command".into(),
        });
    }
    if kind != "static" && input.publish_dir.is_some() {
        return Err(Error::FieldValidation {
            field: "publish_dir".into(),
            detail: "is only valid for a static site".into(),
        });
    }
    let port = match kind.as_str() {
        "worker" => match input.port {
            None | Some(0) => 0,
            Some(_) => {
                return Err(Error::FieldValidation {
                    field: "port".into(),
                    detail: "workers do not listen on a port; leave it empty".into(),
                });
            }
        },
        _ => match input.port {
            Some(p) if p != 0 => p as i64,
            _ => {
                return Err(Error::FieldValidation {
                    field: "port".into(),
                    detail: "is required for a service or static site".into(),
                })
            }
        },
    };
    if kind == "worker" {
        if input.domain.as_ref().is_some_and(|d| !d.is_empty()) {
            return Err(Error::FieldValidation {
                field: "domain".into(),
                detail: "workers have no public route; leave this empty".into(),
            });
        }
        if input.metrics_path.is_some() {
            return Err(Error::FieldValidation {
                field: "metrics_path".into(),
                detail: "workers do not expose an HTTP metrics route".into(),
            });
        }
    }
    Ok((kind, port, binary_path))
}

/// Body for preflight validation: the same draft shape as create, all
/// fields optional (absent means "keep existing" when `app_id` is set).
#[derive(Debug, Deserialize)]
pub struct PreflightBody {
    /// Existing app id when previewing an edit.
    pub app_id: Option<String>,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub binary_path: Option<String>,
    pub args: Option<String>,
    pub command: Option<Vec<String>>,
    pub publish_dir: Option<String>,
    pub port: Option<i64>,
    pub domain: Option<String>,
    pub server_id: Option<String>,
    pub runtime: Option<String>,
    pub mem_limit_mb: Option<i64>,
    pub cpu_quota_pct: Option<i64>,
    /// No network beyond the server itself.
    pub local_only: Option<bool>,
    /// Stricter systemd sandbox (systemd only, default false).
    pub strict: Option<bool>,
    pub metrics_path: Option<String>,
    pub env: Option<BTreeMap<String, String>>,
    pub builds: Option<crate::follow::Source>,
    pub web: Option<web::Settings>,
}

/// `POST /api/v1/orgs/{org}/apps/preflight` — validate a draft without
/// writing anything. Always returns 200 with `{ok, errors, warnings,
/// checks}`; `ok` is false when `errors` is non-empty.
pub async fn preflight(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(org): Path<String>,
    Json(input): Json<PreflightBody>,
) -> Result<Json<PreflightReport>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    let mut extra: Vec<FieldIssue> = Vec::new();
    // Reuse the create/update draft builders so preflight merges values
    // exactly the way submit does. Tri-state `null` (explicit clear) cannot
    // be expressed here, so provided values preview as replacements.
    let draft = match input.app_id.clone() {
        Some(app_id) => {
            let app = fetch_org_app(&state.pool, &org_id, &app_id).await?;
            if let Some(kind) = input.kind.clone() {
                if kind != app.kind {
                    extra.push(FieldIssue {
                        field: "kind".into(),
                        code: "bad_request".into(),
                        detail: format!(
                            "kind cannot change from '{}' to '{kind}' (recreate the app instead)",
                            app.kind
                        ),
                    });
                }
            }
            draft_from_update(
                &app,
                &org_id,
                &UpdateApp {
                    description: None,
                    args: input.args.clone(),
                    port: input.port.and_then(|p| u16::try_from(p).ok()),
                    health_path: None,
                    metrics_path: input.metrics_path.clone(),
                    domain: input.domain.clone(),
                    runtime: input.runtime.clone(),
                    auto_restart: None,
                    server_id: input.server_id.clone(),
                    mem_limit_mb: input
                        .mem_limit_mb
                        .map(PatchValue::Value)
                        .unwrap_or(PatchValue::Missing),
                    cpu_quota_pct: input
                        .cpu_quota_pct
                        .map(PatchValue::Value)
                        .unwrap_or(PatchValue::Missing),
                    local_only: input.local_only,
                    strict: input.strict,
                    command: input
                        .command
                        .clone()
                        .map(PatchValue::Value)
                        .unwrap_or(PatchValue::Missing),
                    workdir: PatchValue::Missing,
                    publish_dir: input
                        .publish_dir
                        .clone()
                        .map(PatchValue::Value)
                        .unwrap_or(PatchValue::Missing),
                },
            )
        }
        None => {
            let mut create = CreateApp {
                name: input.name.clone().unwrap_or_default(),
                description: None,
                binary_path: input.binary_path.clone(),
                args: input.args.clone(),
                command: input.command.clone(),
                workdir: None,
                publish_dir: input.publish_dir.clone(),
                kind: input.kind.clone(),
                port: input.port.and_then(|p| u16::try_from(p).ok()),
                health_path: None,
                metrics_path: input.metrics_path.clone(),
                domain: input.domain.clone(),
                server_id: input.server_id.clone(),
                runtime: input.runtime.clone(),
                auto_restart: None,
                mem_limit_mb: input.mem_limit_mb,
                cpu_quota_pct: input.cpu_quota_pct,
                local_only: input.local_only,
                strict: input.strict,
                env: input.env.clone(),
                builds: input.builds.clone(),
                web: input.web.clone(),
            };
            if let Err(e) = create.check_web(&user) {
                extra.push(app_validation::error_to_issue(e, "web"));
            }
            create.fill_binary_path(&state.cfg);
            for result in create.check_extras(&state, &user).await {
                if let Err(e) = result {
                    extra.push(app_validation::error_to_issue(e, "builds_url"));
                }
            }
            draft_from_create(&state, &org_id, &create, user.is_operator())
        }
    };
    let (mut errors, warnings, checks) = app_validation::validate_draft(&state, &draft).await;
    errors.extend(extra);
    Ok(Json(PreflightReport {
        ok: errors.is_empty(),
        errors,
        warnings,
        checks,
    }))
}

/// `POST /api/v1/orgs/{org}/apps`
pub async fn create(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(org): Path<String>,
    Json(mut input): Json<CreateApp>,
) -> Result<(StatusCode, Json<serde_json::Value>)> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    // Hold across quota check and INSERT so concurrent creates cannot
    // over-admit past the org budgets.
    let _org_guard = state.org_create_lock(&org_id).await;
    validate_name(&input.name).map_err(|error| at_field(error, "name"))?;
    input.fill_binary_path(&state.cfg);
    let mut builds = None;
    for result in input.check_extras(&state, &user).await {
        builds = result?;
    }
    let web = input.check_web(&user)?;
    app_validation::check_unit_fields(&app_validation::UnitFields {
        args: input.args.as_deref(),
        command: input.command.as_deref(),
        workdir: input.workdir.as_deref(),
        binary_path: input.binary_path.as_deref(),
        publish_dir: input.publish_dir.as_deref(),
        metrics_path: input.metrics_path.as_deref(),
        health_path: input.health_path.as_deref(),
    })?;
    let (kind, port, binary_path) = resolve_kind_shape(&input).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let runtime = input
        .runtime
        .clone()
        .unwrap_or_else(|| state.cfg.runtime.driver.clone());
    if !matches!(runtime.as_str(), "systemd" | "proc") {
        return Err(Error::FieldValidation {
            field: "runtime".into(),
            detail: "choose systemd or turaes (proc)".into(),
        });
    }
    crate::exec_policy::require_runtime_allowed(&user, &runtime)?;
    // Command apps exec argv[0] in place as the app user and never copy it;
    // binaries and static trees are read by the control plane on deploy.
    if input.command.is_none() {
        let field = if kind == "static" {
            "publish_dir"
        } else {
            "binary_path"
        };
        crate::exec_policy::require_source_allowed(
            &state.cfg.runtime,
            &user,
            &input.name,
            field,
            &binary_path,
        )?;
    }
    let server_id = input.server_id.clone().unwrap_or_else(|| "local".into());
    app_validation::ensure_name_installable(&state, &input.name, &server_id, user.is_operator())
        .await?;
    let server_exists: i64 = sqlx::query_scalar("SELECT count(*) FROM servers WHERE id = ?")
        .bind(&server_id)
        .fetch_one(&state.pool)
        .await?;
    if server_exists == 0 {
        return Err(Error::FieldValidation {
            field: "server_id".into(),
            detail: format!("server '{server_id}' does not exist"),
        });
    }
    app_validation::require_server_can_run(&kind, input.command.is_some(), &server_id)?;
    if port != 0 {
        ensure_port_free(&state.pool, port, state.cfg.runtime.slot_offset as i64, "")
            .await
            .map_err(|error| at_field(error, "port"))?;
    }
    validate_limits(input.mem_limit_mb, input.cpu_quota_pct, &runtime)?;
    let local_only = input.local_only.unwrap_or(false);
    let strict = input.strict.unwrap_or(false);
    validate_strict(strict, &runtime)?;
    validate_local_only(local_only, &runtime)?;
    quotas::ensure_capacity(
        &state.pool,
        &org_id,
        "",
        input.mem_limit_mb,
        input.cpu_quota_pct,
    )
    .await
    .map_err(quota_field)?;
    let domain = input
        .domain
        .as_deref()
        .filter(|domain| !domain.trim().is_empty())
        .map(crate::routes::domains::validate_domain)
        .transpose()?;
    if domain.is_some() {
        quotas::ensure_domain_capacity(&state.pool, &org_id)
            .await
            .map_err(|error| at_field(error, "domain"))?;
        if let Some(d) = domain.as_deref().filter(|d| !d.trim().is_empty()) {
            app_validation::ensure_domain_available(&state.pool, d, "").await?;
        }
    }
    let command_json = input
        .command
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| Error::BadRequest(format!("invalid command argv: {e}")))?;
    // Last, so that a refused app leaves nothing at the store, and before the
    // app exists, so that a refusal by the store leaves no app.
    if let Some(source) = &builds {
        source.allow(&state, &input.name).await?;
    }
    // One transaction: the follower must never see the app without its variables.
    let env = input.env.unwrap_or_default();
    let mut tx = state.pool.begin().await?;
    let inserted = sqlx::query_as::<_, Application>(
        "INSERT INTO applications \
         (id, org_id, name, description, binary_path, args, port, health_path, metrics_path, domain, \
          server_id, runtime, auto_restart, mem_limit_mb, cpu_quota_pct, local_only, strict, kind, command, workdir, \
          publish_dir, status, desired_state, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'stopped', 'stopped', datetime('now'), datetime('now')) \
         RETURNING *",
    )
    .bind(&id)
    .bind(&org_id)
    .bind(&input.name)
    .bind(&input.description)
    .bind(&binary_path)
    .bind(&input.args)
    .bind(port)
    .bind(input.health_path.unwrap_or_else(|| "/health".into()))
    .bind(match kind.as_str() {
        "worker" => None,
        _ => input.metrics_path.or_else(|| Some("/metrics".into())),
    })
    .bind(&domain)
    .bind(&server_id)
    .bind(&runtime)
    .bind(input.auto_restart.unwrap_or(true) as i64)
    .bind(input.mem_limit_mb)
    .bind(input.cpu_quota_pct)
    .bind(local_only)
    .bind(strict)
    .bind(&kind)
    .bind(&command_json)
    .bind(&input.workdir)
    .bind(&input.publish_dir)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_unique_name)
    .map_err(|error| at_field(error, "name"))?;

    // Seed the app's first placement (replicas can be added later).
    sqlx::query(
        "INSERT OR IGNORE INTO app_servers (id, application_id, server_id, port) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&inserted.id)
    .bind(&inserted.server_id)
    .bind(inserted.port)
    .execute(&mut *tx)
    .await?;
    for (key, value) in &env {
        sqlx::query(
            "INSERT INTO env_vars (id, application_id, key, value_enc) VALUES (?, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&inserted.id)
        .bind(key)
        .bind(state.secrets.seal(value)?)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(source) = &builds {
        crate::follow::save(&mut tx, &inserted.id, source).await?;
    }
    if let Some(max_body_mb) = web {
        web::save(&mut tx, &inserted.id, max_body_mb).await?;
    }
    tx.commit().await?;

    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&inserted.id),
        "app.create",
        Some("application"),
        Some(&inserted.id),
        Some(
            &serde_json::json!({
                "name": inserted.name,
                "port": inserted.port,
                "env": env.keys().collect::<Vec<_>>(),
                "builds": builds.as_ref().map(|b| &b.url),
                "repo": builds.as_ref().and_then(|b| b.repo()),
                "web": web.and(inserted.domain.as_ref()),
            })
            .to_string(),
        ),
    )
    .await?;

    // Publish so the new hostname resolves immediately (parked, until the
    // first deploy cuts a live slot over) instead of 404ing.
    let _ = refresh_proxy_routes(&state).await;

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "application": inserted })),
    ))
}

fn map_unique_name(e: sqlx::Error) -> Error {
    if let sqlx::Error::Database(db) = &e {
        if db.message().contains("UNIQUE") {
            return Error::Conflict("an application with that name already exists".into());
        }
    }
    Error::Db(e)
}

/// `GET /api/v1/orgs/{org}/apps/{id}`
pub async fn get(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Viewer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    let builds = crate::follow::status(&state.pool, &app.id).await?;
    let web = web::status(&state.pool, &app.id).await?;
    Ok(Json(
        serde_json::json!({ "application": app, "builds": builds, "web": web }),
    ))
}

/// Remove an app, and its units if they are on this host. A worker's agent
/// drops its own once the app is gone.
pub(crate) async fn remove_app(state: &AppState, app: &Application) -> Result<()> {
    if app.server_id == "local" {
        let request = request_action(state, app, "remove").await?;
        reconcile::wait_for_action(state, &app.id, request).await?;
        return Ok(());
    }
    sqlx::query("DELETE FROM applications WHERE id = ?")
        .bind(&app.id)
        .execute(&state.pool)
        .await?;
    let _ = refresh_proxy_routes(state).await;
    Ok(())
}

/// `DELETE /api/v1/orgs/{org}/apps/{id}`
pub async fn delete(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    // Record before the row disappears (the FK then nulls the reference).
    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&app.id),
        "app.delete",
        Some("application"),
        Some(&app.id),
        Some(&serde_json::json!({"name": app.name}).to_string()),
    )
    .await?;
    let builds = crate::follow::status(&state.pool, &id).await?;
    remove_app(&state, &app).await?;
    if let Some(builds) = builds {
        crate::store_admin::forbid(&state, &builds.url, &app.name).await;
    }
    let _ = refresh_proxy_routes(&state).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/orgs/{org}/apps/{id}/deploy`
///
/// Without a body, redeploys the app's configured binary path (existing
/// behavior). With `{version}` or `{channel}`, deploys the pinned registry
/// hash instead (registry holds service binaries in v1).
pub async fn deploy(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    OptionalJson(body): OptionalJson<DeployBody>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    // A body naming neither version nor channel is the classic redeploy.
    let pinned = body.and_then(|b| match (b.version, b.channel) {
        (None, None) => None,
        (version, channel) => Some((version, channel)),
    });
    let (dep_id, version) = match pinned {
        None => (queue_app(&state, &app).await?, None),
        Some((version, channel)) => {
            // A pushed release is new code; on a proc app it would run as root.
            crate::exec_policy::require_runtime_allowed(&user, &app.runtime)?;
            if app.kind != "service" || app.command.is_some() {
                return Err(Error::BadRequest(format!(
                    "versioned deploys hold service binaries in v1; '{}' is {}",
                    app.name,
                    if app.command.is_some() {
                        "a command app"
                    } else {
                        "not a service"
                    }
                )));
            }
            let (release, hash) = registry::resolve_release(
                &state.pool,
                &org_id,
                &app.id,
                version.as_deref(),
                channel.as_deref(),
            )
            .await?;
            if !crate::remote::ensure_local(&state, &hash).await? {
                return Err(Error::NotFound(format!(
                    "release {} pins {} which is not in the store",
                    release.version, hash
                )));
            }
            // Pin provenance: which release (and human version) this deploy
            // resolved, so yanked builds stay answerable after the fact.
            let label = Label {
                release_id: Some(&release.id),
                version: Some(&release.version),
            };
            let dep_id = queue_hash(&state, &app, &hash, label).await?;
            (dep_id, Some(release.version))
        }
    };
    // Before waiting, which ends early if the client goes away.
    let artifact = queued_hash(&state, &dep_id).await?;
    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&app.id),
        "app.deploy",
        Some("deployment"),
        Some(&dep_id),
        Some(&serde_json::json!({"artifact": artifact, "version": version}).to_string()),
    )
    .await?;
    let out = reconcile::wait(&state, &dep_id).await?;
    Ok(Json(serde_json::json!({
        "deployment_id": dep_id,
        "state": out.state,
        "artifact_hash": out.artifact_hash,
        "version": version,
        "log": out.log,
    })))
}

async fn queued_hash(state: &AppState, dep_id: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT artifact_hash FROM deployments WHERE id = ?")
            .bind(dep_id)
            .fetch_optional(&state.pool)
            .await?
            .flatten(),
    )
}

/// `POST /api/v1/orgs/{org}/apps/{id}/rollback` — redeploy a build (previous by default).
pub async fn rollback(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    OptionalJson(body): OptionalJson<RollbackBody>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    // Earlier builds may predate the app becoming proc (or be any hash the
    // org holds), so swapping code under a root process is operator-only.
    crate::exec_policy::require_runtime_allowed(&user, &app.runtime)?;
    if app.server_id != "local" && (app.kind == "static" || app.command.is_some()) {
        return Err(Error::BadRequest(
            "workers only run prebuilt binaries, so there is no build to roll back to".into(),
        ));
    }
    // Static trees live in the slot directories, not the artifact store.
    if app.kind == "static" {
        if body.as_ref().is_some_and(|b| b.artifact_hash.is_some()) {
            return Err(Error::FieldValidation {
                field: "artifact_hash".into(),
                detail: "static rollback switches to the previous retained slot; an explicit build target is not supported".into(),
            });
        }
        let dep_id = queue_static_rollback(&state, &app).await?;
        audit::record(
            &state,
            Some(&org_id),
            Some(&user),
            Some(&app.id),
            "app.rollback",
            Some("deployment"),
            Some(&dep_id),
            Some(&serde_json::json!({"rolled_back_to": "previous slot"}).to_string()),
        )
        .await?;
        let out = reconcile::wait(&state, &dep_id).await?;
        return Ok(Json(serde_json::json!({
            "deployment_id": dep_id,
            "rolled_back_to": out.artifact_hash,
            "state": out.state,
            "artifact_hash": out.artifact_hash,
            "log": out.log,
        })));
    }
    if app.command.is_some() {
        return Err(Error::FieldValidation {
            field: "command".into(),
            detail: "command apps do not retain previous argv configurations; restore the desired command in turaes.yaml, run turaes apply, then deploy".into(),
        });
    }
    let target = body.as_ref().and_then(|b| b.artifact_hash.clone());
    let force = body.as_ref().is_some_and(|b| b.force == Some(true));
    let previous = match target {
        Some(hash) => hash,
        None => {
            let hashes: Vec<String> = sqlx::query_scalar(
                // The newest is what to leave, so it counts even if it failed.
                // Going back to an older one that failed helps nobody.
                "SELECT artifact_hash FROM deployments \
                 WHERE application_id = ?1 AND artifact_hash IS NOT NULL \
                   AND (status != 'failed' OR rowid = (SELECT max(rowid) FROM deployments \
                        WHERE application_id = ?1 AND artifact_hash IS NOT NULL)) \
                 ORDER BY rowid DESC",
            )
            .bind(&app.id)
            .fetch_all(&state.pool)
            .await?;
            select_previous_artifact(&hashes).ok_or_else(|| {
                Error::BadRequest(
                    "no previous build to roll back to (deploy at least twice first)".into(),
                )
            })?
        }
    };
    // A hash must have run under this app: store-wide hashes are unguessable
    // but can leak via logs and dashboards, and cross-app redeploys would
    // otherwise need no access to the victim.
    let bare = previous
        .strip_prefix("sha256:")
        .unwrap_or(&previous)
        .to_string();
    let owned: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deployments \
         WHERE application_id = ? AND (artifact_hash = ? OR artifact_hash = ?)",
    )
    .bind(&app.id)
    .bind(&previous)
    .bind(&bare)
    .fetch_one(&state.pool)
    .await?;
    if owned == 0 {
        return Err(Error::NotFound(format!(
            "build {previous} never ran under '{}'",
            app.name
        )));
    }
    // Yanked releases stay redeployable only deliberately: explicit force by
    // an admin. Otherwise a yanked (bad) binary comes straight back.
    let bare = previous
        .strip_prefix("sha256:")
        .unwrap_or(&previous)
        .to_string();
    let yanked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM releases r JOIN artifacts t ON t.id = r.artifact_id \
         WHERE r.application_id = ? AND r.is_yanked != 0 \
           AND (t.hash = ? OR t.hash = ?)",
    )
    .bind(&app.id)
    .bind(&previous)
    .bind(&bare)
    .fetch_one(&state.pool)
    .await?;
    if yanked > 0 {
        if !force {
            return Err(Error::Conflict(format!(
                "build {previous} was yanked; pass {{\"force\":true}} as an admin to redeploy it"
            )));
        }
        authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    }
    // Last, so only a permitted rollback can trigger a download from R2.
    if !crate::remote::ensure_local(&state, &previous).await? {
        return Err(Error::NotFound(format!(
            "build {previous} is no longer in the store"
        )));
    }
    let dep_id = queue_hash(&state, &app, &previous, Label::default()).await?;
    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&app.id),
        "app.rollback",
        Some("deployment"),
        Some(&dep_id),
        Some(&serde_json::json!({"rolled_back_to": previous}).to_string()),
    )
    .await?;
    let out = reconcile::wait(&state, &dep_id).await?;
    Ok(Json(serde_json::json!({
        "deployment_id": dep_id,
        "rolled_back_to": previous,
        "state": out.state,
        "artifact_hash": out.artifact_hash,
        "log": out.log,
    })))
}

/// `POST /api/v1/orgs/{org}/apps/{id}/stop`
pub async fn stop(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    let request = request_action(&state, &app, "stop").await?;
    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&app.id),
        "app.stop",
        Some("application"),
        Some(&app.id),
        None,
    )
    .await?;
    let st = reconcile::wait_for_action(&state, &app.id, request).await?;
    Ok(Json(serde_json::json!({ "state": st })))
}

/// `POST /api/v1/orgs/{org}/apps/{id}/start`
pub async fn start(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    let request = request_action(&state, &app, "start").await?;
    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&app.id),
        "app.start",
        Some("application"),
        Some(&app.id),
        None,
    )
    .await?;
    let st = reconcile::wait_for_action(&state, &app.id, request).await?;
    Ok(Json(serde_json::json!({ "state": st })))
}

/// `POST /api/v1/orgs/{org}/apps/{id}/restart`
pub async fn restart(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    let request = request_action(&state, &app, "restart").await?;
    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&app.id),
        "app.restart",
        Some("application"),
        Some(&app.id),
        None,
    )
    .await?;
    let st = reconcile::wait_for_action(&state, &app.id, request).await?;
    Ok(Json(serde_json::json!({ "state": st })))
}

/// Toggle explicit maintenance mode: the proxy parks the app's hostnames
/// (503 page) while units keep running for instant restore. Allowed on
/// never-deployed apps too — the page shows either way.
pub async fn maintenance(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    Json(input): Json<MaintenanceToggle>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    sqlx::query(
        "UPDATE applications SET maintenance = ?, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(input.enabled)
    .bind(&app.id)
    .execute(&state.pool)
    .await?;
    let action = if input.enabled {
        "app.maintenance_on"
    } else {
        "app.maintenance_off"
    };
    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&app.id),
        action,
        Some("application"),
        Some(&app.id),
        None,
    )
    .await?;
    let _ = refresh_proxy_routes(&state).await;
    Ok(Json(serde_json::json!({ "maintenance": input.enabled })))
}

/// `PATCH /api/v1/orgs/{org}/apps/{id}` — edit an application (and its placement).
pub async fn update(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    Json(input): Json<UpdateApp>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    // Same quota race as create: hold across check and UPDATE.
    let _org_guard = state.org_create_lock(&org_id).await;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    // A placement change resets active_port and stops slots; interleaved
    // with a deploy's cutover, that would leave active_port naming the old
    // placement. Lock only after the org check so unknown ids add no locks.
    let _deploy_guard = state.deploy_lock(&id).await;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    // Only the values this request sets: an unrelated edit must not be
    // blocked by a stored row (the renderer refuses those at deploy).
    fn set<T>(value: &PatchValue<T>) -> Option<&T> {
        match value {
            PatchValue::Value(v) => Some(v),
            _ => None,
        }
    }
    app_validation::check_unit_fields(&app_validation::UnitFields {
        args: input.args.as_deref(),
        command: set(&input.command).map(Vec::as_slice),
        workdir: set(&input.workdir).map(String::as_str),
        binary_path: None,
        publish_dir: set(&input.publish_dir).map(String::as_str),
        metrics_path: input.metrics_path.as_deref(),
        health_path: input.health_path.as_deref(),
    })?;

    let runtime = input.runtime.unwrap_or_else(|| app.runtime.clone());
    if !matches!(runtime.as_str(), "systemd" | "proc") {
        return Err(Error::FieldValidation {
            field: "runtime".into(),
            detail: "choose systemd or turaes (proc)".into(),
        });
    }
    // Checked on the effective runtime, not just a changed one: editing the
    // command, args or workdir of an existing proc app is root execution too.
    crate::exec_policy::require_runtime_allowed(&user, &runtime)?;
    let server_id = input.server_id.unwrap_or_else(|| app.server_id.clone());
    let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM servers WHERE id = ?")
        .bind(&server_id)
        .fetch_one(&state.pool)
        .await?;
    if exists == 0 {
        return Err(Error::FieldValidation {
            field: "server_id".into(),
            detail: format!("server '{server_id}' does not exist"),
        });
    }

    let port = input.port.map(|p| p as i64).unwrap_or(app.port);
    if app.kind == "worker" && port != 0 {
        return Err(Error::FieldValidation {
            field: "port".into(),
            detail: "workers do not listen on a port".into(),
        });
    }
    if app.kind != "worker" && port == 0 {
        return Err(Error::FieldValidation {
            field: "port".into(),
            detail: "is required for a service or static site".into(),
        });
    }
    if port != 0 && port != app.port {
        ensure_port_free(&state.pool, port, state.cfg.runtime.slot_offset as i64, &id)
            .await
            .map_err(|error| at_field(error, "port"))?;
    }
    let mem_limit_mb = input.mem_limit_mb.apply(app.mem_limit_mb);
    let cpu_quota_pct = input.cpu_quota_pct.apply(app.cpu_quota_pct);
    validate_limits(mem_limit_mb, cpu_quota_pct, &runtime)?;
    let local_only = input.local_only.unwrap_or(app.local_only);
    let strict = input.strict.unwrap_or(app.strict);
    validate_strict(strict, &runtime)?;
    validate_local_only(local_only, &runtime)?;
    quotas::ensure_capacity(&state.pool, &org_id, &id, mem_limit_mb, cpu_quota_pct)
        .await
        .map_err(quota_field)?;
    let domain = if app.kind == "worker" {
        if input
            .domain
            .as_ref()
            .is_some_and(|domain| !domain.is_empty())
        {
            return Err(Error::FieldValidation {
                field: "domain".into(),
                detail: "workers have no public route".into(),
            });
        }
        None
    } else {
        input.domain.or(app.domain.clone())
    };
    let domain = domain
        .map(|domain| {
            if domain.trim().is_empty() {
                Ok(String::new())
            } else {
                crate::routes::domains::validate_domain(&domain)
            }
        })
        .transpose()?;
    if domain.as_ref().is_some_and(|d| !d.is_empty()) && domain != app.domain {
        quotas::ensure_domain_capacity(&state.pool, &org_id)
            .await
            .map_err(|error| at_field(error, "domain"))?;
        if let Some(d) = domain.as_deref().filter(|d| !d.trim().is_empty()) {
            app_validation::ensure_domain_available(&state.pool, d, &id).await?;
        }
    }
    web::guard_update(&state.pool, &user, &app, &server_id, domain.as_deref()).await?;
    let domain_change = (domain.as_deref().unwrap_or_default()
        != app.domain.as_deref().unwrap_or_default())
    .then(|| serde_json::json!({ "from": app.domain, "to": domain }));
    // Command/workdir/publish changes take effect on the next deploy. A new
    // command re-points the executable (binary_path tracks argv[0]).
    let command_was_set = matches!(&input.command, PatchValue::Value(_));
    let command: Option<Vec<String>> = match input.command {
        PatchValue::Null => None,
        PatchValue::Value(argv) => {
            if argv.is_empty() || argv.iter().any(|a| a.trim().is_empty()) {
                return Err(Error::FieldValidation {
                    field: "command".into(),
                    detail: "must contain a non-empty executable and arguments".into(),
                });
            }
            if argv[0].contains(' ') {
                return Err(Error::FieldValidation {
                    field: "command".into(),
                    detail: "the executable path cannot contain spaces; no shell is used".into(),
                });
            }
            if input.args.is_some() {
                return Err(Error::FieldValidation {
                    field: "args".into(),
                    detail:
                        "cannot be combined with command; command already contains its arguments"
                            .into(),
                });
            }
            Some(argv)
        }
        PatchValue::Missing => app
            .command
            .as_deref()
            .and_then(|c| serde_json::from_str(c).ok()),
    };
    if app.kind == "static" && command.is_some() {
        return Err(Error::FieldValidation {
            field: "command".into(),
            detail: "static sites serve files and cannot run a command".into(),
        });
    }
    if command_was_set && crate::follow::status(&state.pool, &id).await?.is_some() {
        return Err(Error::FieldValidation {
            field: "command".into(),
            detail: "this app follows a build store; stop following it first".into(),
        });
    }
    // Only when this request causes it, so older rows stay editable.
    if command_was_set || server_id != app.server_id {
        app_validation::require_server_can_run(&app.kind, command.is_some(), &server_id)?;
    }
    let workdir = input.workdir.apply(app.workdir);
    let publish_dir_was_set = matches!(&input.publish_dir, PatchValue::Value(_));
    let publish_dir = input.publish_dir.apply(app.publish_dir);
    if app.kind == "static" && publish_dir.is_none() {
        return Err(Error::FieldValidation {
            field: "publish_dir".into(),
            detail: "a static site must keep a source directory".into(),
        });
    }
    if app.kind != "static" && publish_dir_was_set {
        return Err(Error::FieldValidation {
            field: "publish_dir".into(),
            detail: "is only valid for a static site".into(),
        });
    }
    let metrics_path = if app.kind == "worker" {
        if input
            .metrics_path
            .as_ref()
            .is_some_and(|path| !path.trim().is_empty())
        {
            return Err(Error::FieldValidation {
                field: "metrics_path".into(),
                detail: "workers do not expose an HTTP metrics route".into(),
            });
        }
        None
    } else {
        input.metrics_path.or(app.metrics_path)
    };
    // Setting a command supersedes flat args (argv carries its own).
    let args = if command_was_set {
        None
    } else {
        // An empty value clears them.
        input.args.or(app.args).filter(|a| !a.trim().is_empty())
    };
    let binary_path = match &command {
        Some(argv) => argv[0].clone(),
        None => app.binary_path.clone(),
    };
    // Only new sources are checked, so non-operators can still edit apps an
    // operator pointed at a host path. Clearing a command counts as new: the
    // old argv[0] becomes a binary the control plane copies on deploy.
    if app.kind == "static" {
        if let (true, Some(dir)) = (publish_dir_was_set, publish_dir.as_deref()) {
            crate::exec_policy::require_source_allowed(
                &state.cfg.runtime,
                &user,
                &app.name,
                "publish_dir",
                dir,
            )?;
        }
    } else if command.is_none() && app.command.is_some() {
        crate::exec_policy::require_source_allowed(
            &state.cfg.runtime,
            &user,
            &app.name,
            "binary_path",
            &binary_path,
        )?;
    }
    // Snapshot the previous placement before the UPDATE below moves app fields.
    let prev_placement = (app.port, app.server_id.clone(), app.runtime.clone());
    let mut updated = sqlx::query_as::<_, Application>(
        "UPDATE applications SET description = ?, args = ?, port = ?, health_path = ?, \
          metrics_path = ?, domain = ?, runtime = ?, auto_restart = ?, server_id = ?, \
         mem_limit_mb = ?, cpu_quota_pct = ?, local_only = ?, strict = ?, binary_path = ?, command = ?, workdir = ?, \
         publish_dir = ?, \
         updated_at = datetime('now') WHERE id = ? RETURNING *",
    )
    .bind(input.description.or(app.description))
    .bind(args)
    .bind(port)
    .bind(input.health_path.unwrap_or(app.health_path))
    .bind(metrics_path)
    .bind(domain)
    .bind(&runtime)
    .bind(input.auto_restart.unwrap_or(app.auto_restart) as i64)
    .bind(&server_id)
    .bind(mem_limit_mb)
    .bind(cpu_quota_pct)
    .bind(local_only)
    .bind(strict)
    .bind(&binary_path)
    .bind(
        command
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| Error::BadRequest(format!("invalid command argv: {e}")))?,
    )
    .bind(workdir)
    .bind(publish_dir)
    .bind(&id)
    .fetch_one(&state.pool)
    .await?;

    if domain_change.is_some() {
        web::mark_changed(&state.pool, &id).await?;
    }

    // Keep the placement in sync (single-placement model).
    sqlx::query("UPDATE app_servers SET server_id = ?, port = ? WHERE application_id = ?")
        .bind(&server_id)
        .bind(port)
        .bind(&id)
        .execute(&state.pool)
        .await?;

    // A moved app must cut over fresh: reset the slot pointer so lifecycle
    // and monitor never address the previous ports, stop the previous local
    // slots best-effort, and tell the caller to redeploy. An app that leaves
    // this host is removed, since a stopped unit would return on reboot; a
    // worker's agent does the same when an app leaves it.
    let mut note = None;
    let (prev_port, prev_server, prev_runtime) = prev_placement;
    if updated.port != prev_port || server_id != prev_server || runtime != prev_runtime {
        sqlx::query(
            "UPDATE applications SET active_port = NULL, drain_slot = NULL, drain_at = NULL, \
             action = NULL, \
             updated_at = datetime('now') WHERE id = ?",
        )
        .bind(&id)
        .execute(&state.pool)
        .await?;
        if server_id == "local" && prev_server != "local" {
            // What the other server never got to must not start here by itself.
            sqlx::query(
                "UPDATE deployments SET status = 'superseded', finished_at = datetime('now') \
                 WHERE application_id = ? AND status = 'queued'",
            )
            .bind(&id)
            .execute(&state.pool)
            .await?;
        }
        updated.active_port = None;
        if prev_server == "local" && server_id != "local" {
            let mut prev_app = updated.clone();
            prev_app.port = prev_port;
            prev_app.server_id = prev_server;
            prev_app.runtime = prev_runtime;
            remove_local_install(&state.cfg, &prev_app).await;
        } else if prev_server == "local" {
            let rt = runtime_for(&state.cfg, &prev_runtime);
            let offset = state.cfg.runtime.slot_offset as i64;
            // Unit names derive from the app name + slot; reuse the updated
            // row with the previous port filled back in.
            let mut prev_app = updated.clone();
            prev_app.port = prev_port;
            for slot_port in [prev_port, prev_port + offset] {
                if let Ok(p) = u16::try_from(slot_port) {
                    let slot = if slot_port == prev_port + offset {
                        Slot::B
                    } else {
                        Slot::A
                    };
                    let _ = rt
                        .stop(&spec_for_slot(&state.cfg, &prev_app, Some(slot), p))
                        .await;
                }
            }
            let _ = rt.stop(&spec_for(&state.cfg, &prev_app)).await;
        }
        note = Some("placement changed; redeploy to cut over to the new port/server");
    }

    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&app.id),
        "app.update",
        Some("application"),
        Some(&app.id),
        Some(
            &serde_json::json!({"port": port, "server_id": server_id, "domain": domain_change})
                .to_string(),
        ),
    )
    .await?;

    let _ = refresh_proxy_routes(&state).await;
    Ok(Json(
        serde_json::json!({ "application": updated, "note": note }),
    ))
}

/// `GET /api/v1/orgs/{org}/apps/{id}/stats`
pub async fn stats(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    Query(q): Query<StatsQuery>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Viewer).await?;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    let hours = q.hours.unwrap_or(1).clamp(1, 720);
    let rows: Vec<turaes_core::models::AppMetric> = sqlx::query_as(
        "SELECT * FROM app_metrics \
         WHERE application_id = ? AND recorded_at >= datetime('now', ?) \
         ORDER BY recorded_at ASC",
    )
    .bind(&id)
    .bind(format!("-{hours} hours"))
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(serde_json::json!({ "metrics": rows })))
}

/// `GET /api/v1/orgs/{org}/apps/{id}/visitors`
pub async fn visitors(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    Query(q): Query<StatsQuery>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Viewer).await?;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    let hours = q.hours.unwrap_or(24).clamp(1, 720);
    let rows: Vec<turaes_core::models::VisitMetric> = sqlx::query_as(
        "SELECT * FROM visit_metrics \
         WHERE application_id = ? AND recorded_at >= datetime('now', ?) \
         ORDER BY recorded_at ASC",
    )
    .bind(&id)
    .bind(format!("-{hours} hours"))
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(serde_json::json!({ "visitors": rows })))
}

/// `GET /api/v1/orgs/{org}/apps/{id}/deployments` — recent deployments (log truncated).
pub async fn deployments(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    Query(q): Query<DeploymentsQuery>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Viewer).await?;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    let limit = q.limit.unwrap_or(20).clamp(1, 200);
    let rows = sqlx::query_as::<_, Deployment>(
        "SELECT id, application_id, status, artifact_hash, substr(log, 1, 2000) AS log, \
         previous_artifact, release_id, resolved_version, started_at, finished_at \
         FROM deployments WHERE application_id = ? ORDER BY rowid DESC LIMIT ?",
    )
    .bind(&id)
    .bind(limit)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(serde_json::json!({ "deployments": rows })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_values_distinguish_missing_null_and_value() {
        let missing: UpdateApp = serde_json::from_str("{}").unwrap();
        assert_eq!(missing.mem_limit_mb, PatchValue::Missing);

        let clear: UpdateApp = serde_json::from_str(r#"{"mem_limit_mb":null}"#).unwrap();
        assert_eq!(clear.mem_limit_mb, PatchValue::Null);

        let set: UpdateApp = serde_json::from_str(r#"{"mem_limit_mb":256}"#).unwrap();
        assert_eq!(set.mem_limit_mb, PatchValue::Value(256));
    }

    #[test]
    fn slot_overlap_runs_both_ways() {
        use crate::routes::app_validation::slot_overlapping_names;
        assert_eq!(slot_overlapping_names("foo"), vec!["foo-a", "foo-b"]);
        assert_eq!(
            slot_overlapping_names("foo-a"),
            vec!["foo-a-a", "foo-a-b", "foo"]
        );
        assert_eq!(
            slot_overlapping_names("foo-b"),
            vec!["foo-b-a", "foo-b-b", "foo"]
        );
    }
}
