//! Shared application-draft validation for create, update, preflight and apply.
//!
//! Every check reuses the same primitives as the authoritative handlers
//! (`validate_name`, `validate_limits`, `ensure_port_free`, quota guards,
//! `validate_domain`, `ensure_domain_available`, plus the `resolve_kind_shape`
//! rules mirrored rule-for-rule) so preflight can never disagree with submit.
//! Unlike the handlers — which fail fast on the first problem — validation
//! here runs every check independently and collects *all* problems, plus
//! advisory warnings and a per-check pass/fail/unknown summary.
//!
//! The handlers stay authoritative: create/update run this validation first
//! (returning every problem at once) and then execute their original flow,
//! which revalidates and remains the final word.

use std::collections::BTreeMap;

use serde::Serialize;
use turaes_core::db::Pool;
use turaes_core::{unitsafe, Error, FieldIssue, Result};

use crate::routes::{apps, domains, quotas};
use crate::state::AppState;

/// Effective values for one draft, after PATCH tri-state resolution (update)
/// or direct mapping (create). Empty domains are normalized to `None`.
pub struct CheckedDraft {
    /// Slug; updates never change it (no `name` field on PATCH).
    pub name: String,
    /// Effective kind. Updates keep the existing kind (immutable).
    pub kind: String,
    /// Effective executable source: `argv[0]` when a command is set.
    pub binary_path: Option<String>,
    /// Effective flat args (`None` when a command supersedes them).
    pub args: Option<String>,
    /// Effective argv command.
    pub command: Option<Vec<String>>,
    /// Effective static source directory.
    pub publish_dir: Option<String>,
    /// Effective working directory override.
    pub workdir: Option<String>,
    /// Effective loopback port (`0` means none).
    pub port: i64,
    /// Effective primary domain (`None` means no route).
    pub domain: Option<String>,
    /// Effective placement.
    pub server_id: String,
    /// Effective runtime.
    pub runtime: String,
    /// Effective resource ceilings.
    pub mem_limit_mb: Option<i64>,
    /// Effective CPU ceiling.
    pub cpu_quota_pct: Option<i64>,
    /// No network beyond the server itself.
    pub local_only: bool,
    /// Stricter systemd sandbox.
    pub strict: bool,
    /// Effective metrics path.
    pub metrics_path: Option<String>,
    /// Builds come from a build store, so the binary path is never read.
    pub follows_builds: bool,
    /// The server's agent routes the domain.
    pub web_managed: bool,
    /// App id to exclude from clash checks (`""` on create).
    pub except_app_id: String,
    /// True on create. Gates rules the update flow never enforces: name
    /// uniqueness, binary/port presence, and args+command exclusion (an
    /// update supersedes args instead of rejecting them).
    pub is_create: bool,
    /// Whether the caller is a platform operator. Create-only: operators may
    /// adopt an existing `{state_dir}/{name}`; tenants may not.
    pub operator: bool,
    /// Whether a changed domain should consume budget (create with a domain,
    /// or update to a different domain).
    pub check_domain_budget: bool,
    /// Owning organization, for quota checks.
    pub org_id: String,
}

/// Advisory (non-blocking) finding, e.g. "no public route configured".
#[derive(Debug, Clone, Serialize)]
pub struct DraftWarning {
    /// Request field the warning relates to, when it maps to one.
    pub field: Option<String>,
    /// Human-readable detail.
    pub detail: String,
}

/// Preflight result: always HTTP 200; `ok` is false when `errors` is non-empty.
#[derive(Debug, Serialize)]
pub struct PreflightReport {
    /// True when the draft would pass every blocking check.
    pub ok: bool,
    /// Blocking problems, each naming its field.
    pub errors: Vec<FieldIssue>,
    /// Advisory findings that do not block submit.
    pub warnings: Vec<DraftWarning>,
    /// Per-check outcome: `pass`, `fail`, or `unknown` (cannot be verified
    /// from the control plane, e.g. paths on a remote node).
    pub checks: BTreeMap<String, String>,
}

/// Convert any handler error into a field-scoped issue, keeping the
/// handler's own field when it already has one.
pub fn error_to_issue(error: Error, fallback_field: &str) -> FieldIssue {
    match error {
        Error::FieldValidation { field, detail } => FieldIssue {
            field,
            code: "bad_request".into(),
            detail,
        },
        Error::FieldConflict { field, detail } => FieldIssue {
            field,
            code: "conflict".into(),
            detail,
        },
        Error::Conflict(detail) => FieldIssue {
            field: fallback_field.into(),
            code: "conflict".into(),
            detail,
        },
        other => FieldIssue {
            field: fallback_field.into(),
            code: other.code().into(),
            detail: other.to_string(),
        },
    }
}

/// User-supplied strings that reach the generated systemd unit (or sit next
/// to it as paths and probe routes). `None` means "not provided".
pub(crate) struct UnitFields<'a> {
    pub args: Option<&'a str>,
    pub command: Option<&'a [String]>,
    pub workdir: Option<&'a str>,
    pub binary_path: Option<&'a str>,
    pub publish_dir: Option<&'a str>,
    pub metrics_path: Option<&'a str>,
    pub health_path: Option<&'a str>,
}

/// Unit-injection guards for every provided field, in field order. Create,
/// update and preflight share this list so they always agree; the renderer
/// repeats the checks for rows that predate them.
pub(crate) fn unit_field_errors(fields: &UnitFields<'_>) -> Vec<Error> {
    let mut errors = Vec::new();
    let mut push = |result: Result<()>| {
        if let Err(e) = result {
            errors.push(e);
        }
    };
    if let Some(args) = fields.args {
        push(unitsafe::check_exec_args("args", args));
    }
    if let Some(argv) = fields.command {
        push(unitsafe::check_command("command", argv));
    }
    if let Some(workdir) = fields.workdir {
        push(unitsafe::check_directive_value("workdir", workdir));
    }
    if let Some(binary_path) = fields.binary_path {
        push(unitsafe::reject_control_chars("binary_path", binary_path));
    }
    if let Some(publish_dir) = fields.publish_dir {
        push(unitsafe::reject_control_chars("publish_dir", publish_dir));
    }
    if let Some(metrics_path) = fields.metrics_path {
        push(unitsafe::reject_control_chars("metrics_path", metrics_path));
    }
    if let Some(health_path) = fields.health_path {
        push(unitsafe::reject_control_chars("health_path", health_path));
    }
    errors
}

/// First unit-field problem as an error, for the fail-fast handlers.
pub(crate) fn check_unit_fields(fields: &UnitFields<'_>) -> Result<()> {
    match unit_field_errors(fields).into_iter().next() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn warn(field: Option<&str>, detail: impl Into<String>) -> DraftWarning {
    DraftWarning {
        field: field.map(str::to_string),
        detail: detail.into(),
    }
}

fn issue(field: &str, code: &str, detail: impl Into<String>) -> FieldIssue {
    FieldIssue {
        field: field.into(),
        code: code.into(),
        detail: detail.into(),
    }
}

/// A primary domain or alias already claimed elsewhere. Comparisons are
/// case-insensitive; `except_app_id` excludes the app being edited.
pub(crate) async fn ensure_domain_available(
    pool: &Pool,
    domain: &str,
    except_app_id: &str,
) -> Result<()> {
    let lower = domain.to_ascii_lowercase();
    let primary: Option<String> = sqlx::query_scalar(
        "SELECT name FROM applications WHERE LOWER(domain) = ? AND id != ? LIMIT 1",
    )
    .bind(&lower)
    .bind(except_app_id)
    .fetch_optional(pool)
    .await?;
    if let Some(name) = primary {
        return Err(Error::FieldConflict {
            field: "domain".into(),
            detail: format!("domain '{domain}' is already used by '{name}'"),
        });
    }
    let alias: Option<String> = sqlx::query_scalar(
        "SELECT application_id FROM domains WHERE LOWER(domain) = ? AND application_id != ? LIMIT 1",
    )
    .bind(&lower)
    .bind(except_app_id)
    .fetch_optional(pool)
    .await?;
    if alias.is_some() {
        return Err(Error::FieldConflict {
            field: "domain".into(),
            detail: format!("domain '{domain}' is already used as an alias"),
        });
    }
    Ok(())
}

/// Names a new app may never take. The app name becomes the installed binary
/// name, the systemd unit, the service account and `{state_dir}/{name}`, so a
/// name that matches turaes itself or a core account/tool is a takeover
/// vector. This list is defense in depth only: absolute tool paths, an
/// off-`PATH` bin dir and the service-account ownership check are the real
/// boundary, so it stays short instead of trying to enumerate a distro.
pub(crate) const RESERVED_NAMES: &[&str] = &[
    "turaes",
    "root",
    "daemon",
    "bin",
    "sys",
    "nobody",
    "sudo",
    "su",
    "sshd",
    "ssh",
    "login",
    "systemd",
    "systemctl",
    "journalctl",
    "useradd",
    "getent",
    "chown",
    "kill",
    "dpkg",
    "apt",
];

/// Reject reserved names (422).
pub(crate) fn ensure_name_not_reserved(name: &str) -> Result<()> {
    if RESERVED_NAMES.contains(&name) || name.starts_with("turaes-") {
        return Err(Error::FieldValidation {
            field: "name".into(),
            detail: format!("'{name}' is reserved; choose another name"),
        });
    }
    Ok(())
}

/// Workers receive single files, so they cannot run file trees or commands.
pub(crate) fn require_server_can_run(kind: &str, command: bool, server_id: &str) -> Result<()> {
    if server_id == "local" || !(kind == "static" || command) {
        return Ok(());
    }
    let what = if kind == "static" {
        "static sites"
    } else {
        "apps with an explicit command"
    };
    Err(Error::FieldValidation {
        field: "server_id".into(),
        detail: format!("{what} only run on the control plane's own server for now"),
    })
}

/// Refuse a new local app whose install path is already occupied by a file
/// turaes does not manage (409). Installing would silently overwrite it.
/// Remote placements install on the node, which the control plane cannot
/// inspect here; the agent's service-account check still applies there.
pub(crate) async fn ensure_install_path_free(
    state: &AppState,
    name: &str,
    server_id: &str,
) -> Result<()> {
    if server_id != "local" {
        return Ok(());
    }
    let managed: Option<String> =
        sqlx::query_scalar("SELECT id FROM applications WHERE name = ? LIMIT 1")
            .bind(name)
            .fetch_optional(&state.pool)
            .await?;
    if managed.is_some() {
        // The UNIQUE name constraint reports this clash with a clearer message.
        return Ok(());
    }
    for path in crate::deploy::installed_paths(&state.cfg, name) {
        // symlink_metadata: a dangling symlink still occupies the path.
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(Error::FieldConflict {
                field: "name".into(),
                detail: format!(
                    "'{path}' already exists and is not managed by turaes; choose another name"
                ),
            });
        }
    }
    Ok(())
}

/// Names whose slot instances overlap `name`'s. Slot A of `foo` is
/// `foo-a` (unit and env file), which is exactly the unslotted
/// identity of an app named `foo-a`; the overlap runs both ways.
pub(crate) fn slot_overlapping_names(name: &str) -> Vec<String> {
    let mut names = vec![format!("{name}-a"), format!("{name}-b")];
    if let Some(stem) = name.strip_suffix("-a").or_else(|| name.strip_suffix("-b")) {
        if !stem.is_empty() {
            names.push(stem.to_string());
        }
    }
    names
}

/// Refuse a name that would share unit and env file paths with another
/// app's blue/green slot (409). Applies to every placement: an app can move
/// between servers later, and the names are global.
pub(crate) async fn ensure_no_slot_overlap(state: &AppState, name: &str) -> Result<()> {
    for other in slot_overlapping_names(name) {
        let taken: Option<String> =
            sqlx::query_scalar("SELECT id FROM applications WHERE name = ? LIMIT 1")
                .bind(&other)
                .fetch_optional(&state.pool)
                .await?;
        if taken.is_some() {
            return Err(Error::FieldConflict {
                field: "name".into(),
                detail: format!(
                    "'{name}' would share blue/green slot names with the app '{other}'; choose another name"
                ),
            });
        }
    }
    Ok(())
}

/// The single create-time name check. Every create path (API create and
/// preflight, manifest apply, CLI `app add`) runs it before inserting:
///
/// - reserved name: 422, for everyone;
/// - name overlapping another app's slot names (`foo` vs `foo-a`): 409;
/// - unmanaged file at `{bin_dir}/{name}` or `{bin_dir}/{name}.{a,b}`: 409,
///   for everyone;
/// - existing `{state_dir}/{name}`: 403 for non-operators
///   ([`crate::exec_policy::require_state_dir_unclaimed`]).
///
/// Manifest apply and the CLI run on the host as root, so they pass
/// `operator = true`. Deploy keeps its own guard: a new service user is never
/// handed a populated state dir (`turaes_runtime::identity`).
pub(crate) async fn ensure_name_installable(
    state: &AppState,
    name: &str,
    server_id: &str,
    operator: bool,
) -> Result<()> {
    ensure_name_not_reserved(name)?;
    ensure_no_slot_overlap(state, name).await?;
    ensure_install_path_free(state, name, server_id).await?;
    crate::exec_policy::require_state_dir_unclaimed(&state.cfg.runtime, operator, name)
}

/// Run every draft check independently and collect all problems.
/// Returns `(errors, warnings, checks)`.
pub async fn validate_draft(
    state: &AppState,
    draft: &CheckedDraft,
) -> (Vec<FieldIssue>, Vec<DraftWarning>, BTreeMap<String, String>) {
    let mut errors: Vec<FieldIssue> = Vec::new();
    let mut warnings: Vec<DraftWarning> = Vec::new();
    let mut failed: Vec<&'static str> = Vec::new();
    let check = |failed: &mut Vec<&'static str>,
                 errors: &mut Vec<FieldIssue>,
                 name: &'static str,
                 issue: FieldIssue| {
        if !failed.contains(&name) {
            failed.push(name);
        }
        errors.push(issue);
    };

    // Name format, then uniqueness (create only; updates cannot rename).
    match apps::validate_name(&draft.name) {
        Ok(()) => {
            if draft.is_create {
                if let Err(e) =
                    ensure_name_installable(state, &draft.name, &draft.server_id, draft.operator)
                        .await
                {
                    check(&mut failed, &mut errors, "name", error_to_issue(e, "name"));
                }
                let clash: Option<String> = sqlx::query_scalar(
                    "SELECT id FROM applications WHERE name = ? AND id != ? LIMIT 1",
                )
                .bind(&draft.name)
                .bind(&draft.except_app_id)
                .fetch_optional(&state.pool)
                .await
                .unwrap_or(None);
                if clash.is_some() {
                    check(
                        &mut failed,
                        &mut errors,
                        "name",
                        error_to_issue(
                            Error::Conflict("an application with that name already exists".into()),
                            "name",
                        ),
                    );
                }
            }
        }
        Err(e) => check(&mut failed, &mut errors, "name", error_to_issue(e, "name")),
    }

    // Workload shape. Mirrors `resolve_kind_shape` rule-for-rule (including the
    // on-disk executable check for argv commands); each rule appends
    // independently so one bad field hides no other.
    if !matches!(draft.kind.as_str(), "service" | "static" | "worker") {
        check(
            &mut failed,
            &mut errors,
            "kind",
            issue("kind", "bad_request", "choose service, static or worker"),
        );
    }
    if draft.is_create && draft.args.is_some() && draft.command.is_some() {
        check(
            &mut failed,
            &mut errors,
            "kind",
            issue(
                "args",
                "bad_request",
                "cannot be combined with command; command already contains its arguments",
            ),
        );
    }
    if draft
        .binary_path
        .as_deref()
        .is_some_and(|b| !b.trim().is_empty())
        && draft.command.is_some()
    {
        check(
            &mut failed,
            &mut errors,
            "kind",
            issue(
                "binary_path",
                "bad_request",
                "cannot be combined with command; command[0] is the executable",
            ),
        );
    }
    let unit_errors = unit_field_errors(&UnitFields {
        args: draft.args.as_deref(),
        command: draft.command.as_deref(),
        workdir: draft.workdir.as_deref(),
        // For argv apps binary_path is command[0], already checked above.
        binary_path: draft
            .binary_path
            .as_deref()
            .filter(|_| draft.command.is_none()),
        publish_dir: draft.publish_dir.as_deref(),
        metrics_path: draft.metrics_path.as_deref(),
        health_path: None,
    });
    let unsafe_command = unit_errors
        .iter()
        .any(|e| matches!(e, Error::FieldValidation { field, .. } if field == "command"));
    for e in unit_errors {
        check(&mut failed, &mut errors, "kind", error_to_issue(e, "kind"));
    }
    if let Some(argv) = draft.command.as_ref().filter(|_| !unsafe_command) {
        if argv.is_empty() || argv.iter().any(|a| a.trim().is_empty()) {
            check(
                &mut failed,
                &mut errors,
                "kind",
                issue(
                    "command",
                    "bad_request",
                    "must contain a non-empty executable and arguments",
                ),
            );
        } else if argv[0].contains(' ') {
            check(
                &mut failed,
                &mut errors,
                "kind",
                issue(
                    "command",
                    "bad_request",
                    "the executable path cannot contain spaces; no shell is used",
                ),
            );
        } else if tokio::fs::metadata(&argv[0]).await.is_err() {
            check(
                &mut failed,
                &mut errors,
                "kind",
                issue(
                    "command",
                    "bad_request",
                    format!("executable '{}' does not exist or is not readable", argv[0]),
                ),
            );
        }
    }
    if draft.command.is_none() {
        if draft.kind == "static" {
            if draft
                .publish_dir
                .as_deref()
                .is_none_or(|d| d.trim().is_empty())
            {
                check(
                    &mut failed,
                    &mut errors,
                    "kind",
                    issue(
                        "publish_dir",
                        "bad_request",
                        "is required for a static site",
                    ),
                );
            }
        } else if draft.is_create
            && draft
                .binary_path
                .as_deref()
                .is_none_or(|b| b.trim().is_empty())
        {
            // Updates never enforce binary presence (the path is immutable
            // there); only creates do.
            check(
                &mut failed,
                &mut errors,
                "kind",
                issue(
                    "binary_path",
                    "bad_request",
                    "is required for this workload",
                ),
            );
        }
    }
    if draft.kind == "static"
        && (draft
            .binary_path
            .as_deref()
            .is_some_and(|b| !b.trim().is_empty())
            || draft.command.is_some())
    {
        check(
            &mut failed,
            &mut errors,
            "kind",
            issue(
                "kind",
                "bad_request",
                "static sites use a source directory, not a binary or command",
            ),
        );
    }
    if draft.kind != "static"
        && draft
            .publish_dir
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty())
    {
        check(
            &mut failed,
            &mut errors,
            "kind",
            issue(
                "publish_dir",
                "bad_request",
                "is only valid for a static site",
            ),
        );
    }
    if draft.kind == "worker" {
        if draft.port != 0 {
            check(
                &mut failed,
                &mut errors,
                "kind",
                issue(
                    "port",
                    "bad_request",
                    "workers do not listen on a port; leave it empty",
                ),
            );
        }
        if draft.domain.as_deref().is_some_and(|d| !d.is_empty()) {
            check(
                &mut failed,
                &mut errors,
                "kind",
                issue(
                    "domain",
                    "bad_request",
                    "workers have no public route; leave this empty",
                ),
            );
        }
        if draft.metrics_path.is_some() {
            check(
                &mut failed,
                &mut errors,
                "kind",
                issue(
                    "metrics_path",
                    "bad_request",
                    "workers do not expose an HTTP metrics route",
                ),
            );
        }
    } else if draft.is_create && draft.port == 0 {
        // Updates keep the existing port (which may predate this rule).
        check(
            &mut failed,
            &mut errors,
            "kind",
            issue(
                "port",
                "bad_request",
                "is required for a service or static site",
            ),
        );
    }

    // Runtime value.
    if !matches!(draft.runtime.as_str(), "systemd" | "proc") {
        check(
            &mut failed,
            &mut errors,
            "runtime",
            issue("runtime", "bad_request", "choose systemd or turaes (proc)"),
        );
    }

    // Placement target exists.
    let server_exists: i64 = sqlx::query_scalar("SELECT count(*) FROM servers WHERE id = ?")
        .bind(&draft.server_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(Some(0))
        .unwrap_or(0);
    if server_exists == 0 {
        check(
            &mut failed,
            &mut errors,
            "server",
            issue(
                "server_id",
                "bad_request",
                format!("server '{}' does not exist", draft.server_id),
            ),
        );
    }

    if let Err(e) = require_server_can_run(&draft.kind, draft.command.is_some(), &draft.server_id) {
        check(
            &mut failed,
            &mut errors,
            "server",
            error_to_issue(e, "server_id"),
        );
    }

    // Loopback port (and blue/green pair) availability.
    if draft.port != 0 {
        match apps::ensure_port_free(
            &state.pool,
            draft.port,
            state.cfg.runtime.slot_offset as i64,
            &draft.except_app_id,
        )
        .await
        {
            Ok(()) => {}
            Err(e) => check(&mut failed, &mut errors, "port", error_to_issue(e, "port")),
        }
    }

    // Resource limits, then quota budgets.
    match apps::validate_limits(draft.mem_limit_mb, draft.cpu_quota_pct, &draft.runtime) {
        Ok(()) => {}
        Err(e) => check(
            &mut failed,
            &mut errors,
            "limits",
            error_to_issue(e, "runtime"),
        ),
    }
    match apps::validate_strict(draft.strict, &draft.runtime) {
        Ok(()) => {}
        Err(e) => check(
            &mut failed,
            &mut errors,
            "limits",
            error_to_issue(e, "strict"),
        ),
    }
    match apps::validate_local_only(draft.local_only, &draft.runtime) {
        Ok(()) => {}
        Err(e) => check(
            &mut failed,
            &mut errors,
            "limits",
            error_to_issue(e, "local_only"),
        ),
    }
    match quotas::ensure_capacity(
        &state.pool,
        &draft.org_id,
        &draft.except_app_id,
        draft.mem_limit_mb,
        draft.cpu_quota_pct,
    )
    .await
    {
        Ok(()) => {}
        Err(e) => {
            let issue = match &e {
                Error::Conflict(detail) if detail.starts_with("memory quota") => {
                    error_to_issue(e, "mem_limit_mb")
                }
                Error::Conflict(detail) if detail.starts_with("CPU quota") => {
                    error_to_issue(e, "cpu_quota_pct")
                }
                _ => error_to_issue(e, "quota"),
            };
            check(&mut failed, &mut errors, "quota", issue);
        }
    }

    // Primary domain: format, budget, and global availability. Budget is
    // only consumed by a new or changed domain, mirroring the handlers.
    match draft.domain.as_deref().filter(|d| !d.trim().is_empty()) {
        Some(domain) => match domains::validate_domain(domain) {
            Ok(normalized) => {
                if draft.check_domain_budget {
                    if let Err(e) = quotas::ensure_domain_capacity(&state.pool, &draft.org_id).await
                    {
                        check(
                            &mut failed,
                            &mut errors,
                            "domain",
                            error_to_issue(e, "domain"),
                        );
                    }
                }
                if let Err(e) =
                    ensure_domain_available(&state.pool, &normalized, &draft.except_app_id).await
                {
                    check(
                        &mut failed,
                        &mut errors,
                        "domain",
                        error_to_issue(e, "domain"),
                    );
                }
            }
            Err(e) => check(
                &mut failed,
                &mut errors,
                "domain",
                error_to_issue(e, "domain"),
            ),
        },
        None => {
            if draft.kind != "worker" {
                warnings.push(warn(
                    Some("domain"),
                    "No public domain is configured; the app will have no public route.",
                ));
            }
        }
    }

    if draft
        .domain
        .as_deref()
        .is_some_and(|d| !d.trim().is_empty())
        && !draft.web_managed
        && !turaes_proxy::pingora_enabled()
    {
        warnings.push(warn(
            Some("domain"),
            "This turaes runs without its web proxy, so the domain is only recorded. Point a web server at the app's port to make it reachable.",
        ));
    }

    // Launch source presence. Advisory only: create accepts a missing binary
    // (deploy fails later), so this never blocks — except argv executables,
    // which the shape check above already rejects.
    let source_path: Option<String> = draft
        .command
        .as_ref()
        .and_then(|argv| argv.first().cloned())
        .or_else(|| {
            if draft.kind == "static" {
                draft.publish_dir.clone()
            } else {
                draft.binary_path.clone()
            }
        });
    // Read here whatever the app's server is: workers get a copy.
    let source = match source_path {
        Some(path) if !draft.follows_builds && !path.trim().is_empty() => {
            if tokio::fs::metadata(&path).await.is_ok() {
                "pass"
            } else {
                warnings.push(warn(
                    None,
                    format!(
                        "Source '{path}' was not found on the control plane's server; it must exist there before deploy."
                    ),
                ));
                "unknown"
            }
        }
        _ => "unknown",
    };

    let mut checks = BTreeMap::new();
    for name in [
        "name", "kind", "runtime", "server", "port", "limits", "quota", "domain",
    ] {
        checks.insert(
            name.to_string(),
            if failed.contains(&name) {
                "fail".to_string()
            } else {
                "pass".to_string()
            },
        );
    }
    checks.insert("source".to_string(), source.to_string());
    (errors, warnings, checks)
}
