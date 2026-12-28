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

/// Reject a deploy source outside the turaes-managed directories for
/// non-operators. `field` names the request field in the error detail.
pub fn require_source_allowed(
    cfg: &RuntimeConfig,
    user: &CurrentUser,
    app_name: &str,
    field: &str,
    path: &str,
) -> Result<()> {
    if user.is_operator() || is_managed_path(cfg, app_name, path) {
        return Ok(());
    }
    Err(Error::Forbidden(format!(
        "{field} must be inside the artifact store or this app's state directory \
         ({}/{app_name}); other host paths are restricted to platform operators",
        cfg.state_dir
    )))
}

/// Deploy-time recheck for a source that was accepted as managed. A path that
/// is lexically managed must still resolve inside a managed root: the app's
/// own process can write its state dir and could plant a symlink there after
/// the API accepted the path. Paths outside every root were set by an
/// operator and pass unchanged.
pub fn ensure_source_still_managed(cfg: &RuntimeConfig, app_name: &str, path: &str) -> Result<()> {
    let Some(lexical) = normalize(Path::new(path)) else {
        return Ok(());
    };
    let roots = managed_roots(cfg, app_name);
    if !roots.iter().any(|r| lexical.starts_with(&r.lexical)) {
        return Ok(());
    }
    if is_managed_path(cfg, app_name, path) {
        Ok(())
    } else {
        Err(Error::Forbidden(format!(
            "deploy source '{path}' resolves outside the turaes-managed directories"
        )))
    }
}

/// True when `path` stays inside `{artifact_dir}` or `{state_dir}/{app}`,
/// both lexically (so `..` cannot escape) and, when the path exists, after
/// resolving symlinks.
pub fn is_managed_path(cfg: &RuntimeConfig, app_name: &str, path: &str) -> bool {
    let Some(lexical) = normalize(Path::new(path)) else {
        return false;
    };
    let roots = managed_roots(cfg, app_name);
    let Some(root) = roots.iter().find(|r| lexical.starts_with(&r.lexical)) else {
        return false;
    };
    match std::fs::canonicalize(&lexical) {
        Ok(real) => roots.iter().any(|r| real.starts_with(&r.resolved)) && real != root.resolved,
        // Nothing to follow yet; the deploy-time recheck covers later links.
        Err(_) => lexical != root.lexical,
    }
}

struct Root {
    lexical: PathBuf,
    resolved: PathBuf,
}

fn managed_roots(cfg: &RuntimeConfig, app_name: &str) -> Vec<Root> {
    let app_state = Path::new(&cfg.state_dir).join(app_name);
    [Path::new(&cfg.artifact_dir).to_path_buf(), app_state]
        .into_iter()
        .filter_map(|p| normalize(&p))
        .map(|lexical| Root {
            resolved: std::fs::canonicalize(&lexical).unwrap_or_else(|_| lexical.clone()),
            lexical,
        })
        .collect()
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
        assert!(is_managed_path(
            &cfg,
            "web",
            &format!("{artifacts}/sha256/ab")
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
}
