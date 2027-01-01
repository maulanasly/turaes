//! Web addresses on a node: one nginx site and one certificate per app.
//!
//! Runs beside the agent's main loop, because issuing a certificate can take
//! minutes and deploys must not wait for it. It only ever writes files named
//! `turaes-app-<name>.conf`, tests every change before nginx reloads, and puts
//! the previous file back when the test fails.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use turaes_core::{Error, Result};

use crate::grpc::pb;

/// How often a site that needs nothing is looked at again.
const RECHECK: Duration = Duration::from_secs(60);
/// The app usually becomes healthy within seconds of its first deploy.
const RECHECK_WAITING: Duration = Duration::from_secs(10);
/// An unchanged status is repeated, in case a report was lost.
const REPEAT_REPORT: Duration = Duration::from_secs(300);
/// Let's Encrypt allows few failed attempts per hour.
const CERT_BACKOFF_SECS: [i64; 3] = [15 * 60, 60 * 60, 6 * 60 * 60];

/// What the control plane asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct Want {
    pub app: String,
    /// Primary domain first.
    pub domains: Vec<String>,
    pub max_body_mb: u32,
    pub attempt: u64,
    pub port: u16,
    pub health_path: String,
    pub deployed: bool,
}

impl Want {
    /// `None` for an app whose domain is only a note.
    pub fn of(app: &pb::DesiredApp) -> Option<Self> {
        let web = app.web.as_ref()?;
        Some(Self {
            app: app.name.clone(),
            domains: web.domains.clone(),
            max_body_mb: web.max_body_mb,
            attempt: web.attempt,
            port: app.port as u16,
            health_path: app.health_path.clone(),
            deployed: !app.artifact_hash.is_empty(),
        })
    }
}

/// What the dashboard shows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    /// `waiting`, `dns`, `working`, `live`, `failed` or `changed`.
    pub state: &'static str,
    pub message: String,
    pub cert_expires_at: String,
    pub config: String,
}

impl Status {
    fn new(state: &'static str, message: impl Into<String>) -> Self {
        Self {
            state,
            message: message.into(),
            ..Self::default()
        }
    }
}

/// Where nginx and certbot live on this node.
#[derive(Debug, Clone)]
pub struct Host {
    pub nginx: PathBuf,
    pub certbot: PathBuf,
    pub systemctl: PathBuf,
    /// Loaded after `conf.d` and, by name, after the sites managed by hand, so
    /// that a new file never becomes the site for unknown addresses.
    pub sites: PathBuf,
    pub webroot: PathBuf,
    pub certs: PathBuf,
    /// This node's public address, for the DNS hint. May be empty.
    pub public_address: String,
    /// Base URL used instead of the domain itself (tests only).
    pub gateway: Option<String>,
}

impl Host {
    pub fn new(public_address: &str) -> Self {
        Self {
            nginx: "/usr/sbin/nginx".into(),
            certbot: "/usr/bin/certbot".into(),
            systemctl: "/usr/bin/systemctl".into(),
            sites: "/etc/nginx/sites-enabled".into(),
            webroot: "/var/www/turaes-acme".into(),
            certs: "/etc/letsencrypt/live".into(),
            public_address: public_address.to_string(),
            gateway: None,
        }
    }

    fn file(&self, app: &str) -> PathBuf {
        self.sites.join(format!("{}.conf", site_name(app)))
    }

    fn cert_dir(&self, app: &str) -> PathBuf {
        self.certs.join(site_name(app))
    }
}

/// Name of both the nginx file and the certificate.
fn site_name(app: &str) -> String {
    format!("turaes-app-{app}")
}

/// Progress that must survive a restart of the agent.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct Site {
    attempt: u64,
    /// "Try again" was pressed: replace a file that was edited by hand.
    overwrite: bool,
    /// Names the current certificate was issued for.
    cert_domains: Vec<String>,
    failures: usize,
    failed_for: Vec<String>,
    failed_why: String,
    /// Unix time before which no certificate is requested again.
    retry_at: i64,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct Record {
    server_id: String,
    sites: BTreeMap<String, Site>,
}

pub struct Manager {
    host: Host,
    http: reqwest::Client,
    path: PathBuf,
    record: Record,
    /// Sites that answered over HTTPS since their last change.
    verified: HashSet<String>,
    last: HashMap<String, (Want, Instant)>,
    reported: HashMap<String, (Status, Instant)>,
    reports: mpsc::UnboundedSender<(String, Status)>,
}

impl Manager {
    /// `http` must not follow redirects.
    pub async fn load(
        host: Host,
        http: reqwest::Client,
        path: PathBuf,
        server_id: &str,
        reports: mpsc::UnboundedSender<(String, Status)>,
    ) -> Self {
        let mut record: Record = match tokio::fs::read(&path).await {
            Ok(body) => serde_json::from_slice(&body).unwrap_or_else(|e| {
                tracing::warn!(path = %path.display(), error = %e, "ignoring unreadable web record");
                Record::default()
            }),
            Err(_) => Record::default(),
        };
        // A rebuilt control plane lists no apps, which must not remove sites.
        if record.server_id != server_id {
            record = Record {
                server_id: server_id.to_string(),
                sites: BTreeMap::new(),
            };
        }
        Self {
            host,
            http,
            path,
            record,
            verified: HashSet::new(),
            last: HashMap::new(),
            reported: HashMap::new(),
            reports,
        }
    }

    /// Follow the wanted sites until the agent stops.
    pub async fn run(mut self, mut wants: watch::Receiver<Option<Vec<Want>>>) {
        loop {
            let now = wants.borrow_and_update().clone();
            // `None` until the first poll succeeds: "unknown" is not "nothing".
            if let Some(now) = now {
                self.pass(&now).await;
            }
            tokio::select! {
                changed = wants.changed() => if changed.is_err() { return },
                () = tokio::time::sleep(RECHECK_WAITING) => {}
            }
        }
    }

    /// Bring every site that is due one step further.
    pub async fn pass(&mut self, wants: &[Want]) {
        let gone: Vec<String> = self
            .record
            .sites
            .keys()
            .filter(|app| !wants.iter().any(|w| &w.app == *app))
            .cloned()
            .collect();
        for app in gone {
            if let Err(e) = self.remove(&app).await {
                tracing::warn!(app = %app, error = %e, "web address removal failed");
                continue;
            }
            tracing::info!(app = %app, "web address removed");
            self.record.sites.remove(&app);
            self.verified.remove(&app);
            self.last.remove(&app);
            self.reported.remove(&app);
            self.save().await;
        }
        for want in wants {
            let due = match self.last.get(&want.app) {
                Some((last, due)) if last == want => *due <= Instant::now(),
                _ => {
                    self.reported.remove(&want.app);
                    true
                }
            };
            if !due {
                continue;
            }
            let status = self.sync(want).await;
            let pause = if status.state == "waiting" {
                RECHECK_WAITING
            } else {
                RECHECK
            };
            self.last
                .insert(want.app.clone(), (want.clone(), Instant::now() + pause));
            self.report(&want.app, status);
        }
    }

    fn report(&mut self, app: &str, status: Status) {
        if let Some((last, at)) = self.reported.get(app) {
            if *last == status && at.elapsed() < REPEAT_REPORT {
                return;
            }
        }
        self.reported
            .insert(app.to_string(), (status.clone(), Instant::now()));
        let _ = self.reports.send((app.to_string(), status));
    }

    async fn save(&self) {
        let body = serde_json::to_string(&self.record).unwrap_or_default();
        if let Err(e) = crate::agent::write_private(&self.path, &body).await {
            tracing::warn!(path = %self.path.display(), error = %e, "failed to persist the web record");
        }
    }

    async fn sync(&mut self, want: &Want) -> Status {
        let mut status = match self.advance(want).await {
            Ok(status) => status,
            Err(e) => {
                let message = match e {
                    Error::Internal(m) | Error::BadRequest(m) => m,
                    other => other.to_string(),
                };
                tracing::warn!(app = %want.app, error = %message, "web address failed");
                Status::new("failed", message)
            }
        };
        // Whatever the outcome, show what is on the node now.
        if let Ok(Some(config)) = read(&self.host.file(&want.app)).await {
            status.config = config;
        }
        status.cert_expires_at = expiry(&self.host.cert_dir(&want.app).join("fullchain.pem"))
            .await
            .unwrap_or_default();
        status
    }

    async fn advance(&mut self, want: &Want) -> Result<Status> {
        check_names(want)?;
        let app = want.app.clone();
        let host = self.host.clone();
        let file = host.file(&app);
        let disk = read(&file).await?;

        // Recorded before the first write, so a half-finished setup is cleaned
        // up too.
        let ours = disk.as_deref().and_then(live_domains);
        let edited = disk.is_some() && ours.is_none();
        let known = self.record.sites.contains_key(&app);
        let site = self.record.sites.entry(app.clone()).or_default();
        if site.attempt != want.attempt {
            site.attempt = want.attempt;
            // Only for the edit seen now, never for a later one.
            site.overwrite = edited;
            site.failures = 0;
            site.retry_at = 0;
            self.verified.remove(&app);
            self.save().await;
        } else if !known {
            self.save().await;
        }
        let site = &self.record.sites[&app];

        if edited && !site.overwrite {
            return Ok(Status::new(
                "changed",
                "The nginx file was changed outside turaes, so turaes leaves it alone. Restore replaces it with turaes' version.",
            ));
        }
        let has_cert = host.cert_dir(&app).join("fullchain.pem").exists()
            && host.cert_dir(&app).join("privkey.pem").exists();
        let live = ours.filter(|_| has_cert).unwrap_or_default();
        let certified = has_cert && site.cert_domains == want.domains;
        let target = render(&host, want, &[], &want.domains);
        if certified && disk.as_deref() == Some(target.as_str()) {
            return Ok(self.verify(want).await);
        }

        if !want.deployed {
            return Ok(Status::new("waiting", "Starts once the app is deployed."));
        }
        let health = format!("http://127.0.0.1:{}{}", want.port, want.health_path);
        let outcome =
            turaes_monitor::health::probe(&self.http, &health, Duration::from_secs(3)).await;
        if !outcome.is_healthy() {
            return Ok(if live.is_empty() {
                Status::new("waiting", "Starts once the app answers its health check.")
            } else {
                Status::new(
                    "live",
                    "A change is waiting until the app answers its health check.",
                )
            });
        }
        self.refuse_conflicts(want, &file).await?;

        if !certified {
            let pending: Vec<String> = want
                .domains
                .iter()
                .filter(|d| !live.contains(d))
                .cloned()
                .collect();
            // Names that already work keep working until the new ones do.
            let interim = render(&host, want, &pending, &live);
            if disk.as_deref() != Some(interim.as_str()) {
                self.install(&app, &interim).await?;
            }
            for domain in &pending {
                if let Some(hint) = self.unreachable(domain).await? {
                    return Ok(Status::new("dns", hint));
                }
            }
            let site = &self.record.sites[&app];
            if site.failed_for == want.domains && chrono::Utc::now().timestamp() < site.retry_at {
                return Ok(Status::new("failed", site.failed_why.clone()));
            }
            self.report(
                &app,
                Status {
                    config: interim,
                    ..Status::new("working", "Requesting the certificate.")
                },
            );
            self.certify(want).await?;
        }
        self.install(&app, &target).await?;
        tracing::info!(app = %app, domains = ?want.domains, "web address set up");
        Ok(self.verify(want).await)
    }

    /// Replace the site's file. nginx only reloads a configuration it accepts.
    async fn install(&mut self, app: &str, content: &str) -> Result<()> {
        let file = self.host.file(app);
        let before = read(&file).await?;
        write_site(&file, content).await?;
        let loaded = match nginx_config(&self.host).await {
            Ok(config) if !sections(&config).any(|(path, _)| Path::new(path) == file) => {
                Err(Error::Internal(format!(
                    "nginx on this server does not load {}",
                    self.host.sites.display()
                )))
            }
            Ok(_) => reload(&self.host).await,
            Err(e) => Err(e),
        };
        if let Err(e) = loaded {
            match before {
                Some(before) => write_site(&file, &before).await?,
                None => tokio::fs::remove_file(&file).await?,
            }
            return Err(Error::Internal(format!(
                "nginx refused the new site, so the previous state was restored: {}",
                plain(&e)
            )));
        }
        self.verified.remove(app);
        if let Some(site) = self.record.sites.get_mut(app) {
            if site.overwrite {
                site.overwrite = false;
                self.save().await;
            }
        }
        Ok(())
    }

    /// Refuse a domain that a site managed by hand already serves.
    async fn refuse_conflicts(&self, want: &Want, file: &Path) -> Result<()> {
        let config = nginx_config(&self.host).await.map_err(|e| {
            Error::Internal(format!(
                "nginx on this server already has a problem, so nothing was changed: {}",
                plain(&e)
            ))
        })?;
        for (path, body) in sections(&config) {
            if Path::new(path) == file {
                continue;
            }
            let taken = server_names(body);
            if let Some(domain) = want.domains.iter().find(|d| taken.contains(*d)) {
                return Err(Error::Internal(format!(
                    "{domain} is already used by {path} on this server. Nothing was changed."
                )));
            }
        }
        Ok(())
    }

    fn url(&self, scheme: &str, domain: &str, path: &str) -> String {
        match &self.host.gateway {
            Some(base) => format!("{base}{path}"),
            None => format!("{scheme}://{domain}{path}"),
        }
    }

    /// Fetch a one-time file through the domain: the same route Let's Encrypt
    /// takes. Returns what to do when it does not arrive here.
    async fn unreachable(&self, domain: &str) -> Result<Option<String>> {
        let dir = self.host.webroot.join(".well-known/acme-challenge");
        tokio::fs::create_dir_all(&dir).await?;
        let name = format!("turaes-{}", uuid::Uuid::new_v4());
        let proof = uuid::Uuid::new_v4().to_string();
        tokio::fs::write(dir.join(&name), &proof).await?;
        let url = self.url(
            "http",
            domain,
            &format!("/.well-known/acme-challenge/{name}"),
        );
        let mut answer = String::new();
        // nginx finishes a reload shortly after the command returns.
        for _ in 0..3 {
            let sent = self
                .http
                .get(&url)
                .header("host", domain)
                .timeout(Duration::from_secs(8))
                .send()
                .await;
            answer = match sent {
                Ok(r) => r.text().await.unwrap_or_default(),
                Err(_) => String::new(),
            };
            if answer.trim() == proof {
                break;
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        let _ = tokio::fs::remove_file(dir.join(&name)).await;
        if answer.trim() == proof {
            return Ok(None);
        }
        let mut found: Vec<String> = match tokio::net::lookup_host((domain, 80)).await {
            Ok(addrs) => addrs.map(|a| a.ip().to_string()).collect(),
            Err(_) => Vec::new(),
        };
        found.sort();
        found.dedup();
        let here = &self.host.public_address;
        if !here.is_empty() && found.contains(here) {
            return Ok(Some(format!(
                "{domain} points to this server, but a test request over port 80 did not arrive. Check the firewall, and any other address the name has ({}).",
                found.join(", ")
            )));
        }
        let now = if found.is_empty() {
            "has no DNS record yet".to_string()
        } else {
            format!("points to {}", found.join(", "))
        };
        let target = if here.is_empty() {
            "this server's public address"
        } else {
            here
        };
        Ok(Some(format!(
            "{domain} {now}. Add a DNS A record that points to {target}. turaes checks again every minute."
        )))
    }

    async fn certify(&mut self, want: &Want) -> Result<()> {
        let name = site_name(&want.app);
        let webroot = self.host.webroot.to_string_lossy().to_string();
        let reload = format!("{} reload nginx", self.host.systemctl.display());
        let mut args = vec![
            "certonly",
            "--non-interactive",
            "--agree-tos",
            // Only matters on a node without a Let's Encrypt account.
            "--register-unsafely-without-email",
            "--webroot",
            "-w",
            &webroot,
            "--cert-name",
            &name,
            "--keep-until-expiring",
            "--renew-with-new-domains",
            // certbot remembers this for renewals, which is what makes nginx
            // pick up the new certificate.
            "--deploy-hook",
            &reload,
        ];
        for domain in &want.domains {
            args.extend(["-d", domain]);
        }
        let result = run(&self.host.certbot, &args, Duration::from_secs(300)).await;
        let why = match result {
            Ok(out) if out.ok => None,
            Ok(out) => Some(certbot_reason(&out)),
            Err(e) => Some(plain(&e)),
        };
        let site = self.record.sites.entry(want.app.clone()).or_default();
        let Some(why) = why else {
            site.cert_domains = want.domains.clone();
            site.failures = 0;
            site.retry_at = 0;
            self.save().await;
            return Ok(());
        };
        if site.failed_for != want.domains {
            site.failures = 0;
        }
        let pause = CERT_BACKOFF_SECS[site.failures.min(CERT_BACKOFF_SECS.len() - 1)];
        let at = chrono::Utc::now() + chrono::Duration::seconds(pause);
        site.failures += 1;
        site.failed_for = want.domains.clone();
        site.retry_at = at.timestamp();
        site.failed_why = format!(
            "No certificate: {why} The next attempt is at {} UTC.",
            at.format("%H:%M")
        );
        let message = site.failed_why.clone();
        self.save().await;
        Err(Error::Internal(message))
    }

    /// Open the site the way a visitor does.
    async fn verify(&mut self, want: &Want) -> Status {
        if self.verified.contains(&want.app) {
            return Status::new("live", "");
        }
        for domain in &want.domains {
            let url = self.url("https", domain, &want.health_path);
            let mut failure = String::new();
            for attempt in 0..3 {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                let sent = self
                    .http
                    .get(&url)
                    .header("host", domain)
                    .timeout(Duration::from_secs(8))
                    .send()
                    .await;
                match sent {
                    Ok(_) => {
                        failure.clear();
                        break;
                    }
                    Err(e) => failure = root_cause(&e),
                }
            }
            if !failure.is_empty() {
                return Status::new(
                    "failed",
                    format!("nginx and the certificate are set up, but https://{domain} does not open: {failure}"),
                );
            }
        }
        self.verified.insert(want.app.clone());
        Status::new("live", "")
    }

    async fn remove(&mut self, app: &str) -> Result<()> {
        let file = self.host.file(app);
        if let Some(before) = read(&file).await? {
            tokio::fs::remove_file(&file).await?;
            let checked = match nginx_config(&self.host).await {
                Ok(_) => reload(&self.host).await,
                Err(e) => Err(e),
            };
            if let Err(e) = checked {
                write_site(&file, &before).await?;
                return Err(e);
            }
        }
        // Left behind, it would fail to renew forever.
        if self.host.cert_dir(app).exists() {
            let out = run(
                &self.host.certbot,
                &[
                    "delete",
                    "--non-interactive",
                    "--cert-name",
                    &site_name(app),
                ],
                Duration::from_secs(60),
            )
            .await?;
            if !out.ok {
                return Err(Error::Internal(certbot_reason(&out)));
            }
        }
        Ok(())
    }
}

/// Both end up in an nginx file and on a command line, so the node checks them
/// again instead of trusting the control plane's validation.
fn check_names(want: &Want) -> Result<()> {
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    let app_ok = !want.app.is_empty()
        && want
            .app
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !app_ok || want.domains.is_empty() {
        return Err(Error::BadRequest("the app has no domain".into()));
    }
    for domain in &want.domains {
        if domain.len() > 253 || !domain.contains('.') || !domain.split('.').all(label) {
            return Err(Error::BadRequest(format!(
                "'{domain}' cannot get a certificate; use a name like shop.example.com"
            )));
        }
    }
    Ok(())
}

/// The nginx site. `pending` names only answer certificate checks; `live` ones
/// are served over HTTPS.
fn render(host: &Host, want: &Want, pending: &[String], live: &[String]) -> String {
    // Without IPv6 in the kernel nginx refuses to start on `[::]`.
    let v6 = Path::new("/proc/net/if_inet6").exists();
    let listen = |port: &str| {
        let mut lines = format!("    listen {port};\n");
        if v6 {
            lines.push_str(&format!("    listen [::]:{port};\n"));
        }
        lines
    };
    let webroot = host.webroot.display();
    let http = |names: &[String], rest: &str| {
        format!(
            "\nserver {{\n{}    server_name {};\n\n    \
             location ^~ /.well-known/acme-challenge/ {{\n        \
             default_type text/plain;\n        root {webroot};\n    }}\n\n    \
             location / {{\n        return {rest};\n    }}\n}}\n",
            listen("80"),
            names.join(" "),
        )
    };
    let mut body = String::new();
    if !pending.is_empty() {
        body.push_str(&http(pending, "404"));
    }
    if !live.is_empty() {
        body.push_str(&http(live, "301 https://$host$request_uri"));
        let certs = host.cert_dir(&want.app);
        let certs = certs.display();
        body.push_str(&format!(
            "\nserver {{\n{}    server_name {};\n\n    \
             ssl_certificate {certs}/fullchain.pem;\n    \
             ssl_certificate_key {certs}/privkey.pem;\n\n    \
             client_max_body_size {}m;\n\n    \
             location / {{\n        \
             proxy_pass http://127.0.0.1:{};\n        \
             proxy_http_version 1.1;\n        \
             proxy_set_header Host $host;\n        \
             proxy_set_header X-Real-IP $remote_addr;\n        \
             proxy_set_header X-Forwarded-For $remote_addr;\n        \
             proxy_set_header X-Forwarded-Proto $scheme;\n        \
             proxy_set_header Upgrade $http_upgrade;\n        \
             proxy_set_header Connection $http_connection;\n        \
             proxy_read_timeout 600s;\n    }}\n}}\n",
            listen("443 ssl"),
            live.join(" "),
            want.max_body_mb,
            want.port,
        ));
    }
    let body = format!("# live: {}\n{body}", live.join(" "));
    format!("{}{}\n{body}", HEADER, checksum(&body))
}

const HEADER: &str = "# Managed by turaes. Change it in the dashboard, not here. Checksum: ";

fn checksum(body: &str) -> String {
    Sha256::digest(body.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Names a file of ours serves over HTTPS; `None` when someone else wrote or
/// edited it.
fn live_domains(content: &str) -> Option<Vec<String>> {
    let (sum, body) = content.strip_prefix(HEADER)?.split_once('\n')?;
    if sum != checksum(body) {
        return None;
    }
    let names = body.lines().next()?.strip_prefix("# live:")?;
    Some(names.split_whitespace().map(str::to_string).collect())
}

/// Split `nginx -T` output into its files.
pub(crate) fn sections(config: &str) -> impl Iterator<Item = (&str, &str)> {
    config
        .split("# configuration file ")
        .skip(1)
        .filter_map(|part| part.split_once(":\n"))
}

/// Every `server_name` in a piece of nginx configuration.
fn server_names(config: &str) -> HashSet<String> {
    let code: String = config
        .lines()
        .map(|l| l.split('#').next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    code.split([';', '{', '}'])
        .filter_map(|statement| {
            let mut words = statement.split_whitespace();
            (words.next() == Some("server_name")).then_some(words)
        })
        .flatten()
        .map(|name| name.trim_matches(['"', '\'']).to_ascii_lowercase())
        .collect()
}

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

async fn run(tool: &Path, args: &[&str], limit: Duration) -> Result<Output> {
    let name = tool.file_name().unwrap_or_default().to_string_lossy();
    let out = tokio::process::Command::new(tool)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(limit, out).await {
        Err(_) => Err(Error::Internal(format!("{name} took too long"))),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::Internal(format!(
            "{name} is not installed on this server"
        ))),
        Ok(Err(e)) => Err(Error::Internal(format!("{name} could not run: {e}"))),
        Ok(Ok(out)) => Ok(Output {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }),
    }
}

/// Test the configuration and return it in full.
pub(crate) async fn nginx_config(host: &Host) -> Result<String> {
    let out = run(&host.nginx, &["-T"], Duration::from_secs(30)).await?;
    if out.ok {
        return Ok(out.stdout);
    }
    let line = out
        .stderr
        .lines()
        .find(|l| l.contains("[emerg]"))
        .or(out.stderr.lines().last())
        .unwrap_or("unknown error");
    // Drop the time, level and process id in front of the reason.
    let reason = line.split_once("[emerg] ").map_or(line, |(_, r)| r);
    let reason = match reason.split_once(": ") {
        Some((pid, rest)) if pid.contains('#') => rest,
        _ => reason,
    };
    Err(Error::Internal(shorten(reason)))
}

async fn reload(host: &Host) -> Result<()> {
    let out = run(
        &host.systemctl,
        &["reload", "nginx"],
        Duration::from_secs(60),
    )
    .await?;
    if out.ok {
        return Ok(());
    }
    Err(Error::Internal(format!(
        "nginx did not reload: {}",
        shorten(out.stderr.lines().next().unwrap_or("unknown error"))
    )))
}

/// The useful line of a certbot failure.
fn certbot_reason(out: &Output) -> String {
    let all = format!("{}\n{}", out.stdout, out.stderr);
    let line = all
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("Detail: "))
        .or_else(|| {
            all.lines()
                .map(str::trim)
                .rfind(|l| !l.is_empty() && !l.starts_with("Ask for help") && !l.starts_with("- -"))
        })
        .unwrap_or("certbot failed");
    let line = shorten(line);
    if line.ends_with('.') {
        line
    } else {
        format!("{line}.")
    }
}

fn shorten(text: &str) -> String {
    text.chars().take(400).collect()
}

pub(crate) fn plain(e: &Error) -> String {
    match e {
        Error::Internal(m) | Error::BadRequest(m) => m.clone(),
        other => other.to_string(),
    }
}

/// reqwest hides the reason (DNS, refused, certificate) in the error's source.
fn root_cause(e: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = e;
    while let Some(next) = cause.source() {
        cause = next;
    }
    shorten(&cause.to_string())
}

async fn read(path: &Path) -> Result<Option<String>> {
    match tokio::fs::read_to_string(path).await {
        Ok(body) => Ok(Some(body)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Replace a file in one step. The temporary name starts with a dot because
/// nginx loads every other name in the directory.
async fn write_site(path: &Path, content: &str) -> Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    tokio::fs::write(&tmp, content).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

/// Expiry of a certificate, in UTC like every other time in the database.
pub(crate) async fn expiry(cert: &Path) -> Option<String> {
    if !cert.exists() {
        return None;
    }
    let file = cert.to_string_lossy();
    let out = run(
        Path::new("/usr/bin/openssl"),
        &["x509", "-noout", "-enddate", "-in", &file],
        Duration::from_secs(10),
    )
    .await
    .ok()?;
    let date = out.stdout.trim().strip_prefix("notAfter=")?;
    let at = chrono::NaiveDateTime::parse_from_str(date, "%b %e %H:%M:%S %Y GMT").ok()?;
    Some(at.format("%Y-%m-%d %H:%M:%S").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(path: &Path, body: &str) -> PathBuf {
        std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_path_buf()
    }

    /// Serves the webroot like nginx would, and 200 for anything else.
    async fn gateway(webroot: PathBuf) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let file = webroot.join(uri.path().trim_start_matches('/'));
            async move { std::fs::read_to_string(file).unwrap_or_default() }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    struct Node {
        dir: tempfile::TempDir,
        host: Host,
        port: u16,
        reports: mpsc::UnboundedReceiver<(String, Status)>,
        manager: Manager,
    }

    impl Node {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            for sub in ["sites", "webroot", "live"] {
                std::fs::create_dir(d.join(sub)).unwrap();
            }
            let port = gateway(d.join("webroot")).await;
            let p = d.display();
            let host = Host {
                // Refuses any site that contains BROKEN, as `nginx -T` would.
                nginx: script(
                    &d.join("nginx"),
                    &format!(
                        "for f in {p}/sites/*; do [ -f \"$f\" ] || continue\n\
                         grep -q BROKEN \"$f\" && {{ echo \"nginx: [emerg] bad $f\" >&2; exit 1; }}\n\
                         echo \"# configuration file $f:\"; cat \"$f\"; done\nexit 0\n"
                    ),
                ),
                certbot: script(
                    &d.join("certbot"),
                    &format!(
                        "echo \"$@\" >> {p}/certbot.log\n\
                         [ -f {p}/certbot-fails ] && {{ echo '  Detail: no luck'; exit 1; }}\n\
                         if [ \"$1\" = delete ]; then rm -r {p}/live/$4; exit 0; fi\n\
                         while [ \"$1\" != --cert-name ]; do shift; done\n\
                         mkdir -p {p}/live/$2; touch {p}/live/$2/fullchain.pem {p}/live/$2/privkey.pem\n"
                    ),
                ),
                systemctl: script(&d.join("systemctl"), &format!("echo \"$@\" >> {p}/reloads\n")),
                sites: d.join("sites"),
                webroot: d.join("webroot"),
                certs: d.join("live"),
                public_address: "203.0.113.7".into(),
                gateway: Some(format!("http://127.0.0.1:{port}")),
            };
            let (manager, reports) = Self::manager(&host, d, "s1").await;
            Self {
                dir,
                host,
                port,
                reports,
                manager,
            }
        }

        async fn manager(
            host: &Host,
            dir: &Path,
            server: &str,
        ) -> (Manager, mpsc::UnboundedReceiver<(String, Status)>) {
            let (tx, rx) = mpsc::unbounded_channel();
            let http = reqwest::Client::new();
            let record = dir.join("web.json");
            let manager = Manager::load(host.clone(), http, record, server, tx).await;
            (manager, rx)
        }

        fn want(&self, domains: &[&str]) -> Want {
            Want {
                app: "shop".into(),
                domains: domains.iter().map(|d| d.to_string()).collect(),
                max_body_mb: 10,
                attempt: 0,
                port: self.port,
                health_path: "/health".into(),
                deployed: true,
            }
        }

        async fn pass(&mut self, want: &Want) -> Status {
            self.manager.last.clear();
            self.manager.reported.clear();
            self.manager.pass(std::slice::from_ref(want)).await;
            let mut last = None;
            while let Ok((_, status)) = self.reports.try_recv() {
                last = Some(status);
            }
            last.expect("a status")
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
        }

        fn site(&self) -> String {
            self.read("sites/turaes-app-shop.conf")
        }
    }

    #[tokio::test]
    async fn a_site_goes_live_changes_domain_and_is_removed() {
        let mut node = Node::new().await;
        let want = node.want(&["shop.example.com", "www.example.com"]);
        let mut early = want.clone();
        early.deployed = false;
        assert_eq!(node.pass(&early).await.state, "waiting");
        early.deployed = true;
        early.port = 1;
        assert_eq!(node.pass(&early).await.state, "waiting");
        assert_eq!(node.site(), "", "nothing is written before the app works");

        let status = node.pass(&want).await;
        assert_eq!((status.state, status.message.as_str()), ("live", ""));
        assert_eq!(status.config, node.site());
        assert!(node
            .site()
            .contains("server_name shop.example.com www.example.com;"));
        assert!(node.site().contains("return 301 https://"));
        let log = node.read("certbot.log");
        assert!(log.contains("-d shop.example.com -d www.example.com"));
        assert!(
            log.contains("--deploy-hook"),
            "renewals must reload nginx: {log}"
        );

        // Settled: nothing is requested or reloaded again, also after a restart.
        let reloads = node.read("reloads");
        let (manager, reports) = Node::manager(&node.host, node.dir.path(), "s1").await;
        (node.manager, node.reports) = (manager, reports);
        assert_eq!(node.pass(&want).await.state, "live");
        assert_eq!(node.read("reloads"), reloads);
        assert_eq!(node.read("certbot.log"), log);

        // While a new name has no certificate yet, the old ones stay up.
        std::fs::write(node.dir.path().join("certbot-fails"), "").unwrap();
        let moved = node.want(&["new.example.com"]);
        let status = node.pass(&moved).await;
        assert_eq!(status.state, "failed");
        assert!(status.message.contains("no luck"), "{}", status.message);
        let site = node.site();
        assert!(site.contains("return 404"));
        assert!(site.contains("# live: shop.example.com www.example.com"));

        // No new attempt until the pause is over, unless asked for.
        let log = node.read("certbot.log");
        assert_eq!(node.pass(&moved).await.state, "failed");
        assert_eq!(node.read("certbot.log"), log);
        std::fs::remove_file(node.dir.path().join("certbot-fails")).unwrap();
        let again = Want {
            attempt: 1,
            ..moved
        };
        assert_eq!(node.pass(&again).await.state, "live");
        assert!(!node.site().contains("shop.example.com"));

        node.manager.pass(&[]).await;
        assert!(!node.host.file("shop").exists());
        assert!(!node.host.cert_dir("shop").exists());
    }

    #[tokio::test]
    async fn sites_managed_by_hand_are_never_touched() {
        let mut node = Node::new().await;
        let hand = node.dir.path().join("sites/landing");
        let body = "server {\n  # server_name free.example.com;\n  server_name\n    a.example.com Shop.Example.com;\n}\n";
        std::fs::write(&hand, body).unwrap();
        let taken = node.want(&["shop.example.com"]);
        let status = node.pass(&taken).await;
        assert_eq!(status.state, "failed");
        assert!(status.message.contains("sites/landing"));
        assert_eq!(node.site(), "");

        // A commented-out name is free, and a broken nginx is left alone.
        let free = node.want(&["free.example.com"]);
        std::fs::write(&hand, "BROKEN").unwrap();
        let status = node.pass(&free).await;
        assert!(
            status.message.contains("nothing was changed"),
            "{}",
            status.message
        );
        assert_eq!(node.site(), "");
        std::fs::write(&hand, body).unwrap();
        assert_eq!(node.pass(&free).await.state, "live");
        assert_eq!(std::fs::read_to_string(&hand).unwrap(), body);

        // nginx refusing our own change brings the previous file back.
        let good = node.site();
        let err = node.manager.install("shop", "BROKEN").await.unwrap_err();
        assert!(err.to_string().contains("restored"), "{err}");
        assert_eq!(node.site(), good);

        // Edits by hand win until someone asks for turaes' version, also when
        // the last "Try again" found nothing to replace.
        let free = Want { attempt: 1, ..free };
        assert_eq!(node.pass(&free).await.state, "live");
        std::fs::write(node.host.file("shop"), format!("{good}# mine\n")).unwrap();
        assert_eq!(node.pass(&free).await.state, "changed");
        assert!(node.site().ends_with("# mine\n"));
        let again = Want { attempt: 2, ..free };
        assert_eq!(node.pass(&again).await.state, "live");
        assert_eq!(node.site(), good);

        // Another registration forgets the site instead of removing it.
        let (mut manager, _reports) = Node::manager(&node.host, node.dir.path(), "s2").await;
        manager.pass(&[]).await;
        assert_eq!(node.site(), good);
    }

    #[tokio::test]
    async fn a_domain_that_does_not_arrive_here_gets_a_dns_hint() {
        let mut node = Node::new().await;
        // Another server: answers, but not with the file.
        let other = gateway(node.dir.path().join("elsewhere")).await;
        node.manager.host.gateway = Some(format!("http://127.0.0.1:{other}"));
        let status = node.pass(&node.want(&["nowhere.invalid"])).await;
        assert_eq!(status.state, "dns");
        assert!(
            status.message.contains("no DNS record yet")
                && status.message.contains("points to 203.0.113.7"),
            "{}",
            status.message
        );
        assert_eq!(
            node.read("certbot.log"),
            "",
            "no attempt is spent on a wrong domain"
        );
    }

    #[test]
    fn names_are_checked_again_on_the_node() {
        let want = |app: &str, domain: &str| Want {
            app: app.into(),
            domains: vec![domain.into()],
            max_body_mb: 1,
            attempt: 0,
            port: 1,
            health_path: "/".into(),
            deployed: true,
        };
        assert!(check_names(&want("shop", "shop.example.com")).is_ok());
        for domain in [
            "a.b; include /etc/shadow",
            "-x.com",
            "a..b",
            "localhost",
            "a_b.com",
            "A.com",
            "*.a.com",
        ] {
            assert!(check_names(&want("shop", domain)).is_err(), "{domain}");
        }
        assert!(check_names(&want("../shop", "a.com")).is_err());
    }
}
