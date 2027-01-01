//! Shared application state handed to every request handler.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use sqlx::SqlitePool;

use turaes_core::artifact::ArtifactStore;
use turaes_core::config::Config;
use turaes_core::crypto::{SecretBox, TokenIssuer};

/// Cheap-to-clone state (`Arc` + pooled handles).
#[derive(Clone)]
pub struct AppState {
    /// Resolved configuration.
    pub cfg: Arc<Config>,
    /// SQLite pool.
    pub pool: SqlitePool,
    /// Content-addressed artifact store.
    pub artifacts: ArtifactStore,
    /// Cloudflare R2, when configured.
    pub r2: Option<Arc<crate::r2::R2>>,
    /// Session token issuer.
    pub issuer: TokenIssuer,
    /// Secret sealer for app environment variables.
    pub secrets: SecretBox,
    /// Shared HTTP client (health probes, OAuth calls).
    pub http: reqwest::Client,
    /// Reverse-proxy routing table, when the proxy is enabled.
    pub proxy_router: Option<std::sync::Arc<turaes_proxy::Router>>,
    /// Live logs of apps on other servers.
    pub logs: crate::logs::Hub,
    /// Named mutexes for check-then-act sequences that SQLite cannot constrain
    /// (`deploy:{app}`, `create:{org}`).
    keyed_locks: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// Wakes the reconciler for a deploy queued in this process.
    pub queue_changed: Arc<tokio::sync::Notify>,
    /// Set when the server is asked to shut down.
    pub stopping: Arc<AtomicBool>,
    /// Set when the shutdown cut off a job, which the next start finishes.
    pub cut_off: Arc<AtomicBool>,
    /// Held while a waiting request or command does the reconciler's work.
    pub reconciling: Arc<tokio::sync::Mutex<()>>,
    /// When true (debug builds + `AUTH_DISABLED=1`), requests run as a dev user.
    pub auth_disabled: bool,
}

impl AppState {
    async fn key_lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let slot = {
            let mut locks = self.keyed_locks.lock().await;
            locks.entry(key.to_string()).or_default().clone()
        };
        slot.lock_owned().await
    }

    /// Serialize deploys per application: slot pick → install → cutover must
    /// not interleave, or two concurrent deploys can install the same slot
    /// and the second drain can stop the just-cut-over slot.
    pub async fn deploy_lock(&self, app_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.key_lock(&format!("deploy:{app_id}")).await
    }

    /// The deploy lock if it is free, for background work that should skip an
    /// app being deployed rather than wait for it.
    pub async fn try_deploy_lock(&self, app_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let slot = {
            let mut locks = self.keyed_locks.lock().await;
            locks.entry(format!("deploy:{app_id}")).or_default().clone()
        };
        slot.try_lock_owned().ok()
    }

    /// Serialize app create/update per org so quota check-then-act cannot
    /// over-admit under concurrent requests. (Local CLI one-shots are a
    /// separate process and stay admin-operated.)
    pub async fn org_create_lock(&self, org_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.key_lock(&format!("create:{org_id}")).await
    }

    /// Serialize route refreshes: one that read the apps earlier must not
    /// publish over one that read them later.
    pub async fn routes_lock(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.key_lock("routes").await
    }

    /// Download a missing artifact once, however many requests want it.
    pub async fn artifact_lock(&self, hex: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.key_lock(&format!("artifact:{hex}")).await
    }

    /// Build state from configuration and a database pool.
    pub fn new(cfg: Arc<Config>, pool: SqlitePool) -> Self {
        let auth_disabled = cfg!(debug_assertions)
            && matches!(
                std::env::var("AUTH_DISABLED").as_deref(),
                Ok("1") | Ok("true")
            );
        if auth_disabled {
            tracing::warn!(
                "AUTH_DISABLED=1 — every request runs as the `dev` user (debug builds only)"
            );
        }
        Self {
            artifacts: ArtifactStore::new(&cfg.runtime.artifact_dir),
            r2: crate::r2::R2::from_config(&cfg.r2).map(Arc::new),
            issuer: if cfg.auth.secret_previous.is_empty() {
                TokenIssuer::new(&cfg.auth.jwt_secret, cfg.auth.session_ttl_days)
            } else {
                // Sessions minted before the rotation keep verifying until
                // they expire; new sessions sign with the primary.
                TokenIssuer::new(&cfg.auth.jwt_secret, cfg.auth.session_ttl_days)
                    .with_previous(&cfg.auth.secret_previous)
            },
            secrets: if cfg.auth.secret_previous.is_empty() {
                SecretBox::new(&cfg.auth.jwt_secret)
            } else {
                tracing::warn!(
                    "TURAES_SECRET_PREVIOUS is set: old ciphers still decrypt; \
                     run `turaes secrets reseal`, verify, then unset it"
                );
                SecretBox::with_previous(&cfg.auth.jwt_secret, &cfg.auth.secret_previous)
            },
            http: reqwest::Client::new(),
            proxy_router: None,
            logs: Default::default(),
            keyed_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            queue_changed: Arc::default(),
            stopping: Arc::default(),
            cut_off: Arc::default(),
            reconciling: Arc::default(),
            auth_disabled,
            cfg,
            pool,
        }
    }

    /// Build state with auth forced off (test helper — no env mutation).
    #[cfg(test)]
    pub fn for_test(cfg: Arc<Config>, pool: SqlitePool) -> Self {
        let mut state = Self::new(cfg, pool);
        state.auth_disabled = true;
        state
    }
}
