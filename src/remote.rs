//! Keeps artifacts and database snapshots in Cloudflare R2.
//!
//! The local artifact store stays the only thing deploys read from. A
//! background pass uploads whatever R2 does not have yet, so pushes and deploys
//! never wait on R2 and an outage only delays the copy. Local copies unused for
//! `r2.cache_days` are dropped once R2 confirms it holds them, and fetched back
//! on demand by [`ensure_local`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use turaes_core::config::Config;
use turaes_core::{Error, Result};

use crate::r2::{self, R2};
use crate::state::AppState;
use crate::{alerts, gc};

const SYNC_INTERVAL: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// Backups and local cleanup need far fewer passes than new artifacts.
const SLOW_INTERVAL: Duration = Duration::from_secs(3600);
/// Failed passes in a row before an alert fires.
const ALERT_AFTER: u32 = 3;
/// A snapshot modified this recently may still be being written.
const SNAPSHOT_SETTLE: Duration = Duration::from_secs(600);
const BACKUPS: &str = "backups/";

/// Make sure the artifact is in the local store, downloading it from R2 if it
/// was dropped. `false` means neither place has it.
pub async fn ensure_local(state: &AppState, hash: &str) -> Result<bool> {
    let Ok(path) = state.artifacts.path_for(hash) else {
        return Ok(false);
    };
    if touch(&path) {
        return Ok(true);
    }
    let Some(r2) = state.r2.clone() else {
        return Ok(false);
    };
    let hex = bare(hash).to_ascii_lowercase();
    let state = state.clone();
    // Detached, so a request that times out still leaves the file behind for
    // the retry instead of starting the download over.
    tokio::spawn(async move {
        let _guard = state.artifact_lock(&hex).await;
        if state.artifacts.has(&hex) {
            return Ok(true);
        }
        let (r2, artifacts) = (r2.detached(), state.artifacts.clone());
        crate::quiet::run(move || async move {
            let Some(mut resp) = r2.get(&R2::artifact_key(&hex)).await? else {
                return Ok(false);
            };
            // Verified while streaming: a wrong object never enters the store.
            let mut pending = artifacts.begin_verified(&hex).await?;
            while let Some(chunk) = resp.chunk().await.map_err(r2::transport_error)? {
                pending.write(&chunk).await?;
            }
            pending.commit().await?;
            tracing::info!(hash = %hex, "artifact restored from R2");
            Ok(true)
        })
        .await
    })
    .await
    .map_err(|e| Error::Internal(format!("artifact download task failed: {e}")))?
}

fn bare(hash: &str) -> &str {
    hash.strip_prefix("sha256:").unwrap_or(hash)
}

/// Mark a local copy as just used. `false` when there is no such file.
fn touch(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    // Best effort: a failed touch only means the copy may be dropped earlier.
    let _ = std::fs::File::open(path).and_then(|f| f.set_modified(SystemTime::now()));
    true
}

/// Artifacts in the local store: `(bare hash, path, size, modified)`.
fn local_artifacts(state: &AppState) -> Vec<(String, PathBuf, u64, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(state.artifacts.root().join("sha256")) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let meta = e.metadata().ok().filter(|m| m.is_file())?;
            (!name.starts_with(".tmp-")).then_some(())?;
            Some((name, e.path(), meta.len(), meta.modified().ok()?))
        })
        .collect()
}

async fn uploaded(state: &AppState, r2: &R2) -> Result<HashSet<String>> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT hash FROM remote_artifacts WHERE location = ?")
            .bind(r2.location())
            .fetch_all(&state.pool)
            .await?;
    Ok(rows.into_iter().collect())
}

async fn forget(state: &AppState, r2: &R2, hex: &str) -> Result<()> {
    sqlx::query("DELETE FROM remote_artifacts WHERE location = ? AND hash = ?")
        .bind(r2.location())
        .bind(hex)
        .execute(&state.pool)
        .await?;
    Ok(())
}

/// Upload every referenced artifact R2 does not have. One failure does not stop
/// the rest; the first error is returned after the pass.
pub async fn upload_artifacts(state: &AppState, r2: &R2) -> Result<usize> {
    let referenced = gc::referenced_hashes(state).await?;
    let done = uploaded(state, r2).await?;
    let mut count = 0;
    let mut first_error = None;
    for (hex, path, _, _) in local_artifacts(state) {
        if !referenced.contains(&hex) || done.contains(&hex) {
            continue;
        }
        let result = async {
            let size = r2.put_file(&R2::artifact_key(&hex), &path, &hex).await?;
            sqlx::query(
                "INSERT OR REPLACE INTO remote_artifacts (location, hash, size_bytes) \
                 VALUES (?, ?, ?)",
            )
            .bind(r2.location())
            .bind(&hex)
            .bind(size as i64)
            .execute(&state.pool)
            .await?;
            Ok::<_, Error>(())
        }
        .await;
        match result {
            Ok(()) => count += 1,
            Err(e) => {
                tracing::warn!(hash = %hex, error = %e, "artifact upload to R2 failed");
                first_error.get_or_insert(e);
            }
        }
    }
    first_error.map_or(Ok(count), Err)
}

/// Delete local copies unused for `r2.cache_days`, asking R2 about each one
/// first: the database alone is not proof that the object still exists.
pub async fn drop_unused_local(state: &AppState, r2: &R2) -> Result<usize> {
    let days = state.cfg.r2.cache_days;
    if days == 0 {
        return Ok(0);
    }
    let max_age = Duration::from_secs(days * 86400);
    let unused = |t: SystemTime| t.elapsed().is_ok_and(|age| age > max_age);
    let done = uploaded(state, r2).await?;
    let mut count = 0;
    for (hex, path, size, modified) in local_artifacts(state) {
        if !unused(modified) || !done.contains(&hex) {
            continue;
        }
        if r2.size(&R2::artifact_key(&hex)).await? != Some(size) {
            tracing::warn!(hash = %hex, "artifact missing from R2; uploading it again");
            forget(state, r2, &hex).await?;
            continue;
        }
        // A deploy may have picked the file up while R2 was answering.
        let still_unused = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(unused);
        if still_unused && std::fs::remove_file(&path).is_ok() {
            count += 1;
        }
    }
    Ok(count)
}

/// Delete one artifact from R2, if it was uploaded.
pub async fn delete_artifact(state: &AppState, hex: &str) -> Result<()> {
    let Some(r2) = &state.r2 else { return Ok(()) };
    if uploaded(state, r2).await?.contains(hex) {
        r2.delete(&R2::artifact_key(hex)).await?;
        forget(state, r2, hex).await?;
    }
    Ok(())
}

/// Uploaded artifacts nothing references any more, past the upload grace
/// period, as bare hashes.
pub async fn unreferenced(state: &AppState, referenced: &HashSet<String>) -> Result<Vec<String>> {
    let Some(r2) = &state.r2 else {
        return Ok(Vec::new());
    };
    let mut hashes: Vec<String> = sqlx::query_scalar(
        "SELECT hash FROM remote_artifacts \
         WHERE location = ? AND uploaded_at < datetime('now', '-1 hour')",
    )
    .bind(r2.location())
    .fetch_all(&state.pool)
    .await?;
    hashes.retain(|h| !referenced.contains(h));
    Ok(hashes)
}

fn is_snapshot(name: &str) -> bool {
    name.starts_with("turaes-") && name.ends_with(".db") && !name.contains('/')
}

/// Copy the newest local snapshots to R2 and keep `r2.backup_retain` there.
/// Pre-migration snapshots stay local: every restart writes one. Snapshots
/// touched within `settle` are left for a later pass.
pub async fn sync_backups(cfg: &Config, r2: &R2, settle: Duration) -> Result<usize> {
    let dir = Path::new(&cfg.backup.dir);
    let local: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    let modified = e.metadata().and_then(|m| m.modified());
                    modified.is_ok_and(|t| t.elapsed().is_ok_and(|age| age >= settle))
                })
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| is_snapshot(n))
                .collect()
        })
        .unwrap_or_default();
    let remote = list_backups(r2).await?;

    let mut all: Vec<&String> = local.iter().chain(&remote).collect();
    all.sort();
    all.dedup();
    let keep = cfg.r2.backup_retain.max(1);
    let wanted = all.split_off(all.len().saturating_sub(keep));

    let mut count = 0;
    for name in &wanted {
        if remote.contains(name) {
            continue;
        }
        let path = dir.join(name);
        let sha256 = r2::hash_file(&path).await?;
        r2.put_file(&format!("{BACKUPS}{name}"), &path, &sha256)
            .await?;
        tracing::info!(name = %name, "database snapshot copied to R2");
        count += 1;
    }
    // Only after the uploads worked, so R2 never ends up with fewer copies.
    for name in remote.iter().filter(|n| !wanted.contains(n)) {
        r2.delete(&format!("{BACKUPS}{name}")).await?;
    }
    Ok(count)
}

/// Snapshot names in R2, oldest first.
pub async fn list_backups(r2: &R2) -> Result<Vec<String>> {
    let mut names = r2.list(BACKUPS).await?;
    names.retain(|n| is_snapshot(n));
    names.sort();
    Ok(names)
}

/// Download a snapshot (`latest`, or a name from [`list_backups`]) into the
/// backup dir and return its path.
pub async fn fetch_backup(cfg: &Config, r2: &R2, name: &str) -> Result<PathBuf> {
    let name = if name == "latest" {
        list_backups(r2)
            .await?
            .pop()
            .ok_or_else(|| Error::NotFound("no database snapshots in R2".into()))?
    } else {
        name.to_string()
    };
    if !is_snapshot(&name) {
        return Err(Error::BadRequest(format!(
            "'{name}' is not a snapshot name"
        )));
    }
    let dir = Path::new(&cfg.backup.dir);
    let dest = dir.join(&name);
    if dest.is_file() {
        return Ok(dest);
    }
    let resp = r2
        .get(&format!("{BACKUPS}{name}"))
        .await?
        .ok_or_else(|| Error::NotFound(format!("snapshot {name} is not in R2")))?;
    tokio::fs::create_dir_all(dir).await?;
    r2::save(resp, &dest).await?;
    Ok(dest)
}

async fn pass(state: &AppState, r2: &R2, slow: bool) -> Result<()> {
    let artifacts = upload_artifacts(state, r2).await.map(|_| ());
    if !slow {
        return artifacts;
    }
    let backups = sync_backups(&state.cfg, r2, SNAPSHOT_SETTLE).await;
    let dropped = drop_unused_local(state, r2).await;
    artifacts.and(backups.map(|_| ())).and(dropped.map(|_| ()))
}

/// Run the sync forever. Intended to be spawned on process start.
pub async fn run(state: AppState, r2: Arc<R2>) {
    let mut failures: u32 = 0;
    let mut last_slow: Option<std::time::Instant> = None;
    loop {
        let slow = last_slow.is_none_or(|t| t.elapsed() >= SLOW_INTERVAL);
        match pass(&state, &r2, slow).await {
            Ok(()) => {
                if slow {
                    last_slow = Some(std::time::Instant::now());
                }
                failures = 0;
                alerts::resolve(&state, "r2.sync").await;
            }
            Err(e) => {
                failures = failures.saturating_add(1);
                tracing::warn!(error = %e, failures, "R2 sync failed; will retry");
                if failures >= ALERT_AFTER {
                    alerts::fire(
                        &state,
                        None,
                        "warning",
                        "r2.sync",
                        "r2.sync",
                        "copying builds and backups to R2 is failing",
                        Some(&e.to_string()),
                        None,
                    )
                    .await;
                }
            }
        }
        let wait = SYNC_INTERVAL * 2u32.saturating_pow(failures.min(10));
        tokio::time::sleep(wait.min(MAX_BACKOFF)).await;
    }
}
