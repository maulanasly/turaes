//! The runtime abstraction: everything turaes needs to run an app as a native
//! process, independent of *how* it is supervised.
//!
//! Two implementations ship today:
//! - [`crate::systemd::SystemdRuntime`] — generated units, cgroup accounting,
//!   journald logs (the production default on Linux).
//! - [`crate::proc::ProcRuntime`] — an embedded supervisor that spawns child
//!   processes directly (fallback/dev, no root required).

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use turaes_core::Result;

/// Blue/green slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Slot {
    /// Slot A (base port).
    A,
    /// Slot B (base port + offset).
    B,
}

impl Slot {
    /// Lowercase label used in unit/state names.
    pub fn as_str(self) -> &'static str {
        match self {
            Slot::A => "a",
            Slot::B => "b",
        }
    }
}

/// Everything the runtime needs to manage one application.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSpec {
    /// Application slug (also the unit/install name).
    pub name: String,
    /// Blue/green slot, when running slot-scoped instances.
    #[serde(default)]
    pub slot: Option<Slot>,
    /// Source path of the prebuilt binary.
    pub binary_path: String,
    /// Where the binary is installed on the server.
    pub installed_path: String,
    /// Optional extra arguments appended to `ExecStart`.
    pub args: Option<String>,
    /// Port the process should bind (exported as `PORT`).
    pub port: u16,
    /// Per-app working/state directory.
    pub state_dir: String,
    /// Environment file path, if any.
    pub env_file: Option<String>,
    /// systemd `User=`/`Group=` (defaults to the app name).
    pub user: Option<String>,
    /// Resident memory ceiling in MiB (`MemoryMax=`); unset = unlimited.
    #[serde(default)]
    pub mem_limit_mb: Option<u64>,
    /// CPU ceiling in percent of one core (`CPUQuota=`); unset = unlimited.
    #[serde(default)]
    pub cpu_quota_pct: Option<u32>,
    /// No network beyond the server itself (`IPAddressDeny=`).
    #[serde(default)]
    pub local_only: bool,
    /// Runs with the stricter systemd sandbox.
    #[serde(default)]
    pub strict: bool,
    /// Application kind: `service` (default), `static` (serve a directory),
    /// or `worker` (background process, no HTTP surface).
    #[serde(default = "default_kind")]
    pub kind: String,
    /// Exec argv for interpreted apps; replaces the installed binary as the
    /// process image (no shell involved). Mutually exclusive with `args`.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Working directory override; defaults to `state_dir`.
    #[serde(default)]
    pub workdir: Option<String>,
    /// Source directory synced for `static` apps.
    #[serde(default)]
    pub publish_dir: Option<String>,
}

fn default_kind() -> String {
    "service".to_string()
}

impl AppSpec {
    /// Instance label (`name` or `name-a`/`name-b` when slotted).
    pub fn instance(&self) -> String {
        match self.slot {
            Some(slot) => format!("{}-{}", self.name, slot.as_str()),
            None => self.name.clone(),
        }
    }

    /// systemd unit name, e.g. `beruang.service` or `beruang-a.service`.
    pub fn unit_name(&self) -> String {
        format!("{}.service", self.instance())
    }

    /// Effective service user (falls back to the app name).
    pub fn user(&self) -> String {
        self.user.clone().unwrap_or_else(|| self.name.clone())
    }

    /// Effective working directory (`workdir` override or `state_dir`).
    pub fn working_dir(&self) -> String {
        self.workdir
            .clone()
            .unwrap_or_else(|| self.state_dir.clone())
    }

    /// Directory served for `static` apps, slot-scoped for atomic cutover.
    pub fn public_dir(&self) -> String {
        format!("{}/{}/public", self.state_dir, self.instance())
    }
}

/// Observed runtime state of an application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    /// Running normally.
    Running,
    /// Stopped.
    Stopped,
    /// Failed / crash-looping.
    Failed,
    /// Could not be determined.
    Unknown,
}

impl RunState {
    /// Map to the application `status` string persisted in the database.
    pub fn as_status(self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Stopped => "stopped",
            RunState::Failed => "failed",
            RunState::Unknown => "unknown",
        }
    }
}

/// Install a binary to `dest` atomically, for its owner and `group` only.
/// Builds can contain secrets, and other apps run on the same server.
///
/// Writes `dest.turaes-new-<pid>` then renames it into place. Renaming replaces
/// the path without touching the running process's inode, avoiding
/// `ETXTBSY` ("Text file busy") when redeploying an app that is executing.
pub async fn install_binary(src: &str, dest: &str, group: Option<&str>) -> Result<()> {
    let dest_path = std::path::Path::new(dest);
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = format!("{dest}.turaes-new-{}", std::process::id());
    let staged = stage(src, &tmp, group).await;
    let installed = match staged {
        Ok(()) => tokio::fs::rename(&tmp, dest)
            .await
            .map_err(|e| turaes_core::Error::Internal(format!("failed to install {dest}: {e}"))),
        Err(e) => Err(e),
    };
    if installed.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    installed
}

async fn stage(src: &str, tmp: &str, group: Option<&str>) -> Result<()> {
    let fail = |e: std::io::Error| {
        turaes_core::Error::Internal(format!("failed to stage {src} -> {tmp}: {e}"))
    };
    // Left by a run that was cut off; the mode below is for new files only.
    let _ = tokio::fs::remove_file(tmp).await;
    let mut from = tokio::fs::File::open(src).await.map_err(fail)?;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o700);
    let mut to = opts.open(tmp).await.map_err(fail)?;
    tokio::io::copy(&mut from, &mut to).await.map_err(fail)?;
    tokio::io::AsyncWriteExt::flush(&mut to)
        .await
        .map_err(fail)?;
    drop(to);

    restrict_binary(tmp, group).await
}

/// Let only the owner and `group` read and run an installed binary.
pub async fn restrict_binary(path: &str, group: Option<&str>) -> Result<()> {
    // The group first: without it, the app could not run its own binary.
    if let Some(group) = group {
        let output = tokio::process::Command::new(crate::tools::CHOWN)
            .arg(format!(":{group}"))
            .arg(path)
            .output()
            .await?;
        if !output.status.success() {
            return Err(turaes_core::Error::Internal(format!(
                "chown :{group} {path} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o750)).await?;
    }
    Ok(())
}

/// Write an env file with owner-only permissions. These files hold decrypted
/// secrets: the mode is set explicitly (never inherited from umask) and
/// normalized on every write so pre-existing world-readable files heal.
pub async fn write_env_file(path: &str, body: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    use turaes_core::Error;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .await
            .map_err(|e| Error::Internal(format!("failed to write {path}: {e}")))?;
        // Mode applies at creation only; normalize unconditionally.
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
        file.write_all(body.as_bytes())
            .await
            .map_err(|e| Error::Internal(format!("failed to write {path}: {e}")))?;
        file.flush()
            .await
            .map_err(|e| Error::Internal(format!("failed to write {path}: {e}")))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::fs::write(path, body)
            .await
            .map_err(|e| Error::Internal(format!("failed to write {path}: {e}")))?;
        Ok(())
    }
}

/// Sync a publish directory to `dest`, replacing it.
///
/// Removes `dest` first so deleted files disappear, then copies recursively.
/// Used for `static` apps; both slots keep their own copy for atomic cutover.
pub async fn sync_dir(src: &str, dest: &str) -> Result<()> {
    use turaes_core::Error;
    let src_path = std::path::Path::new(src);
    if !src_path.is_dir() {
        return Err(Error::BadRequest(format!(
            "publish_dir '{src}' is not a directory"
        )));
    }
    if tokio::fs::metadata(dest).await.is_ok() {
        tokio::fs::remove_dir_all(dest)
            .await
            .map_err(|e| Error::Internal(format!("failed to clear {dest}: {e}")))?;
    }
    let mut stack = vec![(src_path.to_path_buf(), std::path::PathBuf::from(dest))];
    while let Some((from_dir, to_dir)) = stack.pop() {
        tokio::fs::create_dir_all(&to_dir)
            .await
            .map_err(|e| Error::Internal(format!("failed to create {}: {e}", to_dir.display())))?;
        let mut entries = tokio::fs::read_dir(&from_dir)
            .await
            .map_err(|e| Error::Internal(format!("failed to read {}: {e}", from_dir.display())))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| Error::Internal(format!("failed to list {}: {e}", from_dir.display())))?
        {
            let from = entry.path();
            let to = to_dir.join(entry.file_name());
            let ftype = entry
                .file_type()
                .await
                .map_err(|e| Error::Internal(format!("failed to stat {}: {e}", from.display())))?;
            if ftype.is_dir() {
                stack.push((from, to));
            } else if ftype.is_file() {
                tokio::fs::copy(&from, &to).await.map_err(|e| {
                    Error::Internal(format!("failed to copy {}: {e}", from.display()))
                })?;
            }
            // Symlinks and friends are skipped deliberately (no escape from dest).
        }
    }
    Ok(())
}

/// A supervisor backend that can install, run and observe a native app.
#[async_trait]
pub trait Runtime: Send + Sync {
    /// Install/update the artifact and (re)write supervision config.
    async fn apply(&self, spec: &AppSpec, env: &BTreeMap<String, String>) -> Result<()>;

    /// Start the app (idempotent). Where the supervisor can, it also starts
    /// at boot from now on.
    async fn start(&self, spec: &AppSpec) -> Result<()>;

    /// Stop the app (idempotent), and keep it stopped across a reboot.
    async fn stop(&self, spec: &AppSpec) -> Result<()>;

    /// Restart the app.
    async fn restart(&self, spec: &AppSpec) -> Result<()>;

    /// Remove the app and its supervision config.
    async fn remove(&self, spec: &AppSpec) -> Result<()>;

    /// Query the current state.
    async fn status(&self, spec: &AppSpec) -> Result<RunState>;

    /// Recent log lines.
    async fn logs(&self, spec: &AppSpec, lines: usize) -> Result<String>;

    /// Whether another user's program answers on the app's port. `false` when
    /// that cannot be told, as with supervisors that run every app as one user.
    async fn port_taken(&self, _spec: &AppSpec) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::install_binary;
    use super::write_env_file;

    #[tokio::test]
    async fn install_binary_replaces_and_sets_exec() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        tokio::fs::write(&src, b"#!/bin/sh\necho hi\n")
            .await
            .unwrap();
        let dest = dir.path().join("dest");
        // Simulate an existing (possibly running) installed binary.
        tokio::fs::write(&dest, b"old").await.unwrap();

        install_binary(src.to_str().unwrap(), dest.to_str().unwrap(), None)
            .await
            .unwrap();

        assert_eq!(
            tokio::fs::read(&dest).await.unwrap(),
            b"#!/bin/sh\necho hi\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(&dest)
                .await
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o750);
        }
    }

    #[tokio::test]
    async fn write_env_file_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("app.env");
        write_env_file(dest.to_str().unwrap(), "SECRET=abc\n")
            .await
            .unwrap();
        assert_eq!(
            tokio::fs::read_to_string(&dest).await.unwrap(),
            "SECRET=abc\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(&dest)
                .await
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn write_env_file_heals_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("app.env");
        tokio::fs::write(&dest, b"OLD=1\n").await.unwrap();
        tokio::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644))
            .await
            .unwrap();
        write_env_file(dest.to_str().unwrap(), "SECRET=abc\n")
            .await
            .unwrap();
        let mode = tokio::fs::metadata(&dest)
            .await
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
