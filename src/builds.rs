//! `turaes builds`: a small public store between CI and the control plane.
//!
//! GitHub Actions uploads a build, proving which repository, branch and
//! workflow it comes from with its short-lived OIDC token, so CI holds no
//! secret. The control plane reads with a token of its own and never has to be
//! reachable. Nothing here can deploy: a build only takes effect when the
//! control plane picks it up. Workers fetch single builds from here with a pass
//! from the control plane.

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
use hmac::{Hmac, Mac};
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
/// How long a pass can start a download.
const PASS_SECONDS: i64 = 15 * 60;
const INDEX: &str = "index.json";
/// App names have no dot, so this never clashes with an app's directory.
const SOURCES: &str = "sources.json";

fn pass(read_token_sha256: &str, app: &str, sha256: &str, expires: i64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(read_token_sha256.as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(format!("turaes build\n{app}\n{sha256}\n{expires}").as_bytes());
    let signature: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{expires}.{signature}")
}

/// A bearer token that opens one build for a short time. The control plane
/// gives it to a worker, which must not get the read token: that one opens the
/// builds of every app. The store can check it because it knows the read
/// token's hash, which is therefore a secret too.
pub fn issue_pass(read_token: &str, app: &str, sha256: &str, now: i64) -> String {
    pass(&token_hash(read_token), app, sha256, now + PASS_SECONDS)
}

/// The only workflow allowed to upload an app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub repo: String,
    pub branch: String,
    pub workflow: String,
}

impl Source {
    /// Clean up what a person typed and refuse what GitHub would not accept.
    pub fn checked(&self) -> Result<Self> {
        let refuse = |field: &str, detail: &str| Error::FieldValidation {
            field: field.into(),
            detail: detail.into(),
        };
        let plain = |text: &str, extra: &str| {
            !text.is_empty()
                && text.len() <= 200
                && !text.contains("..")
                && !text.starts_with(['-', '/', '.'])
                && !text.ends_with(['/', '.'])
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c) || extra.contains(c))
        };
        let repo = self.repo.trim();
        let repo = repo.strip_prefix("https://github.com/").unwrap_or(repo);
        let repo = repo.trim_end_matches('/');
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        let named = repo
            .split_once('/')
            .is_some_and(|(owner, name)| plain(owner, "") && plain(name, ""));
        if !named {
            return Err(refuse("builds_repo", "must look like owner/repository"));
        }
        let branch = self.branch.trim();
        if !plain(branch, "/") {
            return Err(refuse("builds_branch", "must be a branch name like main"));
        }
        let workflow = self.workflow.trim();
        let workflow = workflow
            .strip_prefix(".github/workflows/")
            .unwrap_or(workflow);
        let yaml = workflow.ends_with(".yml") || workflow.ends_with(".yaml");
        if !yaml || !plain(workflow, "") {
            return Err(refuse(
                "builds_workflow",
                "must be a file name like deploy.yml",
            ));
        }
        Ok(Self {
            repo: repo.into(),
            branch: branch.into(),
            workflow: workflow.into(),
        })
    }

    /// GitHub counts runs per workflow, so only the same one keeps its numbers.
    fn same_numbers(&self, other: &Self) -> bool {
        self.repo.eq_ignore_ascii_case(&other.repo) && self.workflow == other.workflow
    }
}

/// An entry of the store's list, as the control plane sees it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Allowed {
    #[serde(flatten)]
    pub source: Source,
    /// Comes from the store's own settings and can only be changed there.
    pub fixed: bool,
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
    /// SHA-256 of the token that may change who uploads. Empty turns that off.
    pub admin_token_sha256: String,
    /// Sources set on this host. They win over the ones set through the API.
    pub sources: HashMap<String, Source>,
    /// OIDC issuer: GitHub, except in tests.
    pub issuer: String,
}

struct Store {
    cfg: BuildsConfig,
    http: reqwest::Client,
    keys: Mutex<Option<(Instant, JwkSet)>>,
    /// Sources set through the API, kept in `sources.json`.
    added: std::sync::RwLock<HashMap<String, Source>>,
    /// Held while an index or the sources change.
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
    let admin = &cfg.admin_token_sha256;
    if !admin.is_empty() && (admin.len() != 64 || *admin == cfg.read_token_sha256) {
        return Err(Error::Config(
            "the admin token must be given as a SHA-256 hash and differ from the read token".into(),
        ));
    }
    if admin.is_empty() && cfg.sources.is_empty() {
        return Err(Error::Config("no build sources configured".into()));
    }
    let added = match std::fs::read(cfg.dir.join(SOURCES)) {
        Ok(body) => serde_json::from_slice(&body)
            .map_err(|e| Error::Config(format!("unreadable {SOURCES}: {e}")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
        Err(e) => return Err(e.into()),
    };
    let store = Arc::new(Store {
        added: std::sync::RwLock::new(added),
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
        .route("/admin/sources", get(list_sources))
        .route("/admin/sources/{app}", put(allow).delete(forbid))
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

    fn source(&self, app: &str) -> Option<Source> {
        let added = || self.added.read().ok()?.get(app).cloned();
        self.cfg.sources.get(app).cloned().or_else(added)
    }

    fn admin(&self, headers: &HeaderMap) -> Result<()> {
        if self.cfg.admin_token_sha256.is_empty() {
            return Err(Error::NotFound("managing sources is turned off".into()));
        }
        if !secrets_equal(&token_hash(bearer(headers)?), &self.cfg.admin_token_sha256) {
            return Err(Error::Unauthorized("invalid token".into()));
        }
        Ok(())
    }

    /// Change the list on disk first, then in memory.
    async fn change(&self, app: &str, source: Option<Source>) -> Result<()> {
        let mut next = self.added.read().map_err(internal)?.clone();
        match source {
            Some(source) => next.insert(app.to_string(), source),
            None => next.remove(app),
        };
        tokio::fs::create_dir_all(&self.cfg.dir).await?;
        let tmp = self.cfg.dir.join(".tmp-sources");
        tokio::fs::write(&tmp, serde_json::to_vec_pretty(&next).map_err(internal)?).await?;
        tokio::fs::rename(&tmp, self.cfg.dir.join(SOURCES)).await?;
        *self.added.write().map_err(internal)? = next;
        Ok(())
    }

    /// Check that an upload comes from the workflow configured for `app`.
    /// Returns that workflow too, since it may change during a long upload.
    async fn uploader(&self, app: &str, token: &str) -> Result<(Claims, Source)> {
        let source = self
            .source(app)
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
        // Repository names do not depend on case at GitHub.
        let workflow = format!(
            "{}/.github/workflows/{}@{git_ref}",
            claims.repository, source.workflow
        );
        if !claims.repository.eq_ignore_ascii_case(&source.repo)
            || claims.git_ref != git_ref
            || claims.workflow_ref != workflow
            || !matches!(claims.event_name.as_str(), "push" | "workflow_dispatch")
        {
            return Err(Error::Forbidden(format!(
                "'{app}' takes builds only from {}/.github/workflows/{}@{git_ref}, not {} ({})",
                source.repo, source.workflow, claims.workflow_ref, claims.event_name
            )));
        }
        Ok((claims, source))
    }

    fn reader(&self, app: &str, headers: &HeaderMap) -> Result<PathBuf> {
        if !secrets_equal(&token_hash(bearer(headers)?), &self.cfg.read_token_sha256) {
            return Err(Error::Unauthorized("invalid token".into()));
        }
        self.dir_of(app)
    }

    /// As [`Self::reader`], for one build: a pass for it will do.
    fn downloader(&self, app: &str, sha256: &str, headers: &HeaderMap) -> Result<PathBuf> {
        let token = bearer(headers)?;
        let expires = token
            .split_once('.')
            .and_then(|(expires, _)| expires.parse::<i64>().ok())
            .filter(|expires| *expires > chrono::Utc::now().timestamp());
        match expires {
            Some(expires)
                if secrets_equal(
                    token,
                    &pass(&self.cfg.read_token_sha256, app, sha256, expires),
                ) =>
            {
                self.dir_of(app)
            }
            _ => self.reader(app, headers),
        }
    }

    fn dir_of(&self, app: &str) -> Result<PathBuf> {
        if self.source(app).is_none() {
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
    let (claims, source) = store.uploader(&app, bearer(&headers)?).await?;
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
    if store.source(&app).as_ref() != Some(&source) {
        return Err(Error::Forbidden(format!(
            "'{app}' stopped taking builds from this workflow during the upload"
        )));
    }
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

/// `GET /admin/sources`
async fn list_sources(
    State(store): State<Arc<Store>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>> {
    store.admin(&headers)?;
    let added = store.added.read().map_err(internal)?.clone();
    let entry = |fixed| move |(app, source)| (app, Allowed { source, fixed });
    let mut all: HashMap<String, Allowed> = added.into_iter().map(entry(false)).collect();
    all.extend(store.cfg.sources.clone().into_iter().map(entry(true)));
    Ok(Json(serde_json::json!({ "sources": all })))
}

fn changeable(store: &Store, app: &str) -> Result<()> {
    if !valid_app(app) {
        return Err(Error::BadRequest(format!("'{app}' is not an app name")));
    }
    if store.cfg.sources.contains_key(app) {
        return Err(Error::Conflict(format!(
            "'{app}' is set in the store's own settings (TURAES_BUILDS_SOURCES) and can only be changed there"
        )));
    }
    Ok(())
}

async fn drop_builds(store: &Store, app: &str) -> Result<()> {
    match tokio::fs::remove_dir_all(store.cfg.dir.join(app)).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// `PUT /admin/sources/{app}`: let one workflow upload an app.
async fn allow(
    State(store): State<Arc<Store>>,
    UrlPath(app): UrlPath<String>,
    headers: HeaderMap,
    Json(source): Json<Source>,
) -> Result<Json<serde_json::Value>> {
    store.admin(&headers)?;
    changeable(&store, &app)?;
    let source = source.checked()?;
    let _guard = store.index.lock().await;
    let reset = store
        .source(&app)
        .is_some_and(|before| !before.same_numbers(&source));
    store.change(&app, Some(source.clone())).await?;
    if reset {
        drop_builds(&store, &app).await?;
    }
    tracing::info!(%app, repo = %source.repo, branch = %source.branch, workflow = %source.workflow, reset, "source allowed");
    Ok(Json(serde_json::json!({ "reset": reset })))
}

/// `DELETE /admin/sources/{app}`: refuse further uploads and drop the builds.
async fn forbid(
    State(store): State<Arc<Store>>,
    UrlPath(app): UrlPath<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>> {
    store.admin(&headers)?;
    changeable(&store, &app)?;
    let _guard = store.index.lock().await;
    store.change(&app, None).await?;
    drop_builds(&store, &app).await?;
    tracing::info!(%app, "source removed");
    Ok(Json(serde_json::json!({})))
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

/// Sends a file in pieces: a build can be larger than the memory a small server
/// has free.
pub fn file_body(file: tokio::fs::File) -> Body {
    Body::from_stream(futures::stream::try_unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0; 64 * 1024];
        let n = file.read(&mut buf).await?;
        buf.truncate(n);
        Ok::<_, std::io::Error>((n > 0).then_some((buf, file)))
    }))
}

/// `GET /v1/{app}/files/{sha256}`
async fn download(
    State(store): State<Arc<Store>>,
    UrlPath((app, sha256)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let dir = store.downloader(&app, &sha256, &headers)?;
    let build = read_index(&dir)
        .await?
        .into_iter()
        .find(|b| b.sha256 == sha256)
        .ok_or_else(|| Error::NotFound(format!("build {sha256}")))?;
    let file = tokio::fs::File::open(dir.join(&build.sha256)).await?;
    Ok((
        [(header::CONTENT_LENGTH, build.size_bytes.to_string())],
        file_body(file),
    )
        .into_response())
}
