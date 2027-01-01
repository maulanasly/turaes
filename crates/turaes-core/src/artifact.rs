//! Content-addressed artifact store.
//!
//! Deploys record an artifact hash and the bytes live under
//! `{root}/sha256/{hex}`. This decouples "where the binary came from" from
//! "which node runs it": rollback reuses a previous hash, and (N1) remote
//! agents fetch artifacts by hash over the control-plane channel.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{Error, Result};

/// A filesystem-backed, content-addressed artifact store.
#[derive(Debug, Clone)]
pub struct ArtifactStore {
    root: PathBuf,
}

impl ArtifactStore {
    /// Create a store rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Root directory of the store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Create the directory of the blobs, or close an existing one to other
    /// users: apps must not read each other's builds.
    pub async fn private_dir(&self) -> Result<PathBuf> {
        let dir = self.root.join("sha256");
        tokio::fs::create_dir_all(&dir).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).await?;
        }
        Ok(dir)
    }

    /// Validate/normalise a hash, returning the bare hex (no `sha256:` prefix).
    fn hex(hash: &str) -> Result<&str> {
        let hex = hash.strip_prefix("sha256:").unwrap_or(hash);
        let ok = hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit());
        if ok {
            Ok(hex)
        } else {
            Err(Error::BadRequest(format!("invalid artifact hash '{hash}'")))
        }
    }

    /// Absolute path for a stored artifact.
    pub fn path_for(&self, hash: &str) -> Result<PathBuf> {
        Ok(self.root.join("sha256").join(Self::hex(hash)?))
    }

    /// Whether the artifact for `hash` is present.
    pub fn has(&self, hash: &str) -> bool {
        Self::hex(hash)
            .ok()
            .map(|hex| self.root.join("sha256").join(hex).is_file())
            .unwrap_or(false)
    }

    /// Store in-memory bytes under `hash`, refusing them unless they hash to it.
    pub async fn store_bytes(&self, hash: &str, bytes: &[u8]) -> Result<PathBuf> {
        let mut pending = self.begin_verified(hash).await?;
        pending.write(bytes).await?;
        pending.commit().await
    }

    /// Start writing an artifact whose content must hash to `expected`.
    ///
    /// Bytes go to a temp file in the store and are hashed as they arrive, so
    /// large downloads never sit in memory. Nothing becomes visible under
    /// `expected` until [`PendingArtifact::commit`] confirms the digest; a
    /// mismatch or an abandoned write deletes the temp file.
    pub async fn begin_verified(&self, expected: &str) -> Result<PendingArtifact> {
        let hex = Self::hex(expected)?.to_ascii_lowercase();
        let dest = self.root.join("sha256").join(&hex);
        let dir = self.private_dir().await?;
        let tmp = dir.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        // Artifacts are executables; set the mode at creation so there is no
        // window where the file exists with a different one.
        #[cfg(unix)]
        opts.mode(0o755);
        let file = opts.open(&tmp).await?;
        Ok(PendingArtifact {
            file: Some(file),
            tmp,
            dest,
            expected_hex: hex,
            hasher: Sha256::new(),
            done: false,
        })
    }

    /// Store the file at `src`, returning its `sha256:<hex>` hash.
    ///
    /// Streams the file (hash + temp copy), then atomically renames it into
    /// place. Idempotent: an existing artifact is reused.
    pub async fn put_file(&self, src: &Path) -> Result<String> {
        let dir = self.private_dir().await?;

        let mut input = tokio::fs::File::open(src).await.map_err(|e| {
            Error::BadRequest(format!("cannot read artifact '{}': {e}", src.display()))
        })?;
        let tmp = dir.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
        let mut output = tokio::fs::File::create(&tmp).await?;

        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = input.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            output.write_all(&buf[..n]).await?;
        }
        output.flush().await?;
        drop(output);

        // Preserve the source's permission bits (executable binaries must stay
        // executable). `File::create` would otherwise drop them.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = tokio::fs::metadata(src).await {
                let mode = meta.permissions().mode() & 0o7777;
                if let Ok(mut perms) = tokio::fs::metadata(&tmp).await.map(|m| m.permissions()) {
                    perms.set_mode(mode);
                    let _ = tokio::fs::set_permissions(&tmp, perms).await;
                }
            }
        }

        let hash = format!("sha256:{}", to_hex(&hasher.finalize()));
        let dest = self.path_for(&hash)?;
        if dest.exists() {
            let _ = tokio::fs::remove_file(&tmp).await;
        } else {
            tokio::fs::rename(&tmp, &dest).await?;
        }
        Ok(hash)
    }
}

/// An in-progress, hash-verified write into an [`ArtifactStore`].
#[derive(Debug)]
pub struct PendingArtifact {
    file: Option<tokio::fs::File>,
    tmp: PathBuf,
    dest: PathBuf,
    expected_hex: String,
    hasher: Sha256,
    done: bool,
}

impl PendingArtifact {
    /// Append a chunk.
    pub async fn write(&mut self, chunk: &[u8]) -> Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| Error::Internal("artifact write after commit".into()))?;
        self.hasher.update(chunk);
        file.write_all(chunk).await?;
        Ok(())
    }

    /// Verify the digest and move the artifact into place.
    ///
    /// On mismatch the temp file is removed and the store is left untouched.
    pub async fn commit(mut self) -> Result<PathBuf> {
        let mut file = self
            .file
            .take()
            .ok_or_else(|| Error::Internal("artifact already committed".into()))?;
        file.flush().await?;
        file.sync_all().await?;
        drop(file);

        let actual = to_hex(&std::mem::take(&mut self.hasher).finalize());
        if actual != self.expected_hex {
            let _ = tokio::fs::remove_file(&self.tmp).await;
            self.done = true;
            return Err(Error::BadRequest(format!(
                "artifact hash mismatch: expected sha256:{}, got sha256:{actual}",
                self.expected_hex
            )));
        }
        if self.dest.exists() {
            let _ = tokio::fs::remove_file(&self.tmp).await;
        } else {
            tokio::fs::rename(&self.tmp, &self.dest).await?;
        }
        self.done = true;
        Ok(self.dest.clone())
    }
}

impl Drop for PendingArtifact {
    fn drop(&mut self) {
        // A dropped write (network error, mismatch path already handled) must
        // not leave a partial blob behind for GC to find later.
        if !self.done {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn put_and_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(dir.path());
        let src = dir.path().join("bin");
        tokio::fs::write(&src, b"hello world").await.unwrap();

        let hash = store.put_file(&src).await.unwrap();
        assert!(hash.starts_with("sha256:"));
        assert_eq!(hash.len(), "sha256:".len() + 64);
        assert!(store.has(&hash));
        assert!(store.has(&hash["sha256:".len()..]));
        let path = store.path_for(&hash).unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"hello world");

        // Idempotent: storing the same bytes yields the same hash.
        let again = store.put_file(&src).await.unwrap();
        assert_eq!(hash, again);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(path.parent().unwrap()).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        }
    }

    fn sha(bytes: &[u8]) -> String {
        format!("sha256:{}", to_hex(&Sha256::digest(bytes)))
    }

    fn sha_dir_entries(store: &ArtifactStore) -> Vec<String> {
        std::fs::read_dir(store.root().join("sha256"))
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn verified_write_accepts_matching_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(dir.path());
        let hash = sha(b"hello world");
        let mut pending = store.begin_verified(&hash).await.unwrap();
        pending.write(b"hello ").await.unwrap();
        pending.write(b"world").await.unwrap();
        let path = pending.commit().await.unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"hello world");
        assert!(store.has(&hash));
        assert_eq!(sha_dir_entries(&store).len(), 1);
    }

    #[tokio::test]
    async fn verified_write_rejects_mismatch_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(dir.path());
        let claimed = sha(b"the real binary");
        let err = store.store_bytes(&claimed, b"evil").await.unwrap_err();
        assert!(matches!(err, Error::BadRequest(ref m) if m.contains("mismatch")));
        assert!(!store.has(&claimed));
        assert!(sha_dir_entries(&store).is_empty());
    }

    #[tokio::test]
    async fn abandoned_write_is_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(dir.path());
        let mut pending = store.begin_verified(&sha(b"x")).await.unwrap();
        pending.write(b"partial").await.unwrap();
        drop(pending);
        assert!(sha_dir_entries(&store).is_empty());
    }

    #[tokio::test]
    async fn rejects_bad_hash() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(dir.path());
        assert!(store.path_for("sha256:nothex").is_err());
        assert!(store.path_for("../../etc/passwd").is_err());
    }

    #[tokio::test]
    async fn missing_source_is_bad_request() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(dir.path());
        let err = store
            .put_file(Path::new("/no/such/file"))
            .await
            .unwrap_err();
        matches!(err, Error::BadRequest(_));
    }
}
