//! What a non-operator may make the control plane execute or read.
//!
//! The control plane runs as root in production. Two app fields reach root
//! directly: the `proc` runtime spawns the app as the control-plane user, and
//! deploy copies `binary_path` (or syncs `publish_dir`) into turaes-owned,
//! world-readable locations. Left open, any org admin could run code as root
//! or read any file on the host, so both are gated here.

use std::path::{Component, Path, PathBuf};

use turaes_core::config::RuntimeConfig;
use turaes_core::{Error, Result};

use crate::authz::CurrentUser;

/// Reject the unconfined `proc` runtime for non-operators.
pub fn require_runtime_allowed(user: &CurrentUser, runtime: &str) -> Result<()> {
    if runtime == "proc" && !user.is_operator() {
        return Err(Error::Forbidden(
            "the proc runtime runs unconfined and is restricted to platform operators".into(),
        ));
    }
    Ok(())
}

/// Reject a deploy source outside the app's own state directory for
/// non-operators. `field` names the request field in the error detail.
///
/// The artifact store is deliberately not a source: it is shared by every
/// org, and registry deploys resolve hashes themselves without reading
/// `binary_path`, so nothing legitimate points a tenant app into it.
///
/// On create, `ensure_name_installable` (routes::app_validation) also runs
/// [`require_state_dir_unclaimed`], so an accepted source can never point
/// into a host directory turaes did not create.
pub fn require_source_allowed(
    cfg: &RuntimeConfig,
    user: &CurrentUser,
    app_name: &str,
    field: &str,
    path: &str,
) -> Result<()> {
    if user.is_operator() {
        return Ok(());
    }
    if !is_managed_path(cfg, app_name, path) {
        return Err(Error::Forbidden(format!(
            "{field} must be inside this app's state directory ({}/{app_name}); \
             other host paths are restricted to platform operators",
            cfg.state_dir
        )));
    }
    Ok(())
}

/// Create-time collision guard for non-operators. `{state_dir}/{app}` is only
/// ours if turaes creates it; the default `state_dir` is `/var/lib`, so an app
/// named after an existing directory (`postgresql`) would otherwise turn that
/// host directory into a readable deploy source and, on first deploy, hand it
/// to the app's service user. Operators may adopt an existing directory.
pub fn require_state_dir_unclaimed(
    cfg: &RuntimeConfig,
    operator: bool,
    app_name: &str,
) -> Result<()> {
    if !operator && Path::new(&cfg.state_dir).join(app_name).exists() {
        return Err(Error::Forbidden(format!(
            "{}/{app_name} already exists on this host and is not managed by turaes; \
             pick another app name or ask a platform operator",
            cfg.state_dir
        )));
    }
    Ok(())
}

/// Deploy-time recheck for a source that was accepted as managed. A path that
/// is lexically managed must still resolve inside the app's state dir: the
/// app's own process can write there and could plant a symlink after the API
/// accepted the path. Paths outside the root were set by an operator and
/// pass unchanged.
pub fn ensure_source_still_managed(cfg: &RuntimeConfig, app_name: &str, path: &str) -> Result<()> {
    let (Some(lexical), Some(root)) = (normalize(Path::new(path)), managed_root(cfg, app_name))
    else {
        return Ok(());
    };
    if !lexical.starts_with(&root.lexical) {
        return Ok(());
    }
    if is_managed_path(cfg, app_name, path) {
        Ok(())
    } else {
        Err(Error::Forbidden(format!(
            "deploy source '{path}' resolves outside the app's state directory"
        )))
    }
}

/// True when `path` stays strictly inside `{state_dir}/{app}`, both
/// lexically (so `..` cannot escape) and, when the path exists, after
/// resolving symlinks. Anything under the artifact store is refused even if
/// the two directories overlap.
pub fn is_managed_path(cfg: &RuntimeConfig, app_name: &str, path: &str) -> bool {
    let (Some(lexical), Some(root)) = (normalize(Path::new(path)), managed_root(cfg, app_name))
    else {
        return false;
    };
    if !lexical.starts_with(&root.lexical) || lexical == root.lexical {
        return false;
    }
    let store = normalize(Path::new(&cfg.artifact_dir));
    let store_real = store
        .as_ref()
        .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| s.clone()));
    let in_store = |p: &Path| {
        store.as_ref().is_some_and(|s| p.starts_with(s))
            || store_real.as_ref().is_some_and(|s| p.starts_with(s))
    };
    if in_store(&lexical) {
        return false;
    }
    match std::fs::canonicalize(&lexical) {
        Ok(real) => real.starts_with(&root.resolved) && real != root.resolved && !in_store(&real),
        // Nothing to follow yet; the deploy-time recheck covers later links.
        Err(_) => true,
    }
}

struct Root {
    lexical: PathBuf,
    resolved: PathBuf,
}

fn managed_root(cfg: &RuntimeConfig, app_name: &str) -> Option<Root> {
    let lexical = normalize(&Path::new(&cfg.state_dir).join(app_name))?;
    Some(Root {
        resolved: std::fs::canonicalize(&lexical).unwrap_or_else(|_| lexical.clone()),
        lexical,
    })
}

/// Lexically normalize an absolute path. Returns `None` for relative paths
/// and for `..` that would climb above `/`.
fn normalize(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(base: &Path) -> RuntimeConfig {
        RuntimeConfig {
            driver: "systemd".into(),
            unit_dir: String::new(),
            bin_dir: String::new(),
            state_dir: base.join("state").to_string_lossy().into_owned(),
            env_dir: String::new(),
            artifact_dir: base.join("artifacts").to_string_lossy().into_owned(),
            slot_offset: 10000,
            drain_secs: 0,
        }
    }

    #[test]
    fn normalize_resolves_dots_without_escaping_root() {
        assert_eq!(
            normalize(Path::new("/a/./b/../c")),
            Some(PathBuf::from("/a/c"))
        );
        assert_eq!(normalize(Path::new("relative/x")), None);
        assert_eq!(normalize(Path::new("/..")), None);
    }

    #[test]
    fn managed_paths_stay_inside_roots() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with(dir.path());
        let state = &cfg.state_dir;
        let artifacts = &cfg.artifact_dir;
        assert!(is_managed_path(
            &cfg,
            "web",
            &format!("{state}/web/bin/web")
        ));
        // The shared artifact store is never a tenant source, even when it
        // sits inside the app's state dir.
        assert!(!is_managed_path(
            &cfg,
            "web",
            &format!("{artifacts}/sha256/ab")
        ));
        let mut nested = cfg.clone();
        nested.artifact_dir = format!("{state}/web/store");
        assert!(!is_managed_path(
            &nested,
            "web",
            &format!("{state}/web/store/sha256/ab")
        ));
        assert!(!is_managed_path(&cfg, "web", &format!("{state}/web")));
        assert!(!is_managed_path(&cfg, "web", &format!("{state}/other/bin")));
        assert!(!is_managed_path(
            &cfg,
            "web",
            &format!("{state}/web/../../../etc/shadow")
        ));
        assert!(!is_managed_path(&cfg, "web", "/etc/shadow"));
        assert!(!is_managed_path(&cfg, "web", "web/bin"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_of_a_managed_root_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with(dir.path());
        let app_dir = Path::new(&cfg.state_dir).join("web");
        std::fs::create_dir_all(&app_dir).unwrap();
        let outside = dir.path().join("secret");
        std::fs::write(&outside, b"x").unwrap();
        let link = app_dir.join("bin");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let link = link.to_string_lossy().into_owned();
        assert!(!is_managed_path(&cfg, "web", &link));
        assert!(ensure_source_still_managed(&cfg, "web", &link).is_err());
        // Operator-chosen host paths are outside every root and pass.
        assert!(ensure_source_still_managed(&cfg, "web", "/srv/web/bin").is_ok());
    }

    #[test]
    fn creating_over_an_existing_host_dir_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with(dir.path());
        let viewer = crate::authz::CurrentUser {
            id: "u".into(),
            github_id: 1,
            login: "t".into(),
            name: None,
            orgs: vec![],
        };
        let src = format!("{}/postgresql/base/1", cfg.state_dir);
        assert!(require_state_dir_unclaimed(&cfg, viewer.is_operator(), "postgresql").is_ok());
        std::fs::create_dir_all(Path::new(&cfg.state_dir).join("postgresql")).unwrap();
        assert!(matches!(
            require_state_dir_unclaimed(&cfg, viewer.is_operator(), "postgresql"),
            Err(Error::Forbidden(_))
        ));
        // Operators may adopt an existing directory.
        assert!(require_state_dir_unclaimed(&cfg, true, "postgresql").is_ok());
        // Source checks no longer care about existence: edits pass.
        assert!(require_source_allowed(&cfg, &viewer, "postgresql", "binary_path", &src).is_ok());
    }
}
