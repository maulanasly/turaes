//! `turaes agent` — reconcile desired state from the control plane.
//!
//! Loop: heartbeat → poll desired apps → fetch missing artifacts over HTTP →
//! install/restart via the local runtime → report status. Apps it installed that
//! are no longer desired are removed. Outbound only.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use turaes_core::artifact::ArtifactStore;
use turaes_core::config::Config;
use turaes_core::Result;
use turaes_monitor::{health, scrape, stats};
use turaes_runtime::{AppSpec, Deployer, RunState};

use futures::StreamExt;

use crate::app_backup::Client;
use crate::deploy::{port_taken_message, runtime_for};
use crate::grpc::pb;

/// How long a deployed app may take to answer its health check. The agent does
/// nothing else meanwhile.
const HEALTHY_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 45 });

const REGISTER_RETRY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// How long a build store may stay silent before the control plane is asked.
const STORE_SILENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
const STORE_CONNECT: Duration = Duration::from_secs(10);
const STORE_DOWNLOAD: Duration = Duration::from_secs(30 * 60);

/// Apps checked at the same time.
const PARALLEL: usize = 16;

/// Per-app sampling state (resource deltas + visitor counters).
#[derive(Default)]
struct MetricsMemo {
    last_cpu_usec: Option<u64>,
    last_tick: Option<Instant>,
    visit_counters: HashMap<String, i64>,
    health: health::Threshold,
}

/// Apps this agent installed, kept on disk so that after a restart it notices
/// a removal made while it was down, and leaves apps alone that did not change.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Installed {
    server_id: String,
    /// name -> runtime
    apps: BTreeMap<String, String>,
    /// name -> the request that left the app running. Missing while one is
    /// carried out, so that an interrupted one is done again.
    #[serde(default)]
    running: BTreeMap<String, Applied>,
}

impl Installed {
    /// Load the record for `server_id`. A record from another registration is
    /// dropped: a rebuilt control plane knows none of the old apps, and its
    /// empty list must not be read as "remove everything".
    pub(crate) async fn load(path: &Path, server_id: &str) -> Self {
        let stored = match tokio::fs::read(path).await {
            Ok(body) => serde_json::from_slice::<Self>(&body).unwrap_or_else(|e| {
                tracing::warn!(path = %path.display(), error = %e, "ignoring unreadable app record");
                Self::default()
            }),
            Err(_) => Self::default(),
        };
        if stored.server_id == server_id {
            return stored;
        }
        if !stored.apps.is_empty() {
            tracing::warn!(apps = ?stored.apps.keys(), "registered as a new server; leaving earlier apps in place");
        }
        Self {
            server_id: server_id.to_string(),
            ..Self::default()
        }
    }

    pub(crate) fn runtime_of(&self, app: &str) -> Option<&str> {
        self.apps.get(app).map(String::as_str)
    }

    async fn save(&self, path: &Path) {
        let body = serde_json::to_string(self).unwrap_or_default();
        if let Err(e) = write_private(path, &body).await {
            tracing::warn!(path = %path.display(), error = %e, "failed to persist the app record");
        }
    }
}

/// The request last carried out for an app.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Applied {
    /// Deployment id, or the build hash from a control plane that sends none.
    deployment: String,
    restart_seq: u64,
    stopped: bool,
}

impl Applied {
    fn wanted(app: &pb::DesiredApp) -> Self {
        Self {
            deployment: if app.deployment_id.is_empty() {
                app.artifact_hash.clone()
            } else {
                app.deployment_id.clone()
            },
            restart_seq: app.restart_seq,
            stopped: app.stopped,
        }
    }
}

/// Arguments for the agent role.
#[derive(Debug, Clone)]
pub struct AgentArgs {
    /// Control-plane gRPC endpoint, e.g. `http://10.0.0.2:9443`.
    pub control: String,
    /// Control-plane HTTP base for artifact downloads, e.g. `http://10.0.0.2:8787`.
    pub http: String,
    /// Shared join token.
    pub token: String,
    /// Node name (unique in the fleet).
    pub name: String,
    /// Reachable address advertised to the control plane.
    pub address: String,
    /// Heartbeat/poll interval, seconds.
    pub interval: u64,
    /// Path of the persisted agent token.
    pub token_file: String,
    /// Extra CA (PEM path) trusted for https:// control-plane endpoints.
    pub control_ca: Option<String>,
    /// Address visitors reach this node at, for DNS hints. May be empty.
    pub public_address: String,
}

/// Connect and exchange the join token for this node's own.
async fn register(args: &AgentArgs) -> Result<(crate::app_backup::Client, pb::RegisterResponse)> {
    let mut client = crate::grpc::connect(&args.control, args.control_ca.as_deref()).await?;
    let token_path = Path::new(&args.token_file);
    let previous = tokio::fs::read_to_string(&token_path)
        .await
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    let registered = client
        .register(pb::RegisterRequest {
            join_token: args.token.clone(),
            name: args.name.clone(),
            address: args.address.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            agent_token: previous,
        })
        .await
        .map_err(|e| turaes_core::Error::Unauthorized(format!("register failed: {}", e.message())))?
        .into_inner();
    Ok((client, registered))
}

/// Register, then reconcile desired state forever.
pub async fn run(cfg: Arc<Config>, args: AgentArgs) -> Result<()> {
    let token_path = Path::new(&args.token_file);
    let mut side = tokio::task::JoinSet::new();
    let backups = crate::app_backup::Backups::load(crate::app_backup::Dirs {
        state: Path::new(&cfg.runtime.state_dir).to_path_buf(),
        backups: token_path.with_file_name("app-backups"),
        record: token_path.with_extension("backups.json"),
    })
    .await;
    side.spawn(backups.clone().run());

    let (mut client, registered) = loop {
        match register(&args).await {
            Ok(done) => break done,
            // Exiting would stop the backups this node can make on its own.
            Err(e) if backups.has_plans() => {
                tracing::warn!(error = %e, "control plane not reached; backups continue");
                tokio::time::sleep(REGISTER_RETRY).await;
            }
            Err(e) => return Err(e),
        }
    };
    let agent_token = registered.agent_token;
    backups.connected(&registered.server_id, client.clone(), &agent_token);
    // The control plane only lets a bound name re-register with its current
    // token, so losing this file means an operator has to reset the binding.
    if let Err(e) = save_agent_token(token_path, &agent_token).await {
        tracing::warn!(path = %token_path.display(), error = %e, "failed to persist agent token; a restart will need `turaes server reset-agent`");
    }
    println!(
        "registered as '{}' (server {})",
        args.name, registered.server_id
    );

    let store = ArtifactStore::new(&cfg.runtime.artifact_dir);
    if let Err(e) = store.private_dir().await {
        tracing::warn!(error = %e, "cannot close the artifact store to other users");
    }
    let origin = Origin {
        http: http_client(args.control_ca.as_deref()).await?,
        http_base: args.http.trim_end_matches('/').to_string(),
        agent_token: agent_token.clone(),
        public_address: args.public_address.clone(),
    };
    let interval = Duration::from_secs(args.interval.max(5));

    let mut applied: HashMap<String, Applied> = HashMap::new();
    // name -> deployment installed since this agent started
    let mut deployed: HashMap<String, String> = HashMap::new();
    let mut memo: HashMap<String, MetricsMemo> = HashMap::new();
    let mut host_cpu: Option<(u64, u64)> = None;
    let installed_path = token_path.with_extension("apps.json");
    let mut installed = Installed::load(&installed_path, &registered.server_id).await;
    side.spawn(
        crate::logs::Source {
            cfg: cfg.clone(),
            client: client.clone(),
            agent_token: agent_token.clone(),
            server_id: registered.server_id.clone(),
            installed: installed_path.clone(),
        }
        .run(),
    );

    // Web addresses are set up on the side; dropping the set stops them.
    let (wants, wanted) = tokio::sync::watch::channel(None);
    let (reports, mut web_reports) = tokio::sync::mpsc::unbounded_channel();
    let host = crate::web::Host::new(&args.public_address);
    let sites = crate::web::Manager::load(
        host.clone(),
        client_builder(args.control_ca.as_deref())
            .await?
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| turaes_core::Error::Internal(format!("http client: {e}")))?,
        token_path.with_extension("web.json"),
        &registered.server_id,
        reports,
    )
    .await;
    side.spawn(sites.run(wanted));
    let (found, mut inventories) = tokio::sync::mpsc::unbounded_channel();
    side.spawn(crate::sites::run(host, found));
    let (mut sites_client, sites_token) = (client.clone(), agent_token.clone());
    side.spawn(async move {
        while let Some(inventory) = inventories.recv().await {
            let sites = inventory.sites.into_iter().map(|s| pb::Site {
                https: s.cert.is_some(),
                domain: s.domain,
                file: s.file,
                port: s.port.into(),
                cert_expires_at: s.cert_expires_at,
            });
            let report = pb::SitesReport {
                agent_token: sites_token.clone(),
                sites: sites.collect(),
                error: inventory.error,
            };
            if let Err(e) = sites_client.report_sites(report).await {
                tracing::warn!(error = %e.message(), "site list report failed");
            }
        }
    });
    let (mut web_client, web_token) = (client.clone(), agent_token.clone());
    side.spawn(async move {
        while let Some((app_name, status)) = web_reports.recv().await {
            let sent = web_client
                .report_web(pb::WebReport {
                    agent_token: web_token.clone(),
                    app_name,
                    state: status.state.into(),
                    message: status.message,
                    cert_expires_at: status.cert_expires_at,
                    config: status.config,
                })
                .await;
            if let Err(e) = sent {
                tracing::warn!(error = %e.message(), "web address report failed");
            }
        }
    });

    // Measured from the start of a round, so that slow checks do not add to it.
    let mut rounds = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    rounds.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let _ = client
            .heartbeat(pb::HeartbeatRequest {
                agent_token: agent_token.clone(),
            })
            .await;

        match client
            .poll(pb::PollRequest {
                agent_token: agent_token.clone(),
            })
            .await
        {
            Ok(resp) => {
                let apps = resp.into_inner().apps;
                wants.send_if_modified(|current| {
                    let next = Some(apps.iter().filter_map(crate::web::Want::of).collect());
                    let changed = *current != next;
                    *current = next;
                    changed
                });

                backups.follow(&apps).await;

                let gone: Vec<(String, String)> = installed
                    .apps
                    .iter()
                    .filter(|(name, _)| !apps.iter().any(|a| &a.name == *name))
                    .map(|(name, runtime)| (name.clone(), runtime.clone()))
                    .collect();
                for (name, runtime) in gone {
                    // A failure stays on record and is retried next poll.
                    if let Err(e) = remove_app(&cfg, &name, &runtime).await {
                        tracing::warn!(app = %name, error = %e, "app removal failed");
                        continue;
                    }
                    tracing::info!(app = %name, "app removed");
                    applied.remove(&name);
                    deployed.remove(&name);
                    memo.remove(&name);
                    installed.apps.remove(&name);
                    installed.running.remove(&name);
                    installed.save(&installed_path).await;
                }

                for app in &apps {
                    if app.artifact_hash.is_empty() {
                        continue; // never deployed
                    }
                    let wanted = Applied::wanted(app);
                    if applied.get(&app.name) == Some(&wanted) {
                        continue; // unchanged
                    }
                    // Only the first look after a start can find an app that
                    // already is as wanted.
                    let kept = !app.stopped
                        && !applied.contains_key(&app.name)
                        && installed.apps.get(&app.name) == Some(&app.runtime)
                        && installed.running.get(&app.name) == Some(&wanted)
                        && still_works(&cfg, &store, &origin.http, app).await;
                    // Recorded before installing, so a half-finished install is
                    // cleaned up too.
                    if !kept {
                        let known = installed
                            .apps
                            .insert(app.name.clone(), app.runtime.clone())
                            .as_ref()
                            == Some(&app.runtime);
                        let was_running = installed.running.remove(&app.name).is_some();
                        if !known || was_running {
                            installed.save(&installed_path).await;
                        }
                    }
                    let installed_now = deployed.get(&app.name) == Some(&wanted.deployment);
                    let deploying = !app.stopped && !installed_now;
                    let outcome = if kept {
                        tracing::info!(app = %app.name, "unchanged and running; left alone");
                        Ok(("running".to_string(), String::new()))
                    } else if deploying {
                        reconcile(&cfg, &store, &origin, &backups, app).await
                    } else {
                        lifecycle(&cfg, &store, app)
                            .await
                            .map(|state| (state, String::new()))
                    };
                    let (state, message) = match outcome {
                        Ok(result) => {
                            if deploying {
                                deployed.insert(app.name.clone(), wanted.deployment.clone());
                            }
                            if !kept && result.0 == "running" {
                                installed.running.insert(app.name.clone(), wanted.clone());
                                installed.save(&installed_path).await;
                            }
                            applied.insert(app.name.clone(), wanted);
                            // Health is judged afresh after a stop or start.
                            memo.remove(&app.name);
                            result
                        }
                        Err(e) => ("failed".to_string(), e.to_string()),
                    };
                    if !message.is_empty() {
                        tracing::warn!(app = %app.name, error = %message, "apply failed");
                    }
                    let (deployment_id, artifact_hash) = if deploying {
                        (app.deployment_id.clone(), app.artifact_hash.clone())
                    } else {
                        Default::default()
                    };
                    let _ = client
                        .report(pb::ReportRequest {
                            agent_token: agent_token.clone(),
                            app_name: app.name.clone(),
                            status: state,
                            artifact_hash,
                            message,
                            deployment_id,
                        })
                        .await;
                }

                // Sample + push metrics for every desired app (including ones
                // already applied).
                // Side by side, so that one that hangs does not hold up the rest.
                let checks: Vec<_> = apps
                    .iter()
                    // Nothing to probe: it would only turn "stopped" into
                    // "unhealthy".
                    .filter(|app| !app.stopped && !app.artifact_hash.is_empty())
                    .map(|app| {
                        let mut m = memo.remove(&app.name).unwrap_or_default();
                        let (cfg, store, http) = (&cfg, &store, &origin.http);
                        let (client, token) = (client.clone(), &agent_token);
                        async move {
                            let sample =
                                check_app(cfg, store, http, client, token, &mut m, app).await;
                            (app.name.clone(), m, sample)
                        }
                    })
                    .collect();
                let mut checks = futures::stream::iter(checks).buffer_unordered(PARALLEL);
                let mut metrics = Vec::new();
                while let Some((name, m, sample)) = checks.next().await {
                    memo.insert(name, m);
                    metrics.extend(sample);
                }
                let host = sample_host(&mut host_cpu).await;
                if host.is_some() || !metrics.is_empty() {
                    let pushed = client
                        .push_metrics(pb::MetricsRequest {
                            agent_token: agent_token.clone(),
                            apps: metrics,
                            host,
                        })
                        .await;
                    if let Err(e) = pushed {
                        tracing::warn!(error = %e.message(), "metrics push failed");
                    }
                }
            }
            // The binding was reset or taken by another agent. This token never
            // becomes valid again, so exit: the supervisor restarts the agent
            // and it registers afresh instead of polling uselessly forever.
            Err(e) if e.code() == tonic::Code::Unauthenticated => {
                return Err(turaes_core::Error::Unauthorized(format!(
                    "agent token rejected ({}); restarting to register again",
                    e.message()
                )));
            }
            Err(e) => tracing::warn!(error = %e.message(), "poll failed"),
        }

        rounds.tick().await;
    }
}

/// HTTP client for artifact downloads, trusting the same extra CA as gRPC so
/// an https:// control plane with a private CA works for both channels.
async fn http_client(ca_path: Option<&str>) -> Result<reqwest::Client> {
    client_builder(ca_path)
        .await?
        .build()
        .map_err(|e| turaes_core::Error::Internal(format!("http client: {e}")))
}

async fn client_builder(ca_path: Option<&str>) -> Result<reqwest::ClientBuilder> {
    let mut builder = reqwest::Client::builder();
    if let Some(path) = ca_path.filter(|p| !p.is_empty()) {
        let pem = tokio::fs::read(path)
            .await
            .map_err(|e| turaes_core::Error::Config(format!("cannot read CA {path}: {e}")))?;
        for cert in reqwest::Certificate::from_pem_bundle(&pem)
            .map_err(|e| turaes_core::Error::Config(format!("invalid CA {path}: {e}")))?
        {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder)
}

/// Atomically replace the stored agent token, owner-only from creation.
pub async fn save_agent_token(path: &Path, token: &str) -> std::io::Result<()> {
    write_private(path, token).await
}

pub(crate) async fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp).await?;
    file.write_all(body.as_bytes()).await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(&tmp, path).await
}

/// Sample this machine. CPU use needs two readings, so the first one yields
/// nothing rather than a false 0%.
async fn sample_host(prev: &mut Option<(u64, u64)>) -> Option<pb::HostMetrics> {
    let now = stats::read_host().await?;
    let (idle, total) = prev.replace((now.cpu_idle_ticks, now.cpu_total_ticks))?;
    Some(pb::HostMetrics {
        cpu_pct: stats::host_cpu_percent(idle, total, now.cpu_idle_ticks, now.cpu_total_ticks),
        mem_bytes: now.mem_bytes,
        mem_total_bytes: now.mem_total_bytes,
    })
}

/// Check an app's health, report a change of it, and sample its metrics.
async fn check_app(
    cfg: &Config,
    store: &ArtifactStore,
    http: &reqwest::Client,
    mut client: Client,
    agent_token: &str,
    memo: &mut MetricsMemo,
    app: &pb::DesiredApp,
) -> Option<pb::AppMetrics> {
    let taken = match app_spec(cfg, store, app) {
        Ok(spec) => runtime_for(cfg, &app.runtime).port_taken(&spec).await,
        Err(_) => false,
    };
    let mut hc = health::HealthConfig {
        path: app.health_path.clone(),
        ..Default::default()
    };
    let url = format!("http://127.0.0.1:{}{}", app.port, app.health_path);
    let outcome = if taken {
        hc.unhealthy_threshold = 1;
        health::HealthOutcome::port_taken(port_taken_message(app.port as u16))
    } else {
        health::probe(http, &url, Duration::from_secs(hc.timeout_secs)).await
    };
    if let Some(t) = memo.health.record(&outcome, &hc) {
        let status = match t {
            health::Transition::BecameHealthy => "running",
            health::Transition::BecameUnhealthy => "unhealthy",
        };
        let _ = client
            .report(pb::ReportRequest {
                agent_token: agent_token.to_string(),
                app_name: app.name.clone(),
                status: status.into(),
                message: outcome.error_message.unwrap_or_default(),
                ..Default::default()
            })
            .await;
    }
    // Those would be another program's numbers.
    if taken {
        return None;
    }
    sample_metrics(cfg, http, memo, app).await
}

/// Sample cgroup/proc resources and the app's `/metrics` into an AppMetrics.
async fn sample_metrics(
    cfg: &Config,
    http: &reqwest::Client,
    m: &mut MetricsMemo,
    app: &pb::DesiredApp,
) -> Option<pb::AppMetrics> {
    let elapsed = m
        .last_tick
        .map(|t| t.elapsed().as_secs_f64())
        .unwrap_or(0.0);
    m.last_tick = Some(Instant::now());

    let reading = match app.runtime.as_str() {
        "proc" => read_proc(cfg, &app.name).await,
        _ => {
            let dir = format!("/sys/fs/cgroup/system.slice/{}.service", app.name);
            stats::read_cgroup(Path::new(&dir)).await
        }
    };
    let (cpu_pct, mem_bytes) = match reading {
        Some(r) => {
            let cpu = match m.last_cpu_usec.replace(r.cpu_usage_usec) {
                Some(prev) => stats::cpu_percent(prev, r.cpu_usage_usec, elapsed),
                None => 0.0,
            };
            (cpu, r.mem_bytes)
        }
        None => (0.0, 0),
    };

    let mut visits = Vec::new();
    if !app.metrics_path.is_empty() {
        let url = format!("http://127.0.0.1:{}{}", app.port, app.metrics_path);
        if let Ok(resp) = http.get(&url).timeout(Duration::from_secs(5)).send().await {
            if resp.status().is_success() {
                if let Ok(body) = resp.text().await {
                    for v in scrape::visitor_samples(&scrape::parse(&body)) {
                        let prev = m.visit_counters.get(&v.region).copied().unwrap_or(0);
                        let delta = if v.visits >= prev {
                            v.visits - prev
                        } else {
                            v.visits
                        };
                        m.visit_counters.insert(v.region.clone(), v.visits);
                        if delta != 0 || v.uniques != 0 {
                            visits.push(pb::RegionVisits {
                                region: v.region,
                                visits: delta,
                                uniques: v.uniques,
                            });
                        }
                    }
                }
            }
        }
    }

    if reading.is_none() && visits.is_empty() {
        return None;
    }
    Some(pb::AppMetrics {
        app_name: app.name.clone(),
        cpu_pct,
        mem_bytes,
        visits,
    })
}

async fn read_proc(cfg: &Config, name: &str) -> Option<stats::ResourceStats> {
    let pid_path = format!("{}/{}/{}.pid", cfg.runtime.state_dir, name, name);
    let pid = tokio::fs::read_to_string(pid_path).await.ok()?;
    let body = tokio::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
        .await
        .ok()?;
    let parsed = stats::parse_proc_stat(&body)?;
    Some(stats::proc_to_stats(parsed, 100, 4096))
}

/// Download `hash` from the control plane into the local store.
///
/// The body is streamed to disk and only kept if it hashes to `hash`: the
/// agent installs and runs whatever lands in the store, so a tampered or
/// truncated transfer must never be stored under the hash it claims.
pub async fn fetch_artifact(
    store: &ArtifactStore,
    http: &reqwest::Client,
    http_base: &str,
    agent_token: &str,
    hash: &str,
) -> Result<std::path::PathBuf> {
    let url = format!("{http_base}/agent/artifacts/{hash}");
    save_verified(store, http.get(&url).bearer_auth(agent_token), &url, hash).await
}

/// Where this node gets builds from.
pub(crate) struct Origin {
    pub http: reqwest::Client,
    pub http_base: String,
    pub agent_token: String,
    /// This node's public address, to recognise a store on the same server.
    /// May be empty.
    pub public_address: String,
}

/// Get the app's build from its build store, or else from the control plane.
/// Returns where it came from.
pub(crate) async fn obtain(
    store: &ArtifactStore,
    origin: &Origin,
    app: &pb::DesiredApp,
) -> Result<&'static str> {
    let hash = &app.artifact_hash;
    if let Some(download) = &app.download {
        // Looked up every time, so that a store can move by changing its DNS.
        if let Some(host) = store_here(&download.url, &origin.public_address).await {
            match fetch_direct(store, download, hash, Some(&host)).await {
                Ok(()) => return Ok("build store on this server"),
                Err(e) => {
                    tracing::warn!(app = %app.name, error = %e, "no build over loopback; trying the store's public address");
                }
            }
        }
        match fetch_direct(store, download, hash, None).await {
            Ok(()) => return Ok("build store"),
            Err(e) => {
                tracing::warn!(app = %app.name, error = %e, "no build from the store; asking the control plane");
            }
        }
    }
    let Origin {
        http,
        http_base,
        agent_token,
        ..
    } = origin;
    fetch_artifact(store, http, http_base, agent_token, hash).await?;
    Ok("control plane")
}

/// The store's host name, if it points to this server.
async fn store_here(url: &str, public_address: &str) -> Option<String> {
    let here: IpAddr = public_address.trim().parse().ok()?;
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?;
    let lookup = tokio::net::lookup_host((host, url.port_or_known_default()?));
    let mut found = tokio::time::timeout(STORE_CONNECT, lookup)
        .await
        .ok()?
        .ok()?;
    found.any(|a| a.ip() == here).then(|| host.to_string())
}

/// `here`: the store's host name, to reach it over loopback. The server's
/// public address would lead out over its internet line and back, in
/// competition with the sites. The certificate is checked either way.
async fn fetch_direct(
    store: &ArtifactStore,
    download: &pb::Download,
    hash: &str,
    here: Option<&str>,
) -> Result<()> {
    let url = &download.url;
    if !url.starts_with("https://") && !cfg!(test) {
        return Err(turaes_core::Error::BadRequest(format!(
            "{url} is not https"
        )));
    }
    let mut http = reqwest::Client::builder()
        .connect_timeout(STORE_CONNECT)
        .read_timeout(STORE_SILENCE)
        .timeout(STORE_DOWNLOAD)
        // The pass is for this host only.
        .redirect(reqwest::redirect::Policy::none());
    if let Some(host) = here {
        // Port 0 stands for the one in the URL.
        http = http.resolve(host, (Ipv4Addr::LOCALHOST, 0).into());
    }
    let http = http
        .build()
        .map_err(|e| turaes_core::Error::Internal(format!("http client: {e}")))?;
    let request = http.get(url).bearer_auth(&download.token);
    save_verified(store, request, url, hash).await?;
    Ok(())
}

async fn save_verified(
    store: &ArtifactStore,
    request: reqwest::RequestBuilder,
    url: &str,
    hash: &str,
) -> Result<std::path::PathBuf> {
    let mut resp = request
        .send()
        .await
        .map_err(|e| turaes_core::Error::Internal(format!("artifact fetch failed: {e}")))?
        .error_for_status()
        .map_err(|e| turaes_core::Error::Internal(format!("artifact fetch {url}: {e}")))?;
    let mut pending = store.begin_verified(hash).await?;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| turaes_core::Error::Internal(format!("artifact body: {e}")))?
    {
        pending.write(&chunk).await?;
    }
    pending.commit().await
}

/// Ensure the artifact is present, then install + restart the app.
async fn reconcile(
    cfg: &Config,
    store: &ArtifactStore,
    origin: &Origin,
    backups: &crate::app_backup::Backups,
    app: &pb::DesiredApp,
) -> Result<(String, String)> {
    let hash = &app.artifact_hash;
    if !store.has(hash) {
        let started = Instant::now();
        let from = obtain(store, origin, app).await?;
        let secs = started.elapsed().as_secs();
        tracing::info!(app = %app.name, hash = %hash, from, secs, "artifact fetched");
    }

    let spec = app_spec(cfg, store, app)?;
    let env: BTreeMap<String, String> = app.env.clone().into_iter().collect();
    let runtime = runtime_for(cfg, &app.runtime);
    let installing = match backups
        .before_deploy(app, Path::new(&spec.installed_path))
        .await
    {
        Ok(guard) => guard,
        // Reported as a result, so that it is not tried again on every poll.
        Err(e) => {
            return Ok((
                "failed".into(),
                format!(
                    "not deployed, because the backup before it failed: {}",
                    crate::web::plain(&e)
                ),
            ))
        }
    };
    let out = Deployer::new(runtime.clone()).deploy(&spec, &env).await?;
    drop(installing);
    if out.state != RunState::Running || app.port == 0 || app.health_path.is_empty() {
        return Ok((out.state.as_status().to_string(), String::new()));
    }
    // A process that started is not yet an app that works.
    Ok(
        match answers(&origin.http, runtime.as_ref(), &spec, app).await {
            Ok(()) => ("running".into(), String::new()),
            Err(why) => ("failed".into(), why),
        },
    )
}

/// Whether an app from before this agent started is running and answers.
async fn still_works(
    cfg: &Config,
    store: &ArtifactStore,
    http: &reqwest::Client,
    app: &pb::DesiredApp,
) -> bool {
    let Ok(spec) = app_spec(cfg, store, app) else {
        return false;
    };
    let runtime = runtime_for(cfg, &app.runtime);
    if !matches!(runtime.status(&spec).await, Ok(RunState::Running)) {
        return false;
    }
    if app.port == 0 || app.health_path.is_empty() {
        // `proc` only knows a pid, which can be another program after a reboot.
        return app.runtime != "proc";
    }
    answers(http, runtime.as_ref(), &spec, app).await.is_ok()
}

/// Wait for the app to answer its health check, or say why it did not.
async fn answers(
    http: &reqwest::Client,
    runtime: &dyn turaes_runtime::Runtime,
    spec: &AppSpec,
    app: &pb::DesiredApp,
) -> std::result::Result<(), String> {
    let url = format!("http://127.0.0.1:{}{}", app.port, app.health_path);
    let started = Instant::now();
    loop {
        let mut outcome = health::probe(http, &url, Duration::from_secs(3)).await;
        if runtime.port_taken(spec).await {
            outcome = health::HealthOutcome::port_taken(port_taken_message(spec.port));
        }
        if outcome.is_healthy() {
            return Ok(());
        }
        if started.elapsed() > HEALTHY_WITHIN {
            let why = outcome.error_message.unwrap_or_default();
            let limit = HEALTHY_WITHIN.as_secs();
            return Err(format!(
                "{} did not answer within {limit}s: {why}",
                app.health_path
            ));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Stop an installed app, or (re)start it without installing anything.
async fn lifecycle(cfg: &Config, store: &ArtifactStore, app: &pb::DesiredApp) -> Result<String> {
    let spec = app_spec(cfg, store, app)?;
    let runtime = runtime_for(cfg, &app.runtime);
    // Status first: stopping an app that was never installed here would fail.
    if !app.stopped {
        runtime.restart(&spec).await?;
    } else if runtime.status(&spec).await? != RunState::Stopped {
        runtime.stop(&spec).await?;
    }
    Ok(runtime.status(&spec).await?.as_status().to_string())
}

fn app_spec(cfg: &Config, store: &ArtifactStore, app: &pb::DesiredApp) -> Result<AppSpec> {
    Ok(AppSpec {
        binary_path: store
            .path_for(&app.artifact_hash)?
            .to_string_lossy()
            .to_string(),
        args: if app.args.trim().is_empty() {
            None
        } else {
            Some(app.args.clone())
        },
        port: app.port as u16,
        mem_limit_mb: Some(app.mem_limit_mb).filter(|m| *m > 0),
        cpu_quota_pct: Some(app.cpu_quota_pct).filter(|c| *c > 0),
        local_only: app.local_only,
        strict: app.strict,
        ..base_spec(cfg, &app.name)
    })
}

/// Stop an app and drop its unit, binary and env file (which holds secrets).
/// Its state dir stays, as it does when a local app is deleted.
async fn remove_app(cfg: &Config, name: &str, runtime: &str) -> Result<()> {
    let spec = base_spec(cfg, name);
    let runtime = runtime_for(cfg, runtime);
    runtime.remove(&spec).await?;
    if runtime.status(&spec).await? == RunState::Running {
        return Err(turaes_core::Error::Internal("still running".into()));
    }
    for path in std::iter::once(&spec.installed_path).chain(&spec.env_file) {
        match tokio::fs::remove_file(path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// Where an app lives on this node; the same for installing and removing.
fn base_spec(cfg: &Config, name: &str) -> AppSpec {
    AppSpec {
        name: name.to_string(),
        slot: None,
        binary_path: String::new(),
        installed_path: format!("{}/{}", cfg.runtime.bin_dir, name),
        args: None,
        port: 0,
        state_dir: format!("{}/{}", cfg.runtime.state_dir, name),
        env_file: Some(format!("{}/{}.env", cfg.runtime.env_dir, name)),
        user: None,
        mem_limit_mb: None,
        cpu_quota_pct: None,
        local_only: false,
        strict: false,
        kind: "service".into(),
        command: None,
        workdir: None,
        publish_dir: None,
    }
}
