//! `turaes builds`: a small public store between CI and the control plane.
//!
//! GitHub Actions uploads a build, proving which repository, branch and
//! workflow it comes from with its short-lived OIDC token, so CI holds no
//! secret. The control plane reads with a token of its own and never has to be
//! reachable. Nothing here can deploy: a build only takes effect when the
//! control plane picks it up.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures::StreamExt;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use turaes_core::crypto::{secrets_equal, token_hash};
use turaes_core::{Error, Result};

/// Largest accepted build.
const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Builds kept per app.
const KEEP: usize = 20;
/// Unknown key ids refetch the key set at most this often.
const KEYS_MIN_AGE: Duration = Duration::from_secs(60);
const INDEX: &str = "index.json";

/// The only workflow allowed to upload an app.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub repo: String,
    pub branch: String,
    pub workflow: String,
}

/// Parse `app=owner/repo@branch:workflow.yml`, comma separated.
pub fn parse_sources(text: &str) -> Result<HashMap<String, Source>> {
    let mut out = HashMap::new();
    for item in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let parsed = (|| {
            let (app, rest) = item.split_once('=')?;
            let (repo, rest) = rest.split_once('@')?;
            let (branch, workflow) = rest.split_once(':')?;
            let filled = ![app, repo, branch, workflow].iter().any(|s| s.is_empty());
            (filled && valid_app(app) && repo.split('/').count() == 2).then(|| {
                let source = Source {
                    repo: repo.into(),
                    branch: branch.into(),
                    workflow: workflow.into(),
                };
                (app.to_string(), source)
            })
        })();
        let (app, source) = parsed.ok_or_else(|| {
            Error::Config(format!(
                "build source '{item}' must look like app=owner/repo@branch:workflow.yml"
            ))
        })?;
        out.insert(app, source);
    }
    if out.is_empty() {
        return Err(Error::Config("no build sources configured".into()));
    }
    Ok(out)
}

/// The app name becomes a directory.
fn valid_app(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// One stored build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    /// CI run number; the highest is the newest, whatever order they arrive in.
    pub number: i64,
    pub commit: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub created_at: String,
}

/// Settings of the store.
#[derive(Debug, Clone)]
pub struct BuildsConfig {
    pub dir: PathBuf,
    /// Public URL, which uploads must name as their token's audience.
    pub url: String,
    /// SHA-256 of the token readers present.
    pub read_token_sha256: String,
    pub sources: HashMap<String, Source>,
    /// OIDC issuer: GitHub, except in tests.
    pub issuer: String,
}

struct Store {
    cfg: BuildsConfig,
    http: reqwest::Client,
    keys: Mutex<Option<(Instant, JwkSet)>>,
    /// Held while an index changes.
    index: Mutex<()>,
}

#[derive(Debug, Deserialize)]
struct Claims {
    repository: String,
    #[serde(rename = "ref")]
    git_ref: String,
    workflow_ref: String,
    event_name: String,
    run_number: String,
    sha: String,
}

/// Run the store until the process ends.
pub async fn run(cfg: BuildsConfig, bind: &str) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, apps = ?cfg.sources.keys(), "build store listening");
    axum::serve(listener, router(cfg)?).await?;
    Ok(())
}

/// The store's routes.
pub fn router(cfg: BuildsConfig) -> Result<Router> {
    if cfg.read_token_sha256.len() != 64 {
        return Err(Error::Config(
            "the read token must be given as a SHA-256 hash".into(),
        ));
    }
    let store = Arc::new(Store {
        cfg,
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| Error::Internal(format!("http client: {e}")))?,
        keys: Mutex::new(None),
        index: Mutex::new(()),
    });
    Ok(Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/v1/{app}", put(upload).layer(DefaultBodyLimit::disable()))
        .route("/v1/{app}/latest", get(latest))
        .route("/v1/{app}/files/{sha256}", get(download))
        .with_state(store))
}

fn bearer(headers: &HeaderMap) -> Result<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| Error::Unauthorized("a bearer token is required".into()))
}

fn internal(e: impl std::fmt::Display) -> Error {
    Error::Internal(e.to_string())
}

impl Store {
    async fn key(&self, kid: &str) -> Result<DecodingKey> {
        let mut keys = self.keys.lock().await;
        let known = |set: &JwkSet| set.find(kid).map(DecodingKey::from_jwk);
        if let Some(key) = keys.as_ref().and_then(|(_, set)| known(set)) {
            return key.map_err(internal);
        }
        if keys
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() > KEYS_MIN_AGE)
        {
            let url = format!("{}/.well-known/jwks", self.cfg.issuer);
            let set = self.http.get(url).send().await.map_err(internal)?;
            let set = set.error_for_status().map_err(internal)?;
            *keys = Some((Instant::now(), set.json().await.map_err(internal)?));
        }
        keys.as_ref()
            .and_then(|(_, set)| known(set))
            .ok_or_else(|| Error::Unauthorized("unknown signing key".into()))?
            .map_err(internal)
    }

    /// Check that an upload comes from the workflow configured for `app`.
    async fn uploader(&self, app: &str, token: &str) -> Result<Claims> {
        let source = self
            .cfg
            .sources
            .get(app)
            .ok_or_else(|| Error::NotFound(format!("app '{app}'")))?;
        let refused = |why: String| Error::Unauthorized(format!("upload token refused: {why}"));
        let kid = jsonwebtoken::decode_header(token)
            .map_err(|e| refused(e.to_string()))?
            .kid
            .ok_or_else(|| refused("no key id".into()))?;
        let key = self.key(&kid).await?;
        let mut rules = Validation::new(Algorithm::RS256);
        rules.set_audience(&[&self.cfg.url]);
        rules.set_issuer(&[&self.cfg.issuer]);
        rules.set_required_spec_claims(&["exp", "aud", "iss"]);
        rules.validate_nbf = true;
        let claims = jsonwebtoken::decode::<Claims>(token, &key, &rules)
            .map_err(|e| refused(e.to_string()))?
            .claims;
        let git_ref = format!("refs/heads/{}", source.branch);
        let workflow = format!(
            "{}/.github/workflows/{}@{git_ref}",
            source.repo, source.workflow
        );
        if claims.repository != source.repo
            || claims.git_ref != git_ref
            || claims.workflow_ref != workflow
            || !matches!(claims.event_name.as_str(), "push" | "workflow_dispatch")
        {
            return Err(Error::Forbidden(format!(
                "'{app}' takes builds only from {workflow}, not {} ({})",
                claims.workflow_ref, claims.event_name
            )));
        }
        Ok(claims)
    }

    fn reader(&self, app: &str, headers: &HeaderMap) -> Result<PathBuf> {
        if !secrets_equal(&token_hash(bearer(headers)?), &self.cfg.read_token_sha256) {
            return Err(Error::Unauthorized("invalid token".into()));
        }
        if !self.cfg.sources.contains_key(app) {
            return Err(Error::NotFound(format!("app '{app}'")));
        }
        Ok(self.cfg.dir.join(app))
    }
}

/// Builds of an app, newest first.
async fn read_index(dir: &Path) -> Result<Vec<Build>> {
    match tokio::fs::read(dir.join(INDEX)).await {
        Ok(body) => serde_json::from_slice(&body).map_err(internal),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// `PUT /v1/{app}`: store the request body, which must hash to `x-sha256`.
async fn upload(
    State(store): State<Arc<Store>>,
    UrlPath(app): UrlPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<Build>)> {
    let claims = store.uploader(&app, bearer(&headers)?).await?;
    let number: i64 = claims.run_number.parse().map_err(internal)?;
    let expected = headers
        .get("x-sha256")
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| Error::BadRequest("the x-sha256 header is required".into()))?;

    let dir = store.cfg.dir.join(&app);
    tokio::fs::create_dir_all(&dir).await?;
    let tmp = Partial(dir.join(format!(".tmp-{}", uuid::Uuid::new_v4())));
    let mut file = tokio::fs::File::create(&tmp.0).await?;
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| Error::BadRequest(format!("upload interrupted: {e}")))?;
        size += chunk.len() as u64;
        if size > MAX_BYTES {
            return Err(Error::BadRequest("a build may be at most 256 MiB".into()));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    let sha256: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if size == 0 || sha256 != expected {
        return Err(Error::BadRequest(format!(
            "received {size} bytes hashing to {sha256}, expected {expected}"
        )));
    }

    let build = Build {
        number,
        commit: claims.sha,
        sha256,
        size_bytes: size,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    let _guard = store.index.lock().await;
    tokio::fs::rename(&tmp.0, dir.join(&build.sha256)).await?;
    let mut builds = read_index(&dir).await?;
    builds.retain(|b| b.number != number);
    builds.push(build.clone());
    builds.sort_by_key(|b| std::cmp::Reverse(b.number));
    let dropped = builds.split_off(builds.len().min(KEEP));
    let next = dir.join(".tmp-index");
    tokio::fs::write(&next, serde_json::to_vec_pretty(&builds).map_err(internal)?).await?;
    tokio::fs::rename(&next, dir.join(INDEX)).await?;
    for old in dropped {
        if !builds.iter().any(|b| b.sha256 == old.sha256) {
            let _ = tokio::fs::remove_file(dir.join(&old.sha256)).await;
        }
    }
    tracing::info!(%app, number, commit = %build.commit, "build stored");
    Ok((StatusCode::CREATED, Json(build)))
}

/// Removes an upload that was not kept.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `GET /v1/{app}/latest`
async fn latest(
    State(store): State<Arc<Store>>,
    UrlPath(app): UrlPath<String>,
    headers: HeaderMap,
) -> Result<Json<Build>> {
    let dir = store.reader(&app, &headers)?;
    let builds = read_index(&dir).await?;
    builds
        .into_iter()
        .next()
        .map(Json)
        .ok_or_else(|| Error::NotFound(format!("no builds of '{app}' yet")))
}

/// `GET /v1/{app}/files/{sha256}`
async fn download(
    State(store): State<Arc<Store>>,
    UrlPath((app, sha256)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let dir = store.reader(&app, &headers)?;
    let build = read_index(&dir)
        .await?
        .into_iter()
        .find(|b| b.sha256 == sha256)
        .ok_or_else(|| Error::NotFound(format!("build {sha256}")))?;
    let file = tokio::fs::File::open(dir.join(&build.sha256)).await?;
    let chunks = futures::stream::try_unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0; 64 * 1024];
        let n = file.read(&mut buf).await?;
        buf.truncate(n);
        Ok::<_, std::io::Error>((n > 0).then_some((buf, file)))
    });
    Ok((
        [(header::CONTENT_LENGTH, build.size_bytes.to_string())],
        Body::from_stream(chunks),
    )
        .into_response())
}
