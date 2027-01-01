//! Layered configuration: `config/default.toml` (embedded) or a file on disk,
//! then `TURAES_*` environment overrides.
//!
//! Precedence, lowest to highest: embedded defaults → file → environment.

use std::path::Path;

use serde::Deserialize;

use crate::error::{Error, Result};

/// Embedded fallback so turaes boots without a config file on disk.
const EMBEDDED_DEFAULT: &str = include_str!("../../../config/default.toml");

/// The shipped placeholder secret. Release builds refuse to boot with it even
/// though it satisfies the length check.
pub const DEFAULT_JWT_PLACEHOLDER: &str = "change-me-change-me-change-me-change-me";

/// Refuse the shipped placeholder secret (release gate).
fn reject_default_secret(secret: &str) -> Result<()> {
    if secret == DEFAULT_JWT_PLACEHOLDER {
        return Err(Error::Config(
            "refusing the default jwt_secret placeholder; set TURAES_JWT_SECRET".into(),
        ));
    }
    Ok(())
}

/// Refuse an empty sign-in allowlist unless explicitly opened (release gate).
fn reject_open_signin(allowed: &[i64], allow_open: bool) -> Result<()> {
    if allowed.is_empty() && !allow_open {
        return Err(Error::Config(
            "allowed_github_ids is empty: sign-in would be open to every GitHub user; \
             add ids or set TURAES_ALLOW_OPEN_SIGNIN=true explicitly"
                .into(),
        ));
    }
    Ok(())
}

/// Root configuration object.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// HTTP server settings.
    pub server: ServerConfig,
    /// Storage settings.
    pub database: DatabaseConfig,
    /// Authentication settings.
    pub auth: AuthConfig,
    /// Reverse-proxy settings.
    pub proxy: ProxyConfig,
    /// Monitoring settings.
    pub monitor: MonitorConfig,
    /// Process runtime settings.
    pub runtime: RuntimeConfig,
    /// Alerting and notification settings.
    #[serde(default)]
    pub alerts: AlertsConfig,
    /// SQLite backup settings.
    #[serde(default)]
    pub backup: BackupConfig,
    /// Cloudflare R2 copy of artifacts and backups.
    #[serde(default)]
    pub r2: R2Config,
    /// gRPC control-plane (agent/edge channel) settings.
    #[serde(default)]
    pub grpc: GrpcConfig,
    /// Agent join settings.
    #[serde(default)]
    pub agent: AgentConfig,
}

/// gRPC listener for agents and the edge.
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
pub struct GrpcConfig {
    /// Whether the gRPC server starts with turaes.
    #[serde(default)]
    pub enabled: bool,
    /// Bind host.
    #[serde(default = "default_grpc_host")]
    pub host: String,
    /// Bind port.
    #[serde(default = "default_grpc_port")]
    pub port: u16,
    /// PEM certificate chain for serving gRPC over TLS. Set together with
    /// `tls_key`; both empty means plaintext.
    #[serde(default)]
    pub tls_cert: String,
    /// PEM private key matching `tls_cert`.
    #[serde(default)]
    pub tls_key: String,
}

impl GrpcConfig {
    /// Whether the gRPC listener serves TLS.
    pub fn tls_enabled(&self) -> bool {
        !self.tls_cert.is_empty() && !self.tls_key.is_empty()
    }

    /// Whether the bind host only accepts local connections.
    pub fn is_loopback(&self) -> bool {
        let host = self.host.trim_start_matches('[').trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }

    /// Warning text when join tokens, decrypted app env and TLS private keys
    /// would cross the network in plaintext; `None` when the listener is off,
    /// TLS-protected, or loopback-only.
    pub fn plaintext_exposure(&self) -> Option<String> {
        if !self.enabled || self.tls_enabled() || self.is_loopback() {
            return None;
        }
        Some(format!(
            "gRPC control channel on {}:{} is plaintext: join/edge tokens, app secrets and TLS \
             private keys cross the network unencrypted. Set TURAES_GRPC_TLS_CERT and \
             TURAES_GRPC_TLS_KEY, or bind TURAES_GRPC_HOST to a private interface only",
            self.host, self.port
        ))
    }
}

fn default_grpc_host() -> String {
    "0.0.0.0".to_string()
}
fn default_grpc_port() -> u16 {
    9443
}

/// Agent registration settings.
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
pub struct AgentConfig {
    /// Shared secret an agent presents to `Register`.
    #[serde(default)]
    pub join_token: String,
    /// Secret an edge presents to `EdgeRoutes`/`EdgeCerts`. Separate from the
    /// join token because edges receive every TLS private key; a worker node
    /// must not be able to fetch them. Empty disables the edge RPCs.
    #[serde(default)]
    pub edge_token: String,
}

/// HTTP listener for the dashboard and API.
#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    /// Bind address.
    pub host: String,
    /// Bind port.
    pub port: u16,
    /// Base domain used to derive app subdomains.
    pub base_domain: String,
    /// Public dashboard URL (used in redirects and OAuth).
    pub public_url: String,
}

/// SQLite connection settings.
#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    /// SQLx SQLite URL, e.g. `sqlite://turaes.db?mode=rwc`.
    pub url: String,
}

/// GitHub OAuth allowlist + session settings.
#[derive(Debug, Clone, Deserialize)]
pub struct AuthConfig {
    /// JWT signing secret (>= 32 chars in production).
    pub jwt_secret: String,
    /// Previous signing/sealing secret, kept only while rotating: its ciphers
    /// decrypt (never encrypt) until `turaes secrets reseal` migrates every
    /// stored value, then unset it.
    #[serde(default)]
    pub secret_previous: String,
    /// GitHub OAuth app client id.
    pub github_client_id: String,
    /// GitHub OAuth app client secret.
    pub github_client_secret: String,
    /// Numeric GitHub user ids allowed to sign in.
    pub allowed_github_ids: Vec<i64>,
    /// Explicitly allow every GitHub user to sign in (empty allowlist).
    /// Default false; release builds refuse an empty allowlist without it.
    #[serde(default)]
    pub allow_open_signin: bool,
    /// Canonical dashboard origin, e.g. `https://turaes.example.com`.
    pub app_origin: String,
    /// Sliding session lifetime in days.
    pub session_ttl_days: i64,
    /// Force `Secure` cookies even on non-https origins.
    pub allow_insecure_cookies: bool,
}

/// Pingora reverse-proxy settings.
#[derive(Debug, Clone, Deserialize)]
pub struct ProxyConfig {
    /// Whether the in-process proxy starts with the server.
    pub enabled: bool,
    /// Plain HTTP listen port.
    pub http_port: u16,
    /// HTTPS listen port.
    pub https_port: u16,
    /// Directory holding certbot per-domain certificate folders.
    pub cert_dir: String,
    /// Hostname routed to the turaes dashboard itself. Defaults to the host of
    /// `server.public_url` when unset.
    #[serde(default)]
    pub dashboard_host: Option<String>,
    /// Address the edge role should use to reach the control plane (for the
    /// dashboard route). Empty = omit the dashboard route.
    #[serde(default)]
    pub control_address: String,
    /// Directory served at `/.well-known/acme-challenge/` for certbot webroot
    /// renewals (so turaes need not be stopped to free port 80).
    #[serde(default = "default_acme_webroot")]
    pub acme_webroot: String,
    /// Enable `SO_REUSEPORT` so two edge instances can bind :80/:443 during a
    /// zero-downtime rolling replace.
    #[serde(default)]
    pub reuse_port: bool,
}

fn default_acme_webroot() -> String {
    "/var/lib/turaes/acme".to_string()
}

/// Health and metrics collection settings.
#[derive(Debug, Clone, Deserialize)]
pub struct MonitorConfig {
    /// Seconds between health checks and metric scrapes.
    pub interval_secs: u64,
    /// Days of samples to retain.
    pub retention_days: i64,
    /// Paths excluded from visitor counting.
    pub visitor_skip_paths: Vec<String>,
}

/// Native process runtime settings.
#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeConfig {
    /// `systemd` (default) or `proc` (embedded supervisor).
    pub driver: String,
    /// systemd unit directory.
    pub unit_dir: String,
    /// Directory where app binaries are installed.
    pub bin_dir: String,
    /// Root for per-app state (`{state_dir}/{app}`).
    pub state_dir: String,
    /// Directory for per-app environment files (`{env_dir}/{app}.env`).
    pub env_dir: String,
    /// Content-addressed artifact store root (`{artifact_dir}/sha256/{hex}`).
    #[serde(default = "default_artifact_dir")]
    pub artifact_dir: String,
    /// Blue/green: slot B port = slot A port + this offset.
    #[serde(default = "default_slot_offset")]
    pub slot_offset: u16,
    /// Seconds to keep the previous slot running after a successful cutover.
    #[serde(default = "default_drain_secs")]
    pub drain_secs: u64,
}

fn default_artifact_dir() -> String {
    "/var/lib/turaes/artifacts".to_string()
}

fn default_slot_offset() -> u16 {
    10000
}

fn default_drain_secs() -> u64 {
    10
}

/// Alerting and notification settings.
#[derive(Debug, Clone, Deserialize)]
pub struct AlertsConfig {
    /// Webhook URL for firing/resolving alerts (generic JSON; Discord/Slack
    /// compatible via `text`/`content`). Empty = record only, never dispatch.
    #[serde(default)]
    pub webhook_url: String,
    /// Fire `backup.stale` when no snapshot is newer than this many hours.
    #[serde(default = "default_backup_stale_hours")]
    pub backup_stale_hours: u64,
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            webhook_url: String::new(),
            backup_stale_hours: default_backup_stale_hours(),
        }
    }
}

fn default_backup_stale_hours() -> u64 {
    48
}

/// SQLite backup settings.
#[derive(Debug, Clone, Deserialize)]
pub struct BackupConfig {
    /// Directory for `turaes-*.db` snapshots (created on demand).
    #[serde(default = "default_backup_dir")]
    pub dir: String,
    /// How many recent snapshots to keep (older ones are pruned).
    #[serde(default = "default_backup_retain")]
    pub retain: usize,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            dir: default_backup_dir(),
            retain: default_backup_retain(),
        }
    }
}

/// Cloudflare R2 storage for artifacts and backups. Off until `endpoint`,
/// `bucket` and both keys are set.
#[derive(Clone, Deserialize)]
pub struct R2Config {
    /// S3 API endpoint, `https://<account id>.r2.cloudflarestorage.com`.
    #[serde(default)]
    pub endpoint: String,
    /// Bucket name.
    #[serde(default)]
    pub bucket: String,
    /// Key prefix. Each turaes install needs its own.
    #[serde(default = "default_r2_prefix")]
    pub prefix: String,
    /// R2 API token access key id.
    #[serde(default)]
    pub access_key_id: String,
    /// R2 API token secret.
    #[serde(default)]
    pub secret_access_key: String,
    /// Drop local artifact copies unused for this many days once R2 has them.
    /// `0` keeps every local copy.
    #[serde(default = "default_r2_cache_days")]
    pub cache_days: u64,
    /// How many database snapshots to keep in R2.
    #[serde(default = "default_backup_retain")]
    pub backup_retain: usize,
}

impl Default for R2Config {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            bucket: String::new(),
            prefix: default_r2_prefix(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            cache_days: default_r2_cache_days(),
            backup_retain: default_backup_retain(),
        }
    }
}

// Written by hand so a debug print of the config can never show the secret.
impl std::fmt::Debug for R2Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("R2Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("cache_days", &self.cache_days)
            .field("backup_retain", &self.backup_retain)
            .finish_non_exhaustive()
    }
}

impl R2Config {
    /// Whether R2 is configured.
    pub fn enabled(&self) -> bool {
        !self.endpoint.is_empty()
    }

    fn validate(&self) -> Result<()> {
        let required = [
            ("TURAES_R2_ENDPOINT", &self.endpoint),
            ("TURAES_R2_BUCKET", &self.bucket),
            ("TURAES_R2_ACCESS_KEY_ID", &self.access_key_id),
            ("TURAES_R2_SECRET_ACCESS_KEY", &self.secret_access_key),
        ];
        let missing: Vec<&str> = required
            .iter()
            .filter(|(_, v)| v.is_empty())
            .map(|(k, _)| *k)
            .collect();
        if missing.len() == required.len() {
            return Ok(());
        }
        if !missing.is_empty() {
            return Err(Error::Config(format!(
                "R2 is partly configured; also set {}",
                missing.join(", ")
            )));
        }
        let host = self
            .endpoint
            .strip_prefix("https://")
            .or_else(|| {
                // Plain http only for a local S3 server used in testing.
                self.endpoint
                    .strip_prefix("http://")
                    .filter(|h| h.starts_with("127.0.0.1") || h.starts_with("localhost"))
            })
            .unwrap_or("")
            .trim_end_matches('/');
        if host.is_empty() || host.contains(['/', '?', '#', '@']) {
            return Err(Error::Config(
                "TURAES_R2_ENDPOINT must look like https://<account id>.r2.cloudflarestorage.com \
                 (without the bucket name)"
                    .into(),
            ));
        }
        // These become part of a signed URL path, so nothing that needs escaping.
        let plain = |s: &str, extra: &str| {
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
        };
        if !plain(&self.bucket, "-.") {
            return Err(Error::Config(
                "TURAES_R2_BUCKET is not a bucket name".into(),
            ));
        }
        if !plain(&self.prefix, "-_/") || self.prefix.contains("//") {
            return Err(Error::Config(
                "TURAES_R2_PREFIX may only use letters, digits, '-', '_' and '/'".into(),
            ));
        }
        Ok(())
    }
}

fn default_r2_prefix() -> String {
    "turaes".to_string()
}

fn default_r2_cache_days() -> u64 {
    30
}

fn default_backup_dir() -> String {
    "/var/lib/turaes/backups".to_string()
}

fn default_backup_retain() -> usize {
    14
}

impl Config {
    /// Load configuration: optional file, then environment overrides, then validate.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let cfg = Self::read(path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Load configuration for an agent or edge. They serve no dashboard and
    /// seal nothing, so they start without a JWT secret or sign-in allowlist.
    pub fn load_node(path: Option<&Path>) -> Result<Self> {
        let cfg = Self::read(path)?;
        cfg.validate_common()?;
        Ok(cfg)
    }

    fn read(path: Option<&Path>) -> Result<Self> {
        let mut cfg: Config = match path {
            Some(p) if p.exists() => {
                let raw = std::fs::read_to_string(p)
                    .map_err(|e| Error::Config(format!("failed to read {}: {e}", p.display())))?;
                toml::from_str(&raw)
                    .map_err(|e| Error::Config(format!("invalid TOML in {}: {e}", p.display())))?
            }
            _ => toml::from_str(EMBEDDED_DEFAULT)
                .map_err(|e| Error::Config(format!("embedded config invalid: {e}")))?,
        };
        apply_env(&mut cfg)?;
        Ok(cfg)
    }

    /// Parse configuration from a TOML string (no environment overrides).
    ///
    /// Useful for tests and for embedding a config blob. Still validated.
    pub fn from_toml(raw: &str) -> Result<Self> {
        let cfg: Config =
            toml::from_str(raw).map_err(|e| Error::Config(format!("invalid TOML: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Boot-time validation. Release builds refuse the placeholder secret, an
    /// empty sign-in allowlist (unless explicitly opened), and insecure
    /// non-localhost cookies.
    pub fn validate(&self) -> Result<()> {
        if !cfg!(debug_assertions) {
            reject_default_secret(&self.auth.jwt_secret)?;
            reject_open_signin(&self.auth.allowed_github_ids, self.auth.allow_open_signin)?;
        }
        if self.auth.jwt_secret.len() < 32 {
            // Debug builds may run with the placeholder for convenience.
            if !cfg!(debug_assertions) {
                return Err(Error::Config(
                    "TURAES_JWT_SECRET must be at least 32 characters".into(),
                ));
            }
            tracing::warn!("jwt_secret is shorter than 32 characters; fine for dev only");
        }
        self.validate_common()
    }

    /// The checks every role needs, without the dashboard's sign-in gates.
    fn validate_common(&self) -> Result<()> {
        if !self.auth.allow_insecure_cookies && !self.is_secure_origin() {
            return Err(Error::Config(format!(
                "APP_ORIGIN '{}' is not https; set allow_insecure_cookies = true to override",
                self.auth.app_origin
            )));
        }
        if self.grpc.tls_cert.is_empty() != self.grpc.tls_key.is_empty() {
            return Err(Error::Config(
                "grpc.tls_cert and grpc.tls_key must be set together \
                 (TURAES_GRPC_TLS_CERT / TURAES_GRPC_TLS_KEY)"
                    .into(),
            ));
        }
        self.r2.validate()?;
        if !matches!(self.runtime.driver.as_str(), "systemd" | "proc") {
            return Err(Error::Config(format!(
                "runtime.driver must be 'systemd' or 'proc', got '{}'",
                self.runtime.driver
            )));
        }
        Ok(())
    }

    /// True when the configured origin is https or a localhost origin.
    pub fn is_secure_origin(&self) -> bool {
        let origin = &self.auth.app_origin;
        origin.starts_with("https://")
            || origin.starts_with("http://localhost")
            || origin.starts_with("http://127.0.0.1")
            || origin.starts_with("http://[::1]")
    }

    /// Hostname the proxy routes to the turaes dashboard itself.
    ///
    /// Uses `proxy.dashboard_host` when set; otherwise derives the host from
    /// `server.public_url` (scheme and port stripped).
    pub fn dashboard_host(&self) -> Option<String> {
        if let Some(host) = self.proxy.dashboard_host.as_deref() {
            if !host.is_empty() {
                return Some(host.to_string());
            }
        }
        let after_scheme = self
            .server
            .public_url
            .split("://")
            .nth(1)
            .unwrap_or(&self.server.public_url);
        let host = after_scheme
            .split('/')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("");
        if host.is_empty() {
            None
        } else {
            Some(host.to_string())
        }
    }

    /// The OAuth callback URL registered with GitHub.
    pub fn callback_url(&self) -> String {
        format!(
            "{}/auth/callback",
            self.auth.app_origin.trim_end_matches('/')
        )
    }

    /// Whether the server should set `Secure` on session cookies.
    pub fn secure_cookies(&self) -> bool {
        self.is_secure_origin()
    }
}

fn env_str(key: &str, target: &mut String) {
    if let Ok(v) = std::env::var(key) {
        if !v.is_empty() {
            *target = v;
        }
    }
}

fn env_parse<T: std::str::FromStr>(key: &str, target: &mut T) {
    if let Ok(v) = std::env::var(key) {
        if let Ok(parsed) = v.parse::<T>() {
            *target = parsed;
        } else {
            tracing::warn!(key, value = %v, "ignoring unparseable env override");
        }
    }
}

fn env_bool(key: &str, target: &mut bool) {
    if let Ok(v) = std::env::var(key) {
        match v.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => *target = true,
            "0" | "false" | "no" | "off" => *target = false,
            _ => tracing::warn!(key, value = %v, "ignoring unparseable bool override"),
        }
    }
}

fn apply_env(cfg: &mut Config) -> Result<()> {
    env_str("TURAES_HOST", &mut cfg.server.host);
    env_parse("TURAES_PORT", &mut cfg.server.port);
    env_str("TURAES_BASE_DOMAIN", &mut cfg.server.base_domain);
    env_str("TURAES_PUBLIC_URL", &mut cfg.server.public_url);

    env_str("TURAES_DATABASE_URL", &mut cfg.database.url);

    env_str("TURAES_JWT_SECRET", &mut cfg.auth.jwt_secret);
    env_str("TURAES_SECRET_PREVIOUS", &mut cfg.auth.secret_previous);
    env_bool("TURAES_ALLOW_OPEN_SIGNIN", &mut cfg.auth.allow_open_signin);
    env_str("TURAES_GITHUB_CLIENT_ID", &mut cfg.auth.github_client_id);
    env_str(
        "TURAES_GITHUB_CLIENT_SECRET",
        &mut cfg.auth.github_client_secret,
    );
    env_str("TURAES_APP_ORIGIN", &mut cfg.auth.app_origin);
    env_parse("TURAES_SESSION_TTL_DAYS", &mut cfg.auth.session_ttl_days);
    env_bool(
        "TURAES_ALLOW_INSECURE_COOKIES",
        &mut cfg.auth.allow_insecure_cookies,
    );
    if let Ok(raw) = std::env::var("TURAES_ALLOWED_GITHUB_IDS") {
        let ids: Vec<i64> = raw
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .filter_map(|s| match s.parse::<i64>() {
                Ok(id) => Some(id),
                Err(_) => {
                    tracing::warn!(value = %s, "ignoring non-numeric allowed github id");
                    None
                }
            })
            .collect();
        cfg.auth.allowed_github_ids = ids;
    }

    env_bool("TURAES_PROXY_ENABLED", &mut cfg.proxy.enabled);
    env_parse("TURAES_PROXY_HTTP_PORT", &mut cfg.proxy.http_port);
    env_parse("TURAES_PROXY_HTTPS_PORT", &mut cfg.proxy.https_port);
    env_str("TURAES_CERT_DIR", &mut cfg.proxy.cert_dir);
    if let Ok(host) = std::env::var("TURAES_PROXY_DASHBOARD_HOST") {
        cfg.proxy.dashboard_host = Some(host);
    }
    env_str(
        "TURAES_PROXY_CONTROL_ADDRESS",
        &mut cfg.proxy.control_address,
    );
    env_str("TURAES_ACME_WEBROOT", &mut cfg.proxy.acme_webroot);
    env_bool("TURAES_PROXY_REUSE_PORT", &mut cfg.proxy.reuse_port);

    env_parse(
        "TURAES_MONITOR_INTERVAL_SECS",
        &mut cfg.monitor.interval_secs,
    );
    env_parse(
        "TURAES_MONITOR_RETENTION_DAYS",
        &mut cfg.monitor.retention_days,
    );

    env_str("TURAES_RUNTIME_DRIVER", &mut cfg.runtime.driver);
    env_str("TURAES_UNIT_DIR", &mut cfg.runtime.unit_dir);
    env_str("TURAES_BIN_DIR", &mut cfg.runtime.bin_dir);
    env_str("TURAES_STATE_DIR", &mut cfg.runtime.state_dir);
    env_str("TURAES_ENV_DIR", &mut cfg.runtime.env_dir);
    env_str("TURAES_ARTIFACT_DIR", &mut cfg.runtime.artifact_dir);
    env_parse("TURAES_SLOT_OFFSET", &mut cfg.runtime.slot_offset);
    env_parse("TURAES_DRAIN_SECS", &mut cfg.runtime.drain_secs);

    env_str("TURAES_BACKUP_DIR", &mut cfg.backup.dir);
    env_parse("TURAES_BACKUP_RETAIN", &mut cfg.backup.retain);

    env_str("TURAES_R2_ENDPOINT", &mut cfg.r2.endpoint);
    env_str("TURAES_R2_BUCKET", &mut cfg.r2.bucket);
    env_str("TURAES_R2_PREFIX", &mut cfg.r2.prefix);
    env_str("TURAES_R2_ACCESS_KEY_ID", &mut cfg.r2.access_key_id);
    env_str("TURAES_R2_SECRET_ACCESS_KEY", &mut cfg.r2.secret_access_key);
    env_parse("TURAES_R2_CACHE_DAYS", &mut cfg.r2.cache_days);
    env_parse("TURAES_R2_BACKUP_RETAIN", &mut cfg.r2.backup_retain);

    env_str("TURAES_ALERT_WEBHOOK_URL", &mut cfg.alerts.webhook_url);
    env_parse(
        "TURAES_ALERT_BACKUP_STALE_HOURS",
        &mut cfg.alerts.backup_stale_hours,
    );

    env_bool("TURAES_GRPC_ENABLED", &mut cfg.grpc.enabled);
    env_str("TURAES_GRPC_HOST", &mut cfg.grpc.host);
    env_parse("TURAES_GRPC_PORT", &mut cfg.grpc.port);
    env_str("TURAES_GRPC_TLS_CERT", &mut cfg.grpc.tls_cert);
    env_str("TURAES_GRPC_TLS_KEY", &mut cfg.grpc.tls_key);
    env_str("TURAES_AGENT_JOIN_TOKEN", &mut cfg.agent.join_token);
    env_str("TURAES_EDGE_TOKEN", &mut cfg.agent.edge_token);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_default_parses() {
        let cfg: Config = toml::from_str(EMBEDDED_DEFAULT).expect("embedded default must parse");
        assert_eq!(cfg.server.port, 8787);
        assert_eq!(cfg.runtime.driver, "systemd");
        assert_eq!(cfg.monitor.interval_secs, 15);
    }

    #[test]
    fn localhost_origin_is_secure_enough() {
        let cfg: Config = toml::from_str(EMBEDDED_DEFAULT).unwrap();
        assert!(cfg.is_secure_origin());
        assert!(cfg.secure_cookies());
    }

    #[test]
    fn callback_url_trims_slash() {
        let mut cfg: Config = toml::from_str(EMBEDDED_DEFAULT).unwrap();
        cfg.auth.app_origin = "https://turaes.example.com/".into();
        assert_eq!(
            cfg.callback_url(),
            "https://turaes.example.com/auth/callback"
        );
    }

    #[test]
    fn grpc_plaintext_exposure() {
        let mut g = GrpcConfig {
            enabled: true,
            host: "0.0.0.0".into(),
            port: 9443,
            ..Default::default()
        };
        assert!(g.plaintext_exposure().is_some());
        for host in ["127.0.0.1", "::1", "[::1]", "localhost"] {
            g.host = host.into();
            assert!(g.plaintext_exposure().is_none(), "{host}");
        }
        g.host = "10.0.0.2".into();
        assert!(g.plaintext_exposure().is_some());
        g.tls_cert = "/c.pem".into();
        g.tls_key = "/k.pem".into();
        assert!(g.plaintext_exposure().is_none());
        g.enabled = false;
        g.tls_cert.clear();
        assert!(g.plaintext_exposure().is_none());
    }

    #[test]
    fn r2_is_all_or_nothing_and_hides_its_secret() {
        let mut cfg: Config = toml::from_str(EMBEDDED_DEFAULT).unwrap();
        assert!(!cfg.r2.enabled());
        assert!(cfg.validate().is_ok());
        cfg.r2.endpoint = "https://abc.r2.cloudflarestorage.com".into();
        cfg.r2.bucket = "builds".into();
        cfg.r2.access_key_id = "id".into();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("TURAES_R2_SECRET_ACCESS_KEY"), "{err}");
        cfg.r2.secret_access_key = "hunter2".into();
        assert!(cfg.validate().is_ok());
        assert!(!format!("{cfg:?}").contains("hunter2"));
        for bad in [
            "http://abc.example.com",
            "abc.r2.cloudflarestorage.com",
            "https://abc.r2.cloudflarestorage.com/builds",
        ] {
            cfg.r2.endpoint = bad.into();
            assert!(cfg.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn grpc_tls_requires_cert_and_key() {
        let mut cfg: Config = toml::from_str(EMBEDDED_DEFAULT).unwrap();
        cfg.grpc.tls_cert = "/c.pem".into();
        assert!(cfg.validate().is_err());
        cfg.grpc.tls_key = "/k.pem".into();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn release_gates_reject_unsafe_defaults() {
        assert!(reject_default_secret(DEFAULT_JWT_PLACEHOLDER).is_err());
        assert!(reject_default_secret("a-real-secret-that-is-long-enough-123").is_ok());
        assert!(reject_open_signin(&[], false).is_err());
        assert!(reject_open_signin(&[], true).is_ok());
        assert!(reject_open_signin(&[5284227], false).is_ok());
    }
}
