//! In-crate integration tests for the HTTP surface.
//!
//! Kept inside the binary crate so they can exercise `crate::app` without a
//! separate library target. Each test gets its own temporary database and
//! builds state directly (no process env), so tests run in parallel safely.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

use crate::app;
use crate::state::AppState;
use turaes_core::{db, Config};

fn test_config(base: &std::path::Path, db_url: &str) -> Config {
    let toml = format!(
        r#"
[server]
host = "127.0.0.1"
port = 0
base_domain = "localhost"
public_url = "http://localhost"

[database]
url = "{db_url}"

[auth]
jwt_secret = "test-secret-that-is-long-enough-123456"
github_client_id = ""
github_client_secret = ""
allowed_github_ids = []
app_origin = "http://localhost"
session_ttl_days = 30
allow_insecure_cookies = false

[proxy]
enabled = false
http_port = 80
https_port = 443
cert_dir = "{base}/certs"
acme_webroot = "{base}/acme"

[monitor]
interval_secs = 15
retention_days = 30
visitor_skip_paths = ["/metrics"]

[alerts]
webhook_url = ""
backup_stale_hours = 48

[backup]
dir = "{base}/backups"
retain = 3

[runtime]
driver = "proc"
unit_dir = "{base}/units"
bin_dir = "{base}/bin"
state_dir = "{base}/state"
env_dir = "{base}/etc"
artifact_dir = "{base}/artifacts"
slot_offset = 1000
drain_secs = 0

[grpc]
enabled = false
host = "127.0.0.1"
port = 0

[agent]
join_token = "test-join"
edge_token = "test-edge"
"#,
        base = base.display()
    );
    Config::from_toml(&toml).expect("test config")
}

async fn test_state(dir: &std::path::Path) -> AppState {
    let url = format!("sqlite://{}/test.db?mode=rwc", dir.display());
    let cfg = Arc::new(test_config(dir, &url));
    let pool = db::connect(&cfg.database.url).await.expect("db");
    db::migrate(&pool).await.expect("migrate");
    AppState::for_test(cfg, pool)
}

async fn test_router(dir: &std::path::Path) -> axum::Router {
    app::build_router(test_state(dir).await)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn health_is_public() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn create_then_list_application() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;

    let payload = json!({
        "name": "beruang",
        "binary_path": "/srv/beruang/beruang-gateway",
        "port": 8000,
        "domain": "kalkulator.example.com"
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = body_json(resp).await;
    assert_eq!(created["application"]["name"], "beruang");
    assert_eq!(created["application"]["status"], "stopped");

    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/orgs/default/apps")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed = body_json(resp).await;
    assert_eq!(listed["applications"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn local_server_is_registered() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/servers")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let servers = body["servers"].as_array().unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0]["id"], "local");
    assert_eq!(servers[0]["is_local"], true);
}

#[tokio::test]
async fn create_and_delete_server() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;

    let payload = json!({"name": "worker-1", "address": "10.0.0.12"});
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/servers")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = body_json(resp).await;
    let id = created["server"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["server"]["name"], "worker-1");

    // The local server cannot be removed.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/servers/local")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // A remote server can.
    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/servers/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn server_capacity_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;

    let now = chrono::Utc::now();
    let older = (now - chrono::Duration::hours(2))
        .format("%Y-%m-%d %H:%M:00")
        .to_string();
    let recent = (now - chrono::Duration::hours(1))
        .format("%Y-%m-%d %H:%M:00")
        .to_string();
    // Same minute twice: the minute-bucket upsert keeps one row.
    crate::monitor::upsert_host_metrics(
        &state.pool,
        "local",
        12.5,
        1_073_741_824,
        4_294_967_296,
        &older,
    )
    .await
    .unwrap();
    crate::monitor::upsert_host_metrics(
        &state.pool,
        "local",
        40.0,
        2_147_483_648,
        4_294_967_296,
        &recent,
    )
    .await
    .unwrap();
    crate::monitor::upsert_host_metrics(&state.pool, "local", 20.0, 1000, 4_294_967_296, &recent)
        .await
        .unwrap();

    let router = app::build_router(state.clone());
    // Fleet list carries the latest sample.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/servers")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let cap = &body["servers"][0]["capacity"];
    assert_eq!(cap["cpu_pct"].as_f64().unwrap(), 20.0);
    assert_eq!(cap["mem_bytes"].as_i64().unwrap(), 1000);

    // History returns both distinct minutes, oldest first.
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/servers/local/stats?hours=720")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let metrics = body["metrics"].as_array().unwrap();
    assert_eq!(metrics.len(), 2);
    assert_eq!(metrics[0]["cpu_pct"].as_f64().unwrap(), 12.5);
    assert_eq!(metrics[1]["cpu_pct"].as_f64().unwrap(), 20.0);
}

async fn create_app(router: &axum::Router, name: &str, binary: &str, port: u16) -> String {
    let payload = json!({"name": name, "binary_path": binary, "port": port});
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Write a tiny HTTP server that answers `/health` with 200, for deploy tests
/// (blue/green health-gates the new slot before cutting over).
/// A port nobody uses now. With a fixed one, a second test run on the same
/// machine answers the health check while the app under test cannot start.
fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn write_health_server(dir: &std::path::Path) -> String {
    let path = dir.join("healthapp.py");
    std::fs::write(
        &path,
        "#!/usr/bin/env python3\n\
         import os\n\
         from http.server import BaseHTTPRequestHandler, HTTPServer\n\
         class H(BaseHTTPRequestHandler):\n\
         \x20   def do_GET(self):\n\
         \x20       self.send_response(200)\n\
         \x20       self.send_header('Content-Length','2')\n\
         \x20       self.end_headers()\n\
         \x20       self.wfile.write(b'ok')\n\
         \x20   def log_message(self,*a): pass\n\
         HTTPServer(('127.0.0.1', int(os.environ.get('PORT','0'))), H).serve_forever()\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_string_lossy().to_string()
}

#[tokio::test]
async fn rollback_without_previous_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let id = create_app(&router, "rapp", "/bin/true", 9200).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/rollback"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn deploy_stores_and_serves_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let bin = write_health_server(dir.path());
    let id = create_app(&router, "dapp", &bin, 9201).await;

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let hash = body["artifact_hash"].as_str().unwrap().to_string();
    assert!(hash.starts_with("sha256:"));

    let resp = router
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/artifacts/{hash}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(!bytes.is_empty());
}

#[tokio::test]
async fn agent_register_and_heartbeat() {
    use crate::grpc::pb::{HeartbeatRequest, RegisterRequest};

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;

    let req = |token: &str| RegisterRequest {
        join_token: token.to_string(),
        name: "w1".into(),
        address: "10.0.0.9".into(),
        version: "0".into(),
        agent_token: String::new(),
    };

    assert!(crate::grpc::register(&state, req("wrong")).await.is_err());

    let reg = crate::grpc::register(&state, req("test-join"))
        .await
        .unwrap();
    assert!(!reg.server_id.is_empty());
    assert!(!reg.agent_token.is_empty());

    let hb = crate::grpc::heartbeat(
        &state,
        HeartbeatRequest {
            agent_token: reg.agent_token.clone(),
        },
    )
    .await
    .unwrap();
    assert!(hb.ok);
    assert_eq!(hb.server_id, reg.server_id);

    let bad = crate::grpc::heartbeat(
        &state,
        HeartbeatRequest {
            agent_token: "bad".into(),
        },
    )
    .await;
    assert!(bad.is_err());
}

#[tokio::test]
async fn agent_poll_and_report() {
    use crate::grpc::pb::{PollRequest, RegisterRequest, ReportRequest};

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());

    let reg = crate::grpc::register(
        &state,
        RegisterRequest {
            join_token: "test-join".into(),
            name: "pollw".into(),
            address: "10.0.0.5".into(),
            version: "0".into(),
            agent_token: String::new(),
        },
    )
    .await
    .unwrap();

    let payload = json!({
        "name": "papp", "binary_path": "/usr/bin/true", "port": 9400,
        "server_id": reg.server_id
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Deploy queues the artifact for the agent.
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let hash = body_json(resp).await["artifact_hash"]
        .as_str()
        .unwrap()
        .to_string();

    sqlx::query("UPDATE applications SET mem_limit_mb = 600 WHERE id = ?")
        .bind(&id)
        .execute(&state.pool)
        .await
        .unwrap();
    let poll = crate::grpc::poll(
        &state,
        PollRequest {
            agent_token: reg.agent_token.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(poll.apps.len(), 1);
    assert_eq!(poll.apps[0].name, "papp");
    assert_eq!(poll.apps[0].artifact_hash, hash);
    assert!(!poll.apps[0].deployment_id.is_empty());
    assert_eq!(poll.apps[0].mem_limit_mb, 600);
    assert!(!poll.apps[0].local_only);
    let agent_token = reg.agent_token.clone();

    let report = crate::grpc::report(
        &state,
        ReportRequest {
            agent_token: reg.agent_token,
            app_name: "papp".into(),
            status: "running".into(),
            artifact_hash: hash.clone(),
            message: String::new(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(report.ok);

    let status: String = sqlx::query_scalar("SELECT status FROM applications WHERE id = ?")
        .bind(&id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "running");

    // A rollback queues the earlier build for the agent.
    let newer = state
        .artifacts
        .put_file(std::path::Path::new("/usr/bin/false"))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash) \
         VALUES ('newer', ?, 'running', ?)",
    )
    .bind(&id)
    .bind(&newer)
    .execute(&state.pool)
    .await
    .unwrap();
    let resp = app::build_router(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/rollback"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let poll = crate::grpc::poll(&state, PollRequest { agent_token })
        .await
        .unwrap();
    assert_eq!(poll.apps[0].artifact_hash, hash);
}

#[tokio::test]
async fn agent_push_metrics_rolls_up() {
    use crate::grpc::pb::{AppMetrics, MetricsRequest, RegionVisits, RegisterRequest};

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());

    let reg = crate::grpc::register(
        &state,
        RegisterRequest {
            join_token: "test-join".into(),
            name: "mw".into(),
            address: "10.0.0.7".into(),
            version: "0".into(),
            agent_token: String::new(),
        },
    )
    .await
    .unwrap();

    let payload = json!({
        "name": "mapp", "binary_path": "/usr/bin/true", "port": 9500,
        "server_id": reg.server_id
    });
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = crate::grpc::push_metrics(
        &state,
        MetricsRequest {
            agent_token: reg.agent_token,
            host: Some(crate::grpc::pb::HostMetrics {
                cpu_pct: 25.0,
                mem_bytes: 2048,
                mem_total_bytes: 4096,
            }),
            apps: vec![AppMetrics {
                app_name: "mapp".into(),
                cpu_pct: 12.5,
                mem_bytes: 1024,
                visits: vec![RegionVisits {
                    region: "ID".into(),
                    visits: 3,
                    uniques: 2,
                }],
            }],
        },
    )
    .await
    .unwrap();
    assert!(resp.ok);

    let cpu: f64 = sqlx::query_scalar(
        "SELECT cpu_pct FROM app_metrics WHERE application_id = (SELECT id FROM applications WHERE name='mapp')",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(cpu, 12.5);

    let (visits, uniques): (i64, i64) = sqlx::query_as(
        "SELECT visits, uniques FROM visit_metrics WHERE application_id = (SELECT id FROM applications WHERE name='mapp')",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(visits, 3);
    assert_eq!(uniques, 2);

    let servers = body_json(
        app::build_router(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/v1/servers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let worker = servers["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["is_local"] == false)
        .unwrap()
        .clone();
    assert_eq!(worker["capacity"]["cpu_pct"], 25.0);
    assert_eq!(worker["capacity"]["mem_total_bytes"], 4096);
}

#[tokio::test]
async fn deployment_history_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let bin = write_health_server(dir.path());
    let id = create_app(&router, "happ", &bin, 9600).await;

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/orgs/default/apps/{id}/deployments"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let deps = body["deployments"].as_array().unwrap();
    assert_eq!(deps.len(), 1);
    let dep_id = deps[0]["id"].as_str().unwrap().to_string();
    assert!(deps[0]["artifact_hash"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));

    let resp = router
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/orgs/default/deployments/{dep_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert!(body["deployment"]["log"].is_string());
}

#[tokio::test]
async fn env_crud_does_not_leak_values() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let id = create_app(&router, "eapp", "/usr/bin/true", 9700).await;

    // invalid key
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/orgs/default/apps/{id}/env/1BAD"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"value": "x"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // set (fresh key → 201)
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/orgs/default/apps/{id}/env/API_KEY"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"value": "secret123"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // replace (existing key → 204)
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/orgs/default/apps/{id}/env/API_KEY"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"value": "secret456"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // list returns the key but never the value
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/orgs/default/apps/{id}/env"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["env"][0]["key"], "API_KEY");
    let text = body.to_string();
    assert!(!text.contains("secret123"));

    // delete
    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/orgs/default/apps/{id}/env/API_KEY"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn edge_routes_lists_apps_and_rejects_bad_token() {
    use crate::grpc::pb::EdgeRoutesRequest;

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());

    let payload = json!({
        "name": "edgeapp", "binary_path": "/usr/bin/true", "port": 9900, "domain": "app.test"
    });
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    for token in ["bad", "test-join", ""] {
        let err = crate::grpc::edge_routes(
            &state,
            EdgeRoutesRequest {
                token: token.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated, "{token}");
    }

    let resp = crate::grpc::edge_routes(
        &state,
        EdgeRoutesRequest {
            token: "test-edge".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(resp
        .routes
        .iter()
        .any(|r| r.host == "app.test" && r.address == "127.0.0.1" && r.port == 9900));
}

/// A routed app with an alias, as if deployed.
async fn edge_app(state: &AppState) -> String {
    let router = app::build_router(state.clone());
    let resp = post_json(
        router,
        "/api/v1/orgs/default/apps",
        json!({"name": "shop", "binary_path": "/usr/bin/true", "port": 9901, "domain": "shop.test"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    sqlx::query("INSERT INTO domains (id, application_id, domain) VALUES ('al', ?, 'Alias.test')")
        .bind(&id)
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE applications SET status = 'running', desired_state = 'running'")
        .execute(&state.pool)
        .await
        .unwrap();
    id
}

async fn ask_as_edge(
    state: &AppState,
    known_version: &str,
    wait_seconds: u32,
) -> crate::grpc::pb::EdgeRoutesResponse {
    let req = crate::grpc::pb::EdgeRoutesRequest {
        token: "test-edge".into(),
        known_version: known_version.into(),
        wait_seconds,
    };
    crate::grpc::edge_routes(state, req).await.unwrap()
}

#[tokio::test]
async fn edge_learns_which_hosts_are_parked() {
    use crate::grpc::pb::EdgeParked;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    edge_app(&state).await;
    for (change, want) in [
        ("status = 'running'", EdgeParked::None),
        ("status = 'unhealthy'", EdgeParked::Unhealthy),
        ("maintenance = 1", EdgeParked::Maintenance),
        (
            "maintenance = 0, desired_state = 'stopped'",
            EdgeParked::Stopped,
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE applications SET {change}"
        )))
        .execute(&state.pool)
        .await
        .unwrap();
        let routes = ask_as_edge(&state, "", 0).await.routes;
        for host in ["shop.test", "alias.test"] {
            let route = routes.iter().find(|r| r.host == host).unwrap();
            assert_eq!(route.parked(), want, "{host}: {change}");
            // For edges that do not know `parked`.
            assert_eq!(route.port, 9901);
        }
    }
}

#[tokio::test]
async fn edge_waits_until_routes_change() {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    edge_app(&state).await;
    let first = ask_as_edge(&state, "", 30).await;

    let start = Instant::now();
    let same = ask_as_edge(&state, &first.version, 1).await;
    assert_eq!(same.version, first.version);
    assert!(start.elapsed() >= Duration::from_secs(1));

    // As a deploy by another process leaves it.
    let pool = state.pool.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        sqlx::query("UPDATE applications SET active_port = 19901")
            .execute(&pool)
            .await
            .unwrap();
    });
    let start = Instant::now();
    let next = ask_as_edge(&state, &first.version, 30).await;
    assert_ne!(next.version, first.version);
    assert!(next.routes.iter().all(|r| r.port == 19901));
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn edge_certs_serves_cert_material() {
    use crate::grpc::pb::EdgeCertsRequest;

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());

    let payload = json!({
        "name": "capp", "binary_path": "/usr/bin/true", "port": 9910, "domain": "x.test"
    });
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    sqlx::query(
        "INSERT INTO domains (id, application_id, domain) \
         SELECT 'al', id, 'Also.test' FROM applications",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let alias_dir = dir.path().join("certs/also.test");
    std::fs::create_dir_all(&alias_dir).unwrap();
    std::fs::write(alias_dir.join("fullchain.pem"), b"ALIASCHAIN").unwrap();
    std::fs::write(alias_dir.join("privkey.pem"), b"ALIASKEY").unwrap();
    let cert_dir = dir.path().join("certs/x.test");
    std::fs::create_dir_all(&cert_dir).unwrap();
    std::fs::write(cert_dir.join("fullchain.pem"), b"FULLCHAIN").unwrap();
    std::fs::write(cert_dir.join("privkey.pem"), b"PRIVKEY").unwrap();

    // The agent join token must never unlock private keys.
    for token in ["bad", "test-join"] {
        let err = crate::grpc::edge_certs(
            &state,
            EdgeCertsRequest {
                token: token.into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated, "{token}");
    }

    let resp = crate::grpc::edge_certs(
        &state,
        EdgeCertsRequest {
            token: "test-edge".into(),
        },
    )
    .await
    .unwrap();
    let cert = resp.certs.iter().find(|c| c.host == "x.test").unwrap();
    assert_eq!(cert.fullchain_pem, b"FULLCHAIN");
    assert_eq!(cert.privkey_pem, b"PRIVKEY");
    let alias = resp.certs.iter().find(|c| c.host == "also.test").unwrap();
    assert_eq!(alias.privkey_pem, b"ALIASKEY");
}

#[tokio::test]
async fn update_app_patches_fields() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let id = create_app(&router, "uapp", "/usr/bin/true", 9800).await;

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "port": 9801,
                        "domain": "u.test",
                        "runtime": "systemd",
                        "mem_limit_mb": 256,
                        "cpu_quota_pct": 50
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["application"]["port"], 9801);
    assert_eq!(body["application"]["domain"], "u.test");
    assert_eq!(body["application"]["mem_limit_mb"], 256);
    assert_eq!(body["application"]["cpu_quota_pct"], 50);

    // Omitted nullable fields preserve their current values.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"domain": "u.test"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["application"]["mem_limit_mb"], 256);
    assert_eq!(body["application"]["cpu_quota_pct"], 50);

    // Explicit null clears both limits to unlimited.
    let resp = router
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"mem_limit_mb": null, "cpu_quota_pct": null}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert!(body["application"]["mem_limit_mb"].is_null());
    assert!(body["application"]["cpu_quota_pct"].is_null());
}

#[tokio::test]
async fn stop_reports_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let id = create_app(&router, "sapp", "/usr/bin/true", 9810).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/stop"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["state"], "stopped");
}

#[tokio::test]
async fn rollback_to_explicit_build() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let bin = write_health_server(dir.path());
    let id = create_app(&router, "rbapp", &bin, 9820).await;

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let hash = body_json(resp).await["artifact_hash"]
        .as_str()
        .unwrap()
        .to_string();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/rollback"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "artifact_hash": hash }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["rolled_back_to"], hash);
}

#[tokio::test]
async fn domains_crud() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let id = create_app(&router, "dapp2", "/usr/bin/true", 9830).await;

    // invalid domain
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/domains"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"domain": "bad"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // add
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/domains"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"domain": "WWW.Example.COM"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(body_json(resp).await["domain"]["domain"], "www.example.com");

    // list
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/orgs/default/apps/{id}/domains"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        body_json(resp).await["domains"].as_array().unwrap().len(),
        1
    );

    // delete
    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/v1/orgs/default/apps/{id}/domains/www.example.com"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn logout_clears_session_cookie_with_path() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/logout")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let set_cookie = resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.contains("turaes_session="), "{set_cookie}");
    assert!(set_cookie.contains("Path=/"), "{set_cookie}");
}

#[tokio::test]
async fn callback_error_redirects_to_login() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/auth/callback?error=access_denied&error_description=denied")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let location = resp
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(location.starts_with("/?login_error="), "{location}");
}

#[tokio::test]
async fn deploy_uses_blue_green_slots() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let bin = write_health_server(dir.path());
    let id = create_app(&router, "bgapp", &bin, 9250).await;

    let deploy = || {
        router.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .body(Body::empty())
                .unwrap(),
        )
    };

    // First deploy -> slot A (base port).
    let resp = deploy().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let app = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/orgs/default/apps/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(app["application"]["active_port"], 9250);

    // Second deploy -> slot B (base + slot_offset = 1000).
    let resp = deploy().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let app = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/orgs/default/apps/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(app["application"]["active_port"], 10250);
}

#[tokio::test]
async fn deploy_health_failure_keeps_previous() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    // /usr/bin/true exits immediately and serves no health endpoint.
    let id = create_app(&router, "badapp", "/usr/bin/true", 9260).await;

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(!resp.status().is_success());

    let app = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/orgs/default/apps/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(app["application"]["status"], "failed");
    assert!(app["application"]["active_port"].is_null());
}

#[tokio::test]
async fn failed_redeploy_preserves_the_serving_slot_status() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let binary = write_health_server(dir.path());
    let id = create_app(&router, "keepapp", &binary, 9261).await;

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let active_before: i64 =
        sqlx::query_scalar("SELECT active_port FROM applications WHERE id = ?")
            .bind(&id)
            .fetch_one(&state.pool)
            .await
            .unwrap();

    // Replace the source with a process that exits instead of serving health.
    sqlx::query("UPDATE applications SET binary_path = '/usr/bin/true' WHERE id = ?")
        .bind(&id)
        .execute(&state.pool)
        .await
        .unwrap();
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(!resp.status().is_success());

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let application = body_json(resp).await["application"].clone();
    assert_eq!(application["status"], "running");
    assert_eq!(application["active_port"], active_before);

    let app: turaes_core::models::Application =
        sqlx::query_as("SELECT * FROM applications WHERE id = ?")
            .bind(&id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    let runtime = crate::deploy::runtime_for(&state.cfg, &app.runtime);
    runtime
        .stop(&crate::deploy::active_spec(&state.cfg, &app))
        .await
        .unwrap();
}

#[tokio::test]
async fn invalid_name_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let payload = json!({"name": "Bad Name", "binary_path": "/bin/true", "port": 1});
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(resp).await;
    assert_eq!(body["field"], "name");
    assert_eq!(body["code"], "bad_request");
}

#[tokio::test]
async fn invalid_primary_domain_is_rejected_on_its_field() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let payload = json!({
        "name": "badomain",
        "binary_path": "/bin/true",
        "port": 9370,
        "domain": "not a hostname",
    });
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body_json(resp).await["field"], "domain");
}

#[tokio::test]
async fn tenancy_schema_backfills_default_org() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let pool = state.pool.clone();

    // The seeded organization exists and is the backfill target.
    let slug: String = sqlx::query_scalar("SELECT slug FROM organizations WHERE id = 'default'")
        .fetch_one(&pool)
        .await
        .expect("default org seeded");
    assert_eq!(slug, "default");

    // New applications are tenant-scoped to the default org.
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port) VALUES ('a1', 'demo', '/bin/true', 9000)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let org_id: String = sqlx::query_scalar("SELECT org_id FROM applications WHERE id = 'a1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(org_id, "default");

    // The tenancy tables accept the expected shapes.
    sqlx::query("INSERT INTO users (id, github_id, login) VALUES ('u1', 5284227, 'maulanasly')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO memberships (id, org_id, user_id, role) VALUES ('m1', 'default', 'u1', 'owner')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO api_tokens (id, org_id, user_id, name, token_hash, scopes) \
         VALUES ('t1', 'default', 'u1', 'ci', 'hash1', 'deploy')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO audit_log (id, org_id, actor_user_id, application_id, action) \
         VALUES ('l1', 'default', 'u1', 'a1', 'app.deploy')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let role: String = sqlx::query_scalar("SELECT role FROM memberships WHERE id = 'm1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(role, "owner");
    let action: String = sqlx::query_scalar("SELECT action FROM audit_log WHERE id = 'l1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(action, "app.deploy");
}

#[tokio::test]
async fn me_returns_resolved_principal_with_org_role() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());

    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/me")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(body["login"], "dev");
    assert_eq!(body["orgs"][0]["slug"], "default");
    assert_eq!(body["orgs"][0]["role"], "owner");

    // A second distinct user bootstraps as viewer, not owner.
    let second = crate::authz::resolve(&state, 12345, "second", None)
        .await
        .unwrap();
    assert_eq!(second.role_in("default"), Some(crate::authz::Role::Viewer));
    assert!(second
        .require("default", crate::authz::Role::Viewer)
        .is_ok());
    assert!(second
        .require("default", crate::authz::Role::Developer)
        .is_err());
}

#[tokio::test]
async fn cross_org_apps_are_invisible() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ('other', 'other', 'Other')")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO applications (id, org_id, name, binary_path, port) \
         VALUES ('x1', 'other', 'otherapp', '/bin/true', 9500)",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    // Another org's app is not listed and not fetchable (404, not 403).
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/default/apps")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(body["applications"]
        .as_array()
        .unwrap()
        .iter()
        .all(|a| a["id"] != "x1"));

    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/orgs/default/apps/x1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // An org the caller is not a member of is indistinguishable from
    // an unknown org (both 404, so slugs cannot be enumerated)...
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/orgs/other/apps")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // ...while an unknown org is not found.
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/orgs/nope/apps")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn duplicate_and_paired_ports_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let mk = |name: &str, port: u16| {
        let payload = json!({"name": name, "binary_path": "/bin/true", "port": port});
        Request::builder()
            .method("POST")
            .uri("/api/v1/orgs/default/apps")
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap()
    };
    let resp = router.oneshot(mk("papp", 9100)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Same port clashes.
    let router = test_router(dir.path()).await;
    let resp = router.oneshot(mk("qapp", 9100)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["field"], "port");
    assert_eq!(body["code"], "conflict");

    // The blue/green pair port (slot_offset is 1000 in tests) clashes too.
    let router = test_router(dir.path()).await;
    let resp = router.oneshot(mk("rapp", 10100)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn role_floors_gate_org_access() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    // Bootstrap the owner first so the subject below lands as viewer.
    crate::authz::resolve(&state, 0, "dev", Some("Dev mode"))
        .await
        .unwrap();
    let viewer = crate::authz::resolve(&state, 777001, "floored", None)
        .await
        .unwrap();
    assert_eq!(viewer.role_in("default"), Some(crate::authz::Role::Viewer));
    // Viewers may read but not administer or operate the fleet.
    crate::authz::authorize_org(&state, &viewer, "default", crate::authz::Role::Viewer)
        .await
        .unwrap();
    let err = crate::authz::authorize_org(&state, &viewer, "default", crate::authz::Role::Admin)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("forbidden"));
    assert!(crate::authz::require_operator(&viewer).is_err());
}

#[tokio::test]
async fn audit_records_mutations_without_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;

    let payload = json!({"name": "auditapp", "binary_path": "/bin/true", "port": 9200});
    let created = body_json(
        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let id = created["application"]["id"].as_str().unwrap().to_string();

    let router = test_router(dir.path()).await;
    let secret = "super-secret-value";
    let resp = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/orgs/default/apps/{id}/env/API_KEY"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"value": secret}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let router = test_router(dir.path()).await;
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/orgs/default/audit?app={id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let rows = body["audit"].as_array().unwrap();
    let actions: Vec<&str> = rows.iter().map(|r| r["action"].as_str().unwrap()).collect();
    assert!(actions.contains(&"app.create"));
    assert!(actions.contains(&"env.set"));
    // Actor attribution resolves to the dev login.
    assert!(rows.iter().all(|r| r["actor_login"] == "dev"));
    // The secret value never lands in the audit trail.
    let dump = serde_json::to_string(rows).unwrap();
    assert!(!dump.contains(secret));
    let env_row = rows.iter().find(|r| r["action"] == "env.set").unwrap();
    assert!(env_row["metadata"].as_str().unwrap().contains("API_KEY"));
}

#[tokio::test]
async fn audit_is_org_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ('other', 'other', 'Other')")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO audit_log (id, org_id, action) VALUES ('lx', 'other', 'app.create')")
        .execute(&state.pool)
        .await
        .unwrap();

    // The other org's rows are invisible from default...
    let router = app::build_router(state.clone());
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/default/audit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(body["audit"].as_array().unwrap().is_empty());

    // ...and the other org itself is indistinguishable from unknown.
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/orgs/other/audit")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

async fn mint_token(router: axum::Router, scopes: &str) -> (String, String) {
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/tokens")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"name": format!("ci-{scopes}"), "scopes": scopes}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(body["token"]["scopes"], scopes);
    // The hash is never serialized; the plaintext is returned exactly once.
    assert!(body["token"].get("token_hash").is_none());
    let plaintext = body["plaintext"].as_str().unwrap().to_string();
    assert!(plaintext.starts_with("turaes_"));
    (body["token"]["id"].as_str().unwrap().to_string(), plaintext)
}

fn bearer(uri: &str, plaintext: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("authorization", format!("Bearer {plaintext}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn token_lifecycle_and_scope_floors() {
    let dir = tempfile::tempdir().unwrap();
    let (_, read_token) = mint_token(test_router(dir.path()).await, "read").await;
    let (_, deploy_token) = mint_token(test_router(dir.path()).await, "deploy").await;

    // Read scope: lists fine, creating is forbidden, fleet is forbidden.
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(bearer("/api/v1/orgs/default/apps", &read_token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(bearer("/api/v1/orgs/default/apps/nope/stop", &read_token))
        .await
        .unwrap();
    // Wrong method for the stop path (GET vs POST) aside, authz runs first.
    assert!(
        resp.status() == StatusCode::FORBIDDEN || resp.status() == StatusCode::METHOD_NOT_ALLOWED
    );
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(bearer("/api/v1/servers", &read_token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Deploy scope passes the developer floor (404: the app itself is missing).
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps/nope/stop")
                .header("authorization", format!("Bearer {deploy_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Revocation kills the token.
    let (id, _) = mint_token(test_router(dir.path()).await, "read").await;
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/orgs/default/tokens/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // A revoked token's plaintext no longer authenticates (mint a fresh one
    // and revoke it to capture the plaintext before it dies).
    let (rid, rplain) = mint_token(test_router(dir.path()).await, "read").await;
    let router = test_router(dir.path()).await;
    router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/orgs/default/tokens/{rid}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(bearer("/api/v1/orgs/default/apps", &rplain))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn token_rejects_unknown_and_cross_org() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let (_, token) = mint_token(app::build_router(state.clone()), "admin").await;

    // Unknown tokens are unauthorized.
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(bearer("/api/v1/orgs/default/apps", "bogus"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // A token is bound to its org: another org reads as unknown.
    sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ('other', 'other', 'Other')")
        .execute(&state.pool)
        .await
        .unwrap();
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(bearer("/api/v1/orgs/other/apps", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Invalid scopes are rejected at mint time.
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/tokens")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name": "x", "scopes": "owner"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

async fn post_json(
    router: axum::Router,
    uri: &str,
    payload: serde_json::Value,
) -> axum::response::Response {
    router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn org_create_and_membership_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;

    let resp = post_json(
        app::build_router(state.clone()),
        "/api/v1/orgs",
        json!({"slug": "acme", "name": "Acme"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Duplicate slugs conflict; malformed slugs are rejected.
    let router = app::build_router(state.clone());
    let resp = post_json(router, "/api/v1/orgs", json!({"slug": "acme"})).await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let router = app::build_router(state.clone());
    let resp = post_json(router, "/api/v1/orgs", json!({"slug": "Bad Slug!"})).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // The creator is the founding owner.
    let router = app::build_router(state.clone());
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/acme/members")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let members = body["members"].as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["login"], "dev");
    assert_eq!(members[0]["role"], "owner");
    let dev_uid = members[0]["user_id"].as_str().unwrap().to_string();

    // Invite by raw GitHub id, then re-invite conflicts.
    let router = app::build_router(state.clone());
    let resp = post_json(
        router,
        "/api/v1/orgs/acme/members",
        json!({"github_id": 424242, "role": "developer"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let router = app::build_router(state.clone());
    let resp = post_json(
        router,
        "/api/v1/orgs/acme/members",
        json!({"github_id": 424242}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // Promote, then the sole-owner guards engage.
    // (PATCH needs a member id; fetch it from the roster.)
    let router = app::build_router(state.clone());
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/acme/members")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let other = body["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["login"] != "dev")
        .unwrap();
    let other_uid = other["user_id"].as_str().unwrap().to_string();

    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/acme/members/{other_uid}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"role": "admin"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Removing the sole owner is refused...
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/orgs/acme/members/{dev_uid}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // ...until a second owner exists.
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/acme/members/{other_uid}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"role": "owner"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/orgs/acme/members/{dev_uid}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Removed members lose access entirely (unknown org, not a guard trip).
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/acme/members/{other_uid}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"role": "viewer"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // The sole-owner demote guard trips where the caller is still a member.
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/default/members/{dev_uid}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"role": "viewer"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn member_management_requires_owner() {
    let dir = tempfile::tempdir().unwrap();
    let (_, read_token) = mint_token(test_router(dir.path()).await, "read").await;

    // Viewers may see the roster but not change it.
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(bearer("/api/v1/orgs/default/members", &read_token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/members")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {read_token}"))
                .body(Body::from(json!({"github_id": 111}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn secrets_reseal_migrates_legacy_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port) \
         VALUES ('s1', 'sres', '/bin/true', 9300)",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let legacy = state.secrets.seal_legacy("old-value").unwrap();
    let current = state.secrets.seal("new-value").unwrap();
    sqlx::query(
        "INSERT INTO env_vars (id, application_id, key, value_enc) VALUES ('e1', 's1', 'A', ?)",
    )
    .bind(&legacy)
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO env_vars (id, application_id, key, value_enc) VALUES ('e2', 's1', 'B', ?)",
    )
    .bind(&current)
    .execute(&state.pool)
    .await
    .unwrap();

    let (up, total, ssh_up, ssh_total) = crate::secrets::reseal(&state).await.unwrap();
    assert_eq!((up, total), (1, 2));
    assert_eq!((ssh_up, ssh_total), (0, 0));

    // Values intact and everything is v1 now; a second run is a no-op.
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value_enc FROM env_vars ORDER BY key")
            .fetch_all(&state.pool)
            .await
            .unwrap();
    for (key, sealed) in &rows {
        assert!(!turaes_core::crypto::SecretBox::is_legacy_format(sealed));
        let want = if key == "A" { "old-value" } else { "new-value" };
        assert_eq!(state.secrets.open(sealed).unwrap(), want);
    }
    let (up2, _, _, _) = crate::secrets::reseal(&state).await.unwrap();
    assert_eq!(up2, 0);

    // The run itself is audited.
    let action: String = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE action = 'secrets.reseal' ORDER BY rowid DESC LIMIT 1",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(action, "secrets.reseal");
}

#[tokio::test]
async fn security_headers_are_present() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let headers = resp.headers();
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["x-frame-options"], "DENY");
    assert_eq!(headers["referrer-policy"], "same-origin");
    // The test origin is http://localhost, which counts as secure.
    assert_eq!(headers["strict-transport-security"], "max-age=31536000");
}

#[tokio::test]
async fn csrf_blocks_cookie_mutations_without_json() {
    let dir = tempfile::tempdir().unwrap();
    // A cross-site form POST carries cookies but no JSON content type.
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("cookie", "turaes_session=junk")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // The same request as a real API call (JSON content type) passes CSRF and
    // reaches the handler (the dev bypass authenticates in tests).
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("cookie", "turaes_session=junk")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name": "csrfapp", "binary_path": "/bin/true", "port": 9400})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}

/// What a button of the dashboard sends when it has nothing to say: a cookie,
/// the JSON label and no body. No handler may trip over the empty body.
#[tokio::test]
async fn signed_in_changes_without_a_body_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let app = "/api/v1/orgs/default/apps/none";
    for (method, uri) in [
        ("POST", format!("{app}/deploy")),
        ("POST", format!("{app}/rollback")),
        ("POST", format!("{app}/stop")),
        ("POST", format!("{app}/start")),
        ("POST", format!("{app}/restart")),
        ("POST", format!("{app}/backups/run")),
        ("POST", format!("{app}/web/retry")),
        ("DELETE", app.to_string()),
        ("DELETE", format!("{app}/builds")),
        ("DELETE", format!("{app}/backups")),
        ("DELETE", format!("{app}/web")),
        ("DELETE", format!("{app}/domains/a.example.com")),
        ("DELETE", format!("{app}/env/KEY")),
        ("DELETE", "/api/v1/orgs/default/tokens/none".into()),
        ("DELETE", "/api/v1/orgs/default/members/none".into()),
        ("DELETE", "/api/v1/servers/none".into()),
        ("POST", "/api/v1/servers/none/validate".into()),
        ("POST", "/api/v1/servers/none/bootstrap".into()),
        ("POST", "/api/v1/orgs/default/alerts/none/resolve".into()),
    ] {
        let resp = crate::app::build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header("cookie", "turaes_session=junk")
                    .header("content-type", "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {uri}");
    }
}

#[tokio::test]
async fn limits_stored_and_validated() {
    let dir = tempfile::tempdir().unwrap();
    // systemd runtime accepts limits.
    let router = test_router(dir.path()).await;
    let payload = json!({
        "name": "limited", "binary_path": "/bin/true", "port": 9500,
        "runtime": "systemd", "mem_limit_mb": 256, "cpu_quota_pct": 50,
    });
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(body["application"]["mem_limit_mb"], 256);
    assert_eq!(body["application"]["cpu_quota_pct"], 50);

    // Out-of-range values are rejected.
    for (bad, field) in [
        (
            json!({"name": "b1", "binary_path": "/bin/true", "port": 9501, "mem_limit_mb": 8}),
            "mem_limit_mb",
        ),
        (
            json!({"name": "b2", "binary_path": "/bin/true", "port": 9502, "cpu_quota_pct": 0}),
            "cpu_quota_pct",
        ),
    ] {
        let router = test_router(dir.path()).await;
        let resp = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(bad.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_json(resp).await["field"], field);
    }

    // The proc runtime cannot confine: limits with it are rejected, not
    // silently ignored (tests default to the proc driver).
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(
                    Body::from(
                        json!({"name": "b3", "binary_path": "/bin/true", "port": 9503, "mem_limit_mb": 256})
                            .to_string(),
                    ),
                )
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body_json(resp).await["field"], "runtime");
}

#[tokio::test]
async fn quota_enforcement() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let mk = |name: &str, port: u16, extra: serde_json::Value| {
        let mut payload = json!({"name": name, "binary_path": "/bin/true", "port": port});
        for (k, v) in extra.as_object().unwrap() {
            payload[k] = v.clone();
        }
        Request::builder()
            .method("POST")
            .uri("/api/v1/orgs/default/apps")
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap()
    };

    // Cap the org at one app.
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/orgs/default/quota")
                .header("content-type", "application/json")
                .body(Body::from(json!({"max_apps": 1}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let router = app::build_router(state.clone());
    let resp = router.oneshot(mk("q1", 9510, json!({}))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let router = app::build_router(state.clone());
    let resp = router.oneshot(mk("q2", 9511, json!({}))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // Memory budget: a 256MB app does not fit in 100MB, but an unlimited
    // app consumes no budget (it still counts toward max_apps, raised first).
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/orgs/default/quota")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"max_apps": 20, "max_mem_mb": 100}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(mk(
            "q3",
            9512,
            json!({"runtime": "systemd", "mem_limit_mb": 256}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // Hostname budget: zero means no new claims.
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/orgs/default/quota")
                .header("content-type", "application/json")
                .body(Body::from(json!({"max_domains": 0}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let app_id: String = sqlx::query_scalar("SELECT id FROM applications WHERE name = 'q1'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{app_id}/domains"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"domain": "blocked.example.com"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn quota_get_reports_usage() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "name": "usageapp", "binary_path": "/bin/true", "port": 9520,
                        "runtime": "systemd", "mem_limit_mb": 128,
                        "domain": "usage.example.com",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let router = app::build_router(state.clone());
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/default/quota")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(body["usage"]["apps"], 1);
    assert_eq!(body["usage"]["mem_mb"], 128);
    assert_eq!(body["usage"]["domains"], 1);
    assert!(body["quota"]["max_apps"].as_i64().unwrap() >= 1);
}

fn age_file(path: &std::path::Path, hours_ago: u64) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(hours_ago * 3600);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

#[tokio::test]
async fn artifact_gc_keeps_referenced_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let live_hex = sha256_hex(b"live");
    let orphan_hex = sha256_hex(b"orphan");
    state
        .artifacts
        .store_bytes(&format!("sha256:{live_hex}"), b"live")
        .await
        .unwrap();
    let orphan = state
        .artifacts
        .store_bytes(&format!("sha256:{orphan_hex}"), b"orphan")
        .await
        .unwrap();
    // Only blobs older than the grace period are collectible.
    age_file(&orphan, 2);

    // A stale crashed upload is swept; a fresh one is spared.
    let sha_dir = state.artifacts.root().join("sha256");
    std::fs::write(sha_dir.join(".tmp-stale"), b"x").unwrap();
    age_file(&sha_dir.join(".tmp-stale"), 2);
    std::fs::write(sha_dir.join(".tmp-fresh"), b"x").unwrap();

    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port) VALUES ('g1', 'gcapp', '/bin/true', 9600)",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash) VALUES ('gd', 'g1', 'running', ?)",
    )
    .bind(format!("sha256:{live_hex}"))
    .execute(&state.pool)
    .await
    .unwrap();

    // Dry run changes nothing.
    let dry = crate::gc::collect_artifacts(&state, true).await.unwrap();
    assert_eq!(dry.blobs_removed, 1);
    assert_eq!(dry.tmps_swept, 1);
    assert_eq!(dry.blobs_kept, 1);
    assert!(orphan.is_file());

    let report = crate::gc::collect_artifacts(&state, false).await.unwrap();
    assert_eq!(report.blobs_removed, 1);
    assert!(report.bytes_freed > 0);
    assert_eq!(report.tmps_swept, 1);
    assert!(!orphan.is_file());
    assert!(!sha_dir.join(".tmp-stale").exists());
    assert!(sha_dir.join(".tmp-fresh").is_file());
    assert!(state.artifacts.has(&format!("sha256:{live_hex}")));

    // The collection itself is audited.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'artifacts.gc'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn alerts_fire_and_resolve_for_unhealthy_app() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port, status) \
         VALUES ('al1', 'alertapp', '/bin/true', 9700, 'unhealthy')",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    crate::alerts::evaluate(&state).await;
    let body = body_json(
        app::build_router(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/default/alerts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let rows = body["alerts"].as_array().unwrap();
    let unl = rows.iter().find(|r| r["kind"] == "app.unhealthy").unwrap();
    assert_eq!(unl["subject"], "alertapp is unhealthy");
    assert!(unl["notified_at"].is_null());

    // Evaluation is idempotent: no duplicate firing rows.
    crate::alerts::evaluate(&state).await;
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM alerts WHERE kind = 'app.unhealthy' AND status = 'firing'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(n, 1);

    // Recovery resolves; history is queryable.
    sqlx::query("UPDATE applications SET status = 'running' WHERE id = 'al1'")
        .execute(&state.pool)
        .await
        .unwrap();
    crate::alerts::evaluate(&state).await;
    let router = app::build_router(state.clone());
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/default/alerts?status=resolved")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(body["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["kind"] == "app.unhealthy"));
}

#[tokio::test]
async fn alerts_fire_for_failed_deploy_until_superseded() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port, status) \
         VALUES ('al2', 'failapp', '/bin/true', 9701, 'failed')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, finished_at) \
         VALUES ('fd1', 'al2', 'failed', datetime('now'))",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    crate::alerts::evaluate(&state).await;
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM alerts WHERE kind = 'deploy.failed' AND status = 'firing'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(n, 1);

    // A newer success resolves it.
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, finished_at) \
         VALUES ('ok1', 'al2', 'running', datetime('now'))",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    crate::alerts::evaluate(&state).await;
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM alerts WHERE kind = 'deploy.failed' AND status = 'firing'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn alerts_backup_stale_resolves_on_fresh_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;

    // Empty backup dir: platform alert fires (visible to org admins).
    crate::alerts::evaluate(&state).await;
    let router = app::build_router(state.clone());
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/default/alerts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let stale = body["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "backup.stale")
        .unwrap()
        .clone();
    assert_eq!(stale["severity"], "critical");
    assert!(stale["org_id"].is_null());

    // A fresh snapshot resolves it.
    let backup_dir = dir.path().join("backups");
    std::fs::create_dir_all(&backup_dir).unwrap();
    std::fs::write(backup_dir.join("turaes-test.db"), b"fake").unwrap();
    crate::alerts::evaluate(&state).await;
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM alerts WHERE kind = 'backup.stale' AND status = 'firing'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(n, 0);

    // Manual resolve of a still-firing alert works and is audited.
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port, status) \
         VALUES ('al3', 'ackapp', '/bin/true', 9702, 'unhealthy')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    crate::alerts::evaluate(&state).await;
    let id: String = sqlx::query_scalar(
        "SELECT id FROM alerts WHERE kind = 'app.unhealthy' AND status = 'firing'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/alerts/{id}/resolve"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'alert.resolve'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(n, 1);

    // Resolving twice is a 404 (nothing firing under that id).
    let router = app::build_router(state.clone());
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/alerts/{id}/resolve"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn cli_org_scoping_and_remove() {
    use crate::cli::AppCommand;

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;

    // Unknown orgs are rejected, not silently defaulted.
    let err = crate::commands::run(&state, AppCommand::List, Some("nope"), false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unknown organization"));

    // Add + show + remove round-trip inside the default org.
    crate::commands::run(
        &state,
        AppCommand::Add {
            name: "cliapp".into(),
            binary: Some("/bin/true".into()),
            command: None,
            workdir: None,
            publish_dir: None,
            kind: "service".into(),
            port: Some(9800),
            domain: None,
            health: "/health".into(),
            metrics: "/metrics".into(),
            runtime: "proc".into(),
            args: None,
        },
        Some("default"),
        false,
    )
    .await
    .unwrap();
    crate::commands::run(
        &state,
        AppCommand::Show {
            name: "cliapp".into(),
        },
        Some("default"),
        true,
    )
    .await
    .unwrap();

    // A second org cannot see the app by name.
    sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ('other', 'other', 'Other')")
        .execute(&state.pool)
        .await
        .unwrap();
    let err = crate::commands::run(
        &state,
        AppCommand::Show {
            name: "cliapp".into(),
        },
        Some("other"),
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("no application named"));

    crate::commands::run(
        &state,
        AppCommand::Remove {
            name: "cliapp".into(),
        },
        Some("default"),
        false,
    )
    .await
    .unwrap();
    let err = crate::commands::run(
        &state,
        AppCommand::Show {
            name: "cliapp".into(),
        },
        Some("default"),
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("no application named"));
}

#[tokio::test]
async fn doctor_passes_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}/test.db?mode=rwc", dir.path().display());
    let cfg = test_config(dir.path(), &url);
    crate::doctor(&cfg, true).await.unwrap();

    let mut bad = test_config(dir.path(), &url);
    bad.database.url = "sqlite:///proc/definitely-not-here/t.db?mode=rwc".into();
    assert!(crate::doctor(&bad, true).await.is_err());
}

#[tokio::test]
async fn errors_carry_stable_codes() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/orgs/default/apps/nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "not_found");
    assert!(body["detail"].as_str().unwrap().contains("nope"));

    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name": "Bad Name", "binary_path": "/bin/true", "port": 1}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "bad_request");
}

#[tokio::test]
async fn list_limit_caps_rows() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    for (name, port) in [("lim1", 9901), ("lim2", 9902), ("lim3", 9903)] {
        let payload = json!({"name": name, "binary_path": "/bin/true", "port": port});
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    let router = test_router(dir.path()).await;
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/default/apps?limit=2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(body["applications"].as_array().unwrap().len(), 2);

    // Absent limit still returns everything (dashboard behavior preserved).
    let router = test_router(dir.path()).await;
    let body = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/orgs/default/apps")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(body["applications"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn cli_secrets_set_unset_roundtrip() {
    use crate::cli::SecretsCommand;

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port) \
         VALUES ('sec1', 'secapp', '/bin/true', 9910)",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    crate::commands::run_secrets(
        &state,
        SecretsCommand::Set {
            app: "secapp".into(),
            key: "API_KEY".into(),
            value: Some("v1".into()),
        },
        Some("default"),
    )
    .await
    .unwrap();
    let sealed: String = sqlx::query_scalar(
        "SELECT value_enc FROM env_vars WHERE application_id = 'sec1' AND key = 'API_KEY'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(state.secrets.open(&sealed).unwrap(), "v1");

    crate::commands::run_secrets(
        &state,
        SecretsCommand::Unset {
            app: "secapp".into(),
            key: "API_KEY".into(),
        },
        Some("default"),
    )
    .await
    .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM env_vars WHERE application_id = 'sec1'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // Unsetting again is a clean NotFound, not a silent no-op.
    let err = crate::commands::run_secrets(
        &state,
        SecretsCommand::Unset {
            app: "secapp".into(),
            key: "API_KEY".into(),
        },
        Some("default"),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("no secret"));
}

async fn apply_manifest(
    state: &AppState,
    org_id: &str,
    yaml: &str,
    base: &std::path::Path,
    dry_run: bool,
) -> turaes_core::Result<crate::apply::ApplyReport> {
    let manifest = turaes_core::manifest::AppManifest::parse(yaml).unwrap();
    crate::apply::apply_manifest(state, org_id, &manifest, base, dry_run).await
}

#[tokio::test]
async fn apply_creates_updates_and_dry_runs() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let yaml = r#"
name: yamlapp
binary: /bin/true
port: 9920
domain: yaml.example.com
aliases: [www.yaml.example.com]
env:
  LOG_LEVEL: info
"#;

    // Dry run first: nothing written.
    let report = apply_manifest(&state, "default", yaml, dir.path(), true)
        .await
        .unwrap();
    assert!(report.created);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM applications WHERE name = 'yamlapp'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // Real apply creates everything.
    let report = apply_manifest(&state, "default", yaml, dir.path(), false)
        .await
        .unwrap();
    assert!(report.created);
    let app: turaes_core::models::Application =
        sqlx::query_as("SELECT * FROM applications WHERE name = 'yamlapp'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(app.port, 9920);
    assert_eq!(app.kind, "service");
    let placements: i64 =
        sqlx::query_scalar("SELECT count(*) FROM app_servers WHERE application_id = ?")
            .bind(&app.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(placements, 1);
    let health_path: String =
        sqlx::query_scalar("SELECT path FROM health_checks WHERE application_id = ?")
            .bind(&app.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(health_path, "/health");
    let aliases: i64 = sqlx::query_scalar("SELECT count(*) FROM domains WHERE application_id = ?")
        .bind(&app.id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(aliases, 1);
    let env_val: String = sqlx::query_scalar(
        "SELECT value_enc FROM env_vars WHERE application_id = ? AND key = 'LOG_LEVEL'",
    )
    .bind(&app.id)
    .fetch_one(&state.pool)
    .await
    .map(|sealed: String| state.secrets.open(&sealed).unwrap())
    .unwrap();
    assert_eq!(env_val, "info");

    // Re-apply is a no-op.
    let report = apply_manifest(&state, "default", yaml, dir.path(), false)
        .await
        .unwrap();
    assert!(!report.created && report.changed.is_empty());

    // Port change shows up as a diff and sticks.
    let yaml2 = yaml.replace("port: 9920", "port: 9921");
    let report = apply_manifest(&state, "default", &yaml2, dir.path(), false)
        .await
        .unwrap();
    assert!(report.changed.contains(&"port".to_string()));
    let port: i64 = sqlx::query_scalar("SELECT port FROM applications WHERE name = 'yamlapp'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(port, 9921);
}

#[tokio::test]
async fn apply_aborts_on_missing_secret_and_prunes() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let yaml = r#"
name: secapp
binary: /bin/true
port: 9930
secrets: [DATABASE_URL]
"#;
    // First apply aborts on the missing secret — but leaves the shell app so
    // `secrets set` has something to attach to (retry completes it).
    let err = apply_manifest(&state, "default", yaml, dir.path(), false)
        .await
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("turaes secrets set secapp DATABASE_URL"));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM applications WHERE name = 'secapp'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);

    crate::commands::run_secrets(
        &state,
        crate::cli::SecretsCommand::Set {
            app: "secapp".into(),
            key: "DATABASE_URL".into(),
            value: Some("postgres://db".into()),
        },
        Some("default"),
    )
    .await
    .unwrap();
    let report = apply_manifest(&state, "default", yaml, dir.path(), false)
        .await
        .unwrap();
    assert!(!report.created);
    let stored: String = sqlx::query_scalar(
        "SELECT value_enc FROM env_vars WHERE key = 'DATABASE_URL' AND application_id = (SELECT id FROM applications WHERE name = 'secapp')",
    )
    .fetch_one(&state.pool)
    .await
    .map(|sealed: String| state.secrets.open(&sealed).unwrap())
    .unwrap();
    assert_eq!(stored, "postgres://db");

    // Prune check: add a stale key + alias outside the file, re-apply, gone.
    let app_id: String = sqlx::query_scalar("SELECT id FROM applications WHERE name = 'secapp'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO env_vars (id, application_id, key, value_enc) VALUES ('stale', ?, 'OLD_KEY', 'x')")
        .bind(&app_id)
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO domains (id, application_id, domain) VALUES ('stdom', ?, 'stale.example.com')",
    )
    .bind(&app_id)
    .execute(&state.pool)
    .await
    .unwrap();
    let report = apply_manifest(&state, "default", yaml, dir.path(), false)
        .await
        .unwrap();
    assert_eq!(report.pruned_env, 1);
    assert_eq!(report.pruned_aliases, 1);
    // ...while the declared secret survives.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM env_vars WHERE key = 'DATABASE_URL'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn api_rejects_kind_mismatches() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    // Worker with a port.
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name": "w1", "binary_path": "/bin/sleep", "port": 1, "kind": "worker"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Static without publish_dir.
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name": "s1", "port": 9941, "kind": "static"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // binary + command together (/usr/bin/true exists on macOS and Linux).
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(
                    Body::from(
                        json!({"name": "c1", "binary_path": "/usr/bin/true", "command": ["/usr/bin/true"], "port": 9942})
                            .to_string(),
                    ),
                )
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn preflight_collects_every_problem_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    // Occupy a port first (tests default to the proc driver, so the memory
    // limit below is also rejected: three independent problems).
    create_app(&router, "taken", "/bin/true", 9600).await;

    let payload = json!({
        "name": "Bad Name!",
        "binary_path": "/bin/true",
        "port": 9600,
        "mem_limit_mb": 256,
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps/preflight")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["ok"], false);
    let fields: Vec<&str> = body["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["field"].as_str().unwrap())
        .collect();
    assert!(
        fields.contains(&"name"),
        "expected a name error: {fields:?}"
    );
    assert!(
        fields.contains(&"port"),
        "expected a port error: {fields:?}"
    );
    assert!(
        fields.contains(&"runtime"),
        "expected a runtime error: {fields:?}"
    );
    assert_eq!(body["checks"]["port"], "fail");
    // A service without a domain warns instead of failing.
    let warnings = body["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w["field"] == "domain"),
        "expected a domain warning"
    );
}

#[tokio::test]
async fn preflight_edit_context_excludes_self() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let id = create_app(&router, "selfone", "/bin/true", 9610).await;

    // Previewing the unchanged port must not clash with itself.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps/preflight")
                .header("content-type", "application/json")
                .body(Body::from(json!({"app_id": id, "port": 9610}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["ok"], true);
    assert!(body["errors"].as_array().unwrap().is_empty());

    // ...but another app's port still clashes.
    create_app(&router, "selftwo", "/bin/true", 9611).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps/preflight")
                .header("content-type", "application/json")
                .body(Body::from(json!({"app_id": id, "port": 9611}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["ok"], false);
    assert_eq!(body["errors"][0]["field"], "port");
}

#[tokio::test]
async fn duplicate_primary_domain_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let mk = |name: &str, port: u16, domain: &str| {
        let payload =
            json!({"name": name, "binary_path": "/bin/true", "port": port, "domain": domain});
        Request::builder()
            .method("POST")
            .uri("/api/v1/orgs/default/apps")
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap()
    };
    let resp = router
        .clone()
        .oneshot(mk("domone", 9620, "d1.test"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = router.oneshot(mk("domtwo", 9621, "D1.TEST")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["field"], "domain");
    assert_eq!(body["code"], "conflict");
}

#[tokio::test]
async fn alias_conflicting_with_primary_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let mk = |name: &str, port: u16| {
        let payload = json!({"name": name, "binary_path": "/bin/true", "port": port});
        Request::builder()
            .method("POST")
            .uri("/api/v1/orgs/default/apps")
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap()
    };
    // App A owns the primary.
    let resp = router.clone().oneshot(mk("aliasone", 9630)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let a = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/default/apps/{a}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"domain": "shared.test"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // App B cannot take it as an alias.
    let resp = router.clone().oneshot(mk("aliastwo", 9631)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let b = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{b}/domains"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"domain": "shared.test"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["field"], "domain");

    // ...nor can A alias its own primary.
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{a}/domains"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"domain": "shared.test"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["field"], "domain");
}

#[tokio::test]
async fn lifecycle_stop_start_restart_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let bin = write_health_server(dir.path());
    let id = create_app(&router, "cycleapp", &bin, 9640).await;
    let act = |method: &str, path: String| {
        router.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let status_of = |router: &axum::Router| {
        let id = id.clone();
        router.clone().oneshot(
            Request::builder()
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
    };

    let resp = act("POST", format!("/api/v1/orgs/default/apps/{id}/deploy"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = act("POST", format!("/api/v1/orgs/default/apps/{id}/restart"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let app = body_json(status_of(&router).await.unwrap()).await;
    assert_eq!(app["application"]["status"], "running");

    let resp = act("POST", format!("/api/v1/orgs/default/apps/{id}/stop"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let app = body_json(status_of(&router).await.unwrap()).await;
    assert_eq!(app["application"]["status"], "stopped");

    let resp = act("POST", format!("/api/v1/orgs/default/apps/{id}/start"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let app = body_json(status_of(&router).await.unwrap()).await;
    assert_eq!(app["application"]["status"], "running");
}

#[tokio::test]
async fn worker_restart_reports_running() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let payload =
        json!({"name": "sleeprestart", "kind": "worker", "command": ["/bin/sleep", "60"]});
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    for action in ["deploy", "restart"] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/orgs/default/apps/{id}/{action}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "worker {action} failed");
    }
    let app = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/orgs/default/apps/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(app["application"]["status"], "running");

    // Park the sleeper so no stray process survives the test run.
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/stop"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn worker_settings_reject_web_only_fields() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name": "jobs", "binary_path": "/bin/sleep", "kind": "worker"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    for (uri, payload, field) in [
        (
            format!("/api/v1/orgs/default/apps/{id}"),
            json!({"domain": "jobs.example.test"}),
            "domain",
        ),
        (
            format!("/api/v1/orgs/default/apps/{id}"),
            json!({"metrics_path": "/metrics"}),
            "metrics_path",
        ),
        (
            format!("/api/v1/orgs/default/apps/{id}/domains"),
            json!({"domain": "jobs.example.test"}),
            "domain",
        ),
    ] {
        let method = if uri.ends_with("/domains") {
            "POST"
        } else {
            "PATCH"
        };
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body_json(resp).await["field"], field);
    }
}

#[tokio::test]
async fn command_app_rollback_returns_a_clear_field_error() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let payload = json!({
        "name": "argvapp",
        "command": ["/usr/bin/true"],
        "port": 9943,
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/rollback"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(resp).await;
    assert_eq!(body["field"], "command");
    assert!(body["detail"]
        .as_str()
        .unwrap()
        .contains("do not retain previous argv"));
}

#[tokio::test]
async fn static_rollback_rejects_unsupported_explicit_targets() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "name": "staticrollback",
                        "kind": "static",
                        "publish_dir": "/tmp/not-deployed",
                        "port": 9944
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/rollback"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"artifact_hash": "dir:old"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body_json(resp).await["field"], "artifact_hash");
}

#[tokio::test]
async fn worker_deploys_without_health_gate() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let yaml = r#"
name: sleeper
kind: worker
command: [/bin/sleep, "60"]
"#;
    let report = apply_manifest(&state, "default", yaml, dir.path(), false)
        .await
        .unwrap();
    assert!(report.created);
    let app: turaes_core::models::Application =
        sqlx::query_as("SELECT * FROM applications WHERE name = 'sleeper'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(app.port, 0);

    // Deploy: no health gate, slot cut over on clean start.
    let (dep_id, out) = crate::deploy::deploy_app(&state, &app).await.unwrap();
    assert_eq!(out.state, turaes_runtime::RunState::Running);
    let active: Option<i64> =
        sqlx::query_scalar("SELECT active_port FROM applications WHERE name = 'sleeper'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert!(active.is_some());

    // Cleanup the stray sleeper.
    let app: turaes_core::models::Application =
        sqlx::query_as("SELECT * FROM applications WHERE name = 'sleeper'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    let rt = crate::deploy::runtime_for(&state.cfg, "proc");
    let spec = crate::deploy::active_spec(&state.cfg, &app);
    rt.stop(&spec).await.unwrap();
    let _ = dep_id;
}

#[tokio::test]
async fn command_service_deploys_and_serves() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    // A $PORT-honoring HTTP server as an argv command (no shell involved).
    let script = dir.path().join("srv.py");
    std::fs::write(
        &script,
        "import http.server, os\nclass H(http.server.BaseHTTPRequestHandler):\n def do_GET(self):\n  self.send_response(200);self.end_headers();self.wfile.write(b'ok')\n def log_message(self, *a): pass\nhttp.server.HTTPServer(('127.0.0.1', int(os.environ['PORT'])), H).serve_forever()\n",
    )
    .unwrap();
    let python = std::env::var("PYTHON").unwrap_or_else(|_| "python3".into());
    let yaml = format!(
        "name: pysvc\ncommand: [{python:?}, {}]\nport: 9950\n",
        script.to_string_lossy()
    );
    let report = apply_manifest(&state, "default", &yaml, dir.path(), false)
        .await
        .unwrap();
    assert!(report.created);

    let app: turaes_core::models::Application =
        sqlx::query_as("SELECT * FROM applications WHERE name = 'pysvc'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(app.binary_path, python);
    let (_dep_id, out) = crate::deploy::deploy_app(&state, &app).await.unwrap();
    assert_eq!(out.state, turaes_runtime::RunState::Running);

    // stop it again so the test process tree stays clean.
    let app: turaes_core::models::Application =
        sqlx::query_as("SELECT * FROM applications WHERE name = 'pysvc'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    let rt = crate::deploy::runtime_for(&state.cfg, "proc");
    let spec = crate::deploy::active_spec(&state.cfg, &app);
    rt.stop(&spec).await.unwrap();
}

#[tokio::test]
async fn static_apply_syncs_on_proc_apply() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let pubdir = dir.path().join("dist");
    std::fs::create_dir(&pubdir).unwrap();
    std::fs::write(pubdir.join("index.html"), "<h1>static</h1>").unwrap();
    let yaml = format!(
        "name: staticsite\nkind: static\nport: 9960\npublish_dir: {}\ndomain: static.example.com\n",
        pubdir.to_string_lossy()
    );
    let report = apply_manifest(&state, "default", &yaml, dir.path(), false)
        .await
        .unwrap();
    assert!(report.created);
    let app: turaes_core::models::Application =
        sqlx::query_as("SELECT * FROM applications WHERE name = 'staticsite'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(app.kind, "static");

    // Applying the spec syncs the slot public dir (no process spawned).
    let rt = crate::deploy::runtime_for(&state.cfg, "proc");
    let spec = crate::deploy::spec_for_slot(&state.cfg, &app, Some(turaes_runtime::Slot::A), 9960);
    rt.apply(&spec, &std::collections::BTreeMap::new())
        .await
        .unwrap();
    let served = std::fs::read_to_string(format!("{}/index.html", spec.public_dir())).unwrap();
    assert_eq!(served, "<h1>static</h1>");
}

#[tokio::test]
async fn static_rollback_needs_a_previous_slot() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let pubdir = dir.path().join("dist");
    std::fs::create_dir(&pubdir).unwrap();
    let yaml = format!(
        "name: rbstatic\nkind: static\nport: 9970\npublish_dir: {}\n",
        pubdir.to_string_lossy()
    );
    apply_manifest(&state, "default", &yaml, dir.path(), false)
        .await
        .unwrap();
    let app: turaes_core::models::Application =
        sqlx::query_as("SELECT * FROM applications WHERE name = 'rbstatic'")
            .fetch_one(&state.pool)
            .await
            .unwrap();

    // Never deployed: nothing to cut back to.
    let err = crate::deploy::queue_static_rollback(&state, &app)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("never deployed"));
}

#[tokio::test]
async fn maintenance_toggle_parks_and_restores() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let payload = json!({
        "name": "held",
        "binary_path": "/srv/held/app",
        "port": 8400,
        "domain": "held.test"
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = body_json(resp).await;
    let id = created["application"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["application"]["maintenance"], false);

    // Toggle on: parks the hostnames.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/maintenance"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["maintenance"], true);

    // Persisted on the application.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["application"]["maintenance"], true);

    // Toggle off: routes restore.
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/maintenance"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["maintenance"], false);
}

#[tokio::test]
async fn maintenance_toggle_parks_hostnames_in_router() {
    use turaes_proxy::ParkedReason;

    let dir = tempfile::tempdir().unwrap();
    let mut state = test_state(dir.path()).await;
    let router_handle = Arc::new(turaes_proxy::Router::new("localhost", Default::default()));
    state.proxy_router = Some(router_handle.clone());
    let router = app::build_router(state.clone());

    let payload = json!({
        "name": "held",
        "binary_path": "/srv/held/app",
        "port": 8400,
        "domain": "held.test"
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = body_json(resp).await;
    let id = created["application"]["id"].as_str().unwrap().to_string();

    // Fresh (never deployed, status stopped) parks as Stopped, not routed.
    crate::routing::refresh_proxy_routes(&state).await.unwrap();
    let parked = router_handle.is_parked("held.test").expect("host parked");
    assert_eq!(parked.app, "held");
    assert_eq!(parked.reason, ParkedReason::Stopped);
    assert!(router_handle.resolve("held.test").is_none());

    // Toggle on via the API: the handler itself republishes as Maintenance.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/maintenance"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let parked = router_handle.is_parked("held.test").expect("host parked");
    assert_eq!(parked.reason, ParkedReason::Maintenance);

    // Toggle off falls back to the status-driven reason.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/maintenance"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let parked = router_handle.is_parked("held.test").expect("host parked");
    assert_eq!(parked.reason, ParkedReason::Stopped);

    // A running app restores routes.
    sqlx::query(
        "UPDATE applications SET status = 'running', desired_state = 'running' WHERE id = ?",
    )
    .bind(&id)
    .execute(&state.pool)
    .await
    .unwrap();
    crate::routing::refresh_proxy_routes(&state).await.unwrap();
    assert!(router_handle.is_parked("held.test").is_none());
    assert_eq!(router_handle.resolve("held.test").unwrap().port, 8400);
}

// --- Registry -----------------------------------------------------------

/// Minimal ELF bytes with the given machine id (uploads require ELF).
fn elf_bytes(machine: u16) -> Vec<u8> {
    let mut b = vec![0u8; 64];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 2;
    b[5] = 1;
    b[6] = 1;
    b[16..18].copy_from_slice(&2u16.to_le_bytes());
    b[18..20].copy_from_slice(&machine.to_le_bytes());
    b
}

/// gzip tarball with a top-level manifest.json plus `files/` members.
fn bundle_bytes(manifest: &str, files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    use std::io::Write;
    let mut tar_data = Vec::new();
    {
        let mut tar = tar::Builder::new(&mut tar_data);
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "manifest.json", manifest.as_bytes())
            .unwrap();
        for (name, bytes) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, format!("files/{name}"), &bytes[..])
                .unwrap();
        }
        tar.finish().unwrap();
    }
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&tar_data).unwrap();
    enc.finish().unwrap()
}

/// Remote app (agent-reconciled, so deploys queue without executing) with a
/// linked CI repo. Returns the app id.
async fn registry_app(state: &AppState, router: &axum::Router, name: &str) -> String {
    sqlx::query(
        "INSERT OR IGNORE INTO servers (id, name, address) VALUES ('edge1', 'edge1', '10.0.0.1')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let payload = json!({
        "name": name,
        "binary_path": format!("/srv/{name}/bin"),
        "port": 19000,
        "server_id": "edge1",
    });
    let created = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let id = created["application"]["id"].as_str().unwrap().to_string();
    let link = json!({"application_id": id, "repo": "acme/regapp"});
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/registry/links")
                .header("content-type", "application/json")
                .body(Body::from(link.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    id
}

fn upload_uri(app: &str, query: &str) -> String {
    format!("/api/v1/orgs/default/registry/artifacts?app={app}&repo=acme%2Fregapp{query}")
}

#[tokio::test]
async fn registry_push_binary_creates_release_without_channel() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let id = registry_app(&state, &router, "regpush").await;

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(upload_uri("regpush", "&version=1.0.0&commit=abc123"))
                .body(Body::from(elf_bytes(62)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["release"]["version"], "1.0.0");
    assert!(body["release"].get("channel").is_none());
    assert!(body["artifact"]["hash"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    assert_eq!(body["artifact"]["arch"], "x86_64");
    assert!(body["ignored_hints"].as_array().unwrap().is_empty());
    let rel_id = body["release"]["id"].as_str().unwrap().to_string();

    // No channel moves on push: latest does not exist yet.
    let listed = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/orgs/default/registry/{id}/releases"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(listed["releases"].as_array().unwrap().len(), 1);
    assert!(listed["channels"].as_array().unwrap().is_empty());
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/orgs/default/registry/{id}/resolve?channel=latest"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Explicit promote moves latest; resolve pins the same hash.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/orgs/default/registry/releases/{rel_id}/promote"
                ))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"channel":"latest"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/orgs/default/registry/{id}/releases"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(listed["channels"][0]["channel"], "latest");
    assert_eq!(listed["channels"][0]["version"], "1.0.0");
    let resolved = body_json(
        router
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/v1/orgs/default/registry/{id}/resolve?channel=latest"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(resolved["hash"], body["artifact"]["hash"]);
}

#[tokio::test]
async fn registry_deploy_by_version_queues_remote_hash() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let id = registry_app(&state, &router, "regdeploy").await;
    let pushed = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(upload_uri("regdeploy", "&version=2.1.0"))
                    .body(Body::from(elf_bytes(183)))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let hash = pushed["artifact"]["hash"].as_str().unwrap().to_string();

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"version":"2.1.0"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let out = body_json(resp).await;
    assert_eq!(out["version"], "2.1.0");
    assert_eq!(out["artifact_hash"], hash);
    // Remote path queues without executing: deployment row pins the hash.
    let row: Option<String> = sqlx::query_scalar(
        "SELECT artifact_hash FROM deployments WHERE application_id = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(&id)
    .fetch_optional(&state.pool)
    .await
    .unwrap()
    .flatten();
    assert_eq!(row, Some(hash));

    // Unknown versions and yanked channels never deploy.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"version":"9.9.9"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"version":"2.1.0","channel":"stable"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn registry_push_rejects_unlinked_repo_and_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    registry_app(&state, &router, "regreject").await;

    // Unlinked repo: forbidden with a linking hint.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/registry/artifacts?app=regreject&repo=acme%2Fstranger&version=1.0.0")
                .body(Body::from(elf_bytes(62)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Bad semver names the field.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(upload_uri("regreject", "&version=latest"))
                .body(Body::from(elf_bytes(62)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(resp).await;
    assert_eq!(body["field"], "version");

    // Non-binaries are refused.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(upload_uri("regreject", "&version=1.0.0"))
                .body(Body::from("#!/bin/sh\necho hi\n"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Runtime hints are reported, never applied.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(upload_uri(
                    "regreject",
                    "&version=1.0.1&port=9999&domain=evil.test",
                ))
                .body(Body::from(elf_bytes(62)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    let hints: Vec<&str> = body["ignored_hints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(hints.contains(&"port") && hints.contains(&"domain"));

    // Duplicate versions conflict.
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(upload_uri("regreject", "&version=1.0.1"))
                .body(Body::from(elf_bytes(62)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn registry_bundle_push_validates_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let id = registry_app(&state, &router, "regbundle").await;

    let manifest = r#"{"name":"regbundle","version":"3.0.0","arch":"x86_64","commit":"def456","files":[{"path":"app"},{"path":"helper"}]}"#;
    let bundle = bundle_bytes(
        manifest,
        &[("app", elf_bytes(62)), ("helper", elf_bytes(62))],
    );
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(upload_uri("regbundle", "&version=3.0.0"))
                .body(Body::from(bundle))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["release"]["version"], "3.0.0");
    assert_eq!(body["release"]["files"].as_array().unwrap().len(), 2);
    let resolved = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/v1/orgs/default/registry/{id}/resolve?version=3.0.0"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(resolved["hash"], body["artifact"]["hash"]);

    // Unknown manifest keys are rejected.
    let bad = bundle_bytes(
        r#"{"name":"regbundle","port":9999}"#,
        &[("app", elf_bytes(62))],
    );
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(upload_uri("regbundle", ""))
                .body(Body::from(bad))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Query/manifest version conflicts fail instead of merging silently.
    let clash = bundle_bytes(
        r#"{"name":"regbundle","version":"3.0.1"}"#,
        &[("app", elf_bytes(62))],
    );
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(upload_uri("regbundle", "&version=3.0.2"))
                .body(Body::from(clash))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn registry_promote_and_yank_move_channels() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let id = registry_app(&state, &router, "regchan").await;

    // Artifact-only push, then pin it via the releases endpoint.
    let pushed = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(upload_uri("regchan", ""))
                    .body(Body::from(elf_bytes(62)))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(pushed.get("release").unwrap().is_null());
    let hash = pushed["artifact"]["hash"].as_str().unwrap().to_string();
    let rel = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/registry/releases")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"application_id": id, "version": "4.0.0", "artifact_hash": hash})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let rel_id = rel["release"]["id"].as_str().unwrap().to_string();

    // Promote to stable (dev resolves to owner in tests).
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/orgs/default/registry/releases/{rel_id}/promote"
                ))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"channel":"stable"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resolved = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/v1/orgs/default/registry/{id}/resolve?channel=stable"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(resolved["version"], "4.0.0");

    // Yank hides the release from every channel and from resolve.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/orgs/default/registry/releases/{rel_id}/yank"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/orgs/default/registry/{id}/resolve?channel=stable"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = router
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/orgs/default/registry/{id}/resolve?version=4.0.0"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn registry_links_crud_and_scoping() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let id = registry_app(&state, &router, "reglinks").await;

    // Duplicate links conflict.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/registry/links")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"application_id": id, "repo": "acme/regapp"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // Bad repo shapes name the field.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/registry/links")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"application_id": id, "repo": "not-a-repo"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Unlink, then unlinking again is 404.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/v1/orgs/default/registry/links?application_id={id}&repo=acme%2Fregapp"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/v1/orgs/default/registry/links?application_id={id}&repo=acme%2Fregapp"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Another org cannot see this org's registry surface (unknown, not forbidden).
    sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ('other', 'other', 'Other')")
        .execute(&state.pool)
        .await
        .unwrap();
    let resp = router
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/orgs/other/registry/{id}/releases"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn catalog_returns_seeded_templates_and_platform() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/orgs/default/catalog")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let templates = body["templates"].as_array().unwrap();
    assert_eq!(templates.len(), 3);
    let slugs: Vec<&str> = templates
        .iter()
        .map(|t| t["slug"].as_str().unwrap())
        .collect();
    assert_eq!(slugs, vec!["axum-service", "static-site", "worker"]);
    for t in templates {
        assert!(!t["name"].as_str().unwrap().is_empty());
        assert!(t["defaults"].is_object());
    }
    assert!(!body["platform"]["version"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn catalog_is_org_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ('other', 'other', 'Other')")
        .execute(&state.pool)
        .await
        .unwrap();

    // An org the caller is not a member of is indistinguishable from
    // an unknown org...
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/orgs/other/catalog")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // ...while an unknown org is not found.
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/orgs/nope/catalog")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn registry_write_endpoints_require_admin() {
    // A deploy-scoped token (Developer floor) must not push executables,
    // pin releases, or manage repo links — app creation is Admin-only.
    let dir = tempfile::tempdir().unwrap();
    let (_, deploy_token) = mint_token(test_router(dir.path()).await, "deploy").await;
    let router = test_router(dir.path()).await;
    let authed = |method: &str, uri: String, body: Body| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {deploy_token}"))
            .header("content-type", "application/json")
            .body(body)
            .unwrap()
    };

    let resp = router
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/orgs/default/registry/artifacts?app=nope".into(),
            Body::from(vec![0x7f, b'E', b'L', b'F', 0, 1]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = router
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/orgs/default/registry/releases".into(),
            Body::from(
                json!({"application_id": "nope", "version": "1.0.0", "artifact_hash": "sha256:00"})
                    .to_string(),
            ),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = router
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/orgs/default/registry/links".into(),
            Body::from(json!({"application_id": "nope", "repo": "acme/app"}).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = router
        .oneshot(authed(
            "DELETE",
            "/api/v1/orgs/default/registry/links?application_id=nope&repo=acme%2Fapp".into(),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn registry_bundle_push_enforces_hardening_rules() {
    use std::io::Write;

    fn gzip_tar(entries: Vec<(tar::Header, &str, Vec<u8>)>) -> Vec<u8> {
        let mut tar_data = Vec::new();
        {
            let mut tar = tar::Builder::new(&mut tar_data);
            for (mut header, path, bytes) in entries {
                header.set_size(bytes.len() as u64);
                header.set_cksum();
                tar.append_data(&mut header, path, &bytes[..]).unwrap();
            }
            tar.finish().unwrap();
        }
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&tar_data).unwrap();
        enc.finish().unwrap()
    }

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _id = registry_app(&state, &router, "regharden").await;
    let push = |uri: String, body: Vec<u8>| {
        let router = router.clone();
        async move {
            router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };
    let tmp_count = || {
        std::fs::read_dir(dir.path().join("artifacts").join("sha256"))
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
                    .count()
            })
            .unwrap_or(0)
    };
    let manifest =
        |v: &str| format!(r#"{{"name":"regharden","version":"{v}","files":[{{"path":"app"}}]}}"#);

    // Symlink members are rejected and leave no temp files.
    let mut link_header = tar::Header::new_gnu();
    let bundle = gzip_tar(vec![
        (
            {
                let mut h = tar::Header::new_gnu();
                h.set_size(manifest("9.0.0").len() as u64);
                h.set_cksum();
                h
            },
            "manifest.json",
            manifest("9.0.0").into_bytes(),
        ),
        (
            {
                link_header.set_size(0);
                link_header.set_entry_type(tar::EntryType::Symlink);
                link_header.set_link_name("target").unwrap();
                link_header.set_cksum();
                link_header
            },
            "files/evil",
            vec![],
        ),
    ]);
    let resp = push(upload_uri("regharden", "&version=9.0.0"), bundle).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(tmp_count(), 0);

    // Non-string identity fields are rejected, not silently downgraded.
    let bundle = bundle_bytes(
        r#"{"name":"regharden","version":123,"files":[{"path":"app"}]}"#,
        &[("app", elf_bytes(62))],
    );
    let resp = push(upload_uri("regharden", "&version=9.0.1"), bundle).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(tmp_count(), 0);

    // Undeclared files/ extras are rejected.
    let bundle = bundle_bytes(
        &manifest("9.0.2"),
        &[("app", elf_bytes(62)), ("extra", elf_bytes(62))],
    );
    let resp = push(upload_uri("regharden", "&version=9.0.2"), bundle).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(tmp_count(), 0);

    // Unknown query fields fail loudly.
    let resp = push(
        upload_uri("regharden", "&version=9.0.3&versoin=1"),
        elf_bytes(62),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // commit_sha is accepted as the canonical commit field.
    let resp = push(
        upload_uri("regharden", "&version=9.0.4&commit_sha=abc123"),
        elf_bytes(62),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Pinned digest mismatch is rejected; match succeeds.
    use sha2::Digest;
    let raw = elf_bytes(62);
    let hex = format!("{:x}", sha2::Sha256::digest(&raw));
    let resp = push(
        upload_uri("regharden", "&version=9.0.5&sha256=sha256:00"),
        raw.clone(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let resp = push(
        upload_uri("regharden", &format!("&version=9.0.6&sha256={hex}")),
        raw,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(tmp_count(), 0);
}

#[tokio::test]
async fn registry_create_release_rejects_foreign_hash() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    // Victim org (default): app + pushed bytes.
    let _victim = registry_app(&state, &router, "victim").await;
    let pushed = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(upload_uri("victim", "&version=1.0.0"))
                    .body(Body::from(elf_bytes(62)))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let victim_hash = pushed["artifact"]["hash"].as_str().unwrap().to_string();

    // Attacker org with its own app + linked repo; dev user joined as owner.
    sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ('other', 'other', 'Other')")
        .execute(&state.pool)
        .await
        .unwrap();
    let dev_id: String = sqlx::query_scalar("SELECT id FROM users WHERE github_id = 0")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO memberships (id, org_id, user_id, role) VALUES ('m9', 'other', ?, 'owner')",
    )
    .bind(&dev_id)
    .execute(&state.pool)
    .await
    .unwrap();
    let payload = json!({"name": "attacker", "binary_path": "/srv/attacker/bin", "port": 19100});
    let created = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/other/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let attacker_id = created["application"]["id"].as_str().unwrap().to_string();
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/other/registry/links")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"application_id": attacker_id, "repo": "acme/other"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Pinning the victim's hash into the attacker org is rejected...
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/other/registry/releases")
                .header("content-type", "application/json")
                .body(
                    Body::from(
                        json!({"application_id": attacker_id, "version": "1.0.0", "artifact_hash": victim_hash})
                            .to_string(),
                    ),
                )
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // ...while the org's own pushed bytes pin fine.
    let own = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/other/registry/artifacts?app=attacker&repo=acme%2Fother&version=2.0.0")
                    .body(Body::from(elf_bytes(183)))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let own_hash = own["artifact"]["hash"].as_str().unwrap().to_string();
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/other/registry/releases")
                .header("content-type", "application/json")
                .body(
                    Body::from(
                        json!({"application_id": attacker_id, "version": "1.0.0", "artifact_hash": own_hash})
                            .to_string(),
                    ),
                )
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn registry_agent_download_scoped_to_placement() {
    use crate::grpc::pb::RegisterRequest;

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let reg_w1 = crate::grpc::register(
        &state,
        RegisterRequest {
            join_token: "test-join".into(),
            name: "w1".into(),
            address: "10.0.0.9".into(),
            version: "0".into(),
            agent_token: String::new(),
        },
    )
    .await
    .unwrap();
    let reg_w2 = crate::grpc::register(
        &state,
        RegisterRequest {
            join_token: "test-join".into(),
            name: "w2".into(),
            address: "10.0.0.10".into(),
            version: "0".into(),
            agent_token: String::new(),
        },
    )
    .await
    .unwrap();

    // App placed on w1 with a pushed release.
    let payload = json!({"name": "nodeapp", "binary_path": "/srv/nodeapp/bin", "port": 19200, "server_id": reg_w1.server_id});
    let created = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let app_id = created["application"]["id"].as_str().unwrap().to_string();
    let link = json!({"application_id": app_id, "repo": "acme/nodeapp"});
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/registry/links")
                .header("content-type", "application/json")
                .body(Body::from(link.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    // Larger than one piece of the download.
    let mut build = elf_bytes(62);
    build.resize(200_000, 7);
    let pushed = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/registry/artifacts?app=nodeapp&repo=acme%2Fnodeapp&version=1.0.0")
                    .body(Body::from(build.clone()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let hash = pushed["artifact"]["hash"].as_str().unwrap().to_string();

    // Placed node's agent fetches fine...
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/agent/artifacts/{hash}"))
                .header("authorization", format!("Bearer {}", reg_w1.agent_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-length"], "200000");
    let sent = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(sent == build, "the agent gets the build unchanged");

    // ...an unplaced node's agent cannot, same 404 as missing.
    let resp = router
        .oneshot(
            Request::builder()
                .uri(format!("/agent/artifacts/{hash}"))
                .header("authorization", format!("Bearer {}", reg_w2.agent_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn registry_provenance_caps_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let app_id = registry_app(&state, &router, "regprov").await;

    // Oversized notes, bogus arch, non-http build URL all fail.
    let big = "n".repeat(5000);
    for query in [
        format!("&version=5.0.0&notes={big}"),
        "&version=5.0.1&arch=bogus".to_string(),
        "&version=5.0.2&build_url=ftp://example.com/x".to_string(),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(upload_uri("regprov", &query))
                    .body(Body::from(elf_bytes(62)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    // create_release inputs capped too.
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/registry/releases")
                .header("content-type", "application/json")
                .body(
                    Body::from(
                        json!({"application_id": app_id, "version": "1.0.0", "artifact_hash": "sha256:00", "notes": big})
                            .to_string(),
                    ),
                )
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn registry_rollback_refuses_yanked_without_force_admin() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    // Local app: rollback executes here.
    let payload = json!({"name": "localrb", "binary_path": "/srv/localrb/bin", "port": 19300});
    let created = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let app_id = created["application"]["id"].as_str().unwrap().to_string();
    let link = json!({"application_id": app_id, "repo": "acme/localrb"});
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/registry/links")
                .header("content-type", "application/json")
                .body(Body::from(link.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let pushed = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/registry/artifacts?app=localrb&repo=acme%2Flocalrb&version=1.0.0")
                    .body(Body::from(elf_bytes(62)))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let hash = pushed["artifact"]["hash"].as_str().unwrap().to_string();
    let rel_id = pushed["release"]["id"].as_str().unwrap().to_string();
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/orgs/default/registry/releases/{rel_id}/yank"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // The yanked build ran here before (deployment history is the
    // ownership proof rollback demands).
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash, started_at) \
         VALUES ('d-rb', (SELECT id FROM applications WHERE name = 'localrb'), 'running', ?, datetime('now'))",
    )
    .bind(&hash)
    .execute(&state.pool)
    .await
    .unwrap();

    // Yanked hash cannot come back by default...
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{app_id}/rollback"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"artifact_hash": hash}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // ...nor with force on a deploy-scoped (Developer-floor) token.
    let (_, deploy_token) = mint_token(test_router(dir.path()).await, "deploy").await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{app_id}/rollback"))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {deploy_token}"))
                .body(Body::from(
                    json!({"artifact_hash": hash, "force": true}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn registry_version_deploy_records_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let app_id = registry_app(&state, &router, "regprov2").await;
    let pushed = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(upload_uri("regprov2", "&version=7.1.0"))
                    .body(Body::from(elf_bytes(62)))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let rel_id = pushed["release"]["id"].as_str().unwrap().to_string();
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{app_id}/deploy"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"version":"7.1.0"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let row: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT release_id, resolved_version FROM deployments WHERE application_id = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(&app_id)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(row, (Some(rel_id), Some("7.1.0".to_string())));
}

#[tokio::test]
async fn registry_gc_expires_orphans_and_delete_endpoint_guards_pins() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let app_id = registry_app(&state, &router, "reggc").await;

    // Pinned blob: push + release, then backdate both row and file.
    let pushed = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(upload_uri("reggc", "&version=1.0.0"))
                    .body(Body::from(elf_bytes(62)))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let pinned_hash: String = pushed["artifact"]["hash"].as_str().unwrap().to_string();
    // Orphan blob: pushed with no version (no release row).
    let orphan = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(upload_uri("reggc", ""))
                    .body(Body::from(elf_bytes(183)))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let orphan_hash: String = orphan["artifact"]["hash"].as_str().unwrap().to_string();

    sqlx::query("UPDATE artifacts SET created_at = datetime('now', '-31 days')")
        .execute(&state.pool)
        .await
        .unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 86400);
    for h in [&pinned_hash, &orphan_hash] {
        let bare = h.strip_prefix("sha256:").unwrap_or(h);
        let p = dir.path().join("artifacts").join("sha256").join(bare);
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    let report = crate::gc::collect_artifacts(&state, false).await.unwrap();
    assert_eq!(report.rows_expired, 1);
    // Orphan blob + row gone; pinned blob + row survive.
    let bare_orphan = orphan_hash.strip_prefix("sha256:").unwrap_or(&orphan_hash);
    assert!(!dir
        .path()
        .join("artifacts")
        .join("sha256")
        .join(bare_orphan)
        .exists());
    let gone: i64 = sqlx::query_scalar("SELECT count(*) FROM artifacts WHERE hash = ?")
        .bind(&orphan_hash)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(gone, 0);
    let bare_pinned = pinned_hash.strip_prefix("sha256:").unwrap_or(&pinned_hash);
    assert!(dir
        .path()
        .join("artifacts")
        .join("sha256")
        .join(bare_pinned)
        .exists());

    // DELETE refuses the pinned blob...
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/v1/orgs/default/registry/artifacts/{pinned_hash}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // ...and 404s a blob that was never stored.
    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/orgs/default/registry/artifacts/sha256:00")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let _ = app_id;
}

#[tokio::test]
async fn deploy_locks_serialize_per_app() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<&str>(4);
    // First holder takes the app-1 lock, then signals it holds it.
    let s1 = state.clone();
    let tx1 = tx.clone();
    let t1 = tokio::spawn(async move {
        let _guard = s1.deploy_lock("app-1").await;
        tx1.send("t1-in").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        tx1.send("t1-out").await.unwrap();
    });
    assert_eq!(rx.recv().await.unwrap(), "t1-in");
    // A contender for the same app, plus an unrelated app that must proceed.
    let s2 = state.clone();
    let tx2 = tx.clone();
    let t2 = tokio::spawn(async move {
        let _guard = s2.deploy_lock("app-1").await;
        tx2.send("t2-in").await.unwrap();
    });
    let s3 = state.clone();
    let t3 = tokio::spawn(async move {
        let _guard = s3.deploy_lock("app-2").await;
    });
    t1.await.unwrap();
    t2.await.unwrap();
    t3.await.unwrap();
    drop(tx);
    let mut order = Vec::new();
    while let Some(m) = rx.recv().await {
        order.push(m);
    }
    // t2 entered only after t1 released: same-app deploys serialize.
    assert_eq!(order, vec!["t1-out", "t2-in"]);
}

#[tokio::test]
async fn monitor_set_status_never_leaves_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port, server_id, org_id, status, desired_state) \
         VALUES ('a1', 'stopped-app', '/bin/true', 19999, 'local', 'default', 'stopped', 'stopped')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    crate::monitor::set_status(&state, "a1", "running")
        .await
        .unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM applications WHERE id = 'a1'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "stopped");

    sqlx::query(
        "UPDATE applications SET status = 'running', desired_state = 'running' WHERE id = 'a1'",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    crate::monitor::set_status(&state, "a1", "unhealthy")
        .await
        .unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM applications WHERE id = 'a1'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(status, "unhealthy");
}

#[tokio::test]
async fn app_create_parks_hostname_until_first_deploy() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = test_state(dir.path()).await;
    let router_handle = Arc::new(turaes_proxy::Router::new("localhost", Default::default()));
    state.proxy_router = Some(router_handle.clone());
    let router = app::build_router(state.clone());

    let payload = json!({
        "name": "fresh",
        "binary_path": "/srv/fresh/bin",
        "port": 19800,
        "domain": "fresh.test"
    });
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    // The create handler republishes: never-deployed hostname parks as
    // Stopped instead of 404ing.
    let parked = router_handle.is_parked("fresh.test").expect("host parked");
    assert_eq!(parked.app, "fresh");
    assert!(router_handle.resolve("fresh.test").is_none());
}

#[tokio::test]
async fn agent_report_republishes_parked_routes() {
    use crate::grpc::pb::RegisterRequest;

    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let reg = crate::grpc::register(
        &state,
        RegisterRequest {
            join_token: "test-join".into(),
            name: "w9".into(),
            address: "10.0.0.19".into(),
            version: "0".into(),
            agent_token: String::new(),
        },
    )
    .await
    .unwrap();
    let mut state = state;
    let router_handle = Arc::new(turaes_proxy::Router::new("localhost", Default::default()));
    state.proxy_router = Some(router_handle.clone());
    let router = app::build_router(state.clone());

    let payload = json!({
        "name": "nodeapp",
        "binary_path": "/srv/nodeapp/bin",
        "port": 19700,
        "domain": "nodeapp.test",
        "server_id": reg.server_id,
    });
    let created = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let app_name = created["application"]["name"].as_str().unwrap().to_string();

    // As a deploy leaves it: wanted running.
    sqlx::query("UPDATE applications SET desired_state = 'running' WHERE name = ?")
        .bind(&app_name)
        .execute(&state.pool)
        .await
        .unwrap();

    // Agent reports stopped: routes republish with the host parked.
    crate::grpc::report(
        &state,
        crate::grpc::pb::ReportRequest {
            agent_token: reg.agent_token.clone(),
            app_name: app_name.clone(),
            status: "stopped".into(),
            message: "halted".into(),
            artifact_hash: String::new(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let parked = router_handle
        .is_parked("nodeapp.test")
        .expect("host parked");
    assert_eq!(parked.app, app_name);

    // Agent reports running: routes restore.
    crate::grpc::report(
        &state,
        crate::grpc::pb::ReportRequest {
            agent_token: reg.agent_token.clone(),
            app_name,
            status: "running".into(),
            message: "back".into(),
            artifact_hash: String::new(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(router_handle.is_parked("nodeapp.test").is_none());
}

#[tokio::test]
async fn quota_gate_serializes_concurrent_creates() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    sqlx::query("INSERT OR IGNORE INTO org_quotas (org_id) VALUES ('default')")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE org_quotas SET max_apps = 1 WHERE org_id = 'default'")
        .execute(&state.pool)
        .await
        .unwrap();

    let mk = |name: &str, port: u16| {
        let router = router.clone();
        let payload = json!({"name": name, "binary_path": "/srv/x/bin", "port": port}).to_string();
        async move {
            let resp = router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/orgs/default/apps")
                        .header("content-type", "application/json")
                        .body(Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let body = body_json(resp).await;
            (status, body)
        }
    };
    let (a, b) = tokio::join!(mk("quota-a", 21101), mk("quota-b", 21102));
    let mut statuses = vec![a.0, b.0];
    statuses.sort();
    // Exactly one admits; the loser sees the quota, never two apps.
    assert_eq!(
        statuses,
        vec![StatusCode::CREATED, StatusCode::CONFLICT],
        "responses: {a:?} {b:?}"
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM applications WHERE org_id = 'default'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn port_pair_range_and_zero_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    // Slot B overflows u16 (test slot offset is 1000).
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/apps")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name": "bigport", "binary_path": "/srv/x/bin", "port": 65000})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let created = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"name": "porty", "binary_path": "/srv/x/bin", "port": 21200})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let id = created["application"]["id"].as_str().unwrap().to_string();
    // Zeroing a service port and overflowing the pair both fail on update.
    for payload in [json!({"port": 0}), json!({"port": 65000})] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/v1/orgs/default/apps/{id}"))
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
}

#[tokio::test]
async fn placement_change_resets_slot_and_asks_redeploy() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let created = body_json(
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"name": "mover", "binary_path": "/srv/x/bin", "port": 21300})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let id = created["application"]["id"].as_str().unwrap().to_string();
    let resp = router
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"port": 21400}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert!(body["application"]["active_port"].is_null());
    assert_eq!(body["application"]["port"], 21400);
    assert!(body["note"].as_str().unwrap().contains("redeploy"));
}

#[tokio::test]
async fn rollback_rejects_foreign_hash() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    for (name, port) in [("owner-a", 21501), ("owner-b", 21502)] {
        let payload = json!({"name": name, "binary_path": "/srv/x/bin", "port": port});
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/orgs/default/apps")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }
    // B ran hash H (deployment row + blob in store); A never did.
    let hash = format!("sha256:{}", "ab".repeat(32));
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash, started_at) \
         VALUES ('d-b', (SELECT id FROM applications WHERE name = 'owner-b'), 'running', ?, datetime('now'))",
    )
    .bind(&hash)
    .execute(&state.pool)
    .await
    .unwrap();
    let bare = "ab".repeat(32);
    std::fs::create_dir_all(dir.path().join("artifacts").join("sha256")).unwrap();
    std::fs::write(
        dir.path().join("artifacts").join("sha256").join(&bare),
        b"fake-bytes",
    )
    .unwrap();
    let app_a: String = sqlx::query_scalar("SELECT id FROM applications WHERE name = 'owner-a'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/apps/{app_a}/rollback"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"artifact_hash": hash}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_json(resp).await;
    assert!(body["detail"].as_str().unwrap().contains("never ran under"));
}

#[tokio::test]
async fn quota_put_and_validate_are_audited() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/orgs/default/quota")
                .header("content-type", "application/json")
                .body(Body::from(json!({"max_apps": 7}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let action: Option<String> =
        sqlx::query_scalar("SELECT action FROM audit_log WHERE action = 'quota.set'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(action.as_deref(), Some("quota.set"));

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/servers/local/validate")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let action: Option<String> =
        sqlx::query_scalar("SELECT action FROM audit_log WHERE action = 'server.validate'")
            .fetch_optional(&state.pool)
            .await
            .unwrap();
    assert_eq!(action.as_deref(), Some("server.validate"));
}

#[test]
#[cfg(unix)]
fn doctor_flags_world_readable_secrets() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();

    // Missing paths pass (nothing to protect).
    assert!(crate::check_private_file("db.mode", dir.path().join("nope.db").to_str().unwrap()).ok);

    // 0644 database fails; 0600 passes.
    let db = dir.path().join("t.db");
    std::fs::write(&db, b"x").unwrap();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
    let check = crate::check_private_file("db.mode", db.to_str().unwrap());
    assert!(!check.ok);
    assert!(check.detail.contains("0600"));
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(crate::check_private_file("db.mode", db.to_str().unwrap()).ok);

    // Env dir audit names the offender and clears once fixed.
    let envdir = dir.path().join("env");
    std::fs::create_dir(&envdir).unwrap();
    std::fs::write(envdir.join("a.env"), b"K=1").unwrap();
    std::fs::set_permissions(envdir.join("a.env"), std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(envdir.join("b.env"), b"K=2").unwrap();
    std::fs::set_permissions(envdir.join("b.env"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let check = crate::check_env_file_modes(envdir.to_str().unwrap());
    assert!(!check.ok);
    assert!(check.detail.contains("a.env"));
    std::fs::set_permissions(envdir.join("a.env"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let check = crate::check_env_file_modes(envdir.to_str().unwrap());
    assert!(check.ok);
}

#[tokio::test]
async fn alert_webhook_outbox_retries_then_delivers_resolution() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut events = Vec::new();
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&data[..end + 4]);
                    let len = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if data.len() >= end + 4 + len {
                        break;
                    }
                }
            }
            let body_start = data.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let body: serde_json::Value = serde_json::from_slice(&data[body_start..]).unwrap();
            events.push(body["status"].as_str().unwrap().to_string());
            let call = seen.fetch_add(1, Ordering::SeqCst);
            let status = if call == 0 {
                "500 Internal Server Error"
            } else {
                "200 OK"
            };
            let response =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        events
    });

    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}/alerts.db?mode=rwc", dir.path().display());
    let mut cfg = test_config(dir.path(), &url);
    cfg.alerts.webhook_url = format!("http://{addr}/hook");
    std::fs::create_dir_all(&cfg.backup.dir).unwrap();
    std::fs::write(
        std::path::Path::new(&cfg.backup.dir).join("recent.db"),
        b"snapshot",
    )
    .unwrap();
    let cfg = Arc::new(cfg);
    let pool = db::connect(&cfg.database.url).await.unwrap();
    db::migrate(&pool).await.unwrap();
    let state = AppState::for_test(cfg, pool);
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port, server_id, org_id, status) \
         VALUES ('alert-app', 'alert-app', '/bin/true', 21900, 'local', 'default', 'unhealthy')",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    crate::alerts::evaluate(&state).await;
    let ac: i64 = sqlx::query_scalar("SELECT count(*) FROM alerts")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    let dc: i64 = sqlx::query_scalar("SELECT count(*) FROM alert_deliveries")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "alerts={ac}, deliveries={dc}, webhook={}",
        state.cfg.alerts.webhook_url
    ); // first attempt failed
    let pending: (i64, Option<String>) = sqlx::query_as(
        "SELECT attempts, delivered_at FROM alert_deliveries WHERE event = 'firing'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(pending.0, 1);
    assert!(pending.1.is_none());

    // Due-time backoff is respected, then an overdue row retries and succeeds.
    crate::alerts::drain_outbox(&state).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    sqlx::query("UPDATE alert_deliveries SET next_attempt_at = datetime('now', '-1 second') WHERE event = 'firing'")
        .execute(&state.pool)
        .await
        .unwrap();
    crate::alerts::drain_outbox(&state).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let fired = sqlx::query_scalar::<_, Option<String>>(
        "SELECT delivered_at FROM alert_deliveries WHERE event = 'firing'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert!(fired.is_some());

    // Manual resolve uses the same durable queue path (it used to update the
    // row directly and silently skip the webhook).
    let alert_id: String = sqlx::query_scalar("SELECT id FROM alerts WHERE kind = 'app.unhealthy'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    let app_router = app::build_router(state.clone());
    let resp = app_router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/orgs/default/alerts/{alert_id}/resolve"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let events: Vec<String> =
        sqlx::query_scalar("SELECT event FROM alert_deliveries ORDER BY created_at, rowid")
            .fetch_all(&state.pool)
            .await
            .unwrap();
    assert_eq!(events, vec!["firing", "resolved"]);
    assert_eq!(server.await.unwrap(), vec!["firing", "firing", "resolved"]);
}

#[test]
fn doctor_parses_df_available_kib() {
    let output = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 1000000 1000 998000 1% /\n";
    assert_eq!(
        crate::parse_df_available_bytes(output),
        Some(998_000 * 1024)
    );
    assert_eq!(crate::parse_df_available_bytes("bad output\n"), None);
}

/// Send a JSON request and return (status, body).
async fn send_json(
    router: &axum::Router,
    method: &str,
    uri: &str,
    payload: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = if status == StatusCode::NO_CONTENT {
        serde_json::Value::Null
    } else {
        body_json(resp).await
    };
    (status, body)
}

#[tokio::test]
async fn create_rejects_unit_injection() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let base = json!({"name": "inj", "binary_path": "/bin/true", "port": 9970});
    let with = |extra: serde_json::Value| {
        let mut p = base.clone();
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        p
    };
    for (payload, field) in [
        (
            with(json!({"args": "x\nExecStartPre=+/bin/sh -c 'id > /root/pwn'"})),
            "args",
        ),
        (with(json!({"args": "--a\nUser=root"})), "args"),
        (with(json!({"args": "x ; +/bin/sh -c id"})), "args"),
        (with(json!({"args": "--flag \\"})), "args"),
        (
            json!({"name": "inj", "command": ["+/bin/sh", "-c", "id"], "port": 9970}),
            "command",
        ),
        (
            json!({"name": "inj", "command": ["/bin/echo", "x\nUser=root"], "port": 9970}),
            "command",
        ),
        (with(json!({"workdir": "/srv\r"})), "workdir"),
        (with(json!({"binary_path": "/bin/true\n"})), "binary_path"),
        (with(json!({"metrics_path": "/metrics\n"})), "metrics_path"),
        (with(json!({"health_path": "/health\n"})), "health_path"),
    ] {
        let (status, body) = send_json(
            &router,
            "POST",
            "/api/v1/orgs/default/apps",
            payload.clone(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{payload}: {body}"
        );
        assert_eq!(body["field"], field, "{payload}: {body}");
    }

    // `$` expansion and `%` stay valid input (the unit escapes `%`).
    let (status, body) = send_json(
        &router,
        "POST",
        "/api/v1/orgs/default/apps",
        with(json!({"args": "--port ${PORT} --limit 100%"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn update_rejects_unit_injection() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let id = create_app(&router, "injupd", "/bin/true", 9971).await;
    let uri = format!("/api/v1/orgs/default/apps/{id}");
    for (payload, field) in [
        (json!({"args": "x\nUser=root"}), "args"),
        (json!({"command": ["+/bin/sh", "-c", "id"]}), "command"),
        (json!({"command": ["/bin/true", "a\rb"]}), "command"),
        (json!({"workdir": "/srv\r"}), "workdir"),
        (json!({"metrics_path": "/m\n"}), "metrics_path"),
    ] {
        let (status, body) = send_json(&router, "PATCH", &uri, payload.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{payload}: {body}"
        );
        assert_eq!(body["field"], field, "{payload}: {body}");
    }
    let (status, body) = send_json(&router, "PATCH", &uri, json!({"workdir": "/srv/100%"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn preflight_flags_unit_injection() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let (status, body) = send_json(
        &router,
        "POST",
        "/api/v1/orgs/default/apps/preflight",
        json!({
            "name": "pf",
            "command": ["+/bin/sh", "x\nUser=root"],
            "port": 9972,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], false);
    assert_eq!(body["checks"]["kind"], "fail");
    let fields: Vec<&str> = body["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["field"].as_str().unwrap())
        .collect();
    assert!(fields.contains(&"command"), "{body}");
}

#[tokio::test]
async fn manifest_apply_rejects_unit_injection() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    for yaml in [
        "name: yinj\nport: 9973\ncommand: [/bin/echo, \"x\\nExecStartPre=+/bin/sh -c id\"]\n",
        "name: yinj\nport: 9973\ncommand: [\"+/bin/sh\", -c, id]\n",
        "name: yinj\nport: 9973\nbinary: /bin/true\nworkdir: \"/srv\\nUser=root\"\n",
    ] {
        let err = apply_manifest(&state, "default", yaml, dir.path(), false)
            .await
            .unwrap_err();
        assert_eq!(
            err.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{yaml}: {err}"
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM applications WHERE name = 'yinj'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn env_values_accept_multiline_but_not_nul() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let id = create_app(&router, "envinj", "/bin/true", 9974).await;
    let (status, body) = send_json(
        &router,
        "PUT",
        &format!("/api/v1/orgs/default/apps/{id}/env/PEM"),
        json!({"value": "-----BEGIN KEY-----\nabc\n-----END KEY-----\n"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = send_json(
        &router,
        "PUT",
        &format!("/api/v1/orgs/default/apps/{id}/env/BAD"),
        json!({"value": "a\u{0}b"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["field"], "value");
}

// ---- Platform operator boundary -------------------------------------------
//
// Operator = admin or above in `default`. Owning any other org (even one the
// caller created) must never reach fleet, quota, platform-alert or
// root-execution surfaces.

/// Seed `login` with `role` in `org` (created if missing) and return an API
/// token for that org with `scopes`. The dev owner is bootstrapped first so
/// the subject never becomes the default-org owner by accident.
async fn seeded_token(
    state: &AppState,
    github_id: i64,
    login: &str,
    org: &str,
    role: &str,
    scopes: &str,
) -> String {
    crate::authz::resolve(state, 0, "dev", Some("Dev mode"))
        .await
        .unwrap();
    let user = crate::authz::resolve(state, github_id, login, None)
        .await
        .unwrap();
    sqlx::query("INSERT OR IGNORE INTO organizations (id, slug, name) VALUES (?, ?, ?)")
        .bind(org)
        .bind(org)
        .bind(org)
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO memberships (id, org_id, user_id, role) VALUES (?, ?, ?, ?) \
         ON CONFLICT(org_id, user_id) DO UPDATE SET role = excluded.role",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(org)
    .bind(&user.id)
    .bind(role)
    .execute(&state.pool)
    .await
    .unwrap();
    let plaintext = format!("turaes_test_{login}_{org}");
    sqlx::query(
        "INSERT INTO api_tokens (id, org_id, user_id, name, token_hash, scopes) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(org)
    .bind(&user.id)
    .bind(format!("{login}-{org}"))
    .bind(turaes_core::crypto::token_hash(&plaintext))
    .bind(scopes)
    .execute(&state.pool)
    .await
    .unwrap();
    plaintext
}

/// Resolve a session-style principal (all memberships) for direct handler
/// calls, e.g. to act as an org `owner`, which tokens can never reach.
async fn principal(state: &AppState, github_id: i64, login: &str) -> crate::authz::CurrentUser {
    crate::authz::resolve(state, github_id, login, None)
        .await
        .unwrap()
}

async fn send_as(
    state: &AppState,
    token: Option<&str>,
    method: &str,
    uri: &str,
    payload: Option<serde_json::Value>,
) -> axum::response::Response {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let body = match payload {
        Some(p) => {
            req = req.header("content-type", "application/json");
            Body::from(p.to_string())
        }
        None => Body::empty(),
    };
    app::build_router(state.clone())
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn only_operators_create_orgs() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let viewer = seeded_token(&state, 880001, "viewer", "default", "viewer", "read").await;
    let resp = send_as(
        &state,
        Some(&viewer),
        "POST",
        "/api/v1/orgs",
        Some(json!({"slug": "mine"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(body_json(resp).await["detail"].is_string());

    // The admin of a non-default org cannot mint further orgs either.
    let tenant = seeded_token(&state, 880002, "tenant", "acme", "admin", "admin").await;
    let resp = send_as(
        &state,
        Some(&tenant),
        "POST",
        "/api/v1/orgs",
        Some(json!({"slug": "mine2"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // The default owner (dev) is an operator.
    let resp = send_as(
        &state,
        None,
        "POST",
        "/api/v1/orgs",
        Some(json!({"slug": "mine"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn non_default_org_admin_is_not_an_operator() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let tenant = seeded_token(&state, 880010, "tenant", "acme", "owner", "admin").await;
    // Sanity: the org-scoped role itself works.
    let resp = send_as(&state, Some(&tenant), "GET", "/api/v1/orgs/acme/apps", None).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let checks: [(&str, &str, Option<serde_json::Value>); 5] = [
        ("GET", "/api/v1/servers", None),
        (
            "POST",
            "/api/v1/servers",
            Some(json!({"name": "evil", "address": "203.0.113.9"})),
        ),
        ("POST", "/api/v1/servers/local/validate", Some(json!({}))),
        ("POST", "/api/v1/servers/local/bootstrap", Some(json!({}))),
        ("DELETE", "/api/v1/servers/local", None),
    ];
    for (method, uri, payload) in checks {
        let resp = send_as(&state, Some(&tenant), method, uri, payload).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }
    let me = body_json(send_as(&state, Some(&tenant), "GET", "/api/v1/me", None).await).await;
    assert_eq!(me["is_operator"], false);

    // An admin-scope token on `default` held by a default admin is one.
    let ops = seeded_token(&state, 880011, "ops", "default", "admin", "admin").await;
    let resp = send_as(&state, Some(&ops), "GET", "/api/v1/servers", None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let me = body_json(send_as(&state, Some(&ops), "GET", "/api/v1/me", None).await).await;
    assert_eq!(me["is_operator"], true);
}

#[tokio::test]
async fn proc_runtime_is_operator_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let tenant = seeded_token(&state, 880020, "tenant", "acme", "admin", "admin").await;
    let inside = format!("{}/papp/bin/papp", state.cfg.runtime.state_dir);

    // Explicit proc, and proc via the configured default driver (tests run
    // with driver = "proc").
    for payload in [
        json!({"name": "papp", "binary_path": inside, "port": 9701, "runtime": "proc"}),
        json!({"name": "papp", "binary_path": inside, "port": 9701}),
    ] {
        let resp = send_as(
            &state,
            Some(&tenant),
            "POST",
            "/api/v1/orgs/acme/apps",
            Some(payload),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let detail = body_json(resp).await["detail"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(detail.contains("proc runtime"), "{detail}");
    }

    // systemd is fine; switching it to proc afterwards is not.
    let resp = send_as(
        &state,
        Some(&tenant),
        "POST",
        "/api/v1/orgs/acme/apps",
        Some(json!({"name": "papp", "binary_path": inside, "port": 9701, "runtime": "systemd"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let resp = send_as(
        &state,
        Some(&tenant),
        "PATCH",
        &format!("/api/v1/orgs/acme/apps/{id}"),
        Some(json!({"runtime": "proc"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // An operator-made proc app stays operator-only to edit: its command
    // would run as the control-plane user.
    sqlx::query("UPDATE applications SET runtime = 'proc' WHERE id = ?")
        .bind(&id)
        .execute(&state.pool)
        .await
        .unwrap();
    let resp = send_as(
        &state,
        Some(&tenant),
        "PATCH",
        &format!("/api/v1/orgs/acme/apps/{id}"),
        Some(json!({"command": ["/bin/sh", "-c", "id"]})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Operators may choose proc on create and update.
    let resp = send_as(
        &state,
        None,
        "POST",
        "/api/v1/orgs/default/apps",
        Some(
            json!({"name": "opproc", "binary_path": "/bin/true", "port": 9711, "runtime": "proc"}),
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let resp = send_as(
        &state,
        None,
        "POST",
        "/api/v1/orgs/default/apps",
        Some(json!({"name": "opsys", "binary_path": "/bin/true", "port": 9721, "runtime": "systemd"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let op_id = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let resp = send_as(
        &state,
        None,
        "PATCH",
        &format!("/api/v1/orgs/default/apps/{op_id}"),
        Some(json!({"runtime": "proc"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn non_operator_sources_stay_in_managed_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let tenant = seeded_token(&state, 880030, "tenant", "acme", "admin", "admin").await;
    let state_dir = state.cfg.runtime.state_dir.clone();
    let create = |name: &str, binary: String, port: u16| json!({"name": name, "binary_path": binary, "port": port, "runtime": "systemd"});

    let denied = [
        create("leak", "/etc/shadow".into(), 9801),
        create(
            "leak",
            format!("{state_dir}/leak/../../../../etc/shadow"),
            9801,
        ),
        // Another app's state dir is not this app's.
        create("leak", format!("{state_dir}/victim/bin"), 9801),
        create("leak", "relative/bin".into(), 9801),
    ];
    for payload in denied {
        let resp = send_as(
            &state,
            Some(&tenant),
            "POST",
            "/api/v1/orgs/acme/apps",
            Some(payload.clone()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{payload}");
    }
    let resp = send_as(
        &state,
        Some(&tenant),
        "POST",
        "/api/v1/orgs/acme/apps",
        Some(json!({"name": "site", "kind": "static", "publish_dir": "/etc", "port": 9811, "runtime": "systemd"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    for (name, binary, port) in [
        ("ok1", format!("{state_dir}/ok1/bin/ok1"), 9821),
        ("ok2", format!("{state_dir}/ok2/./bin/../ok2"), 9831),
    ] {
        let resp = send_as(
            &state,
            Some(&tenant),
            "POST",
            "/api/v1/orgs/acme/apps",
            Some(create(name, binary, port)),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED, "{name}");
    }

    // The shared artifact store is no tenant source: another org's blob and
    // the caller's own org's blob are both refused (registry deploys resolve
    // hashes themselves and never read binary_path).
    let blob = |name: &str, bytes: &[u8]| {
        let src = dir.path().join(name);
        std::fs::write(&src, bytes).unwrap();
        src
    };
    let foreign = state
        .artifacts
        .put_file(&blob("foreign", b"other tenant's binary"))
        .await
        .unwrap();
    let own = state
        .artifacts
        .put_file(&blob("own", b"acme binary"))
        .await
        .unwrap();
    for (org, hash) in [("other", &foreign), ("acme", &own)] {
        sqlx::query("INSERT OR IGNORE INTO organizations (id, slug, name) VALUES (?, ?, ?)")
            .bind(org)
            .bind(org)
            .bind(org)
            .execute(&state.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO artifacts (id, org_id, hash) VALUES (?, ?, ?)")
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(org)
            .bind(hash)
            .execute(&state.pool)
            .await
            .unwrap();
    }
    for hash in [&foreign, &own] {
        let path = state.artifacts.path_for(hash).unwrap();
        let resp = send_as(
            &state,
            Some(&tenant),
            "POST",
            "/api/v1/orgs/acme/apps",
            Some(create("blob", path.to_string_lossy().into_owned(), 9841)),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{hash}");
    }

    // A name that collides with an existing host directory under state_dir
    // (the default is /var/lib) is not the app's to read from.
    std::fs::create_dir_all(format!("{state_dir}/postgresql")).unwrap();
    std::fs::write(format!("{state_dir}/postgresql/secret"), b"x").unwrap();
    let resp = send_as(
        &state,
        Some(&tenant),
        "POST",
        "/api/v1/orgs/acme/apps",
        Some(create(
            "postgresql",
            format!("{state_dir}/postgresql/secret"),
            9871,
        )),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Clearing a command turns argv[0] into a copied binary: re-checked.
    let resp = send_as(
        &state,
        Some(&tenant),
        "POST",
        "/api/v1/orgs/acme/apps",
        Some(json!({"name": "cmd", "command": ["/bin/sh", "-c", "true"], "port": 9851, "runtime": "systemd"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let resp = send_as(
        &state,
        Some(&tenant),
        "PATCH",
        &format!("/api/v1/orgs/acme/apps/{id}"),
        Some(json!({"command": null})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Operators keep arbitrary host paths.
    let resp = send_as(
        &state,
        None,
        "POST",
        "/api/v1/orgs/default/apps",
        Some(create("hostbin", "/usr/bin/true".into(), 9861)),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn quota_put_is_operator_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    seeded_token(&state, 880040, "tenant", "acme", "owner", "admin").await;
    let owner = principal(&state, 880040, "tenant").await;
    assert_eq!(owner.role_in("acme"), Some(crate::authz::Role::Owner));

    let body: crate::routes::quotas::QuotaBody =
        serde_json::from_value(json!({"max_apps": 9999})).unwrap();
    let err = crate::routes::quotas::put(
        axum::extract::State(state.clone()),
        axum::Extension(owner),
        axum::extract::Path("acme".to_string()),
        axum::Json(body),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, turaes_core::Error::Forbidden(_)), "{err}");

    // Reads stay with org members; operators set any org's ceilings.
    let resp = send_as(
        &state,
        None,
        "PUT",
        "/api/v1/orgs/acme/quota",
        Some(json!({"max_apps": 3})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let tenant = seeded_token(&state, 880041, "reader", "acme", "viewer", "read").await;
    let body = body_json(
        send_as(
            &state,
            Some(&tenant),
            "GET",
            "/api/v1/orgs/acme/quota",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(body["quota"]["max_apps"], 3);
}

#[tokio::test]
async fn platform_alerts_are_operator_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let tenant = seeded_token(&state, 880050, "tenant", "acme", "admin", "admin").await;
    sqlx::query(
        "INSERT INTO alerts (id, org_id, kind, key, subject) \
         VALUES ('plat1', NULL, 'backup_stale', 'backup', 'backups are stale')",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    let body = body_json(
        send_as(
            &state,
            Some(&tenant),
            "GET",
            "/api/v1/orgs/acme/alerts",
            None,
        )
        .await,
    )
    .await;
    assert!(body["alerts"].as_array().unwrap().is_empty(), "{body}");
    let resp = send_as(
        &state,
        Some(&tenant),
        "POST",
        "/api/v1/orgs/acme/alerts/plat1/resolve",
        Some(json!({})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Operators see and resolve it.
    let body =
        body_json(send_as(&state, None, "GET", "/api/v1/orgs/default/alerts", None).await).await;
    assert!(body["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == "plat1"));
    let resp = send_as(
        &state,
        None,
        "POST",
        "/api/v1/orgs/default/alerts/plat1/resolve",
        Some(json!({})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn proc_app_env_and_code_swaps_are_operator_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let developer = seeded_token(&state, 880060, "devel", "default", "developer", "deploy").await;
    // Tests default to driver = "proc", so this operator-made app is proc.
    let resp = send_as(
        &state,
        None,
        "POST",
        "/api/v1/orgs/default/apps",
        Some(json!({"name": "rootapp", "binary_path": "/bin/true", "port": 9901})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let app = body_json(resp).await["application"].clone();
    assert_eq!(app["runtime"], "proc");
    let id = app["id"].as_str().unwrap().to_string();
    let env = format!("/api/v1/orgs/default/apps/{id}/env/LD_PRELOAD");

    let resp = send_as(
        &state,
        Some(&developer),
        "PUT",
        &env,
        Some(json!({"value": "/tmp/x.so"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = send_as(&state, Some(&developer), "DELETE", &env, None).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // Pinned registry deploys and rollbacks swap the code a root process runs.
    let resp = send_as(
        &state,
        Some(&developer),
        "POST",
        &format!("/api/v1/orgs/default/apps/{id}/deploy"),
        Some(json!({"version": "1.0.0"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = send_as(
        &state,
        Some(&developer),
        "POST",
        &format!("/api/v1/orgs/default/apps/{id}/rollback"),
        Some(json!({})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Operators may; developers keep env on confined (systemd) apps.
    let resp = send_as(
        &state,
        None,
        "PUT",
        &env,
        Some(json!({"value": "/tmp/x.so"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let resp = send_as(&state, None, "DELETE", &env, None).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = send_as(
        &state,
        None,
        "POST",
        "/api/v1/orgs/default/apps",
        Some(json!({"name": "confined", "binary_path": "/bin/true", "port": 9911, "runtime": "systemd"})),
    )
    .await;
    let cid = body_json(resp).await["application"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let resp = send_as(
        &state,
        Some(&developer),
        "PUT",
        &format!("/api/v1/orgs/default/apps/{cid}/env/PATH"),
        Some(json!({"value": "/usr/bin"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn create_rejects_reserved_names() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    for name in ["turaes", "turaes-agent", "root", "systemctl"] {
        let resp = post_json(
            router.clone(),
            "/api/v1/orgs/default/apps",
            json!({"name": name, "binary_path": "/bin/true", "port": 9300}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        let body = body_json(resp).await;
        assert!(
            body["detail"].as_str().unwrap().contains("reserved"),
            "{name}: {body}"
        );
    }
}

#[tokio::test]
async fn create_refuses_unmanaged_file_at_install_path() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    std::fs::create_dir_all(dir.path().join("bin")).unwrap();
    std::fs::write(dir.path().join("bin/stray"), "#!/bin/sh\n").unwrap();

    let resp = post_json(
        router.clone(),
        "/api/v1/orgs/default/apps",
        json!({"name": "stray", "binary_path": "/bin/true", "port": 9301}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("not managed by turaes"),
        "{body}"
    );
    // The stray file is left untouched.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("bin/stray")).unwrap(),
        "#!/bin/sh\n"
    );
}

#[tokio::test]
async fn apply_refuses_unmanaged_file_at_install_path() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    std::fs::create_dir_all(dir.path().join("bin")).unwrap();
    std::fs::write(dir.path().join("bin/strayapply"), "x").unwrap();
    let yaml = "name: strayapply\nbinary: /bin/true\nport: 9302\n";
    let err = apply_manifest(&state, "default", yaml, dir.path(), false)
        .await
        .unwrap_err();
    assert!(
        matches!(err, turaes_core::Error::FieldConflict { .. }),
        "{err}"
    );
    let reserved = apply_manifest(
        &state,
        "default",
        "name: turaes\nbinary: /bin/true\nport: 9303\n",
        dir.path(),
        false,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(reserved, turaes_core::Error::FieldValidation { .. }),
        "{reserved}"
    );
}

#[tokio::test]
async fn redeploy_and_recreate_reuse_managed_install_path() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let bin = write_health_server(dir.path());
    let id = create_app(&router, "again", &bin, 9304).await;

    let deploy = |id: String| {
        let router = router.clone();
        async move {
            router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/api/v1/orgs/default/apps/{id}/deploy"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }
    };
    // Each slot installs its own binary.
    assert_eq!(deploy(id.clone()).await, StatusCode::OK);
    assert!(dir.path().join("bin/again.a").exists());
    assert_eq!(deploy(id.clone()).await, StatusCode::OK);
    assert!(dir.path().join("bin/again.b").exists());

    // Delete drops the installed binary, so the name is free again.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    for name in ["again", "again.a", "again.b"] {
        assert!(!dir.path().join("bin").join(name).exists(), "{name}");
    }
    create_app(&router, "again", &bin, 9304).await;
}

#[test]
fn doctor_flags_bin_dir_on_path() {
    for dir in ["/usr/local/bin", "/usr/bin/", "/bin"] {
        assert!(!crate::check_bin_dir_off_path(dir).ok, "{dir}");
    }
    assert!(crate::check_bin_dir_off_path("/var/lib/turaes/bin").ok);
}

#[tokio::test]
async fn create_name_guard_reserved_then_state_dir() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let tenant = seeded_token(&state, 880090, "tenant", "acme", "admin", "admin").await;
    let state_dir = state.cfg.runtime.state_dir.clone();
    std::fs::create_dir_all(format!("{state_dir}/legacydata")).unwrap();
    let command_app = |name: &str, port: u16| json!({"name": name, "command": ["/bin/sh", "-c", "true"], "port": port, "runtime": "systemd"});

    // Reserved wins over everything else, for tenants too.
    let resp = send_as(
        &state,
        Some(&tenant),
        "POST",
        "/api/v1/orgs/acme/apps",
        Some(command_app("turaes", 9881)),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // An existing state dir is off limits to tenants even for command apps
    // (no deploy source involved): the first deploy would chown it.
    let resp = send_as(
        &state,
        Some(&tenant),
        "POST",
        "/api/v1/orgs/acme/apps",
        Some(command_app("legacydata", 9882)),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(body_json(resp).await["detail"]
        .as_str()
        .unwrap()
        .contains("already exists on this host"));

    // Operators may adopt it.
    let resp = send_as(
        &state,
        None,
        "POST",
        "/api/v1/orgs/default/apps",
        Some(command_app("legacydata", 9883)),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
}

/// A router with auth enforced and tight write/sign-in floors.
async fn limited_router(
    dir: &std::path::Path,
    limiter: crate::security::RateLimiter,
) -> (AppState, axum::Router) {
    let mut state = test_state(dir).await;
    state.auth_disabled = false;
    let router = app::build_router_with_limits(state.clone(), limiter);
    (state, router)
}

fn session_post(state: &AppState, github_id: i64, login: &str) -> Request<Body> {
    let token = state.issuer.mint(github_id, login, None).unwrap();
    Request::builder()
        .method("POST")
        .uri("/api/v1/orgs")
        .header("cookie", format!("turaes_session={token}"))
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap()
}

fn anonymous_post() -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/v1/orgs/default/apps")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap()
}

#[tokio::test]
async fn anonymous_writes_do_not_drain_authenticated_buckets() {
    let dir = tempfile::tempdir().unwrap();
    let (state, router) =
        limited_router(dir.path(), crate::security::RateLimiter::new(60, 600, 2)).await;

    // Far more anonymous mutations than the per-principal floor: all are
    // rejected by auth, none by the limiter.
    for _ in 0..20 {
        let resp = router.clone().oneshot(anonymous_post()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // The operator still has their full allowance.
    for _ in 0..2 {
        let resp = router
            .clone()
            .oneshot(session_post(&state, 1001, "alice"))
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let resp = router
        .clone()
        .oneshot(session_post(&state, 1001, "alice"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().contains_key("retry-after"));
    let body = body_json(resp).await;
    assert!(body["detail"].as_str().unwrap().contains("rate limit"));

    // A different principal has an independent bucket.
    let resp = router
        .clone()
        .oneshot(session_post(&state, 1002, "bob"))
        .await
        .unwrap();
    assert_ne!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn session_probe_and_logout_are_not_rate_limited() {
    let dir = tempfile::tempdir().unwrap();
    let (_, router) =
        limited_router(dir.path(), crate::security::RateLimiter::new(1, 1, 600)).await;
    for _ in 0..10 {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/auth/me")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/auth/logout")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}

#[tokio::test]
async fn sign_in_limit_is_per_remote_peer() {
    use axum::extract::ConnectInfo;
    let dir = tempfile::tempdir().unwrap();
    let (_, router) =
        limited_router(dir.path(), crate::security::RateLimiter::new(1, 600, 600)).await;
    let login_from = |peer: &str| {
        let mut req = Request::builder()
            .uri("/auth/login")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(peer.parse::<std::net::SocketAddr>().unwrap()));
        req
    };

    let first = router.clone().oneshot(login_from("203.0.113.7:5000")).await;
    assert_ne!(first.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    let again = router.clone().oneshot(login_from("203.0.113.7:5001")).await;
    assert_eq!(again.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    // A second remote client is unaffected.
    let other = router
        .clone()
        .oneshot(login_from("198.51.100.4:5000"))
        .await;
    assert_ne!(other.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    // Loopback peers (everything behind the proxy) share one bucket.
    let local = router.clone().oneshot(login_from("127.0.0.1:6000")).await;
    assert_ne!(local.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    let local = router.clone().oneshot(login_from("127.0.0.1:6001")).await;
    assert_eq!(local.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn preview_pages_are_not_embedded() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/preview/registry.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    // The real dashboard is still embedded.
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ---- One-time membership bootstrap ------------------------------------------

#[tokio::test]
async fn removed_member_is_not_rebootstrapped() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    // The dev user signs in first and owns `default`; the next user is viewer.
    crate::authz::resolve(&state, 0, "dev", Some("Dev mode"))
        .await
        .unwrap();
    let member = crate::authz::resolve(&state, 4242, "leaver", None)
        .await
        .unwrap();
    assert_eq!(member.role_in("default"), Some(crate::authz::Role::Viewer));

    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/orgs/default/members/{}", member.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Their next request must not quietly re-add them to `default`.
    let again = crate::authz::resolve(&state, 4242, "leaver", None)
        .await
        .unwrap();
    assert!(again.orgs.is_empty(), "{:?}", again.orgs);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM memberships WHERE user_id = ?")
        .bind(&member.id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn invited_user_keeps_only_the_invited_membership() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    crate::authz::resolve(&state, 0, "dev", Some("Dev mode"))
        .await
        .unwrap();
    let router = test_router(dir.path()).await;
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/orgs/default/members")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"github_id": 5151, "role": "developer"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // First sign-in after the invite: bootstrap runs once and adds nothing.
    let user = crate::authz::resolve(&state, 5151, "invitee", None)
        .await
        .unwrap();
    assert_eq!(user.orgs.len(), 1);
    assert_eq!(user.role_in("default"), Some(crate::authz::Role::Developer));
    let done: bool =
        sqlx::query_scalar("SELECT bootstrapped_at IS NOT NULL FROM users WHERE id = ?")
            .bind(&user.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert!(done);
}

#[tokio::test]
async fn resolve_skips_redundant_user_writes() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let user = crate::authz::resolve(&state, 0, "dev", Some("Dev mode"))
        .await
        .unwrap();
    sqlx::query("UPDATE users SET last_seen_at = '2000-01-01 00:00:00' WHERE id = ?")
        .bind(&user.id)
        .execute(&state.pool)
        .await
        .unwrap();
    // Stale last_seen: refreshed.
    crate::authz::resolve(&state, 0, "dev", Some("Dev mode"))
        .await
        .unwrap();
    let seen: String = sqlx::query_scalar("SELECT last_seen_at FROM users WHERE id = ?")
        .bind(&user.id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_ne!(seen, "2000-01-01 00:00:00");
    // Fresh and unchanged: left alone (marker value survives).
    sqlx::query("UPDATE users SET last_seen_at = datetime('now', '-1 minute') WHERE id = ?")
        .bind(&user.id)
        .execute(&state.pool)
        .await
        .unwrap();
    let before: String = sqlx::query_scalar("SELECT last_seen_at FROM users WHERE id = ?")
        .bind(&user.id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    crate::authz::resolve(&state, 0, "dev", Some("Dev mode"))
        .await
        .unwrap();
    let after: String = sqlx::query_scalar("SELECT last_seen_at FROM users WHERE id = ?")
        .bind(&user.id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(before, after);
    // A changed login is written immediately.
    crate::authz::resolve(&state, 0, "dev-renamed", Some("Dev mode"))
        .await
        .unwrap();
    let login: String = sqlx::query_scalar("SELECT login FROM users WHERE id = ?")
        .bind(&user.id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(login, "dev-renamed");
}

/// Kills every proc-runtime instance of an app (legacy + both slots) on drop,
/// so a failing assertion never leaks the test's HTTP servers.
struct ProcAppGuard {
    state_dir: std::path::PathBuf,
    name: String,
}

impl ProcAppGuard {
    fn new(state: &AppState, name: &str) -> Self {
        Self {
            state_dir: std::path::Path::new(&state.cfg.runtime.state_dir).join(name),
            name: name.to_string(),
        }
    }
}

impl Drop for ProcAppGuard {
    fn drop(&mut self) {
        for instance in [
            self.name.clone(),
            format!("{}-a", self.name),
            format!("{}-b", self.name),
        ] {
            let pid_file = self.state_dir.join(format!("{instance}.pid"));
            if let Ok(pid) = std::fs::read_to_string(&pid_file) {
                // A crashed instance leaves its pid file; ignore "no such process".
                let _ = std::process::Command::new("kill")
                    .arg(pid.trim())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }
}

async fn load_app(state: &AppState, id: &str) -> turaes_core::models::Application {
    sqlx::query_as("SELECT * FROM applications WHERE id = ?")
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn slot_deploy_keeps_the_previous_slot_build_installed() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "twobuilds");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "twobuilds", &source, 9470).await;

    let build1 = std::fs::read(&source).unwrap();
    let (_, out) = crate::deploy::deploy_app(&state, &load_app(&state, &id).await)
        .await
        .unwrap();
    assert_eq!(out.state, turaes_runtime::RunState::Running);

    // build2 differs only by a trailing comment; enough for a distinct file.
    let mut build2 = build1.clone();
    build2.extend_from_slice(b"# build2\n");
    std::fs::write(&source, &build2).unwrap();
    crate::deploy::deploy_app(&state, &load_app(&state, &id).await)
        .await
        .unwrap();
    assert_eq!(load_app(&state, &id).await.active_port, Some(10470));

    // Slot A (blue) still holds build1: a restart there brings back the
    // previous build, not the one slot B (green) was just deployed with.
    let bin = dir.path().join("bin");
    assert_eq!(std::fs::read(bin.join("twobuilds.a")).unwrap(), build1);
    assert_eq!(std::fs::read(bin.join("twobuilds.b")).unwrap(), build2);
    assert!(!bin.join("twobuilds").exists());
}

#[tokio::test]
async fn delete_removes_slot_and_legacy_binaries() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let id = create_app(&router, "gone", "/bin/true", 9471).await;
    // As left by a pre-slot install plus deploys to both slots.
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["gone", "gone.a", "gone.b"] {
        std::fs::write(bin.join(name), "x").unwrap();
    }

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    for name in ["gone", "gone.a", "gone.b"] {
        assert!(!bin.join(name).exists(), "{name}");
    }
}

#[tokio::test]
async fn create_refuses_names_that_overlap_slot_instances() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;
    let create = |name: &str, port: u16| {
        post_json(
            router.clone(),
            "/api/v1/orgs/default/apps",
            json!({"name": name, "binary_path": "/bin/true", "port": port}),
        )
    };

    // `foo`'s slot A is `foo-a`: the slotted app blocks the suffixed name...
    assert_eq!(create("foo", 9472).await.status(), StatusCode::CREATED);
    let resp = create("foo-a", 9473).await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(body_json(resp).await["detail"]
        .as_str()
        .unwrap()
        .contains("'foo'"));
    // ...and an existing suffixed app blocks its stem.
    assert_eq!(create("bar-b", 9474).await.status(), StatusCode::CREATED);
    assert_eq!(create("bar", 9475).await.status(), StatusCode::CONFLICT);
    // Unrelated suffixes stay allowed.
    assert_eq!(create("foo-c", 9476).await.status(), StatusCode::CREATED);

    // A stray file at a slot install path is as foreign as one at the base.
    std::fs::create_dir_all(dir.path().join("bin")).unwrap();
    std::fs::write(dir.path().join("bin/stray.b"), "x").unwrap();
    assert_eq!(create("stray", 9477).await.status(), StatusCode::CONFLICT);
}

async fn slot_state(
    state: &AppState,
    app: &turaes_core::models::Application,
    slot: turaes_runtime::Slot,
) -> turaes_runtime::RunState {
    let offset = state.cfg.runtime.slot_offset as i64;
    let port = match slot {
        turaes_runtime::Slot::A => app.port,
        turaes_runtime::Slot::B => app.port + offset,
    };
    let spec = crate::deploy::spec_for_slot(&state.cfg, app, Some(slot), port as u16);
    crate::deploy::runtime_for(&state.cfg, &app.runtime)
        .status(&spec)
        .await
        .unwrap()
}

/// Poll until `slot` reports stopped (drains run in the background).
async fn wait_until_stopped(
    state: &AppState,
    app: &turaes_core::models::Application,
    slot: turaes_runtime::Slot,
) {
    for _ in 0..150 {
        if slot_state(state, app, slot).await == turaes_runtime::RunState::Stopped {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("slot {slot:?} was never drained");
}

async fn assert_slot_serves(state: &AppState, port: i64) {
    let resp = state
        .http
        .get(format!("http://127.0.0.1:{port}/health"))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

#[tokio::test]
async fn deploy_rereads_the_slot_pointer_under_the_lock() {
    use turaes_runtime::Slot;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "stalerow");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "stalerow", &source, 9480).await;
    crate::deploy::deploy_app(&state, &load_app(&state, &id).await)
        .await
        .unwrap();

    // Both callers read the row while slot A was active, as two requests
    // racing for the lock would. The second must see B active and target A,
    // not restart the live slot B in place.
    let stale = load_app(&state, &id).await;
    assert_eq!(stale.active_port, Some(9480));
    crate::deploy::deploy_app(&state, &stale).await.unwrap();
    assert_eq!(load_app(&state, &id).await.active_port, Some(10480));
    crate::deploy::deploy_app(&state, &stale).await.unwrap();
    let app = load_app(&state, &id).await;
    assert_eq!(app.active_port, Some(9480));

    wait_until_stopped(&state, &app, Slot::B).await;
    assert_eq!(
        slot_state(&state, &app, Slot::A).await,
        turaes_runtime::RunState::Running
    );
    assert_slot_serves(&state, 9480).await;
}

#[tokio::test]
async fn drain_never_stops_the_slot_a_later_deploy_made_active() {
    use turaes_runtime::Slot;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}/test.db?mode=rwc", dir.path().display());
    let mut cfg = test_config(dir.path(), &url);
    // Long enough that deploy #3 cuts back to slot A before deploy #2's
    // drain of A fires; short enough to keep the test quick.
    cfg.runtime.drain_secs = 1;
    let pool = db::connect(&cfg.database.url).await.unwrap();
    db::migrate(&pool).await.unwrap();
    let state = AppState::for_test(Arc::new(cfg), pool);
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "draincheck");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "draincheck", &source, 9481).await;

    let deploy = || async {
        crate::deploy::deploy_app(&state, &load_app(&state, &id).await)
            .await
            .unwrap()
    };
    deploy().await; // A active, nothing to drain
    deploy().await; // B active, schedules the drain of A
    deploy().await; // A active again, schedules the drain of B
    let app = load_app(&state, &id).await;
    assert_eq!(app.active_port, Some(9481));

    // Drains queue on the deploy lock in schedule order, so once B (drained
    // second) is stopped, deploy #2's drain of A has already run.
    wait_until_stopped(&state, &app, Slot::B).await;
    assert_eq!(
        slot_state(&state, &app, Slot::A).await,
        turaes_runtime::RunState::Running
    );
    assert_slot_serves(&state, 9481).await;
}

/// A second process on the same database: nothing in memory is shared.
fn other_process(state: &AppState) -> AppState {
    AppState::for_test(state.cfg.clone(), state.pool.clone())
}

/// End a server the way a crash does.
async fn kill(server: tokio::task::JoinHandle<()>) {
    server.abort();
    let _ = server.await;
}

/// Statuses of an app's deployments, oldest first.
async fn deploy_statuses(state: &AppState, id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT status FROM deployments WHERE application_id = ? ORDER BY rowid")
        .bind(id)
        .fetch_all(&state.pool)
        .await
        .unwrap()
}

async fn wait_for_statuses(state: &AppState, id: &str, want: &[&str]) {
    let mut got = Vec::new();
    for _ in 0..200 {
        got = deploy_statuses(state, id).await;
        if got == want {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("deployments are {got:?}, not {want:?}");
}

/// A build that never answers its health check.
fn write_hanging_build(dir: &std::path::Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("hangs");
    std::fs::write(&path, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_string_lossy().into_owned()
}

#[tokio::test]
async fn interrupted_deploy_is_finished_after_a_restart() {
    use turaes_runtime::{RunState, Slot};
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "cutoff");
    let good = write_health_server(dir.path());
    let id = create_app(&router, "cutoff", &good, 9486).await;
    crate::deploy::deploy_app(&state, &load_app(&state, &id).await)
        .await
        .unwrap();
    crate::reconcile::finish(&state).await;

    // Hangs in its health gate until the marker exists.
    let marker = dir.path().join("ready");
    let slow = dir.path().join("slow");
    std::fs::write(
        &slow,
        format!(
            "#!/bin/sh\nwhile [ ! -e {} ]; do sleep 0.1; done\nexec {good}\n",
            marker.display()
        ),
    )
    .unwrap();
    let hash = state.artifacts.put_file(&slow).await.unwrap();

    let first = other_process(&state);
    let server = tokio::spawn(crate::reconcile::run(first.clone()));
    crate::deploy::queue_hash(
        &first,
        &load_app(&state, &id).await,
        &hash,
        Default::default(),
    )
    .await
    .unwrap();
    wait_for_statuses(&state, &id, &["running", "installing"]).await;
    kill(server).await;
    assert_eq!(load_app(&state, &id).await.active_port, Some(9486));

    std::fs::write(&marker, "").unwrap();
    let server = tokio::spawn(crate::reconcile::run(other_process(&state)));
    wait_for_statuses(&state, &id, &["running", "running"]).await;
    let app = load_app(&state, &id).await;
    assert_eq!(app.active_port, Some(10486));
    wait_until_stopped(&state, &app, Slot::A).await;
    assert_eq!(slot_state(&state, &app, Slot::B).await, RunState::Running);
    kill(server).await;
}

#[tokio::test]
async fn deploy_interrupted_twice_is_given_up() {
    use turaes_runtime::{RunState, Slot};
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "twice");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "twice", &source, 9487).await;
    crate::deploy::deploy_app(&state, &load_app(&state, &id).await)
        .await
        .unwrap();
    crate::reconcile::finish(&state).await;
    let app = load_app(&state, &id).await;
    let hash = state
        .artifacts
        .put_file(std::path::Path::new(&write_hanging_build(dir.path())))
        .await
        .unwrap();
    crate::deploy::queue_hash(&state, &app, &hash, Default::default())
        .await
        .unwrap();
    for attempt in 1..=2 {
        let server = tokio::spawn(crate::reconcile::run(other_process(&state)));
        // The status alone may still be from the attempt before.
        for _ in 0..200 {
            let attempts: i64 = sqlx::query_scalar("SELECT max(attempts) FROM deployments")
                .fetch_one(&state.pool)
                .await
                .unwrap();
            if attempts == attempt {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        wait_for_statuses(&state, &id, &["running", "installing"]).await;
        for _ in 0..100 {
            if slot_state(&state, &app, Slot::B).await == RunState::Running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        kill(server).await;
    }

    let server = tokio::spawn(crate::reconcile::run(other_process(&state)));
    wait_for_statuses(&state, &id, &["running", "failed"]).await;
    wait_until_stopped(&state, &app, Slot::B).await;
    let app = load_app(&state, &id).await;
    assert_eq!(
        (app.status.as_str(), app.active_port),
        ("running", Some(9487))
    );
    assert_slot_serves(&state, 9487).await;
    kill(server).await;
}

#[tokio::test]
async fn deploy_outlives_the_request_that_asked_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "hangup");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "hangup", &source, 9488).await;
    let server = tokio::spawn(crate::reconcile::run(other_process(&state)));

    let uri = format!("/api/v1/orgs/default/apps/{id}/deploy");
    let request = tokio::spawn(async move { post_json(router, &uri, json!({})).await });
    for _ in 0..200 {
        let audited: i64 =
            sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'app.deploy'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        if audited == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());

    wait_for_statuses(&state, &id, &["running"]).await;
    assert_slot_serves(&state, 9488).await;
    kill(server).await;
}

#[tokio::test]
async fn only_the_newest_queued_deploy_runs() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "newest");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "newest", &source, 9489).await;
    let app = load_app(&state, &id).await;
    let hanging = state
        .artifacts
        .put_file(std::path::Path::new(&write_hanging_build(dir.path())))
        .await
        .unwrap();
    let older = crate::deploy::queue_hash(&state, &app, &hanging, Default::default())
        .await
        .unwrap();
    // As from the command line next to a running server.
    let cli = other_process(&state);
    let newer = crate::deploy::queue_app(&cli, &app).await.unwrap();
    let server = tokio::spawn(crate::reconcile::run(state.clone()));
    let (older, newer) = tokio::join!(
        crate::reconcile::wait(&state, &older),
        crate::reconcile::wait(&cli, &newer)
    );
    assert!(matches!(
        older.unwrap_err(),
        turaes_core::Error::Conflict(_)
    ));
    newer.unwrap();
    assert_eq!(
        deploy_statuses(&state, &id).await,
        ["superseded", "running"]
    );
    // It never ran, so there is nothing to go back to.
    let resp = post_json(
        router,
        &format!("/api/v1/orgs/default/apps/{id}/rollback"),
        json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    kill(server).await;
}

#[tokio::test]
async fn command_without_a_server_stops_the_replaced_slot_before_it_exits() {
    use turaes_runtime::{RunState, Slot};
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "oneshot");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "oneshot", &source, 9490).await;
    for _ in 0..2 {
        let deploy = crate::cli::AppCommand::Deploy {
            name: "oneshot".into(),
        };
        crate::commands::run(&other_process(&state), deploy, None, false)
            .await
            .unwrap();
    }
    let app = load_app(&state, &id).await;
    assert_eq!(app.active_port, Some(10490));
    assert_eq!(slot_state(&state, &app, Slot::A).await, RunState::Stopped);
    assert_eq!(slot_state(&state, &app, Slot::B).await, RunState::Running);
}

#[tokio::test]
async fn deploy_queued_for_another_server_does_not_start_here() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let source = write_health_server(dir.path());
    let id = create_app(&router, "movedin", &source, 9492).await;
    sqlx::query("INSERT INTO servers (id, name, address) VALUES ('w9', 'w9', '')")
        .execute(&state.pool)
        .await
        .unwrap();
    let move_to = |server: &'static str| {
        router.clone().oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "server_id": server }).to_string()))
                .unwrap(),
        )
    };
    assert_eq!(move_to("w9").await.unwrap().status(), StatusCode::OK);
    crate::deploy::queue_app(&state, &load_app(&state, &id).await)
        .await
        .unwrap();
    assert_eq!(deploy_statuses(&state, &id).await, ["queued"]);
    assert_eq!(move_to("local").await.unwrap().status(), StatusCode::OK);
    assert_eq!(deploy_statuses(&state, &id).await, ["superseded"]);
}

/// An app deployed with nobody left working on the queue.
async fn deployed_app(
    state: &AppState,
    dir: &std::path::Path,
    name: &str,
    port: u16,
) -> (String, ProcAppGuard) {
    let procs = ProcAppGuard::new(state, name);
    let source = write_health_server(dir);
    let id = create_app(&app::build_router(state.clone()), name, &source, port).await;
    crate::deploy::deploy_app(state, &load_app(state, &id).await)
        .await
        .unwrap();
    crate::reconcile::finish(state).await;
    (id, procs)
}

async fn ask(state: &AppState, id: &str, action: &str) -> Option<i64> {
    crate::deploy::request_action(state, &load_app(state, id).await, action)
        .await
        .unwrap()
}

#[tokio::test]
async fn stop_is_carried_out_after_a_restart_of_turaes() {
    use turaes_runtime::{RunState, Slot};
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let (id, _procs) = deployed_app(&state, dir.path(), "latestop", free_port()).await;
    // Whoever asked is gone, and so is the server.
    ask(&other_process(&state), &id, "stop").await;

    let server = tokio::spawn(crate::reconcile::run(other_process(&state)));
    let app = load_app(&state, &id).await;
    wait_until_stopped(&state, &app, Slot::A).await;
    for _ in 0..100 {
        if desired_state(&state, &id).await == "stopped" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let mut memo = crate::monitor::AppMemo::default();
    monitor_passes(&state, &id, &mut memo).await;
    assert_eq!(slot_state(&state, &app, Slot::A).await, RunState::Stopped);
    assert_eq!(load_app(&state, &id).await.status, "stopped");
    kill(server).await;
}

#[tokio::test]
async fn actions_and_deploys_run_in_the_order_asked() {
    use turaes_runtime::RunState;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let (id, _procs) = deployed_app(&state, dir.path(), "inorder", free_port()).await;
    let app = load_app(&state, &id).await;

    // Deploy, then stop: ends stopped.
    let deploy = crate::deploy::queue_app(&state, &app).await.unwrap();
    let stop = ask(&state, &id, "stop").await;
    crate::reconcile::wait(&state, &deploy).await.unwrap();
    let st = crate::reconcile::wait_for_action(&state, &id, stop).await;
    assert_eq!(st.unwrap(), RunState::Stopped);
    crate::reconcile::finish(&state).await;
    assert_eq!(desired_state(&state, &id).await, "stopped");

    // Stop, then deploy: ends running.
    ask(&state, &id, "start").await;
    ask(&state, &id, "stop").await;
    let deploy = crate::deploy::queue_app(&state, &app).await.unwrap();
    crate::reconcile::wait(&state, &deploy).await.unwrap();
    crate::reconcile::finish(&state).await;
    assert_eq!(desired_state(&state, &id).await, "running");
}

#[tokio::test]
async fn newer_request_replaces_a_waiting_one() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let (id, _procs) = deployed_app(&state, dir.path(), "changed", free_port()).await;
    let stop = ask(&state, &id, "stop").await;
    assert_eq!(ask(&state, &id, "stop").await, stop, "a double click");
    let restart = ask(&state, &id, "restart").await;
    assert!(matches!(
        crate::reconcile::wait_for_action(&state, &id, stop).await,
        Err(turaes_core::Error::Conflict(_))
    ));
    crate::reconcile::wait_for_action(&state, &id, restart)
        .await
        .unwrap();
    assert_eq!(desired_state(&state, &id).await, "running");
}

#[tokio::test]
async fn command_removes_an_app_the_server_is_deploying() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let (id, procs) = deployed_app(&state, dir.path(), "goner", free_port()).await;
    let server = tokio::spawn(crate::reconcile::run(other_process(&state)));
    let hanging = state
        .artifacts
        .put_file(std::path::Path::new(&write_hanging_build(dir.path())))
        .await
        .unwrap();
    let app = load_app(&state, &id).await;
    crate::deploy::queue_hash(&state, &app, &hanging, Default::default())
        .await
        .unwrap();
    wait_for_statuses(&state, &id, &["running", "installing"]).await;

    let remove = crate::cli::AppCommand::Remove {
        name: "goner".into(),
    };
    crate::commands::run(&other_process(&state), remove, None, false)
        .await
        .unwrap();
    for file in ["goner-a.pid", "goner-b.pid"] {
        assert!(!procs.state_dir.join(file).exists(), "{file}");
    }
    for bin in ["goner.a", "goner.b"] {
        assert!(!dir.path().join("bin").join(bin).exists(), "{bin}");
    }
    kill(server).await;
}

#[tokio::test]
async fn failure_during_a_shutdown_is_not_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let (id, _procs) = deployed_app(&state, dir.path(), "goingdown", free_port()).await;
    let app = load_app(&state, &id).await;
    // Fails right away: there is no such build.
    let missing = format!("sha256:{}", "0".repeat(64));
    let deploy = crate::deploy::queue_hash(&state, &app, &missing, Default::default())
        .await
        .unwrap();

    let first = other_process(&state);
    first
        .stopping
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let server = tokio::spawn(crate::reconcile::run(first.clone()));
    let err = crate::reconcile::wait(&first, &deploy).await.unwrap_err();
    assert!(err.to_string().contains("restarting"), "{err}");
    assert_eq!(
        deploy_statuses(&state, &id).await,
        ["running", "installing"]
    );
    kill(server).await;

    let server = tokio::spawn(crate::reconcile::run(other_process(&state)));
    wait_for_statuses(&state, &id, &["running", "failed"]).await;
    kill(server).await;
}

#[tokio::test]
async fn refused_settings_stay_a_client_error() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let pubdir = dir.path().join("site");
    std::fs::create_dir(&pubdir).unwrap();
    let yaml = format!(
        "name: nosite\nkind: static\nport: 9491\npublish_dir: {}\n",
        pubdir.display()
    );
    apply_manifest(&state, "default", &yaml, dir.path(), false)
        .await
        .unwrap();
    std::fs::remove_dir(&pubdir).unwrap();
    let id: String = sqlx::query_scalar("SELECT id FROM applications WHERE name = 'nosite'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    let uri = format!("/api/v1/orgs/default/apps/{id}/deploy");
    let resp = post_json(router, &uri, json!({})).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body_json(resp).await["detail"]
        .as_str()
        .unwrap()
        .contains("is not a directory"));
    assert_eq!(deploy_statuses(&state, &id).await, ["failed"]);
}

/// Enough monitor passes to cross the unhealthy threshold.
async fn monitor_passes(state: &AppState, id: &str, memo: &mut crate::monitor::AppMemo) {
    for _ in 0..5 {
        crate::monitor::watch_app(state, &load_app(state, id).await, memo)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn monitor_leaves_a_stopped_app_stopped() {
    use turaes_runtime::{RunState, Slot};
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "staysdown");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "staysdown", &source, 9483).await;
    crate::deploy::deploy_app(&state, &load_app(&state, &id).await)
        .await
        .unwrap();
    // The monitor has seen the app healthy, as it has for any running app.
    let mut memo = crate::monitor::AppMemo::default();
    monitor_passes(&state, &id, &mut memo).await;
    let resp = post_json(
        router,
        &format!("/api/v1/orgs/default/apps/{id}/stop"),
        json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    monitor_passes(&state, &id, &mut memo).await;

    let app = load_app(&state, &id).await;
    assert_eq!(app.status, "stopped");
    assert_eq!(slot_state(&state, &app, Slot::A).await, RunState::Stopped);
}

#[tokio::test]
async fn unique_visitors_are_the_latest_estimate_not_the_highest() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query("INSERT INTO applications (id, name, binary_path, port) VALUES ('a', 'a', '', 1)")
        .execute(&state.pool)
        .await
        .unwrap();
    assert_eq!(
        crate::commands::visits_24h(&state.pool, "a").await.unwrap(),
        (0, 0)
    );
    for (region, visits, uniques, age) in [
        ("ID", 5, 40, "-3 hours"),
        ("ID", 2, 7, "-1 hours"),
        ("SG", 1, 9, "-2 hours"),
        ("SG", 1, 90, "-25 hours"),
    ] {
        sqlx::query(
            "INSERT INTO visit_metrics (id, application_id, region, visits, uniques, recorded_at) \
             VALUES (lower(hex(randomblob(8))), 'a', ?, ?, ?, datetime('now', ?))",
        )
        .bind(region)
        .bind(visits)
        .bind(uniques)
        .bind(age)
        .execute(&state.pool)
        .await
        .unwrap();
    }
    assert_eq!(
        crate::commands::visits_24h(&state.pool, "a").await.unwrap(),
        (8, 9)
    );
}

#[tokio::test]
async fn old_history_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query("INSERT INTO applications (id, name, binary_path, port) VALUES ('a', 'a', '', 1)")
        .execute(&state.pool)
        .await
        .unwrap();
    for (id, age) in [("old", "-31 days"), ("new", "-29 days")] {
        for sql in [
            "INSERT INTO app_metrics (id, application_id, recorded_at) \
             VALUES (?1, 'a', datetime('now', ?2))",
            "INSERT INTO visit_metrics (id, application_id, recorded_at) \
             VALUES (?1, 'a', datetime('now', ?2))",
            "INSERT INTO health_results (id, application_id, status, checked_at) \
             VALUES (?1, 'a', 'healthy', datetime('now', ?2))",
            "INSERT INTO server_metrics (id, server_id, recorded_at) \
             VALUES (?1, 'local', datetime('now', ?2))",
            "INSERT INTO events (id, application_id, kind, message, created_at) \
             VALUES (?1, 'a', 'health', '', datetime('now', ?2))",
            // Of an app that was deleted.
            "INSERT INTO events (id, kind, message, created_at) \
             VALUES (?1 || '-gone', 'health', '', datetime('now', ?2))",
        ] {
            sqlx::query(sql)
                .bind(id)
                .bind(age)
                .execute(&state.pool)
                .await
                .unwrap();
        }
    }

    crate::monitor::cleanup(&state).await.unwrap();

    let left: Vec<(String, String)> = sqlx::query_as(
        "SELECT 'app', id FROM app_metrics UNION ALL SELECT 'visit', id FROM visit_metrics \
         UNION ALL SELECT 'health', id FROM health_results \
         UNION ALL SELECT 'server', id FROM server_metrics \
         UNION ALL SELECT 'event', id FROM events ORDER BY 1, 2",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap();
    let left: Vec<String> = left
        .into_iter()
        .map(|(t, id)| format!("{t} {id}"))
        .collect();
    assert_eq!(
        left,
        [
            "app new",
            "event new",
            "event new-gone",
            "health new",
            "server new",
            "visit new"
        ]
    );
}

#[tokio::test]
async fn apps_that_hang_do_not_delay_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = test_state(dir.path()).await;
    let mut cfg = (*state.cfg).clone();
    cfg.monitor.interval_secs = 1;
    state.cfg = std::sync::Arc::new(cfg);
    // Connections are accepted by the kernel and never answered.
    let hangs = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let works = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (hang_port, work_port) = (
        hangs.local_addr().unwrap().port(),
        works.local_addr().unwrap().port(),
    );
    let ok = axum::Router::new().fallback(|| async { "ok" });
    tokio::spawn(async move { axum::serve(works, ok).await });
    for (id, port) in [("a", hang_port), ("b", hang_port), ("z", work_port)] {
        sqlx::query(
            "INSERT INTO applications (id, name, binary_path, port, active_port, runtime, \
             status, desired_state, auto_restart) \
             VALUES (?1, 'par' || ?1, '', ?2, ?2, 'proc', 'running', 'running', 0)",
        )
        .bind(id)
        .bind(port)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    let mut memo = crate::monitor::Memos::new();
    let started = std::time::Instant::now();
    for _ in 0..2 {
        crate::monitor::tick(&state, &mut memo, &mut None)
            .await
            .unwrap();
    }

    // Before a hanging app even reaches its 5 second limit.
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let checked: Vec<(String, i64)> = sqlx::query_as(
        "SELECT application_id, count(*) FROM health_results GROUP BY application_id",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap();
    assert_eq!(checked, [("z".to_string(), 2)]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_app_whose_port_was_taken_is_parked_at_once() {
    use std::os::unix::fs::MetadataExt;
    if std::fs::metadata("/proc/self").unwrap().uid() == 0 {
        return; // Root may hold any port.
    }
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    // Answers every check, but runs as the user of this test, not the app's.
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = other.local_addr().unwrap().port();
    let ok = axum::Router::new().fallback(|| async { "ok" });
    tokio::spawn(async move { axum::serve(other, ok).await });
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port, active_port, runtime, status, \
         desired_state, auto_restart) \
         VALUES ('t1', 'nobody', '', ?1, ?1, 'systemd', 'running', 'running', 0)",
    )
    .bind(port)
    .execute(&state.pool)
    .await
    .unwrap();

    let mut memo = crate::monitor::AppMemo::default();
    crate::monitor::watch_app(&state, &load_app(&state, "t1").await, &mut memo)
        .await
        .unwrap();

    assert_eq!(load_app(&state, "t1").await.status, "unhealthy");
    let why: String = sqlx::query_scalar("SELECT error_message FROM health_results")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert!(why.contains("another program"), "{why}");
}

async fn app_action(router: &axum::Router, id: &str, action: &str) {
    let resp = post_json(
        router.clone(),
        &format!("/api/v1/orgs/default/apps/{id}/{action}"),
        json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{action}");
}

async fn desired_state(state: &AppState, id: &str) -> String {
    sqlx::query_scalar("SELECT desired_state FROM applications WHERE id = ?")
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn local_apps_record_what_was_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "intent");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "intent", &source, 9484).await;
    assert_eq!(desired_state(&state, &id).await, "stopped");

    let deploy = || async { crate::deploy::deploy_app(&state, &load_app(&state, &id).await).await };
    deploy().await.unwrap();
    assert_eq!(desired_state(&state, &id).await, "running");
    app_action(&router, &id, "stop").await;
    assert_eq!(desired_state(&state, &id).await, "stopped");

    // A build that does not start changes nothing about the stopped app.
    std::fs::write(&source, "#!/bin/sh\nexit 1\n").unwrap();
    assert!(deploy().await.is_err());
    assert_eq!(desired_state(&state, &id).await, "stopped");
    assert_eq!(load_app(&state, &id).await.status, "stopped");

    app_action(&router, &id, "start").await;
    assert_eq!(desired_state(&state, &id).await, "running");
}

#[tokio::test]
async fn a_started_app_is_not_judged_by_checks_from_before() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    let _procs = ProcAppGuard::new(&state, "comeback");
    let source = write_health_server(dir.path());
    let id = create_app(&router, "comeback", &source, 9485).await;
    crate::deploy::deploy_app(&state, &load_app(&state, &id).await)
        .await
        .unwrap();
    // It went down by itself and the monitor noticed.
    sqlx::query("UPDATE applications SET auto_restart = 0 WHERE id = ?")
        .bind(&id)
        .execute(&state.pool)
        .await
        .unwrap();
    let app = load_app(&state, &id).await;
    crate::deploy::runtime_for(&state.cfg, "proc")
        .stop(&crate::deploy::active_spec(&state.cfg, &app))
        .await
        .unwrap();
    let mut memo = crate::monitor::AppMemo::default();
    monitor_passes(&state, &id, &mut memo).await;
    assert_eq!(load_app(&state, &id).await.status, "unhealthy");

    app_action(&router, &id, "start").await;
    for _ in 0..50 {
        if state
            .http
            .get("http://127.0.0.1:9485/health")
            .send()
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // One good check: fewer than it takes to earn "healthy" from scratch.
    crate::monitor::watch_app(&state, &load_app(&state, &id).await, &mut memo)
        .await
        .unwrap();
    assert_eq!(load_app(&state, &id).await.status, "running");
}

#[tokio::test]
async fn monitor_restarts_a_worker_that_died() {
    use turaes_runtime::{RunState, Slot};
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let _procs = ProcAppGuard::new(&state, "diedworker");
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port, kind, command, runtime) \
         VALUES ('w1', 'diedworker', '', 0, 'worker', '[\"/bin/sleep\",\"300\"]', 'proc')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    crate::deploy::deploy_app(&state, &load_app(&state, "w1").await)
        .await
        .unwrap();
    let app = load_app(&state, "w1").await;
    let spec = crate::deploy::active_spec(&state.cfg, &app);
    // Gone without anyone asking for a stop.
    crate::deploy::runtime_for(&state.cfg, "proc")
        .stop(&spec)
        .await
        .unwrap();

    monitor_passes(&state, "w1", &mut crate::monitor::AppMemo::default()).await;

    let app = load_app(&state, "w1").await;
    assert_eq!(slot_state(&state, &app, Slot::A).await, RunState::Running);
    assert_eq!(app.status, "running");
}

/// `foo` and `foo-a` can coexist on hosts that predate the overlap guard.
/// Deleting one must leave the binary the other still runs from.
#[tokio::test]
async fn delete_spares_the_binary_of_an_overlapping_legacy_app() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = test_router(dir.path()).await;
    let id = create_app(&router, "pair", "/bin/true", 9481).await;
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port) \
         VALUES ('legacy-pair-a', 'pair-a', '/bin/true', 9482)",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["pair.a", "pair-a"] {
        std::fs::write(bin.join(name), "x").unwrap();
    }
    let resp = router
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/orgs/default/apps/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    assert!(!bin.join("pair.a").exists());
    assert!(bin.join("pair-a").exists());
}

/// Serve `body` for every request on an ephemeral loopback port.
async fn serve_static_body(body: &'static [u8]) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(move || async move { body });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn agent_fetch_rejects_tampered_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let store = turaes_core::artifact::ArtifactStore::new(dir.path());
    let claimed = format!("sha256:{}", sha256_hex(b"genuine binary"));
    let base = serve_static_body(b"tampered binary").await;

    let err = crate::agent::fetch_artifact(&store, &reqwest::Client::new(), &base, "tok", &claimed)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("mismatch"), "{err}");
    assert!(!store.has(&claimed));
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("sha256"))
        .map(|rd| rd.filter_map(|e| e.ok()).collect())
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "store must stay empty: {leftovers:?}");
}

#[tokio::test]
async fn agent_fetch_stores_verified_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let store = turaes_core::artifact::ArtifactStore::new(dir.path());
    let hash = format!("sha256:{}", sha256_hex(b"genuine binary"));
    let base = serve_static_body(b"genuine binary").await;

    let path = crate::agent::fetch_artifact(&store, &reqwest::Client::new(), &base, "tok", &hash)
        .await
        .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"genuine binary");
    assert!(store.has(&hash));
}

#[tokio::test]
async fn create_server_rejects_injection_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let router = test_router(dir.path()).await;

    let bad = [
        json!({"name": "w\nTURAES_ENV", "address": "10.0.0.12"}),
        json!({"name": "Worker", "address": "10.0.0.12"}),
        json!({"name": "w1", "address": "-oProxyCommand=sh"}),
        json!({"name": "w1", "address": "10.0.0.12", "ssh_host": "-oProxyCommand=sh"}),
        json!({"name": "w1", "address": "10.0.0.12", "ssh_user": "-oProxyCommand=sh"}),
        json!({"name": "w1", "address": "10.0.0.12", "ssh_user": "root@evil"}),
        json!({"name": "w1", "address": "10.0.0.12", "ssh_port": 0}),
    ];
    for payload in bad {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/servers")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "{payload}");
        assert!(body_json(resp).await["detail"].is_string());
    }

    let ok = json!({"name": "w1", "address": "10.0.0.12", "ssh_host": "node1.internal", "ssh_user": "deploy", "ssh_port": 2222});
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/servers")
                .header("content-type", "application/json")
                .body(Body::from(ok.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}

fn reg_req(name: &str, agent_token: &str) -> crate::grpc::pb::RegisterRequest {
    crate::grpc::pb::RegisterRequest {
        join_token: "test-join".into(),
        name: name.into(),
        address: "10.0.0.40".into(),
        version: "0".into(),
        agent_token: agent_token.into(),
    }
}

async fn heartbeat_ok(state: &AppState, token: &str) -> bool {
    crate::grpc::heartbeat(
        state,
        crate::grpc::pb::HeartbeatRequest {
            agent_token: token.into(),
        },
    )
    .await
    .is_ok()
}

#[tokio::test]
async fn register_refuses_rebinding_a_bound_server() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;

    let first = crate::grpc::register(&state, reg_req("bound", ""))
        .await
        .unwrap();

    // Join token alone cannot take over the name.
    let err = crate::grpc::register(&state, reg_req("bound", ""))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::AlreadyExists);
    let err = crate::grpc::register(&state, reg_req("bound", "not-the-token"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::AlreadyExists);
    assert!(heartbeat_ok(&state, &first.agent_token).await);
    let refused: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'agent.rebind_refused'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(refused, 2);

    // The current owner may rotate; the old token stops working.
    let rotated = crate::grpc::register(&state, reg_req("bound", &first.agent_token))
        .await
        .unwrap();
    assert_eq!(rotated.server_id, first.server_id);
    assert!(!heartbeat_ok(&state, &first.agent_token).await);
    assert!(heartbeat_ok(&state, &rotated.agent_token).await);

    // An operator reset reopens the name for a fresh agent.
    assert!(
        crate::grpc::reset_agent_binding(&state.pool, &first.server_id)
            .await
            .unwrap()
    );
    let fresh = crate::grpc::register(&state, reg_req("bound", ""))
        .await
        .unwrap();
    assert_eq!(fresh.server_id, first.server_id);
    assert!(!heartbeat_ok(&state, &rotated.agent_token).await);
}

#[tokio::test]
async fn register_binds_operator_created_server_once() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());

    // Created by an operator, never joined: no agent binding yet.
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/servers")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name": "pending-1", "address": "10.0.0.41"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["server"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let reg = crate::grpc::register(&state, reg_req("pending-1", ""))
        .await
        .unwrap();
    assert_eq!(reg.server_id, id);
    let err = crate::grpc::register(&state, reg_req("pending-1", ""))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::AlreadyExists);
}

#[tokio::test]
async fn register_validates_name_and_address() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;

    let mut bad_addr = reg_req("w-addr", "");
    bad_addr.address = "10.0.0.1\nTURAES_ENV".into();
    let err = crate::grpc::register(&state, bad_addr).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);

    let err = crate::grpc::register(&state, reg_req("Bad Name", ""))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);

    // An empty address on rotation keeps the recorded one.
    let first = crate::grpc::register(&state, reg_req("w-keep", ""))
        .await
        .unwrap();
    let mut again = reg_req("w-keep", &first.agent_token);
    again.address = String::new();
    crate::grpc::register(&state, again).await.unwrap();
    let address: String = sqlx::query_scalar("SELECT address FROM servers WHERE name = 'w-keep'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(address, "10.0.0.40");
}

#[tokio::test]
async fn agent_token_file_is_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state").join("agent.token");
    crate::agent::save_agent_token(&path, "one").await.unwrap();
    crate::agent::save_agent_token(&path, "two").await.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn edge_rpcs_disabled_without_edge_token() {
    use crate::grpc::pb::{EdgeCertsRequest, EdgeRoutesRequest};

    let dir = tempfile::tempdir().unwrap();
    let mut state = test_state(dir.path()).await;
    let mut cfg = (*state.cfg).clone();
    cfg.agent.edge_token = String::new();
    state.cfg = Arc::new(cfg);

    for token in ["", "test-join"] {
        let err = crate::grpc::edge_routes(
            &state,
            EdgeRoutesRequest {
                token: token.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert!(err.message().contains("TURAES_EDGE_TOKEN"));
        let err = crate::grpc::edge_certs(
            &state,
            EdgeCertsRequest {
                token: token.into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    // An edge token equal to the join token is treated as unset.
    let mut cfg = (*state.cfg).clone();
    cfg.agent.edge_token = cfg.agent.join_token.clone();
    state.cfg = Arc::new(cfg);
    let err = crate::grpc::edge_certs(
        &state,
        EdgeCertsRequest {
            token: "test-join".into(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
}

/// Write a throwaway CA and a localhost leaf signed by it into `dir`, using
/// the openssl CLI (generated per run so no private key is ever committed).
/// Returns `None` when openssl is unavailable.
fn make_test_tls(dir: &std::path::Path) -> Option<(String, String, String)> {
    let run = |args: &[&str]| {
        std::process::Command::new("openssl")
            .args(args)
            .current_dir(dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    };
    std::fs::write(
        dir.join("ext.cnf"),
        "subjectAltName=DNS:localhost,IP:127.0.0.1\n\
         basicConstraints=critical,CA:FALSE\n\
         keyUsage=critical,digitalSignature\n\
         extendedKeyUsage=serverAuth\n",
    )
    .ok()?;
    let ok = run(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
        "-days",
        "2",
        "-subj",
        "/CN=turaes test CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]) && run(&[
        "req",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        "server.key",
        "-out",
        "server.csr",
        "-subj",
        "/CN=localhost",
    ]) && run(&[
        "x509",
        "-req",
        "-in",
        "server.csr",
        "-CA",
        "ca.pem",
        "-CAkey",
        "ca.key",
        "-CAcreateserial",
        "-out",
        "server.pem",
        "-days",
        "2",
        "-extfile",
        "ext.cnf",
    ]);
    if !ok {
        return None;
    }
    let p = |f: &str| dir.join(f).to_string_lossy().into_owned();
    Some((p("ca.pem"), p("server.pem"), p("server.key")))
}

#[tokio::test]
async fn grpc_serves_tls_and_clients_verify_it() {
    let dir = tempfile::tempdir().unwrap();
    let tls_dir = dir.path().join("tls");
    std::fs::create_dir_all(&tls_dir).unwrap();
    let Some((ca, cert, key)) = make_test_tls(&tls_dir) else {
        eprintln!("skipping: openssl not available");
        return;
    };

    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut state = test_state(dir.path()).await;
    let mut cfg = (*state.cfg).clone();
    cfg.grpc.enabled = true;
    cfg.grpc.port = port;
    cfg.grpc.tls_cert = cert;
    cfg.grpc.tls_key = key;
    state.cfg = Arc::new(cfg);
    tokio::spawn(crate::grpc::serve(state));

    let url = format!("https://localhost:{port}");
    let mut client = None;
    for _ in 0..50 {
        if let Ok(c) = crate::grpc::connect(&url, Some(&ca)).await {
            client = Some(c);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let mut client = client.expect("TLS connect with the test CA");
    let reg = client
        .register(reg_req("tls-node", ""))
        .await
        .expect("register over TLS")
        .into_inner();
    assert!(!reg.agent_token.is_empty());

    // Without the private CA the server certificate is not trusted.
    let untrusted = match crate::grpc::connect(&url, None).await {
        Err(_) => true,
        Ok(mut c) => c.register(reg_req("tls-other", "")).await.is_err(),
    };
    assert!(untrusted);
    // A plaintext client cannot talk to the TLS listener.
    let plaintext = match crate::grpc::connect(&format!("http://127.0.0.1:{port}"), None).await {
        Err(_) => true,
        Ok(mut c) => c.register(reg_req("tls-plain", "")).await.is_err(),
    };
    assert!(plaintext);
}

/// Resetting the binding of a live agent must not leave it polling with a dead
/// token: it exits so its supervisor can restart it into a new registration.
#[tokio::test]
async fn agent_exits_when_its_binding_is_reset() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = futures::stream::unfold(listener, |l| async move {
        let conn = l.accept().await.map(|(tcp, _)| tcp);
        Some((conn, l))
    });
    let service = crate::grpc::pb::control_server::ControlServer::new(
        crate::grpc::ControlService::new(state.clone()),
    );
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(incoming),
    );

    let args = || crate::agent::AgentArgs {
        control: format!("http://{addr}"),
        http: "http://127.0.0.1:9".into(),
        token: state.cfg.agent.join_token.clone(),
        name: "live-1".into(),
        address: "10.0.0.77".into(),
        interval: 5,
        token_file: dir.path().join("agent.token").to_string_lossy().into(),
        control_ca: None,
        public_address: String::new(),
    };
    let agent = tokio::spawn(crate::agent::run(state.cfg.clone(), args()));
    let bound = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT id FROM servers WHERE name = 'live-1' AND agent_token_hash IS NOT NULL",
        )
        .fetch_optional(&state.pool)
        .await
        .unwrap()
    };
    let mut id = None;
    for _ in 0..100 {
        id = bound().await;
        if id.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let id = id.expect("agent registered");
    assert!(crate::grpc::reset_agent_binding(&state.pool, &id)
        .await
        .unwrap());

    let err = tokio::time::timeout(std::time::Duration::from_secs(20), agent)
        .await
        .expect("agent exits after the reset")
        .unwrap()
        .unwrap_err();
    assert!(err.to_string().contains("agent token rejected"), "{err}");

    // The restarted agent joins again under the same server row.
    let restarted = tokio::spawn(crate::agent::run(state.cfg.clone(), args()));
    let mut again = None;
    for _ in 0..100 {
        again = bound().await;
        if again.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    restarted.abort();
    server.abort();
    assert_eq!(again.as_deref(), Some(id.as_str()));
}

/// A worker follows stop, start, restart and a redeploy of the same build. It
/// removes an app the control plane no longer lists, and deleting that app must
/// not touch something of the same name on the control plane's host.
#[tokio::test]
async fn agent_follows_the_whole_life_of_an_app() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let state = test_state(dir.path()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = futures::stream::unfold(listener, |l| async move {
        let conn = l.accept().await.map(|(tcp, _)| tcp);
        Some((conn, l))
    });
    let service = crate::grpc::pb::control_server::ControlServer::new(
        crate::grpc::ControlService::new(state.clone()),
    );
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(incoming),
    );

    // The worker shares the artifact store, so it has nothing to download.
    let node = dir.path().join("node");
    let mut cfg = (*state.cfg).clone();
    cfg.runtime.bin_dir = node.join("bin").to_string_lossy().into();
    cfg.runtime.state_dir = node.join("state").to_string_lossy().into();
    cfg.runtime.env_dir = node.join("env").to_string_lossy().into();
    let _procs = ProcAppGuard {
        state_dir: node.join("state/remoteapp"),
        name: "remoteapp".into(),
    };
    let script = write_health_server(dir.path());
    let hash = state
        .artifacts
        .put_file(std::path::Path::new(&script))
        .await
        .unwrap();
    sqlx::query("INSERT INTO servers (id, name, address) VALUES ('w1', 'w1', '10.0.0.9')")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port, args, runtime, server_id) \
         VALUES ('ra', 'remoteapp', '/srv/remoteapp', ?, '60', 'proc', 'w1')",
    )
    .bind(port)
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO app_servers (id, application_id, server_id, port) \
         VALUES ('ras', 'ra', 'w1', ?)",
    )
    .bind(port)
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash) \
         VALUES ('rad', 'ra', 'queued', ?)",
    )
    .bind(&hash)
    .execute(&state.pool)
    .await
    .unwrap();

    let cfg = Arc::new(cfg);
    let start_agent = || {
        let args = crate::agent::AgentArgs {
            control: format!("http://{addr}"),
            http: "http://127.0.0.1:9".into(),
            token: state.cfg.agent.join_token.clone(),
            name: "w1".into(),
            address: "10.0.0.9".into(),
            interval: 5,
            token_file: node.join("agent.token").to_string_lossy().into(),
            control_ca: None,
            public_address: String::new(),
        };
        tokio::spawn(crate::agent::run(cfg.clone(), args))
    };
    let agent = start_agent();
    let wait = |path: std::path::PathBuf, present: bool| async move {
        for _ in 0..300 {
            if path.exists() == present {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{} present != {present}", path.display());
    };
    let pid_file = node.join("state/remoteapp/remoteapp.pid");
    wait(pid_file.clone(), true).await;

    let settles = |sql: &'static str, want: &'static str| {
        let pool = state.pool.clone();
        async move {
            let mut got = String::new();
            for _ in 0..300 {
                got = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
                if got == want {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("{sql}: {got}, not {want}");
        }
    };
    const APP: &str = "SELECT status FROM applications WHERE id = 'ra'";
    const LATEST: &str = "SELECT id || ' ' || status FROM deployments \
                          WHERE application_id = 'ra' ORDER BY rowid DESC LIMIT 1";
    let post = |action: &'static str| {
        let router = app::build_router(state.clone());
        async move {
            let resp = router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/api/v1/orgs/default/apps/ra/{action}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let body = body_json(resp).await;
            assert_eq!(status, StatusCode::OK, "{action}: {body}");
            assert_eq!(body["state"], "unknown", "{action}");
        }
    };
    let pid = || std::fs::read_to_string(&pid_file).unwrap_or_default();
    settles(LATEST, "rad running").await;
    settles(APP, "running").await;

    // Its log can be read from here, and nothing keeps reading afterwards.
    let log = node.join("state/remoteapp/remoteapp.log");
    std::fs::write(&log, "hello from w1\n").unwrap();
    let within = std::time::Duration::from_secs(10);
    let mut viewing = state.logs.open("w1", "remoteapp").unwrap();
    let line = tokio::time::timeout(within, viewing.next()).await.unwrap();
    assert_eq!(line, Ok("hello from w1".into()));
    let mut elsewhere = state.logs.open("w1", "../etc").unwrap();
    let line = tokio::time::timeout(within, elsewhere.next())
        .await
        .unwrap();
    assert_eq!(line, Err(crate::logs::why::NOT_INSTALLED.into()));
    let log = log.to_string_lossy().to_string();
    let reading = || {
        std::fs::read_dir("/proc").unwrap().flatten().any(|p| {
            std::fs::read(p.path().join("cmdline"))
                .is_ok_and(|c| String::from_utf8_lossy(&c).contains(&log))
        })
    };
    assert!(reading());
    drop(viewing);
    for _ in 0..100 {
        if !reading() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(!reading(), "the tail outlived its viewer");

    post("stop").await;
    settles(APP, "stopped").await;
    assert!(!pid_file.exists());
    // Stopping is not a deploy, so it leaves the deployment history alone.
    settles(LATEST, "rad running").await;

    post("start").await;
    settles(APP, "running").await;
    let before = pid();
    assert!(!before.is_empty());

    post("restart").await;
    for _ in 0..300 {
        if !pid().is_empty() && pid() != before {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_ne!(pid(), before, "restarted");

    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash) \
         VALUES ('again', 'ra', 'queued', ?)",
    )
    .bind(&hash)
    .execute(&state.pool)
    .await
    .unwrap();
    settles(LATEST, "again running").await;
    // By now the agent has polled more than twice.
    settles(
        "SELECT CASE WHEN count(*) > 0 AND min(mem_total_bytes) > 0 THEN 'sampled' ELSE 'none' END \
         FROM server_metrics WHERE server_id = 'w1'",
        "sampled",
    )
    .await;

    // A new agent leaves the running app alone, and says so.
    let record = node.join("agent.apps.json");
    let running = || std::fs::read_to_string(&record).unwrap().contains("again");
    assert!(running());
    let before = pid();
    let forget_status = || async {
        sqlx::query("UPDATE applications SET status = 'unknown' WHERE id = 'ra'")
            .execute(&state.pool)
            .await
            .unwrap();
    };
    agent.abort();
    let _ = agent.await;
    forget_status().await;
    let agent = start_agent();
    settles(APP, "running").await;
    assert_eq!(pid(), before, "left alone");

    // One that died meanwhile is started again.
    agent.abort();
    let _ = agent.await;
    forget_status().await;
    let _ = std::process::Command::new("kill")
        .args(["-9", before.trim()])
        .status();
    let agent = start_agent();
    settles(APP, "running").await;
    let after = pid();
    assert_ne!(after, before, "started again");

    // So is one whose last deploy was not finished.
    agent.abort();
    let _ = agent.await;
    forget_status().await;
    let body = std::fs::read_to_string(&record).unwrap();
    std::fs::write(&record, body.replace("again", "earlier")).unwrap();
    let agent = start_agent();
    settles(APP, "running").await;
    assert_ne!(pid(), after, "installed again");
    assert!(running());

    let own = std::path::Path::new(&state.cfg.runtime.state_dir).join("remoteapp");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("remoteapp.log"), "unrelated").unwrap();
    let resp = app::build_router(state.clone())
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/orgs/default/apps/ra")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(own.join("remoteapp.log").exists());

    wait(node.join("env/remoteapp.env"), false).await;
    assert!(!pid_file.exists());
    assert!(!node.join("bin/remoteapp").exists());
    agent.abort();
    server.abort();
}

/// A rebuilt control plane lists no apps; that must not wipe the worker.
#[tokio::test]
async fn agent_forgets_apps_of_an_earlier_registration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.apps.json");
    std::fs::write(&path, r#"{"server_id":"old","apps":{"keep":"systemd"}}"#).unwrap();
    let same = crate::agent::Installed::load(&path, "old").await;
    assert!(format!("{same:?}").contains("keep"));
    let fresh = crate::agent::Installed::load(&path, "new").await;
    assert!(!format!("{fresh:?}").contains("keep"), "{fresh:?}");
}

/// Two orgs pushed identical bytes: the store keeps one blob, so either org
/// dropping its metadata must not take the file from the other.
#[tokio::test]
async fn registry_delete_keeps_blob_other_orgs_use() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let router = app::build_router(state.clone());
    sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ('other', 'other', 'Other')")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port, org_id) \
         VALUES ('oa', 'otherapp', '/bin/true', 9610, 'other')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let delete = |hash: String| {
        let router = router.clone();
        async move {
            router
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(format!("/api/v1/orgs/default/registry/artifacts/{hash}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }
    };
    let own_row = |hash: String| {
        let pool = state.pool.clone();
        async move {
            sqlx::query("INSERT INTO artifacts (id, org_id, hash) VALUES (?, 'default', ?)")
                .bind(format!("mine-{hash}"))
                .bind(&hash)
                .execute(&pool)
                .await
                .unwrap();
        }
    };

    // Used by the other org as registry metadata, as a deployment, and as a
    // bundle member; the last blob is used by nobody else.
    let mut hashes = Vec::new();
    for bytes in [&b"row"[..], b"deployment", b"member", b"mine only"] {
        let hash = format!("sha256:{}", sha256_hex(bytes));
        state.artifacts.store_bytes(&hash, bytes).await.unwrap();
        own_row(hash.clone()).await;
        hashes.push(hash);
    }
    sqlx::query("INSERT INTO artifacts (id, org_id, hash) VALUES ('t1', 'other', ?)")
        .bind(&hashes[0])
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash) \
         VALUES ('od', 'oa', 'running', ?)",
    )
    .bind(&hashes[1])
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO releases (id, org_id, application_id, version, artifact_id, files_json) \
         VALUES ('or', 'other', 'oa', '1.0.0', 't1', ?)",
    )
    .bind(json!([{"path": "extra", "hash": hashes[2]}]).to_string())
    .execute(&state.pool)
    .await
    .unwrap();

    for hash in &hashes {
        assert_eq!(delete(hash.clone()).await, StatusCode::NO_CONTENT);
    }
    assert!(state.artifacts.has(&hashes[0]), "other org's artifact row");
    assert!(state.artifacts.has(&hashes[1]), "other org's deployment");
    assert!(state.artifacts.has(&hashes[2]), "other org's bundle member");
    assert!(!state.artifacts.has(&hashes[3]), "unused blob is deleted");
}

/// A pushed artifact without a release is kept for the orphan window, not
/// just for the one-hour upload grace period.
#[tokio::test]
async fn artifact_gc_keeps_recent_unreleased_pushes() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let hash = format!("sha256:{}", sha256_hex(b"pushed"));
    let path = state.artifacts.store_bytes(&hash, b"pushed").await.unwrap();
    age_file(&path, 2);
    sqlx::query("INSERT INTO artifacts (id, org_id, hash) VALUES ('p1', 'default', ?)")
        .bind(&hash)
        .execute(&state.pool)
        .await
        .unwrap();
    crate::gc::collect_artifacts(&state, false).await.unwrap();
    assert!(state.artifacts.has(&hash));

    sqlx::query("UPDATE artifacts SET created_at = datetime('now', '-31 days')")
        .execute(&state.pool)
        .await
        .unwrap();
    crate::gc::collect_artifacts(&state, false).await.unwrap();
    assert!(!state.artifacts.has(&hash));
}

/// In-memory stand-in for R2: path-style objects, listing, and the payload
/// hash check that makes R2 refuse corrupted uploads.
#[derive(Clone, Default)]
struct FakeR2 {
    objects: Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    down: Arc<std::sync::atomic::AtomicBool>,
    gets: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeR2 {
    async fn start(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .fallback(Self::handle)
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        url
    }

    async fn handle(
        axum::extract::State(fake): axum::extract::State<FakeR2>,
        req: Request<Body>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        use std::sync::atomic::Ordering;
        let (parts, body) = req.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let sha = parts.headers["x-amz-content-sha256"].to_str().unwrap();
        assert!(parts.headers.contains_key("authorization"));
        if fake.down.load(Ordering::SeqCst) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let key = parts.uri.path().trim_start_matches("/builds").to_string();
        let key = key.trim_start_matches('/').to_string();
        let mut objects = fake.objects.lock().unwrap();
        match parts.method.as_str() {
            "PUT" if sha256_hex(&body) != sha => (
                StatusCode::BAD_REQUEST,
                "<Error><Code>XAmzContentSHA256Mismatch</Code></Error>",
            )
                .into_response(),
            "PUT" => {
                objects.insert(key, body.to_vec());
                StatusCode::OK.into_response()
            }
            "DELETE" => {
                objects.remove(&key);
                StatusCode::NO_CONTENT.into_response()
            }
            "GET" if key.is_empty() => {
                // Two per page, to exercise paging.
                let query = parts.uri.query().unwrap();
                let arg = |name: &str| {
                    query
                        .split('&')
                        .find_map(|p| p.strip_prefix(&format!("{name}=")))
                        .map(|v| urlencoding::decode(v).unwrap().into_owned())
                        .unwrap_or_default()
                };
                let (prefix, after) = (arg("prefix"), arg("start-after"));
                let all: Vec<&String> = objects
                    .keys()
                    .filter(|k| k.starts_with(&prefix) && **k > after)
                    .collect();
                let keys: String = all
                    .iter()
                    .take(2)
                    .map(|k| format!("<Contents><Key>{k}</Key></Contents>"))
                    .collect();
                format!(
                    "<ListBucketResult><IsTruncated>{}</IsTruncated>{keys}</ListBucketResult>",
                    all.len() > 2
                )
                .into_response()
            }
            _ => {
                if parts.method == "GET" {
                    fake.gets.fetch_add(1, Ordering::SeqCst);
                }
                match objects.get(&key) {
                    Some(bytes) => bytes.clone().into_response(),
                    None => (
                        StatusCode::NOT_FOUND,
                        "<Error><Code>NoSuchKey</Code></Error>",
                    )
                        .into_response(),
                }
            }
        }
    }

    fn keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }
}

/// State whose artifacts and backups go to a fresh [`FakeR2`].
async fn r2_state(dir: &std::path::Path) -> (AppState, FakeR2, Arc<crate::r2::R2>) {
    let fake = FakeR2::default();
    let mut state = test_state(dir).await;
    let mut cfg = (*state.cfg).clone();
    cfg.r2.endpoint = fake.start().await;
    cfg.r2.bucket = "builds".into();
    cfg.r2.access_key_id = "id".into();
    cfg.r2.secret_access_key = "secret".into();
    cfg.r2.backup_retain = 3;
    cfg.validate().unwrap();
    let r2 = Arc::new(crate::r2::R2::from_config(&cfg.r2).unwrap());
    state.r2 = Some(r2.clone());
    state.cfg = Arc::new(cfg);
    (state, fake, r2)
}

/// Store bytes and register them as a recent push of the default org.
async fn push_blob(state: &AppState, bytes: &[u8]) -> (String, std::path::PathBuf) {
    let hash = format!("sha256:{}", sha256_hex(bytes));
    let path = state.artifacts.store_bytes(&hash, bytes).await.unwrap();
    sqlx::query("INSERT INTO artifacts (id, org_id, hash) VALUES (?, 'default', ?)")
        .bind(&hash)
        .bind(&hash)
        .execute(&state.pool)
        .await
        .unwrap();
    (hash, path)
}

#[tokio::test]
async fn r2_round_trip_uploads_drops_and_restores_artifacts() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let (state, fake, r2) = r2_state(dir.path()).await;
    r2.check().await.unwrap();
    assert!(fake.keys().is_empty(), "the check cleans up after itself");

    let (hash, path) = push_blob(&state, b"build one").await;
    let (_, fresh) = push_blob(&state, b"build two").await;
    let stray = format!("sha256:{}", sha256_hex(b"stray"));
    state.artifacts.store_bytes(&stray, b"stray").await.unwrap();

    // An outage reports an error, keeps every file, and the next pass recovers.
    fake.down.store(true, Ordering::SeqCst);
    assert!(crate::remote::upload_artifacts(&state, &r2).await.is_err());
    age_file(&path, 31 * 24);
    assert_eq!(
        crate::remote::drop_unused_local(&state, &r2).await.unwrap(),
        0
    );
    assert!(path.is_file(), "never dropped before R2 has it");
    fake.down.store(false, Ordering::SeqCst);
    assert_eq!(
        crate::remote::upload_artifacts(&state, &r2).await.unwrap(),
        2,
        "unreferenced blobs are not uploaded"
    );
    assert_eq!(
        crate::remote::upload_artifacts(&state, &r2).await.unwrap(),
        0
    );

    // Only the copy unused for longer than cache_days goes.
    assert_eq!(
        crate::remote::drop_unused_local(&state, &r2).await.unwrap(),
        1
    );
    assert!(!path.exists());
    assert!(fresh.is_file());

    // Concurrent requests share one download, and the file is runnable again.
    let (a, b) = tokio::join!(
        crate::remote::ensure_local(&state, &hash),
        crate::remote::ensure_local(&state, &hash)
    );
    assert!(a.unwrap() && b.unwrap());
    assert_eq!(fake.gets.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(&path).unwrap(), b"build one");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
    }

    // Unknown and malformed hashes are "not found", not errors.
    let missing = format!("sha256:{}", sha256_hex(b"never stored"));
    assert!(!crate::remote::ensure_local(&state, &missing).await.unwrap());
    assert!(!crate::remote::ensure_local(&state, "cmd:x").await.unwrap());
}

#[tokio::test]
async fn r2_never_trusts_tampered_or_vanished_objects() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake, r2) = r2_state(dir.path()).await;
    let (hash, path) = push_blob(&state, b"genuine").await;
    crate::remote::upload_artifacts(&state, &r2).await.unwrap();
    let key = fake.keys()[0].clone();
    assert_eq!(
        key,
        format!("turaes/artifacts/sha256/{}", sha256_hex(b"genuine"))
    );

    // Object gone from the bucket: keep the local copy and upload it again.
    fake.objects.lock().unwrap().clear();
    age_file(&path, 31 * 24);
    assert_eq!(
        crate::remote::drop_unused_local(&state, &r2).await.unwrap(),
        0
    );
    assert!(path.is_file());
    assert_eq!(
        crate::remote::upload_artifacts(&state, &r2).await.unwrap(),
        1
    );

    // Object swapped in the bucket: refused, nothing lands in the store.
    std::fs::remove_file(&path).unwrap();
    fake.objects
        .lock()
        .unwrap()
        .insert(key, b"malware".to_vec());
    assert!(crate::remote::ensure_local(&state, &hash).await.is_err());
    assert!(!path.exists());
}

#[tokio::test]
async fn r2_download_requires_access_and_gc_deletes_remote_copies() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let (state, fake, r2) = r2_state(dir.path()).await;
    let (hash, path) = push_blob(&state, b"build").await;
    crate::remote::upload_artifacts(&state, &r2).await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let router = app::build_router(state.clone());
    let get = || {
        let router = router.clone();
        let uri = format!("/api/v1/artifacts/{hash}");
        async move {
            router
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap()
        }
    };

    // No deployment names it: 404 without contacting R2.
    assert_eq!(get().await.status(), StatusCode::NOT_FOUND);
    assert_eq!(fake.gets.load(Ordering::SeqCst), 0);
    sqlx::query(
        "INSERT INTO applications (id, name, binary_path, port) VALUES ('ra', 'rapp', '/bin/true', 9620)",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash) VALUES ('rd', 'ra', 'running', ?)",
    )
    .bind(&hash)
    .execute(&state.pool)
    .await
    .unwrap();
    let resp = get().await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"build");

    // gc leaves R2 alone while something references the build...
    sqlx::query("UPDATE remote_artifacts SET uploaded_at = datetime('now', '-2 hours')")
        .execute(&state.pool)
        .await
        .unwrap();
    let report = crate::gc::collect_artifacts(&state, false).await.unwrap();
    assert_eq!(report.remote_removed, 0);
    // ...and deletes it afterwards, but not on a dry run.
    for table in ["deployments", "artifacts"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(&state.pool)
            .await
            .unwrap();
    }
    let dry = crate::gc::collect_artifacts(&state, true).await.unwrap();
    assert_eq!((dry.remote_removed, fake.keys().len()), (1, 1));
    let report = crate::gc::collect_artifacts(&state, false).await.unwrap();
    assert_eq!((report.remote_removed, fake.keys().len()), (1, 0));
}

#[tokio::test]
async fn r2_keeps_the_newest_backups_and_restores_them() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let (state, fake, r2) = r2_state(dir.path()).await;
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let snap = |day: u32| format!("turaes-2026010{day}T000000Z.db");
    for day in 1..=5 {
        std::fs::write(backups.join(snap(day)), format!("day {day}")).unwrap();
    }
    std::fs::write(backups.join("pre-migration-20260109T000000Z.db"), b"x").unwrap();

    // A file still being written is left for a later pass.
    let settle = Duration::from_secs(600);
    let sync = |settle| crate::remote::sync_backups(&state.cfg, &r2, settle);
    assert_eq!(sync(settle).await.unwrap(), 0);
    assert_eq!(sync(Duration::ZERO).await.unwrap(), 3);
    let listed = crate::remote::list_backups(&r2).await.unwrap();
    assert_eq!(listed, [snap(3), snap(4), snap(5)]);

    // A new snapshot pushes out the oldest; losing local files deletes nothing.
    std::fs::write(backups.join(snap(6)), b"day 6").unwrap();
    assert_eq!(sync(Duration::ZERO).await.unwrap(), 1);
    std::fs::remove_dir_all(&backups).unwrap();
    assert_eq!(sync(Duration::ZERO).await.unwrap(), 0);
    let listed = crate::remote::list_backups(&r2).await.unwrap();
    assert_eq!(listed, [snap(4), snap(5), snap(6)]);
    assert_eq!(fake.keys().len(), 3);

    let path = crate::remote::fetch_backup(&state.cfg, &r2, "latest")
        .await
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"day 6");
    for bad in ["../turaes.db", "turaes-20200101T000000Z.db"] {
        assert!(crate::remote::fetch_backup(&state.cfg, &r2, bad)
            .await
            .is_err());
    }
}

/// A signing key as GitHub's OIDC issuer would hold it, plus its public half.
/// Made with the openssl CLI so no private key is committed; `None` without it.
fn oidc_key(dir: &std::path::Path) -> Option<(jsonwebtoken::EncodingKey, serde_json::Value)> {
    use base64::Engine;
    let openssl = |args: &[&str]| {
        let out = std::process::Command::new("openssl")
            .args(args)
            .current_dir(dir)
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    };
    openssl(&["genrsa", "-traditional", "-out", "oidc.pem", "2048"])?;
    let modulus =
        String::from_utf8(openssl(&["rsa", "-in", "oidc.pem", "-noout", "-modulus"])?).ok()?;
    let hex = modulus.trim().strip_prefix("Modulus=")?.to_string();
    let n: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
        .collect();
    let n = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(n);
    let pem = std::fs::read(dir.join("oidc.pem")).ok()?;
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(&pem).ok()?;
    let jwks = json!({"keys": [
        {"kty": "RSA", "alg": "RS256", "use": "sig", "kid": "k1", "n": n, "e": "AQAB"}
    ]});
    Some((key, jwks))
}

/// A running build store that takes `shop` builds from `me/shop`, its URL and
/// a function that makes upload tokens.
async fn build_store(
    dir: &std::path::Path,
) -> Option<(String, impl Fn(i64, serde_json::Value) -> String)> {
    let (key, jwks) = oidc_key(dir)?;
    let serve = |router: axum::Router, listener: tokio::net::TcpListener| {
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    };
    let issuer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer_url = format!("http://{}", issuer.local_addr().unwrap());
    let keys = axum::routing::get(move || async move { axum::Json(jwks) });
    serve(axum::Router::new().route("/.well-known/jwks", keys), issuer);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let cfg = crate::builds::BuildsConfig {
        dir: dir.join("builds"),
        url: url.clone(),
        read_token_sha256: turaes_core::crypto::token_hash("reader"),
        admin_token_sha256: turaes_core::crypto::token_hash("admin"),
        sources: crate::builds::parse_sources("shop=me/shop@main:dev.yml").unwrap(),
        issuer: issuer_url.clone(),
    };
    serve(crate::builds::router(cfg).unwrap(), listener);
    let audience = url.clone();
    let sign = move |number: i64, changes: serde_json::Value| {
        let mut claims = json!({
            "iss": issuer_url, "aud": audience,
            "exp": chrono::Utc::now().timestamp() + 300,
            "repository": "me/shop", "ref": "refs/heads/main",
            "workflow_ref": "me/shop/.github/workflows/dev.yml@refs/heads/main",
            "event_name": "push", "run_number": number.to_string(),
            "sha": "0123456789abcdef0123456789abcdef01234567",
        });
        for (k, v) in changes.as_object().unwrap() {
            claims[k] = v.clone();
        }
        let mut head = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        head.kid = Some("k1".into());
        jsonwebtoken::encode(&head, &claims, &key).unwrap()
    };
    Some((url, sign))
}

async fn put_build(url: &str, token: &str, body: &[u8], sha256: &str) -> u16 {
    reqwest::Client::new()
        .put(format!("{url}/v1/shop"))
        .bearer_auth(token)
        .header("x-sha256", sha256)
        .body(body.to_vec())
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Only the configured repository, branch and workflow may upload, and only
/// the read token may read.
#[tokio::test]
async fn build_store_checks_who_uploads_and_who_reads() {
    let dir = tempfile::tempdir().unwrap();
    let Some((url, sign)) = build_store(dir.path()).await else {
        eprintln!("skipping: openssl not available");
        return;
    };
    let body = b"build one";
    let sum = sha256_hex(body);
    for (changes, want) in [
        (json!({"ref": "refs/heads/feature"}), 403),
        (json!({"repository": "someone/shop"}), 403),
        (
            json!({"workflow_ref": "me/shop/.github/workflows/other.yml@refs/heads/main"}),
            403,
        ),
        (json!({"event_name": "pull_request"}), 403),
        (json!({"aud": "https://elsewhere.example"}), 401),
        (json!({"iss": "https://elsewhere.example"}), 401),
        (json!({"exp": chrono::Utc::now().timestamp() - 3600}), 401),
    ] {
        let got = put_build(&url, &sign(1, changes.clone()), body, &sum).await;
        assert_eq!(got, want, "{changes}");
    }
    // Signed with something else entirely.
    let mut head = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    head.kid = Some("k1".into());
    let forged = jsonwebtoken::encode(
        &head,
        &json!({"repository": "me/shop"}),
        &jsonwebtoken::EncodingKey::from_secret(b"x").unwrap(),
    )
    .unwrap();
    assert_eq!(put_build(&url, &forged, body, &sum).await, 401);
    assert_eq!(
        put_build(&url, &sign(1, json!({})), body, &sha256_hex(b"no")).await,
        422
    );

    let get = |path: String, token: &'static str| {
        let url = format!("{url}{path}");
        async move {
            reqwest::Client::new()
                .get(url)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
        }
    };
    assert_eq!(get("/v1/shop/latest".into(), "reader").await.status(), 404);
    assert_eq!(put_build(&url, &sign(7, json!({})), body, &sum).await, 201);
    // A slower, older run finishing later does not become the newest build.
    assert_eq!(
        put_build(&url, &sign(6, json!({})), b"old", &sha256_hex(b"old")).await,
        201
    );
    assert_eq!(get("/v1/shop/latest".into(), "guess").await.status(), 401);
    let newest: serde_json::Value = get("/v1/shop/latest".into(), "reader")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        (&newest["number"], &newest["sha256"]),
        (&json!(7), &json!(sum))
    );
    let file = format!("/v1/shop/files/{sum}");
    assert_eq!(get(file.clone(), "guess").await.status(), 401);
    assert_eq!(get(file, "reader").await.bytes().await.unwrap(), &body[..]);
    let outside = get("/v1/shop/files/..%2findex.json".into(), "reader").await;
    assert_eq!(outside.status(), 404);

    // The oldest builds make room.
    for n in 8..=27 {
        let body = format!("build {n}");
        let sum = sha256_hex(body.as_bytes());
        assert_eq!(
            put_build(&url, &sign(n, json!({})), body.as_bytes(), &sum).await,
            201
        );
    }
    assert!(!dir.path().join("builds/shop").join(&sum).exists());
    let kept = std::fs::read_dir(dir.path().join("builds/shop")).unwrap();
    assert_eq!(kept.count(), 21, "20 builds and the index");
}

/// A followed app takes a new build, and goes back when the next one does not
/// come up on its worker.
#[tokio::test]
async fn followed_app_deploys_new_builds_and_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let Some((url, sign)) = build_store(dir.path()).await else {
        eprintln!("skipping: openssl not available");
        return;
    };
    let state = test_state(dir.path()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = futures::stream::unfold(listener, |l| async move {
        let conn = l.accept().await.map(|(tcp, _)| tcp);
        Some((conn, l))
    });
    let service = crate::grpc::pb::control_server::ControlServer::new(
        crate::grpc::ControlService::new(state.clone()),
    );
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(incoming),
    );
    for sql in [
        "INSERT INTO servers (id, name, address) VALUES ('w1', 'w1', '10.0.0.9')",
        "INSERT INTO applications (id, name, binary_path, port, runtime, server_id) \
         VALUES ('sh', 'shop', '/srv/shop', 9630, 'proc', 'w1')",
        "INSERT INTO app_servers (id, application_id, server_id, port) \
         VALUES ('shs', 'sh', 'w1', 9630)",
    ] {
        sqlx::query(sql).execute(&state.pool).await.unwrap();
    }
    sqlx::query("INSERT INTO build_sources (application_id, url, token_enc) VALUES ('sh', ?, ?)")
        .bind(&url)
        .bind(state.secrets.seal("reader").unwrap())
        .execute(&state.pool)
        .await
        .unwrap();

    // The control plane's own downloads cannot be reached (see `http` below), so
    // the worker has to get every build from the store.
    let node = dir.path().join("node");
    let mut cfg = (*state.cfg).clone();
    cfg.runtime.artifact_dir = node.join("artifacts").to_string_lossy().into();
    cfg.runtime.bin_dir = node.join("bin").to_string_lossy().into();
    cfg.runtime.state_dir = node.join("state").to_string_lossy().into();
    cfg.runtime.env_dir = node.join("env").to_string_lossy().into();
    let agent = tokio::spawn(crate::agent::run(
        Arc::new(cfg),
        crate::agent::AgentArgs {
            control: format!("http://{addr}"),
            http: "http://127.0.0.1:9".into(),
            token: state.cfg.agent.join_token.clone(),
            name: "w1".into(),
            address: "10.0.0.9".into(),
            interval: 5,
            token_file: node.join("agent.token").to_string_lossy().into(),
            control_ca: None,
            public_address: String::new(),
        },
    ));

    let result = || async {
        sqlx::query_as::<_, (i64, String)>(
            "SELECT last_number, last_result FROM build_sources WHERE application_id = 'sh'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap()
    };
    let installed = || sha256_hex(&std::fs::read(node.join("bin/shop")).unwrap());

    let good = std::fs::read(write_health_server(dir.path())).unwrap();
    let good_sum = sha256_hex(&good);
    assert_eq!(
        put_build(&url, &sign(1, json!({})), &good, &good_sum).await,
        201
    );
    crate::follow::check(&state, "sh").await.unwrap();
    assert_eq!(result().await, (1, "build 1 (0123456): running".into()));
    assert_eq!(installed(), good_sum);

    let broken = b"#!/bin/sh\nexec sleep 60\n";
    assert_eq!(
        put_build(&url, &sign(2, json!({})), broken, &sha256_hex(broken)).await,
        201
    );
    crate::follow::check(&state, "sh").await.unwrap();
    let (number, text) = result().await;
    assert_eq!(number, 2);
    assert!(
        text.contains("went back to the previous build (running)"),
        "{text}"
    );
    assert_eq!(installed(), good_sum);

    // One attempt per build.
    let deployments = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM deployments WHERE application_id = 'sh'")
            .fetch_one(&state.pool)
            .await
            .unwrap()
    };
    assert_eq!(deployments().await, 3);
    crate::follow::check(&state, "sh").await.unwrap();
    assert_eq!(deployments().await, 3);

    // The Deploy button repeats the build in use instead of going back to the
    // file the app was registered with, and the build keeps its name.
    let router = app::build_router(state.clone());
    let send = |method: &'static str, path: &'static str| {
        let router = router.clone();
        async move {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/v1/orgs/default/apps/sh{path}"))
                // As the dashboard used to: labelled as JSON, but empty.
                .header("content-type", "application/json")
                .body(Body::empty())
                .unwrap();
            let resp = router.oneshot(request).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            body_json(resp).await
        }
    };
    // Not even when a failed build is the newest, as after a restart of the
    // control plane halfway through going back.
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash) \
         VALUES ('bad', 'sh', 'failed', 'sha256:bad')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let in_use = crate::follow::deployed(&state.pool, "sh").await.unwrap();
    assert_eq!(in_use, Some(format!("sha256:{good_sum}")));
    sqlx::query("DELETE FROM deployments WHERE id = 'bad'")
        .execute(&state.pool)
        .await
        .unwrap();
    let redeployed = send("POST", "/deploy").await;
    assert_eq!(redeployed["artifact_hash"], format!("sha256:{good_sum}"));
    let list = send("GET", "/deployments").await;
    let names: Vec<&str> = list["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["resolved_version"].as_str().unwrap())
        .collect();
    let (one, two) = ("build 1 (0123456)", "build 2 (0123456)");
    assert_eq!(names, [one, one, two, one]);
    assert_eq!(send("GET", "").await["builds"]["last_number"], 2);
    // Roll back never picks the build that failed, and here no other is left.
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/orgs/default/apps/sh/rollback")
        .header("content-type", "application/json")
        .body(Body::empty())
        .unwrap();
    let resp = app::build_router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // A build does not start an app that was stopped.
    sqlx::query(
        "UPDATE applications SET status = 'stopped', desired_state = 'stopped' WHERE id = 'sh'",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let next = [&good[..], b"\n"].concat();
    assert_eq!(
        put_build(&url, &sign(3, json!({})), &next, &sha256_hex(&next)).await,
        201
    );
    crate::follow::check(&state, "sh").await.unwrap();
    assert_eq!(deployments().await, 4);

    sqlx::query("DELETE FROM applications WHERE id = 'sh'")
        .execute(&state.pool)
        .await
        .unwrap();
    for _ in 0..200 {
        if !node.join("bin/shop").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    agent.abort();
    server.abort();
}

/// A pass opens one build of one app, for a while, and nothing else.
#[tokio::test]
async fn a_pass_opens_one_build_for_a_while() {
    let dir = tempfile::tempdir().unwrap();
    let Some((url, sign)) = build_store(dir.path()).await else {
        eprintln!("skipping: openssl not available");
        return;
    };
    let sums = [b"one", b"two"].map(|body| sha256_hex(body));
    for (number, body) in [(1, b"one"), (2, b"two")] {
        let sum = &sums[number as usize - 1];
        assert_eq!(
            put_build(&url, &sign(number, json!({})), body, sum).await,
            201
        );
    }
    let get = |path: String, token: String| {
        let url = format!("{url}/v1/{path}");
        async move {
            let request = reqwest::Client::new().get(url).bearer_auth(token);
            request.send().await.unwrap().status().as_u16()
        }
    };
    let now = chrono::Utc::now().timestamp();
    let pass = |app: &str, sum: &str, at: i64| crate::builds::issue_pass("reader", app, sum, at);
    let file = format!("shop/files/{}", sums[0]);
    let good = pass("shop", &sums[0], now);
    assert_eq!(get(file.clone(), good.clone()).await, 200);
    assert_eq!(get(file.clone(), "reader".into()).await, 200);

    let (_, signature) = good.split_once('.').unwrap();
    for (why, token) in [
        ("expired", pass("shop", &sums[0], now - 3600)),
        ("another build", pass("shop", &sums[1], now)),
        ("another app", pass("other", &sums[0], now)),
        ("extended", format!("{}.{signature}", now + 999_999)),
        (
            "other key",
            crate::builds::issue_pass("guess", "shop", &sums[0], now),
        ),
        ("the hash itself", turaes_core::crypto::token_hash("reader")),
    ] {
        assert_eq!(get(file.clone(), token).await, 401, "{why}");
    }
    assert_eq!(get("shop/latest".into(), good.clone()).await, 401);
    assert_eq!(get(format!("shop/files/{}", sums[1]), good).await, 401);
    let gone = sha256_hex(b"dropped");
    let token = pass("shop", &gone, now);
    assert_eq!(get(format!("shop/files/{gone}"), token).await, 404);
}

/// A store on this server is reached over loopback. Whatever goes wrong at the
/// store, the control plane's copy is installed.
#[tokio::test]
async fn agent_falls_back_when_the_store_fails() {
    use crate::grpc::pb;
    let dir = tempfile::tempdir().unwrap();
    let hash = format!("sha256:{}", sha256_hex(b"genuine binary"));
    let control = serve_static_body(b"genuine binary").await;
    let http = reqwest::Client::new();

    let serve = |app: axum::Router| async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    };
    let refuses = serve(axum::Router::new()).await;
    let stalls = axum::Router::new().fallback(|| async {
        let start = futures::stream::iter([Ok::<_, std::io::Error>("genuine")]);
        Body::from_stream(futures::StreamExt::chain(start, futures::stream::pending()))
    });
    let stalls = serve(stalls).await;
    let moved = format!("{control}/elsewhere");
    let moves = axum::Router::new()
        .fallback(move || async move { axum::response::Redirect::temporary(&moved) });
    let moves = serve(moves).await;
    let wrong = serve_static_body(b"tampered binary").await;
    let works = serve_static_body(b"genuine binary").await;
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let second_time = axum::Router::new().fallback(move || {
        let first = asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        async move {
            if first {
                return Err(StatusCode::BAD_GATEWAY);
            }
            Ok("genuine binary")
        }
    });
    let second_time = serve(second_time).await;
    let named = |url: &str| url.replace("127.0.0.1", "localhost");
    let (elsewhere, here) = ("203.0.113.7", "127.0.0.1");
    for (case, url, here, from) in [
        ("works", works.clone(), elsewhere, "build store"),
        ("address not set", named(&works), "", "build store"),
        ("on another server", named(&works), elsewhere, "build store"),
        (
            "on this server",
            named(&works),
            here,
            "build store on this server",
        ),
        ("loopback fails", named(&second_time), here, "build store"),
        ("both fail", named(&refuses), here, "control plane"),
        (
            "nobody there",
            "http://127.0.0.1:9".into(),
            elsewhere,
            "control plane",
        ),
        ("refuses", refuses, elsewhere, "control plane"),
        ("stalls", stalls, elsewhere, "control plane"),
        ("redirects", moves, elsewhere, "control plane"),
        ("another file", wrong, elsewhere, "control plane"),
    ] {
        let root = dir.path().join(case);
        let store = turaes_core::artifact::ArtifactStore::new(&root);
        let app = pb::DesiredApp {
            name: "shop".into(),
            artifact_hash: hash.clone(),
            download: Some(pb::Download {
                url,
                token: "pass".into(),
            }),
            ..Default::default()
        };
        let origin = crate::agent::Origin {
            http: http.clone(),
            http_base: control.clone(),
            agent_token: "tok".into(),
            public_address: here.into(),
        };
        let got = crate::agent::obtain(&store, &origin, &app).await;
        assert_eq!(got.unwrap(), from, "{case}");
        let kept = std::fs::read(store.path_for(&hash).unwrap()).unwrap();
        assert_eq!(kept, b"genuine binary", "{case}");
        let files = std::fs::read_dir(root.join("sha256")).unwrap().count();
        assert_eq!(files, 1, "{case}: nothing half-finished stays");
    }
}

/// The dashboard can create an app that follows a build store: variables and
/// store are saved with it, a known store needs no token, and mistakes are
/// reported on their field.
#[tokio::test]
async fn app_following_builds_is_created_from_the_dashboard() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query("INSERT INTO servers (id, name, address) VALUES ('w1', 'w1', '10.0.0.9')")
        .execute(&state.pool)
        .await
        .unwrap();
    let router = app::build_router(state.clone());
    let send = |method: &'static str, path: String, body: serde_json::Value| {
        let router = router.clone();
        async move {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/v1/orgs/default{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(request).await.unwrap();
            let status = resp.status().as_u16();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, body)
        }
    };
    let draft = |changes: serde_json::Value| {
        let mut draft = json!({
            "name": "shop", "port": 9640, "server_id": "w1", "args": "serve",
            "env": {"RUST_LOG": "info"},
            "builds": {"url": "https://builds.example.com/", "token": "reader"},
        });
        for (k, v) in changes.as_object().unwrap() {
            draft[k] = v.clone();
        }
        draft
    };

    for (changes, field) in [
        (
            json!({"builds": {"url": "http://builds.example.com", "token": "x"}}),
            "builds_url",
        ),
        (
            json!({"builds": {"url": "https://u:p@builds.example.com", "token": "x"}}),
            "builds_url",
        ),
        (
            json!({"builds": {"url": "https://builds.example.com"}}),
            "builds_token",
        ),
        (json!({"env": {"BAD NAME": "hunter2"}}), "env"),
        (json!({"kind": "worker", "port": 0}), "builds_url"),
        (
            json!({"kind": "static", "publish_dir": "/srv", "builds": null}),
            "server_id",
        ),
        (
            json!({"command": ["/bin/true"], "args": null, "builds": null}),
            "server_id",
        ),
    ] {
        let (_, report) = send("POST", "/apps/preflight".into(), draft(changes.clone())).await;
        let fields: Vec<_> = report["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| &e["field"])
            .collect();
        assert!(fields.contains(&&json!(field)), "{changes}: {report}");
        let (status, error) = send("POST", "/apps".into(), draft(changes.clone())).await;
        assert_eq!(
            (status, &error["field"]),
            (422, &json!(field)),
            "{changes}: {error}"
        );
        assert!(!error.to_string().contains("hunter2"));
    }
    let apps: i64 = sqlx::query_scalar("SELECT count(*) FROM applications")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(apps, 0, "a refused app leaves nothing behind");

    let (_, report) = send("POST", "/apps/preflight".into(), draft(json!({}))).await;
    assert_eq!(report["ok"], true, "{report}");
    assert!(
        !report["warnings"].to_string().contains("Source"),
        "{report}"
    );
    let (status, created) = send("POST", "/apps".into(), draft(json!({}))).await;
    assert_eq!(status, 201, "{created}");
    let id = created["application"]["id"].as_str().unwrap().to_string();
    let env = crate::deploy::load_env(&state, &id).await.unwrap();
    assert_eq!(env["RUST_LOG"], "info");
    let (_, shown) = send("GET", format!("/apps/{id}"), json!(null)).await;
    assert_eq!(shown["builds"]["url"], "https://builds.example.com");
    assert!(!shown.to_string().contains("reader"));

    // A second app needs no token, and gets the same one.
    let (_, stores) = send("GET", "/build-stores".into(), json!(null)).await;
    assert_eq!(stores["stores"], json!(["https://builds.example.com"]));
    let second = draft(json!({
        "name": "blog", "port": 9641, "builds": {"url": "https://builds.example.com"},
    }));
    let (status, created) = send("POST", "/apps".into(), second).await;
    assert_eq!(status, 201, "{created}");
    let sealed: Vec<String> = sqlx::query_scalar("SELECT token_enc FROM build_sources")
        .fetch_all(&state.pool)
        .await
        .unwrap();
    for token in sealed {
        assert_eq!(state.secrets.open(&token).unwrap(), "reader");
    }

    // Saving the same store keeps the place; another store starts over.
    let builds = format!("/apps/{id}/builds");
    sqlx::query("UPDATE build_sources SET last_number = 7")
        .execute(&state.pool)
        .await
        .unwrap();
    let same = json!({"url": "https://builds.example.com"});
    let (_, body) = send("PUT", builds.clone(), same).await;
    assert_eq!(body["builds"]["last_number"], 7);
    let other = json!({"url": "https://other.example.com", "token": "t"});
    let (_, body) = send("PUT", builds.clone(), other).await;
    assert_eq!(body["builds"]["last_number"], 0);

    // Arguments can be changed and cleared; a command would bypass the builds.
    let (_, body) = send("PATCH", format!("/apps/{id}"), json!({"args": "run"})).await;
    assert_eq!(body["application"]["args"], "run");
    let (_, body) = send("PATCH", format!("/apps/{id}"), json!({"args": ""})).await;
    assert_eq!(body["application"]["args"], json!(null));
    let (status, body) = send(
        "PATCH",
        format!("/apps/{id}"),
        json!({"command": ["/bin/true"]}),
    )
    .await;
    assert_eq!((status, &body["field"]), (422, &json!("command")));

    let (status, _) = send("DELETE", builds, json!(null)).await;
    assert_eq!(status, 200);
    let (_, shown) = send("GET", format!("/apps/{id}"), json!(null)).await;
    assert_eq!(shown["builds"], json!(null));
}

/// The control plane calls the store itself and one token opens every build in
/// it, so a tenant admin may neither set nor list stores.
#[tokio::test]
async fn following_builds_is_operator_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let tenant = seeded_token(&state, 880040, "tenant", "acme", "admin", "admin").await;
    sqlx::query(
        "INSERT INTO applications (id, org_id, name, binary_path, port) \
         SELECT 'sh', id, 'shop', '/srv/shop', 9650 FROM organizations WHERE slug = 'acme'",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let source = json!({"url": "https://builds.example.com", "token": "t"});
    for (method, path, body) in [
        ("GET", "/build-stores", None),
        ("PUT", "/apps/sh/builds", Some(source.clone())),
        ("DELETE", "/apps/sh/builds", None),
        (
            "POST",
            "/apps",
            Some(json!({"name": "blog", "port": 9651, "runtime": "systemd", "builds": source})),
        ),
    ] {
        let path = format!("/api/v1/orgs/acme{path}");
        let resp = send_as(&state, Some(&tenant), method, &path, body).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
}

/// The whole conversation about a web address: asked for in the dashboard,
/// handed to the right agent, reported back, and protected from edits that
/// would pull the domain away underneath it.
#[tokio::test]
async fn web_address_is_managed_through_the_agent() {
    use crate::grpc::pb;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let token = crate::grpc::register(&state, reg_req("w1", ""))
        .await
        .unwrap();
    let (server, agent_token) = (token.server_id, token.agent_token);
    let router = app::build_router(state.clone());
    let send = |method: &'static str, path: String, body: serde_json::Value| {
        let router = router.clone();
        async move {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/v1/orgs/default{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(request).await.unwrap();
            let status = resp.status().as_u16();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
            )
        }
    };
    let draft = |changes: serde_json::Value| {
        let mut draft = json!({
            "name": "shop", "port": 9660, "server_id": server, "binary_path": "/bin/true",
            "domain": "shop.example.com", "web": {},
        });
        for (k, v) in changes.as_object().unwrap() {
            draft[k] = v.clone();
        }
        draft
    };
    for (changes, field) in [
        (json!({"domain": ""}), "domain"),
        (json!({"domain": "my_shop.example.com"}), "domain"),
        (json!({"server_id": "local"}), "web"),
        (json!({"web": {"max_body_mb": 0}}), "max_body_mb"),
    ] {
        let (_, report) = send("POST", "/apps/preflight".into(), draft(changes.clone())).await;
        assert!(
            report["errors"]
                .to_string()
                .contains(&format!("\"{field}\"")),
            "{report}"
        );
        let (status, error) = send("POST", "/apps".into(), draft(changes)).await;
        assert_eq!((status, &error["field"]), (422, &json!(field)), "{error}");
    }
    let (_, report) = send("POST", "/apps/preflight".into(), draft(json!({}))).await;
    assert!(
        !report["warnings"].to_string().contains("only recorded"),
        "{report}"
    );
    let (status, created) = send("POST", "/apps".into(), draft(json!({}))).await;
    assert_eq!(status, 201, "{created}");
    let id = created["application"]["id"].as_str().unwrap().to_string();
    let path = format!("/apps/{id}");

    // A plain domain stays a note: only managed apps reach the agent.
    let plain = json!({"name": "note", "port": 9661, "web": null, "domain": "note.example.com"});
    assert_eq!(send("POST", "/apps".into(), draft(plain)).await.0, 201);
    let (status, _) = send(
        "POST",
        format!("{path}/domains"),
        json!({"domain": "www.example.com"}),
    )
    .await;
    assert_eq!(status, 201);
    let poll = || async {
        let req = pb::PollRequest {
            agent_token: agent_token.clone(),
        };
        let apps = crate::grpc::poll(&state, req).await.unwrap().apps;
        let web = |name: &str| apps.iter().find(|a| a.name == name).unwrap().web.clone();
        (web("shop"), web("note"))
    };
    let (shop, note) = poll().await;
    assert_eq!(note, None);
    let shop = shop.unwrap();
    assert_eq!(shop.domains, ["shop.example.com", "www.example.com"]);
    assert_eq!((shop.max_body_mb, shop.attempt), (10, 0));

    let report = |server: &str, state_name: &str| {
        let pool = state.pool.clone();
        let (server, state_name) = (server.to_string(), state_name.to_string());
        async move {
            let report = pb::WebReport {
                app_name: "shop".into(),
                state: state_name,
                cert_expires_at: "2027-04-01 00:00:00".into(),
                config: "server {}".into(),
                ..Default::default()
            };
            crate::routes::web::record(&pool, &server, report).await
        }
    };
    assert!(
        !report("other", "live").await.unwrap(),
        "another server's app"
    );
    assert!(report(&server, "great").await.is_err());
    assert!(report(&server, "live").await.unwrap());
    let (_, shown) = send("GET", path.clone(), json!(null)).await;
    assert_eq!(shown["web"]["state"], "live");
    assert_eq!(shown["web"]["config"], "server {}");

    // Unrelated edits keep the state; the domain cannot vanish or move away.
    assert_eq!(
        send("PATCH", path.clone(), json!({"description": "x"}))
            .await
            .0,
        200
    );
    for (edit, field) in [
        (json!({"domain": ""}), "domain"),
        (json!({"server_id": "local"}), "server_id"),
    ] {
        let (status, error) = send("PATCH", path.clone(), edit).await;
        assert_eq!((status, &error["field"]), (422, &json!(field)), "{error}");
    }
    let (_, shown) = send("GET", path.clone(), json!(null)).await;
    assert_eq!(shown["web"]["state"], "live");
    assert_eq!(
        send("PATCH", path.clone(), json!({"domain": "new.example.com"}))
            .await
            .0,
        200
    );
    let (_, retried) = send("POST", format!("{path}/web/retry"), json!(null)).await;
    assert_eq!(retried["web"]["state"], "working");
    let (_, changed) = send("PUT", format!("{path}/web"), json!({"max_body_mb": 50})).await;
    assert_eq!(changed["web"]["max_body_mb"], 50);
    let shop = poll().await.0.unwrap();
    assert_eq!(shop.domains[0], "new.example.com");
    assert_eq!((shop.max_body_mb, shop.attempt), (50, 1));

    assert_eq!(
        send("DELETE", format!("{path}/web"), json!(null)).await.0,
        204
    );
    assert_eq!(poll().await.0, None);
    assert!(!report(&server, "live").await.unwrap());
    assert_eq!(send("PATCH", path, json!({"domain": ""})).await.0, 200);
}

/// A tenant admin may neither publish a site nor change the names of one.
#[tokio::test]
async fn web_addresses_are_operator_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let tenant = seeded_token(&state, 880050, "tenant", "acme", "admin", "admin").await;
    for sql in [
        "INSERT INTO servers (id, name, address) VALUES ('w1', 'w1', '10.0.0.9')",
        "INSERT INTO applications (id, org_id, name, binary_path, port, server_id, domain) \
         SELECT 'sh', id, 'shop', '/srv/shop', 9670, 'w1', 'a.example.com' \
         FROM organizations WHERE slug = 'acme'",
        "INSERT INTO web_addresses (application_id) VALUES ('sh')",
    ] {
        sqlx::query(sql).execute(&state.pool).await.unwrap();
    }
    for (method, path, body) in [
        ("PUT", "/apps/sh/web", Some(json!({}))),
        ("DELETE", "/apps/sh/web", None),
        ("POST", "/apps/sh/web/retry", None),
        (
            "PATCH",
            "/apps/sh",
            Some(json!({"domain": "b.example.com", "runtime": "systemd"})),
        ),
        (
            "POST",
            "/apps/sh/domains",
            Some(json!({"domain": "b.example.com"})),
        ),
        ("DELETE", "/apps/sh/domains/b.example.com", None),
    ] {
        let path = format!("/api/v1/orgs/acme{path}");
        let resp = send_as(&state, Some(&tenant), method, &path, body).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
}

/// Every site of a server is listed with who manages it, and a certificate
/// that is not renewed in time raises an alert until it is.
#[tokio::test]
async fn server_sites_are_listed_and_expiring_certificates_alert() {
    use crate::grpc::pb;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    for sql in [
        "INSERT INTO servers (id, name, address) VALUES ('w1', 'w1', '10.0.0.9')",
        "INSERT INTO applications (id, name, binary_path, port, server_id) VALUES \
         ('a', 'shop', '/x', 9000, 'w1'), ('b', 'blog', '/x', 9001, 'w1')",
        "INSERT INTO web_addresses (application_id, state) VALUES ('a', 'changed')",
    ] {
        sqlx::query(sql).execute(&state.pool).await.unwrap();
    }
    let site = |domain: &str, file: &str, port, days: i64| pb::Site {
        domain: domain.into(),
        file: format!("/etc/nginx/sites-enabled/{file}"),
        port,
        https: days > 0,
        cert_expires_at: if days > 0 {
            (chrono::Utc::now() + chrono::Duration::days(days))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        } else {
            String::new()
        },
    };
    let report = |days, error: &str| {
        let sites = vec![
            site("shop.example.com", "turaes-app-shop.conf", 9000, 80),
            site("blog.example.com", "blog", 9001, days),
            site("old.example.com", "old", 0, 0),
        ];
        let report = pb::SitesReport {
            agent_token: String::new(),
            sites: if error.is_empty() { sites } else { Vec::new() },
            error: error.into(),
        };
        crate::routes::sites::record(&state.pool, "w1", report)
    };
    let get = || async {
        let request = Request::builder()
            .uri("/api/v1/servers/w1/sites")
            .body(Body::empty())
            .unwrap();
        let resp = app::build_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        body_json(resp).await
    };
    assert_eq!(get().await["checked_at"], json!(null));
    report(60, "").await.unwrap();
    let body = get().await;
    let (shop, blog, old) = (&body["sites"][0], &body["sites"][1], &body["sites"][2]);
    assert_eq!(
        (&shop["managed"], &shop["changed"]),
        (&json!(true), &json!(true))
    );
    // Set up by hand, but still recognizably the app behind it.
    assert_eq!(
        (&blog["managed"], &blog["app"]["name"]),
        (&json!(false), &json!("blog"))
    );
    assert_eq!((&old["app"], &old["https"]), (&json!(null), &json!(false)));

    // While nginx is broken it still serves the sites it loaded.
    report(60, "unknown directive").await.unwrap();
    let body = get().await;
    assert_eq!(body["error"], "unknown directive");
    assert_eq!(body["sites"].as_array().unwrap().len(), 3);

    let firing = || async {
        crate::alerts::evaluate(&state).await;
        sqlx::query_scalar::<_, String>(
            "SELECT subject FROM alerts WHERE kind = 'cert.expiring' AND status = 'firing'",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap()
    };
    assert!(firing().await.is_empty());
    report(13, "").await.unwrap();
    assert_eq!(
        firing().await,
        ["certificate for blog.example.com on w1 was not renewed"]
    );
    report(89, "").await.unwrap();
    assert!(firing().await.is_empty());
    report(13, "").await.unwrap();
    assert_eq!(firing().await.len(), 1);
    sqlx::query("DELETE FROM server_sites")
        .execute(&state.pool)
        .await
        .unwrap();
    assert!(
        firing().await.is_empty(),
        "a removed server leaves no alert behind"
    );

    let tenant = seeded_token(&state, 880060, "tenant", "acme", "admin", "admin").await;
    let resp = send_as(
        &state,
        Some(&tenant),
        "GET",
        "/api/v1/servers/w1/sites",
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// With the store's admin key, creating an app lets its repository upload, a
/// new workflow starts over, and removing the app shuts the door again.
#[tokio::test]
async fn the_control_plane_manages_who_uploads() {
    let dir = tempfile::tempdir().unwrap();
    let Some((url, sign)) = build_store(dir.path()).await else {
        return;
    };
    let http = reqwest::Client::new();
    // The list is closed to readers and strangers.
    for token in ["reader", "nope"] {
        let list = http.get(format!("{url}/admin/sources"));
        assert_eq!(list.bearer_auth(token).send().await.unwrap().status(), 401);
        let put = http.put(format!("{url}/admin/sources/blog"));
        let put = put.json(&json!({"repo": "a/b", "branch": "main", "workflow": "d.yml"}));
        assert_eq!(put.bearer_auth(token).send().await.unwrap().status(), 401);
    }

    let state = test_state(dir.path()).await;
    let send = |method: &'static str, path: String, body: serde_json::Value| {
        let router = app::build_router(state.clone());
        async move {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/v1/orgs/default{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(request).await.unwrap();
            (resp.status().as_u16(), body_json(resp).await)
        }
    };
    let upload = |number: i64, repo: &str, workflow: &str| {
        let token = sign(
            number,
            json!({
                "repository": repo,
                "workflow_ref": format!("{repo}/.github/workflows/{workflow}@refs/heads/main"),
            }),
        );
        let request = http
            .put(format!("{url}/v1/blog"))
            .bearer_auth(token)
            .header("x-sha256", turaes_core::crypto::token_hash("build"))
            .body("build");
        async move { request.send().await.unwrap().status().as_u16() }
    };
    let repo =
        |repo: &str, workflow: &str| json!({"repo": repo, "branch": "main", "workflow": workflow});
    let draft = |name: &str, builds: serde_json::Value| json!({"name": name, "kind": "service", "port": 9650, "builds": builds});

    assert_eq!(upload(1, "Me/blog", "deploy.yml").await, 404);
    for (name, builds, field) in [
        // No key yet, a wrong key, no repository, and bad names.
        (
            "blog",
            json!({"url": url, "token": "reader", "repo": repo("me/blog", "deploy.yml")}),
            "builds_admin_token",
        ),
        (
            "blog",
            json!({"url": url, "token": "reader", "admin_token": "x", "repo": repo("me/blog", "deploy.yml")}),
            "builds_admin_token",
        ),
        (
            "blog",
            json!({"url": url, "token": "reader", "admin_token": "admin"}),
            "builds_repo",
        ),
        (
            "blog",
            json!({"url": url, "token": "reader", "admin_token": "admin", "repo": repo("blog", "deploy.yml")}),
            "builds_repo",
        ),
        (
            "blog",
            json!({"url": url, "token": "reader", "admin_token": "admin", "repo": repo("me/blog", "deploy.sh")}),
            "builds_workflow",
        ),
        // The store already takes this name from another repository.
        (
            "shop",
            json!({"url": url, "token": "reader", "admin_token": "admin", "repo": repo("me/other", "dev.yml")}),
            "builds_repo",
        ),
    ] {
        let (status, error) = send("POST", "/apps".into(), draft(name, builds)).await;
        assert_eq!((status, &error["field"]), (422, &json!(field)), "{error}");
    }
    let (_, stores) = send("GET", "/build-stores".into(), json!(null)).await;
    assert_eq!(stores["managed"], json!([]), "a refused key is not kept");

    // What people paste is cleaned up.
    let given = repo(
        "https://github.com/me/blog.git",
        ".github/workflows/deploy.yml",
    );
    let builds = json!({"url": url, "token": "reader", "admin_token": "admin", "repo": given});
    let (status, created) = send("POST", "/apps".into(), draft("blog", builds)).await;
    assert_eq!(status, 201, "{created}");
    let id = created["application"]["id"].as_str().unwrap().to_string();
    let (_, stores) = send("GET", "/build-stores".into(), json!(null)).await;
    assert_eq!(stores["managed"], json!([url]));
    let (_, shown) = send("GET", format!("/apps/{id}/builds/source"), json!(null)).await;
    assert_eq!(
        shown["source"],
        json!({"repo": "me/blog", "branch": "main", "workflow": "deploy.yml", "fixed": false})
    );
    // GitHub reports the name as its owner writes it.
    assert_eq!(upload(7, "Me/blog", "deploy.yml").await, 201);
    assert_eq!(upload(8, "me/other", "deploy.yml").await, 403);

    // Same workflow: nothing starts over. Another one: its numbers start at 1.
    sqlx::query("UPDATE build_sources SET last_number = 7")
        .execute(&state.pool)
        .await
        .unwrap();
    let path = format!("/apps/{id}/builds");
    let same = json!({"url": url, "repo": repo("me/blog", "deploy.yml")});
    let (_, body) = send("PUT", path.clone(), same).await;
    assert_eq!(body["builds"]["last_number"], 7);
    let moved = json!({"url": url, "repo": repo("me/blog", "ship.yml")});
    let (_, body) = send("PUT", path.clone(), moved).await;
    assert_eq!(body["builds"]["last_number"], 0);
    assert_eq!(upload(9, "me/blog", "deploy.yml").await, 403);
    let latest = || {
        let request = http
            .get(format!("{url}/v1/blog/latest"))
            .bearer_auth("reader");
        async move { request.send().await.unwrap().status().as_u16() }
    };
    assert_eq!(latest().await, 404, "the old workflow's builds are gone");
    assert_eq!(upload(1, "me/blog", "ship.yml").await, 201);
    assert_eq!(latest().await, 200);

    // The list survives a restart of the store.
    let saved = std::fs::read_to_string(dir.path().join("builds/sources.json")).unwrap();
    assert!(saved.contains("ship.yml"));

    // An entry from the store's own settings cannot be changed from here.
    let put = http
        .put(format!("{url}/admin/sources/shop"))
        .bearer_auth("admin");
    let put = put.json(&repo("me/evil", "dev.yml")).send().await.unwrap();
    assert_eq!(put.status(), 409);

    let path = format!("/api/v1/orgs/default/apps/{id}");
    let resp = send_as(&state, None, "DELETE", &path, None).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(upload(2, "me/blog", "ship.yml").await, 404);

    let tenant = seeded_token(&state, 880061, "tenant", "acme", "admin", "admin").await;
    let resp = send_as(
        &state,
        Some(&tenant),
        "GET",
        "/api/v1/orgs/acme/build-stores",
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// Everything needed to run an agent against `state` over real gRPC.
async fn control_plane(state: &AppState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let incoming = futures::stream::unfold(listener, |l| async move {
        let conn = l.accept().await.map(|(tcp, _)| tcp);
        Some((conn, l))
    });
    let service = crate::grpc::pb::control_server::ControlServer::new(
        crate::grpc::ControlService::new(state.clone()),
    );
    let server = tonic::transport::Server::builder()
        .add_service(service)
        .serve_with_incoming(incoming);
    let handle = tokio::spawn(async move { server.await.unwrap() });
    (url, handle)
}

fn agent_args(state: &AppState, control: &str, node: &std::path::Path) -> crate::agent::AgentArgs {
    crate::agent::AgentArgs {
        control: control.into(),
        http: "http://127.0.0.1:9".into(),
        token: state.cfg.agent.join_token.clone(),
        name: "w1".into(),
        address: "10.0.0.9".into(),
        interval: 5,
        token_file: node.join("agent.token").to_string_lossy().into(),
        control_ca: None,
        public_address: String::new(),
    }
}

/// Rows of the `t` table in a compressed copy.
async fn rows_in(copy: &[u8], dir: &std::path::Path) -> i64 {
    use sqlx::ConnectOptions;
    let path = dir.join(format!("restored-{}.db", uuid::Uuid::new_v4()));
    let mut out = std::fs::File::create(&path).unwrap();
    std::io::copy(&mut flate2::read::GzDecoder::new(copy), &mut out).unwrap();
    let mut db = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .connect()
        .await
        .unwrap();
    sqlx::query_scalar("SELECT count(*) FROM t")
        .fetch_one(&mut db)
        .await
        .unwrap()
}

/// The agent copies a database in use, hands it over for R2, makes a copy
/// before a new build, and does not install that build when it cannot.
#[tokio::test]
async fn agent_backs_up_an_app_and_before_each_new_build() {
    use age::secrecy::ExposeSecret;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let (state, fake, _) = r2_state(dir.path()).await;
    let (url, _server) = control_plane(&state).await;
    let node = dir.path().join("node");
    let mut cfg = (*state.cfg).clone();
    cfg.runtime.bin_dir = node.join("bin").to_string_lossy().into();
    cfg.runtime.state_dir = node.join("state").to_string_lossy().into();
    cfg.runtime.env_dir = node.join("env").to_string_lossy().into();
    let script = write_health_server(dir.path());
    let first = std::fs::read(&script).unwrap();
    let hash = state.artifacts.put_file(script.as_ref()).await.unwrap();
    for sql in [
        "INSERT INTO servers (id, name, address) VALUES ('w1', 'w1', '10.0.0.9')",
        "INSERT INTO applications (id, org_id, name, binary_path, port, args, runtime, server_id) \
         VALUES ('k', 'default', 'kas', '/srv/kas', ?, '60', 'proc', 'w1')",
        "INSERT INTO app_servers (id, application_id, server_id, port) VALUES ('ks', 'k', 'w1', ?)",
    ] {
        let query = sqlx::query(sql);
        let query = if sql.contains('?') {
            query.bind(port)
        } else {
            query
        };
        query.execute(&state.pool).await.unwrap();
    }
    let deploy = |id: &'static str, hash: String| {
        let pool = state.pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO deployments (id, application_id, status, artifact_hash) \
                 VALUES (?, 'k', 'queued', ?)",
            )
            .bind(id)
            .bind(hash)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    deploy("d1", hash).await;

    // A writer keeps the database open, with changes still in its log.
    let home = node.join("state/kas");
    std::fs::create_dir_all(&home).unwrap();
    let live = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(home.join("data.db"))
                .create_if_missing(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
        )
        .await
        .unwrap();
    for sql in [
        "CREATE TABLE t (n INTEGER)",
        "INSERT INTO t VALUES (1), (2)",
    ] {
        sqlx::query(sql).execute(&live).await.unwrap();
    }

    let send = |method: &'static str, path: &'static str, body: serde_json::Value| {
        let router = app::build_router(state.clone());
        async move {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/v1/orgs/default/apps/k/backups{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(request).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{method} {path}");
            body_json(resp).await
        }
    };
    send("PUT", "", json!({})).await;
    let agent = tokio::spawn(crate::agent::run(
        Arc::new(cfg),
        agent_args(&state, &url, &node),
    ));

    // Copies as (reason, in R2), once there are `count` and all are sent.
    let copies = |count: usize| {
        let send = &send;
        async move {
            let mut got = json!(null);
            for _ in 0..400 {
                got = send("GET", "", json!(null)).await;
                let list = got["report"]["copies"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if list.len() == count && list.iter().all(|c| c["sent"] == true) {
                    return list
                        .iter()
                        .map(|c| c["reason"].as_str().unwrap().to_string())
                        .collect::<Vec<_>>();
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("no {count} copies: {got}");
        }
    };
    // Turning it on makes the first copy.
    assert_eq!(copies(1).await, ["manual"]);
    let objects = || fake.objects.lock().unwrap().clone();
    let (name, copy) = objects().into_iter().next_back().unwrap();
    assert!(
        name.contains("apps/kas/2") && name.ends_with(".db.gz"),
        "{name}"
    );
    assert_eq!(rows_in(&copy, dir.path()).await, 2);
    let settled = |want: &'static str| {
        let pool = state.pool.clone();
        async move {
            let mut got = String::new();
            for _ in 0..400 {
                got = sqlx::query_scalar(
                    "SELECT id || ' ' || status || ' ' || coalesce(log, '') FROM deployments \
                     ORDER BY rowid DESC LIMIT 1",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                if got.starts_with(want) {
                    return got;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("{got}, not {want}");
        }
    };
    settled("d1 running").await;

    // A new build: the copy comes first.
    let build = |extra: &str| [first.as_slice(), extra.as_bytes()].concat();
    let second = build("\n# 2\n");
    let (hash, _) = push_blob(&state, &second).await;
    deploy("d2", hash).await;
    settled("d2 running").await;
    assert_eq!(copies(2).await, ["manual", "deploy"]);
    let installed = || std::fs::read(node.join("bin/kas")).unwrap();
    assert_eq!(installed(), second);

    // Without a copy the build is not installed, and the app keeps running.
    live.close().await;
    std::fs::rename(home.join("data.db"), node.join("data.db")).unwrap();
    let (hash, _) = push_blob(&state, &build("\n# 3\n")).await;
    deploy("d3", hash).await;
    let why = settled("d3 failed").await;
    assert!(
        why.contains("backup before it failed: no SQLite database"),
        "{why}"
    );
    assert_eq!(installed(), second);
    let health = reqwest::get(format!("http://127.0.0.1:{port}/health"))
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    std::fs::rename(node.join("data.db"), home.join("data.db")).unwrap();

    // With a public key, only its owner can read what is in R2.
    let key = age::pq::Identity::generate();
    send(
        "PUT",
        "",
        json!({ "recipient": key.to_public().to_string() }),
    )
    .await;
    send("POST", "/run", json!(null)).await;
    assert_eq!(copies(3).await, ["manual", "deploy", "manual"]);
    let (name, sealed) = objects().into_iter().next_back().unwrap();
    assert!(name.ends_with(".db.gz.age"), "{name}");
    let opened = age::decrypt(&key, &sealed).unwrap();
    assert_eq!(rows_in(&opened, dir.path()).await, 2);
    assert!(key
        .to_string()
        .expose_secret()
        .starts_with("AGE-SECRET-KEY"));
    // The R2 list and download used for a restore. R2 keeps the last of a day.
    let listed = send("GET", "/offsite", json!(null)).await;
    // Two when the test runs over midnight.
    assert!((1..=2).contains(&listed["copies"].as_array().unwrap().len()));
    let to = dir.path().join("fetched");
    crate::routes::backups::fetch(&state, "kas", "latest", Some(&to))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), sealed);

    agent.abort();
    let _ = std::process::Command::new("kill")
        .arg(
            std::fs::read_to_string(home.join("kas.pid"))
                .unwrap()
                .trim(),
        )
        .status();
}

/// With the control plane away, a restarted agent still makes the copy that is
/// due: one, however many runs were missed.
#[tokio::test]
async fn backups_go_on_without_the_control_plane() {
    use sqlx::ConnectOptions;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let node = dir.path().join("node");
    let home = node.join("state/kas");
    std::fs::create_dir_all(&home).unwrap();
    let mut db = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(home.join("data.db"))
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE t (n)")
        .execute(&mut db)
        .await
        .unwrap();
    let days_ago = chrono::Utc::now().timestamp() - 5 * 86400;
    let record = json!({
        "server_id": "w1",
        "plans": { "kas": {
            "runtime": "proc", "database": "", "schedules": ["30 2 * * *"],
            "time_zone": "Asia/Jakarta", "keep_hours": 24, "keep_days": 14, "offsite": true,
            "recipient": "", "before_deploy": true, "attempt": 1,
        }},
        "apps": { "kas": {
            "handled": days_ago, "attempt": 1, "last_ok_at": days_ago, "error": "",
            "error_at": 0, "retry_at": 0, "upload_error": "", "upload_retry_at": 0, "copies": [],
        }},
    });
    std::fs::write(node.join("agent.backups.json"), record.to_string()).unwrap();
    let mut cfg = (*state.cfg).clone();
    cfg.runtime.state_dir = node.join("state").to_string_lossy().into();
    let agent = tokio::spawn(crate::agent::run(
        Arc::new(cfg),
        agent_args(&state, "http://127.0.0.1:9", &node),
    ));
    let count = || {
        std::fs::read_dir(node.join("app-backups/kas")).map_or(0, |d| {
            d.filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".db.gz")
            })
            .count()
        })
    };
    for _ in 0..200 {
        if count() > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(count(), 1);
    assert!(!agent.is_finished());
    agent.abort();
}

/// A node can add newer copies and nothing else.
#[tokio::test]
async fn r2_copies_are_out_of_reach_for_the_node() {
    use crate::grpc::pb;
    let dir = tempfile::tempdir().unwrap();
    let (state, fake, _) = r2_state(dir.path()).await;
    let (url, _server) = control_plane(&state).await;
    for sql in [
        "INSERT INTO servers (id, name, address) VALUES ('w1', 'w1', '10.0.0.9'), ('w2', 'w2', '10.0.0.8')",
        "INSERT INTO applications (id, org_id, name, binary_path, port, server_id) VALUES \
         ('k', 'default', 'kas', '/x', 9000, 'w1'), ('o', 'default', 'other', '/x', 9001, 'w2')",
    ] {
        sqlx::query(sql).execute(&state.pool).await.unwrap();
    }
    sqlx::query("UPDATE servers SET agent_token_hash = ? WHERE id = 'w1'")
        .bind(turaes_core::crypto::token_hash("node"))
        .execute(&state.pool)
        .await
        .unwrap();
    for app in ["k", "o"] {
        let request = Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/orgs/default/apps/{app}/backups"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "offsite_days": 2, "offsite_months": 0 }).to_string(),
            ))
            .unwrap();
        let resp = app::build_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let client = crate::grpc::connect(&url, None).await.unwrap();
    let name = |hours: i64| {
        let at = chrono::Utc::now() + chrono::Duration::hours(hours);
        at.format("%Y%m%dT%H%M%SZ.db.gz").to_string()
    };
    let put = |token: &str, app: &str, name: String, size: u64, data: &[u8]| {
        let first = pb::BackupPart {
            agent_token: token.into(),
            app_name: app.into(),
            name,
            size,
            sha256: sha256_hex(b"copy"),
            data: Vec::new(),
        };
        let rest = pb::BackupPart {
            data: data.to_vec(),
            ..Default::default()
        };
        let mut client = client.clone();
        async move {
            let sent = client
                .store_backup(futures::stream::iter([first, rest]))
                .await;
            sent.map_or_else(|e| e.code(), |_| tonic::Code::Ok)
        }
    };
    use tonic::Code;
    assert_eq!(
        put("nope", "kas", name(-90), 4, b"copy").await,
        Code::Unauthenticated
    );
    assert_eq!(
        put("node", "other", name(-90), 4, b"copy").await,
        Code::NotFound
    );
    for (name, size, data) in [
        (name(1), 4, &b"copy"[..]),
        ("../../backups/x.db.gz".into(), 4, b"copy"),
        (name(-90), 4, b"cop"),
        (name(-90), 4, b"copy and more"),
        (name(-90), 4, b"copx"),
    ] {
        assert_eq!(
            put("node", "kas", name, size, data).await,
            Code::InvalidArgument
        );
    }
    assert!(fake.keys().is_empty());

    let old = name(-90);
    assert_eq!(put("node", "kas", old.clone(), 4, b"copy").await, Code::Ok);
    // The answer got lost and it is sent again: fine. Different content: no.
    let existing = || fake.keys().len();
    assert_eq!(existing(), 1);
    fake.objects
        .lock()
        .unwrap()
        .values_mut()
        .for_each(|v| *v = b"copy!".to_vec());
    assert_eq!(
        put("node", "kas", old, 4, b"copy").await,
        Code::FailedPrecondition
    );
    assert_eq!(
        put("node", "kas", name(-100), 4, b"copy").await,
        Code::FailedPrecondition
    );
    // Past its time, it goes once a newer one is stored.
    assert_eq!(put("node", "kas", name(-1), 4, b"copy").await, Code::Ok);
    assert_eq!(existing(), 1);
    // Nothing is left of uploads in between.
    let left = std::fs::read_dir(&state.cfg.backup.dir).unwrap();
    assert!(!left
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("incoming-")));
}

/// Wrong settings are refused with the field to fix, and a backup that does
/// not come raises an alert until one does.
#[tokio::test]
async fn backup_settings_are_checked_and_late_backups_alert() {
    use crate::grpc::pb;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    for sql in [
        "INSERT INTO servers (id, name, address) VALUES ('w1', 'w1', '10.0.0.9')",
        "INSERT INTO applications (id, org_id, name, binary_path, port, server_id) VALUES \
         ('k', 'default', 'kas', '/x', 9000, 'w1'), ('l', 'default', 'here', '/x', 9001, 'local')",
    ] {
        sqlx::query(sql).execute(&state.pool).await.unwrap();
    }
    let send = |method: &'static str, path: &'static str, body: serde_json::Value| {
        let router = app::build_router(state.clone());
        async move {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/v1/orgs/default{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(request).await.unwrap();
            let status = resp.status().as_u16();
            (
                status,
                if status == 204 {
                    json!(null)
                } else {
                    body_json(resp).await
                },
            )
        }
    };
    let path = "/apps/k/backups";
    for (body, field) in [
        // R2 is not set up in this test.
        (json!({}), "offsite"),
        (
            json!({"offsite": false, "schedules": ["* * * * *"]}),
            "schedules",
        ),
        (json!({"offsite": false, "time_zone": "WIB"}), "time_zone"),
        (
            json!({"offsite": false, "database": "../turaes/turaes.db"}),
            "database",
        ),
        (
            json!({"offsite": false, "database": "/etc/passwd"}),
            "database",
        ),
        (json!({"offsite": false, "keep_days": -1}), "keep_days"),
        (json!({"offsite": false, "late_minutes": 1}), "late_minutes"),
        (
            json!({"offsite": false, "recipient": "hunter2"}),
            "recipient",
        ),
    ] {
        let (status, error) = send("PUT", path, body.clone()).await;
        assert_eq!(
            (status, &error["field"]),
            (422, &json!(field)),
            "{body}: {error}"
        );
    }
    let secret = json!({"offsite": false, "recipient": "AGE-SECRET-KEY-1ABC"});
    let (_, error) = send("PUT", path, secret).await;
    assert!(error["detail"].as_str().unwrap().contains("private key"));
    assert_eq!(
        send("PUT", "/apps/l/backups", json!({"offsite": false}))
            .await
            .0,
        422
    );

    let preview = json!({"schedules": ["30 2 * * *"], "time_zone": "Asia/Jakarta"});
    let (_, next) = send("POST", "/backups/preview", preview).await;
    assert_eq!(next["next_runs"].as_array().unwrap().len(), 3);
    let (_, shown) = send("GET", path, json!(null)).await;
    assert_eq!(
        (&shown["on"], &shown["settings"]["keep_days"]),
        (&json!(false), &json!(14))
    );
    assert_eq!(
        send("POST", "/apps/k/backups/run", json!(null)).await.0,
        404
    );

    let on = json!({"offsite": false, "schedules": ["0 * * * *"]});
    let (status, shown) = send("PUT", path, on).await;
    assert_eq!((status, &shown["pending"]), (200, &json!(true)));
    let late = |hours: i64| {
        let pool = state.pool.clone();
        async move {
            let now = chrono::Utc::now() + chrono::Duration::hours(hours);
            let found = crate::routes::backups::problems(&pool, now).await.unwrap();
            found
                .iter()
                .map(|p| format!("{} {}", p.kind, p.detail))
                .collect::<Vec<_>>()
        }
    };
    assert!(late(0).await.is_empty());
    assert!(late(3).await[0].starts_with("backup.late the server did not report"));
    let report = |ok_at: i64, error: &str| pb::BackupReport {
        app_name: "kas".into(),
        last_ok_at: ok_at,
        error: error.into(),
        attempt: 1,
        ..Default::default()
    };
    let now = chrono::Utc::now().timestamp();
    let record = |r| crate::routes::backups::record(&state.pool, "w1", r);
    record(report(0, "disk is full")).await.unwrap();
    assert_eq!(late(3).await, ["backup.late disk is full"]);
    // Through the real rule: it fires, and a copy resolves it.
    sqlx::query("UPDATE backup_plans SET updated_at = updated_at - 20000")
        .execute(&state.pool)
        .await
        .unwrap();
    let firing = || async {
        crate::alerts::evaluate(&state).await;
        sqlx::query_scalar::<_, String>(
            "SELECT subject FROM alerts WHERE kind LIKE 'backup.late' AND status = 'firing'",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap()
    };
    assert_eq!(firing().await, ["no backup of kas since the one expected"]);
    record(report(now, "")).await.unwrap();
    assert!(firing().await.is_empty());
    // Another server cannot speak for this app.
    let foreign = crate::routes::backups::record(&state.pool, "w2", report(0, "x")).await;
    assert!(!foreign.unwrap());

    assert_eq!(send("DELETE", path, json!(null)).await.0, 204);
    assert!(late(99).await.is_empty());
    let tenant = seeded_token(&state, 880070, "tenant", "acme", "admin", "admin").await;
    let uri = "/api/v1/orgs/acme/backups/preview";
    let body = json!({"schedules": [], "time_zone": "UTC"});
    let resp = send_as(&state, Some(&tenant), "POST", uri, Some(body)).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_sign_in_survives_other_writes() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let pool = state.pool.clone();
    let writer = tokio::spawn(async move {
        loop {
            sqlx::query("UPDATE organizations SET name = name")
                .execute(&pool)
                .await
                .unwrap();
        }
    });
    for n in 0..200 {
        let user = crate::authz::resolve(&state, 990_000 + n, &format!("user{n}"), None)
            .await
            .unwrap();
        assert_eq!(user.orgs.len(), 1);
    }
    writer.abort();
}

/// Both settings are stored; each survives other edits, reaches the agent, and is
/// refused where nothing would enforce it.
#[tokio::test]
async fn local_only_reaches_the_agent_and_needs_systemd() {
    use crate::grpc::pb;
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path()).await;
    sqlx::query("INSERT INTO servers (id, name, address) VALUES ('w1', 'w1', '10.0.0.9')")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE servers SET agent_token_hash = ? WHERE id = 'w1'")
        .bind(turaes_core::crypto::token_hash("node"))
        .execute(&state.pool)
        .await
        .unwrap();
    let send = |method: &'static str, path: String, body: serde_json::Value| {
        let router = app::build_router(state.clone());
        async move {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/v1/orgs/default/apps{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(request).await.unwrap();
            (resp.status().as_u16(), body_json(resp).await)
        }
    };
    let app = |runtime: &str| {
        json!({"name": "ocr", "binary_path": "/bin/true", "port": 9690, "runtime": runtime,
               "server_id": "w1", "local_only": true, "strict": true})
    };
    for field in ["local_only", "strict"] {
        let mut draft = app("proc");
        draft["local_only"] = json!(field == "local_only");
        draft["strict"] = json!(field == "strict");
        let (status, error) = send("POST", String::new(), draft.clone()).await;
        assert_eq!((status, &error["field"]), (422, &json!(field)));
        let (_, report) = send("POST", "/preflight".into(), draft).await;
        assert_eq!(report["errors"][0]["field"], field, "{report}");
    }

    let (status, created) = send("POST", String::new(), app("systemd")).await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["application"]["local_only"], true);
    let path = format!("/{}", created["application"]["id"].as_str().unwrap());
    let (_, edited) = send("PATCH", path.clone(), json!({"description": "reads"})).await;
    assert_eq!(edited["application"]["local_only"], true);
    assert_eq!(edited["application"]["strict"], true);
    let (status, error) = send("PATCH", path.clone(), json!({"runtime": "proc"})).await;
    assert_eq!((status, &error["field"]), (422, &json!("strict")));

    let polled = || async {
        let request = pb::PollRequest {
            agent_token: "node".into(),
        };
        let apps = crate::grpc::poll(&state, request).await.unwrap().apps;
        (apps[0].local_only, apps[0].strict)
    };
    sqlx::query(
        "INSERT INTO deployments (id, application_id, status, artifact_hash) \
         SELECT 'd', id, 'running', 'sha256:00' FROM applications",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    assert_eq!(polled().await, (true, true));
    send("PATCH", path, json!({"local_only": false})).await;
    assert_eq!(polled().await, (false, true));
}
