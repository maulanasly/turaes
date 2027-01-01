//! `turaes edge` — a standalone Pingora edge that pulls its route table and
//! certificate material from the control plane. The control plane owns the
//! data; the edge is stateless and restartable.
//!
//! Requires a build with `--features proxy`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use turaes_core::config::Config;
use turaes_core::Result;
use turaes_proxy::{ParkedHost, ParkedReason, Router, Upstream};

use crate::grpc::pb;
use crate::routing::{route_table, HostRoute};

/// Arguments for the edge role.
#[derive(Debug, Clone)]
pub struct EdgeArgs {
    /// Control-plane gRPC endpoint, e.g. `http://10.0.0.2:9443`.
    pub control: String,
    /// Edge token (`TURAES_EDGE_TOKEN`), distinct from the agent join token.
    pub token: String,
    /// Longest time between route/cert refreshes, seconds.
    pub interval: u64,
    /// Extra CA (PEM path) trusted for an https:// control plane.
    pub control_ca: Option<String>,
}

/// Start the proxy and poll the control plane for routes + certs.
pub async fn run(cfg: Arc<Config>, args: EdgeArgs) -> Result<()> {
    if !turaes_proxy::pingora_enabled() {
        return Err(turaes_core::Error::Config(
            "the edge role requires a build with `--features proxy`".into(),
        ));
    }

    // Best-effort: fetch certs before starting the proxy so TLS can come up.
    // Retries briefly if the control plane isn't ready yet.
    for _ in 0..10 {
        match fetch_certs(&args.control, args.control_ca.as_deref(), &args.token).await {
            Ok(certs) if !certs.is_empty() => {
                write_certs(&cfg.proxy.cert_dir, certs).await;
                break;
            }
            _ => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }

    let router = Arc::new(Router::new(cfg.server.base_domain.clone(), HashMap::new()));
    let proxy_state = turaes_proxy::state(&cfg.proxy, router.clone(), cfg.dashboard_host());
    turaes_proxy::service::spawn(cfg.proxy.clone(), proxy_state);
    tracing::info!(
        http_port = cfg.proxy.http_port,
        https_port = cfg.proxy.https_port,
        "edge proxy started"
    );

    let interval = Duration::from_secs(args.interval.max(5));

    // Keep serving even if the control plane is temporarily unreachable:
    // reconnect and keep the last published routes/certs.
    loop {
        let mut client = match crate::grpc::connect(&args.control, args.control_ca.as_deref()).await
        {
            Ok(client) => client,
            Err(e) => {
                tracing::warn!(control = %args.control, error = %e, "edge: control plane unreachable; retrying");
                tokio::time::sleep(interval).await;
                continue;
            }
        };

        // A control plane that waits answers as soon as routes change.
        let mut version = String::new();
        loop {
            let asked = client.edge_routes(pb::EdgeRoutesRequest {
                token: args.token.clone(),
                known_version: version,
                wait_seconds: interval.as_secs() as u32,
            });
            match asked.await {
                Ok(resp) => {
                    let resp = resp.into_inner();
                    version = resp.version;
                    let table = route_table(&cfg.server.base_domain, hosts(resp.routes));
                    tracing::debug!(routes = table.len(), "edge routes updated");
                    router.publish_if_changed(table);

                    if let Ok(certs) = fetch_certs_with(&mut client, &args.token).await {
                        write_certs(&cfg.proxy.cert_dir, certs).await;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e.message(), "edge: route fetch failed; reconnecting");
                    break;
                }
            }
            if version.is_empty() {
                tokio::time::sleep(interval).await;
            }
        }
        tokio::time::sleep(interval).await;
    }
}

/// Collect the backends of each host.
fn hosts(routes: Vec<pb::EdgeRoute>) -> Vec<HostRoute> {
    let mut hosts: BTreeMap<String, HostRoute> = BTreeMap::new();
    for r in routes {
        let reason = match r.parked() {
            pb::EdgeParked::None => None,
            pb::EdgeParked::Stopped => Some(ParkedReason::Stopped),
            pb::EdgeParked::Unhealthy => Some(ParkedReason::Unhealthy),
            pb::EdgeParked::Maintenance => Some(ParkedReason::Maintenance),
        };
        let host = r.host.to_lowercase();
        hosts
            .entry(host.clone())
            .or_insert_with(|| HostRoute {
                host,
                upstreams: Vec::new(),
                parked: reason.map(|reason| ParkedHost { app: r.app, reason }),
            })
            .upstreams
            .push(Upstream {
                host: r.address,
                port: r.port as u16,
                tls: r.tls,
            });
    }
    hosts.into_values().collect()
}

async fn fetch_certs(
    control: &str,
    control_ca: Option<&str>,
    token: &str,
) -> Result<Vec<pb::EdgeCert>> {
    let mut client = crate::grpc::connect(control, control_ca).await?;
    fetch_certs_with(&mut client, token).await
}

async fn fetch_certs_with(
    client: &mut pb::control_client::ControlClient<tonic::transport::Channel>,
    token: &str,
) -> Result<Vec<pb::EdgeCert>> {
    let resp = client
        .edge_certs(pb::EdgeCertsRequest {
            token: token.to_string(),
        })
        .await
        .map_err(|e| turaes_core::Error::Internal(format!("edge_certs: {}", e.message())))?;
    Ok(resp.into_inner().certs)
}

/// Write cert material under `cert_dir` (only when changed, so the proxy's
/// mtime-based reload picks it up).
async fn write_certs(cert_dir: &str, certs: Vec<pb::EdgeCert>) {
    for cert in certs {
        let dir = Path::new(cert_dir).join(&cert.host);
        if tokio::fs::create_dir_all(&dir).await.is_err() {
            continue;
        }
        let _ = write_if_changed(&dir.join("fullchain.pem"), &cert.fullchain_pem).await;
        let _ = write_if_changed(&dir.join("privkey.pem"), &cert.privkey_pem).await;
    }
}

async fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Ok(existing) = tokio::fs::read(path).await {
        if existing == bytes {
            return Ok(());
        }
    }
    // Atomic with owner-only mode pre-set: the previous write-then-chmod left
    // private keys world-readable between the two syscalls.
    let tmp = path.with_extension(format!(
        "tmp-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    #[cfg(unix)]
    {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .await?;
        use tokio::io::AsyncWriteExt;
        file.write_all(bytes).await?;
        file.flush().await?;
        drop(file);
    }
    #[cfg(not(unix))]
    {
        tokio::fs::write(&tmp, bytes).await?;
    }
    tokio::fs::rename(&tmp, path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parked_hosts_are_not_routed() {
        let route = |host: &str, port, parked: pb::EdgeParked| pb::EdgeRoute {
            host: host.into(),
            address: "10.0.0.5".into(),
            port,
            parked: parked.into(),
            app: "shop".into(),
            ..Default::default()
        };
        let table = route_table(
            "",
            hosts(vec![
                // A control plane from before parked hosts never sets the field.
                route("Live.test", 8000, pb::EdgeParked::None),
                route("live.test", 8001, pb::EdgeParked::None),
                route("held.test", 8002, pb::EdgeParked::Maintenance),
            ]),
        );
        assert_eq!(table.resolve_all("live.test").len(), 2);
        assert!(table.resolve("held.test").is_none());
        let parked = table.is_parked("held.test").unwrap();
        assert_eq!(parked.reason, ParkedReason::Maintenance);
        assert_eq!(parked.app, "shop");
    }

    #[tokio::test]
    async fn cert_write_is_atomic_and_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("privkey.pem");
        write_if_changed(&path, b"one").await.unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"one");
        // Idempotent rewrite leaves no temp files behind.
        write_if_changed(&path, b"one").await.unwrap();
        write_if_changed(&path, b"two").await.unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"two");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(&path)
                .await
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
