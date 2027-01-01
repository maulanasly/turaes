//! Perimeter defenses for the dashboard server.
//!
//! - **CSRF binding**: cookie-authenticated mutations must carry a JSON
//!   content type. Browsers can be tricked into cross-site form POSTs, but
//!   those cannot set `Content-Type: application/json` without a CORS
//!   preflight — which turaes never grants (there is no CORS layer).
//! - **Rate limits**, sliding windows:
//!   - sign-in (`/auth/login`, `/auth/callback`) per TCP peer when the peer is
//!     remote. Behind Pingora every client arrives as loopback and the proxy
//!     does not set a trusted `X-Forwarded-For`, so loopback (and unknown)
//!     peers share one bucket. A global backstop caps all sign-in traffic.
//!     `/auth/me` and `/auth/logout` are never counted.
//!   - mutating `/api/*` calls per authenticated principal. This layer runs
//!     after `require_auth`, so anonymous junk is rejected with 401 before it
//!     can touch any bucket.
//! - **Request timeout**: caps handler futures (deploys legitimately take up
//!   to ~a minute through health-gating and drain, hence 120s). The streaming
//!   artifact upload gets a longer cap; its handler bounds the size itself.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::auth::SESSION_COOKIE;
use crate::authz::CurrentUser;

/// Window for the sliding-window rate buckets.
const WINDOW: Duration = Duration::from_secs(60);

/// Cap slow handlers (well above the worst legitimate deploy).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Cap for the streaming artifact upload: 256 MiB over a slow uplink.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn has_session_cookie(req: &Request) -> bool {
    req.headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|cookies| {
            cookies
                .split(';')
                .any(|c| c.trim().starts_with(&format!("{SESSION_COOKIE}=")))
        })
}

fn has_bearer(req: &Request) -> bool {
    req.headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("Bearer ") || v.starts_with("bearer "))
}

fn is_json_content_type(req: &Request) -> bool {
    req.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        })
}

fn is_mutation(req: &Request) -> bool {
    matches!(
        req.method(),
        &Method::POST | &Method::PATCH | &Method::PUT | &Method::DELETE
    )
}

/// Reject cookie-driven mutations that do not look like API calls.
/// Bearer-authed and cookie-less requests pass through untouched.
pub async fn csrf(req: Request, next: Next) -> Response {
    if is_mutation(&req)
        && has_session_cookie(&req)
        && !has_bearer(&req)
        && !is_json_content_type(&req)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "detail": "refusing non-JSON cookie-authenticated mutation (CSRF protection)"
            })),
        )
            .into_response();
    }
    next.run(req).await
}

/// How many distinct keys one bucket table tracks before it sweeps idle keys
/// and, if still full, folds newcomers into a shared overflow key. Bounds
/// memory against key churn (e.g. many source addresses).
const MAX_KEYS: usize = 4096;

/// Key used by unattributable traffic (loopback peers, missing peer info) and
/// by keys that arrive while the table is full.
const SHARED_KEY: &str = "*";

/// A table of independent sliding windows, one per key.
struct KeyedWindow {
    cap: u32,
    max_keys: usize,
    buckets: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl KeyedWindow {
    fn new(cap: u32, max_keys: usize) -> Self {
        Self {
            cap,
            max_keys,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Seconds until the oldest hit in a full window expires.
    fn retry_after(oldest: Instant, now: Instant) -> u64 {
        WINDOW
            .checked_sub(now.duration_since(oldest))
            .map(|d| d.as_secs() + 1)
            .unwrap_or(1)
            .max(1)
    }

    fn prune(hits: &mut VecDeque<Instant>, now: Instant) {
        while hits
            .front()
            .is_some_and(|t| now.duration_since(*t) >= WINDOW)
        {
            hits.pop_front();
        }
    }

    /// Resolve the key actually used, keeping the table bounded.
    fn slot<'a>(
        buckets: &mut HashMap<String, VecDeque<Instant>>,
        key: &'a str,
        max_keys: usize,
        now: Instant,
    ) -> &'a str {
        if buckets.contains_key(key) || buckets.len() < max_keys {
            return key;
        }
        buckets.retain(|_, hits| {
            Self::prune(hits, now);
            !hits.is_empty()
        });
        if buckets.len() < max_keys {
            key
        } else {
            SHARED_KEY
        }
    }

    /// Would a hit for `key` be admitted? Does not record.
    fn check(&self, key: &str, now: Instant) -> Result<(), u64> {
        let mut buckets = self.buckets.lock().expect("rate limiter lock");
        let key = Self::slot(&mut buckets, key, self.max_keys, now);
        let Some(hits) = buckets.get_mut(key) else {
            return if self.cap == 0 { Err(1) } else { Ok(()) };
        };
        Self::prune(hits, now);
        if hits.len() >= self.cap as usize {
            let oldest = hits.front().copied().unwrap_or(now);
            return Err(Self::retry_after(oldest, now));
        }
        Ok(())
    }

    /// Record a hit for `key`.
    fn record(&self, key: &str, now: Instant) {
        let mut buckets = self.buckets.lock().expect("rate limiter lock");
        let key = Self::slot(&mut buckets, key, self.max_keys, now);
        let hits = buckets.entry(key.to_string()).or_default();
        Self::prune(hits, now);
        hits.push_back(now);
    }

    /// Check and record in one step.
    fn hit(&self, key: &str, now: Instant) -> Result<(), u64> {
        self.check(key, now)?;
        self.record(key, now);
        Ok(())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.buckets.lock().unwrap().len()
    }
}

/// Sign-in endpoints that are counted. `/auth/me` (polled on every page
/// load) and `/auth/logout` are cheap and must never lock an operator out.
fn is_limited_auth_path(path: &str) -> bool {
    path.starts_with("/auth/") && !matches!(path, "/auth/me" | "/auth/logout")
}

/// Per-client key for the sign-in bucket. Only a non-loopback TCP peer is
/// trustworthy: behind Pingora every client is loopback and the proxy does
/// not set a trusted `X-Forwarded-For`, so those share one bucket.
fn client_key(req: &Request) -> String {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip().to_canonical())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| SHARED_KEY.to_string())
}

/// Sliding-window rate limiter state (shared across requests).
pub struct RateLimiter {
    /// Sign-in attempts per client key (loopback peers share one key).
    auth_per_client: KeyedWindow,
    /// Ceiling on all sign-in attempts, whatever their key.
    auth_backstop: KeyedWindow,
    /// Mutations per authenticated principal.
    writes: KeyedWindow,
}

impl RateLimiter {
    /// Production floors: sign-in handshakes are rare, operator clicks many.
    pub fn defaults() -> Self {
        Self::new(60, 600, 600)
    }

    /// Custom floors (tests).
    pub fn new(auth_per_client: u32, auth_backstop: u32, write_per_principal: u32) -> Self {
        Self {
            auth_per_client: KeyedWindow::new(auth_per_client, MAX_KEYS),
            auth_backstop: KeyedWindow::new(auth_backstop, 1),
            writes: KeyedWindow::new(write_per_principal, MAX_KEYS),
        }
    }

    /// Both the client bucket and the backstop must admit; a rejected
    /// attempt is not recorded, so a throttled client cannot drain the
    /// backstop for everyone else.
    fn check_auth(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        self.auth_per_client.check(key, now)?;
        self.auth_backstop.check(SHARED_KEY, now)?;
        self.auth_per_client.record(key, now);
        self.auth_backstop.record(SHARED_KEY, now);
        Ok(())
    }

    fn check_write(&self, principal: &str) -> Result<(), u64> {
        self.writes.hit(principal, Instant::now())
    }
}

fn too_many(retry: u64) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, retry.to_string())],
        Json(serde_json::json!({
            "detail": format!("rate limit exceeded, retry in {retry}s")
        })),
    )
        .into_response()
}

/// Limit sign-in handshakes (runs before auth; see [`client_key`]).
pub async fn limit_auth(
    State(limiter): State<Arc<RateLimiter>>,
    req: Request,
    next: Next,
) -> Response {
    if is_limited_auth_path(req.uri().path()) {
        if let Err(retry) = limiter.check_auth(&client_key(&req)) {
            return too_many(retry);
        }
    }
    next.run(req).await
}

/// Limit mutations per authenticated principal. Must sit inside
/// `require_auth`, so requests it rejects never reach (or drain) a bucket.
pub async fn limit_writes(
    State(limiter): State<Arc<RateLimiter>>,
    req: Request,
    next: Next,
) -> Response {
    if is_mutation(&req) {
        let principal = req
            .extensions()
            .get::<CurrentUser>()
            .map(|u| u.id.as_str())
            .unwrap_or(SHARED_KEY);
        if let Err(retry) = limiter.check_write(principal) {
            return too_many(retry);
        }
    }
    next.run(req).await
}

/// The artifact upload streams up to 256 MiB and enforces its own size cap
/// while reading, so a slow link must not trip the generic handler timeout.
fn is_artifact_upload(req: &Request) -> bool {
    if req.method() != Method::POST {
        return false;
    }
    let segments: Vec<&str> = req.uri().path().trim_end_matches('/').split('/').collect();
    matches!(
        segments.as_slice(),
        ["", "api", "v1", "orgs", org, "registry", "artifacts"] if !org.is_empty()
    )
}

fn timeout_for(req: &Request) -> Duration {
    if is_artifact_upload(req) {
        UPLOAD_TIMEOUT
    } else {
        REQUEST_TIMEOUT
    }
}

/// Cap handler futures so one wedged request cannot hold a connection forever.
pub async fn timeout(req: Request, next: Next) -> Response {
    let limit = timeout_for(&req);
    match tokio::time::timeout(limit, next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(serde_json::json!({ "detail": "request timed out" })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, uri: &str) -> Request {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    fn from_peer(addr: &str) -> Request {
        let mut r = req("GET", "/auth/login");
        r.extensions_mut()
            .insert(ConnectInfo(addr.parse::<SocketAddr>().unwrap()));
        r
    }

    #[test]
    fn window_admits_then_rejects_with_retry() {
        let w = KeyedWindow::new(2, 16);
        let now = Instant::now();
        assert!(w.hit("a", now).is_ok());
        assert!(w.hit("a", now).is_ok());
        let retry = w.hit("a", now).unwrap_err();
        assert!((1..=61).contains(&retry));
        // Keys are independent.
        assert!(w.hit("b", now).is_ok());
        // The window slides: hits older than WINDOW stop counting.
        assert!(w.hit("a", now + WINDOW).is_ok());
    }

    #[test]
    fn rejected_hits_are_not_recorded() {
        let w = KeyedWindow::new(1, 16);
        let now = Instant::now();
        assert!(w.hit("a", now).is_ok());
        for _ in 0..10 {
            assert!(w.hit("a", now).is_err());
        }
        assert_eq!(w.buckets.lock().unwrap()["a"].len(), 1);
    }

    #[test]
    fn key_table_is_bounded() {
        let w = KeyedWindow::new(5, 4);
        let now = Instant::now();
        for i in 0..100 {
            let _ = w.hit(&format!("k{i}"), now);
        }
        // Four live keys plus the shared overflow key.
        assert!(w.len() <= 5);
        // Once the old keys go idle they are swept to make room.
        assert!(w.hit("fresh", now + WINDOW).is_ok());
        assert!(w.buckets.lock().unwrap().contains_key("fresh"));
        assert!(w.len() <= 2);
    }

    #[test]
    fn write_buckets_are_per_principal() {
        let limiter = RateLimiter::new(60, 600, 2);
        assert!(limiter.check_write("alice").is_ok());
        assert!(limiter.check_write("alice").is_ok());
        assert!(limiter.check_write("alice").is_err());
        assert!(limiter.check_write("bob").is_ok());
    }

    #[test]
    fn auth_buckets_are_per_peer_with_backstop() {
        let limiter = RateLimiter::new(2, 5, 600);
        assert!(limiter.check_auth("203.0.113.1").is_ok());
        assert!(limiter.check_auth("203.0.113.1").is_ok());
        assert!(limiter.check_auth("203.0.113.1").is_err());
        // Another client is unaffected by the first one's lockout ...
        assert!(limiter.check_auth("203.0.113.2").is_ok());
        assert!(limiter.check_auth("203.0.113.3").is_ok());
        assert!(limiter.check_auth("203.0.113.4").is_ok());
        // ... until the global backstop (5) is reached.
        assert!(limiter.check_auth("203.0.113.5").is_err());
    }

    #[test]
    fn only_sign_in_paths_are_auth_limited() {
        assert!(is_limited_auth_path("/auth/login"));
        assert!(is_limited_auth_path("/auth/callback"));
        assert!(!is_limited_auth_path("/auth/me"));
        assert!(!is_limited_auth_path("/auth/logout"));
        assert!(!is_limited_auth_path("/api/v1/me"));
        assert!(!is_limited_auth_path("/health"));
    }

    #[test]
    fn client_key_trusts_only_remote_peers() {
        assert_eq!(client_key(&from_peer("203.0.113.9:4000")), "203.0.113.9");
        assert_eq!(client_key(&from_peer("[2001:db8::1]:4000")), "2001:db8::1");
        assert_eq!(client_key(&from_peer("127.0.0.1:4000")), SHARED_KEY);
        assert_eq!(client_key(&from_peer("[::1]:4000")), SHARED_KEY);
        assert_eq!(
            client_key(&from_peer("[::ffff:127.0.0.1]:4000")),
            SHARED_KEY
        );
        assert_eq!(client_key(&req("GET", "/auth/login")), SHARED_KEY);
    }

    #[test]
    fn upload_route_gets_the_long_timeout() {
        assert_eq!(
            timeout_for(&req("POST", "/api/v1/orgs/default/registry/artifacts")),
            UPLOAD_TIMEOUT
        );
        assert_eq!(
            timeout_for(&req("POST", "/api/v1/orgs/acme/registry/artifacts/")),
            UPLOAD_TIMEOUT
        );
        for (m, u) in [
            ("GET", "/api/v1/orgs/default/registry/artifacts"),
            ("DELETE", "/api/v1/orgs/default/registry/artifacts/abc"),
            ("POST", "/api/v1/orgs/default/registry/releases"),
            ("POST", "/api/v1/orgs//registry/artifacts"),
            ("POST", "/api/v1/orgs/default/apps/x/deploy"),
            ("POST", "/registry/artifacts"),
        ] {
            assert_eq!(timeout_for(&req(m, u)), REQUEST_TIMEOUT, "{m} {u}");
        }
    }
}
