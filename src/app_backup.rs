//! Backups of an app's SQLite database, made by the agent on its node.
//!
//! The agent keeps the time itself and remembers its plans on disk, so copies
//! are still made while the control plane is away. They wait here until it can
//! take them to R2; this node never holds the keys to that bucket.
//!
//! An app's directory belongs to the app, so the database is read as the app's
//! user and its copy comes back through a pipe into a directory only root can
//! write to.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use turaes_core::{Error, Result};

use crate::grpc::pb;
use crate::schedule::{self, Keep, Schedule};
use crate::web::plain;

const TICK: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
/// An unchanged state is repeated, so the dashboard knows the agent is there.
const REPEAT: i64 = 600;
const RETRY_COPY: i64 = 15 * 60;
const RETRY_UPLOAD: i64 = 5 * 60;
const COPY_TIMEOUT: &str = "600";
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CHUNK: usize = 256 * 1024;
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

pub type Client = pb::control_client::ControlClient<tonic::transport::Channel>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Plan {
    runtime: String,
    database: String,
    schedules: Vec<String>,
    time_zone: String,
    keep_hours: i64,
    keep_days: i64,
    offsite: bool,
    recipient: String,
    before_deploy: bool,
    attempt: u64,
}

impl Plan {
    fn of(app: &pb::DesiredApp) -> Option<Self> {
        let b = app.backup.clone()?;
        Some(Self {
            runtime: app.runtime.clone(),
            database: b.database,
            schedules: b.schedules,
            time_zone: b.time_zone,
            keep_hours: b.keep_hours.into(),
            keep_days: b.keep_days.into(),
            offsite: b.offsite,
            recipient: b.recipient,
            before_deploy: b.before_deploy,
            attempt: b.attempt,
        })
    }

    fn next(&self, after: i64) -> Option<i64> {
        let schedule = Schedule::parse(&self.schedules, &self.time_zone).ok()?;
        Some(schedule.next(time(after))?.timestamp())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Copy {
    name: String,
    taken_at: i64,
    reason: String,
    size: u64,
    /// In R2.
    sent: bool,
    /// R2 already has newer ones, so it will not take this one.
    skipped: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Progress {
    /// Scheduled runs up to here are dealt with.
    handled: i64,
    attempt: u64,
    last_ok_at: i64,
    error: String,
    error_at: i64,
    retry_at: i64,
    upload_error: String,
    upload_retry_at: i64,
    copies: Vec<Copy>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    server_id: String,
    plans: BTreeMap<String, Plan>,
    /// Kept when a plan goes, so that turning backups on again finds the
    /// earlier copies.
    apps: BTreeMap<String, Progress>,
}

/// Where files live on this node.
#[derive(Debug, Clone)]
pub struct Dirs {
    /// Parent of each app's own directory.
    pub state: PathBuf,
    /// Root-only directory for the copies.
    pub backups: PathBuf,
    pub record: PathBuf,
}

pub struct Backups {
    dirs: Dirs,
    record: Mutex<Record>,
    /// Held while copying and while installing a build, so the two never mix.
    work: tokio::sync::Mutex<()>,
    wake: tokio::sync::Notify,
    link: Mutex<Option<(Client, String)>>,
    reported: Mutex<BTreeMap<String, (String, i64)>>,
}

fn now() -> i64 {
    Utc::now().timestamp()
}

fn time(unix: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(unix, 0).unwrap_or_default()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn internal(e: impl std::fmt::Display) -> Error {
    Error::Internal(e.to_string())
}

impl Backups {
    pub async fn load(dirs: Dirs) -> Arc<Self> {
        let record = match tokio::fs::read(&dirs.record).await {
            Ok(body) => serde_json::from_slice(&body).unwrap_or_else(|e| {
                tracing::warn!(path = %dirs.record.display(), error = %e, "ignoring unreadable backup record");
                Record::default()
            }),
            Err(_) => Record::default(),
        };
        Arc::new(Self {
            dirs,
            record: Mutex::new(record),
            work: tokio::sync::Mutex::default(),
            wake: tokio::sync::Notify::new(),
            link: Mutex::default(),
            reported: Mutex::default(),
        })
    }

    pub fn has_plans(&self) -> bool {
        !lock(&self.record).plans.is_empty()
    }

    /// The control plane answers.
    pub fn connected(&self, server_id: &str, client: Client, token: &str) {
        {
            let mut record = lock(&self.record);
            if record.server_id != server_id {
                record.server_id = server_id.to_string();
                record.plans.clear();
            }
        }
        *lock(&self.link) = Some((client, token.to_string()));
        self.wake.notify_one();
    }

    /// Follow what the control plane wants now.
    pub async fn follow(&self, apps: &[pb::DesiredApp]) {
        let plans: BTreeMap<String, Plan> = apps
            .iter()
            .filter_map(|a| Some((a.name.clone(), Plan::of(a)?)))
            .collect();
        {
            let mut record = lock(&self.record);
            if record.plans == plans {
                return;
            }
            for (app, plan) in &plans {
                let old = record.plans.get(app);
                // A new schedule starts from now, not with runs it "missed".
                if !old
                    .is_some_and(|o| o.schedules == plan.schedules && o.time_zone == plan.time_zone)
                {
                    record.apps.entry(app.clone()).or_default().handled = now();
                }
            }
            record.plans = plans;
        }
        self.save().await;
        self.wake.notify_one();
    }

    async fn save(&self) {
        let body = serde_json::to_string(&*lock(&self.record)).unwrap_or_default();
        if let Err(e) = crate::agent::write_private(&self.dirs.record, &body).await {
            tracing::warn!(error = %e, "failed to persist the backup record");
        }
    }

    fn update(&self, app: &str, change: impl FnOnce(&mut Progress)) {
        change(lock(&self.record).apps.entry(app.to_string()).or_default());
    }

    pub async fn run(self: Arc<Self>) {
        loop {
            let plans = lock(&self.record).plans.clone();
            for (app, plan) in &plans {
                self.copy_if_due(app, plan).await;
                self.upload(app, plan).await;
                self.report(app, plan).await;
            }
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep(TICK) => {}
            }
        }
    }

    async fn copy_if_due(&self, app: &str, plan: &Plan) {
        let p = lock(&self.record)
            .apps
            .get(app)
            .cloned()
            .unwrap_or_default();
        let asked = plan.attempt > p.attempt;
        // However many runs were missed, one copy makes up for them.
        let due = plan.next(p.handled).is_some_and(|t| t <= now());
        let again = p.retry_at > 0 && p.retry_at <= now();
        if !(asked || due || again) {
            return;
        }
        let reason = if asked { "manual" } else { "schedule" };
        let work = self.work.lock().await;
        let result = self.copy(app, plan, reason).await;
        drop(work);
        self.update(app, |p| {
            p.attempt = plan.attempt;
            p.handled = now();
            if let Err(e) = &result {
                p.error = plain(e);
                p.error_at = now();
                p.retry_at = now() + RETRY_COPY;
            }
        });
        if let Err(e) = result {
            tracing::warn!(app, error = %plain(&e), "backup failed");
        }
        self.save().await;
    }

    /// Before a new build of `app` starts: nothing else may copy while the
    /// returned guard lives, and a copy is made if the plan asks for one.
    pub async fn before_deploy(
        &self,
        app: &pb::DesiredApp,
        installed: &Path,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        let work = self.work.lock().await;
        let Some(plan) = Plan::of(app).filter(|p| p.before_deploy) else {
            return Ok(work);
        };
        // The same build again, as after every restart of the agent, changes
        // nothing in the database.
        let wanted = app.artifact_hash.trim_start_matches("sha256:");
        match crate::r2::hash_file(installed).await {
            Ok(hash) if !hash.eq_ignore_ascii_case(wanted) => {}
            _ => return Ok(work),
        }
        let first = lock(&self.record)
            .apps
            .get(&app.name)
            .is_none_or(|p| p.copies.is_empty());
        // An app that never had a database has nothing to lose yet.
        if first && self.databases(&app.name).is_empty() {
            return Ok(work);
        }
        let result = self.copy(&app.name, &plan, "deploy").await;
        if let Err(e) = &result {
            let why = plain(e);
            self.update(&app.name, |p| {
                p.error = why;
                p.error_at = now();
            });
        }
        self.save().await;
        self.wake.notify_one();
        result.map(|()| work)
    }

    /// SQLite files directly in the app's directory.
    fn databases(&self, app: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.dirs.state.join(app)) else {
            return Vec::new();
        };
        let mut found: Vec<String> = entries
            .filter_map(|e| e.ok())
            // Not through links, which could point anywhere.
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter(|e| {
                let mut head = [0u8; 16];
                std::fs::File::open(e.path())
                    .and_then(|mut f| f.read_exact(&mut head))
                    .is_ok_and(|()| head == SQLITE_MAGIC)
            })
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        found.sort();
        found
    }

    fn database(&self, app: &str, plan: &Plan) -> Result<PathBuf> {
        let dir = self.dirs.state.join(app);
        if !plan.database.is_empty() {
            let inside = Path::new(&plan.database)
                .components()
                .all(|c| matches!(c, Component::Normal(_)));
            if !inside {
                return Err(internal("the database must be inside the app's directory"));
            }
            return Ok(dir.join(&plan.database));
        }
        match self.databases(app).as_slice() {
            [one] => Ok(dir.join(one)),
            [] => Err(internal(format!("no SQLite database in {}", dir.display()))),
            many => Err(internal(format!(
                "{} has more than one database ({}); enter which one to back up",
                dir.display(),
                many.join(", ")
            ))),
        }
    }

    /// Copy, check and compress the database, then drop copies past their time.
    /// The caller holds `work`.
    async fn copy(&self, app: &str, plan: &Plan, reason: &str) -> Result<()> {
        let database = self.database(app, plan)?;
        let dir = self.dirs.backups.join(app);
        private_dir(&self.dirs.backups).await?;
        private_dir(&dir).await?;
        let mut taken = Utc::now();
        let mut name = file_name(taken);
        while dir.join(&name).exists() {
            tokio::time::sleep(Duration::from_millis(200)).await;
            taken = Utc::now();
            name = file_name(taken);
        }
        let part = Partial(dir.join(format!(".{name}.part")));
        let size = if plan.runtime == "proc" {
            // Such an app runs as the agent's own user.
            let plain = Partial(dir.join(format!(".{name}.plain")));
            copy_database(&database, &plain.0).await?;
            let (from, to) = (plain.0.clone(), part.0.clone());
            blocking(move || compress(std::fs::File::open(from)?, &to)).await?
        } else {
            let (app, to) = (app.to_string(), part.0.clone());
            let state = self.dirs.state.join(&app);
            blocking(move || copy_as_app(&app, &state, &database, &to)).await?
        };
        tokio::fs::rename(&part.0, dir.join(&name)).await?;
        tracing::info!(app, name, size, reason, "database backed up");
        self.update(app, |p| {
            p.copies.push(Copy {
                name,
                taken_at: taken.timestamp(),
                reason: reason.into(),
                size,
                sent: false,
                skipped: false,
            });
            p.last_ok_at = taken.timestamp();
            p.error.clear();
            p.retry_at = 0;
        });
        self.prune(app, plan).await;
        Ok(())
    }

    async fn prune(&self, app: &str, plan: &Plan) {
        let Ok(tz) = schedule::time_zone(&plan.time_zone) else {
            return;
        };
        let keep = Keep {
            hours: plan.keep_hours,
            days: plan.keep_days,
            months: 0,
        };
        let copies = lock(&self.record)
            .apps
            .get(app)
            .map(|p| p.copies.clone())
            .unwrap_or_default();
        let times: Vec<_> = copies.iter().map(|c| time(c.taken_at)).collect();
        let stays = schedule::keep(&times, Utc::now(), &tz, keep);
        let mut gone = Vec::new();
        for (copy, _) in copies.iter().zip(stays).filter(|(_, stays)| !stays) {
            match tokio::fs::remove_file(self.dirs.backups.join(app).join(&copy.name)).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    tracing::warn!(app, name = copy.name, error = %e, "old backup not deleted");
                }
                _ => gone.push(copy.name.clone()),
            }
        }
        self.update(app, |p| p.copies.retain(|c| !gone.contains(&c.name)));
    }

    /// Hand copies over for R2, oldest first.
    async fn upload(&self, app: &str, plan: &Plan) {
        if !plan.offsite {
            return;
        }
        let Some((client, token)) = lock(&self.link).clone() else {
            return;
        };
        let p = lock(&self.record)
            .apps
            .get(app)
            .cloned()
            .unwrap_or_default();
        if p.upload_retry_at > now() {
            return;
        }
        for copy in p.copies.iter().filter(|c| !c.sent && !c.skipped) {
            let path = self.dirs.backups.join(app).join(&copy.name);
            let sending = send(client.clone(), &token, app, &path, &plan.recipient);
            let result = match tokio::time::timeout(UPLOAD_TIMEOUT, sending).await {
                Ok(result) => result,
                Err(_) => Err(internal("sending the copy took too long")),
            };
            let failed = result.is_err();
            self.update(app, |p| match &result {
                Ok(taken) => {
                    if let Some(c) = p.copies.iter_mut().find(|c| c.name == copy.name) {
                        c.sent = *taken;
                        c.skipped = !taken;
                    }
                    p.upload_error.clear();
                    p.upload_retry_at = 0;
                }
                Err(e) => {
                    p.upload_error = plain(e);
                    p.upload_retry_at = now() + RETRY_UPLOAD;
                }
            });
            self.save().await;
            if let Err(e) = result {
                tracing::warn!(app, name = copy.name, error = %plain(&e), "copy did not reach R2");
            }
            if failed {
                return;
            }
        }
    }

    async fn report(&self, app: &str, plan: &Plan) {
        let Some((mut client, token)) = lock(&self.link).clone() else {
            return;
        };
        let p = lock(&self.record)
            .apps
            .get(app)
            .cloned()
            .unwrap_or_default();
        let state = serde_json::to_string(&(plan, &p)).unwrap_or_default();
        let known = lock(&self.reported)
            .get(app)
            .is_some_and(|(seen, at)| *seen == state && now() - at < REPEAT);
        if known {
            return;
        }
        let sent = client
            .report_backups(pb::BackupReport {
                agent_token: token,
                app_name: app.to_string(),
                copies: p
                    .copies
                    .into_iter()
                    .map(|c| pb::BackupCopy {
                        name: c.name,
                        taken_at: c.taken_at,
                        reason: c.reason,
                        size: c.size,
                        sent: c.sent,
                        skipped: c.skipped,
                    })
                    .collect(),
                last_ok_at: p.last_ok_at,
                error: p.error,
                error_at: p.error_at,
                upload_error: p.upload_error,
                attempt: p.attempt,
            })
            .await;
        match sent {
            Ok(_) => {
                lock(&self.reported).insert(app.to_string(), (state, now()));
            }
            Err(e) => tracing::debug!(app, error = %e.message(), "backup report failed"),
        }
    }
}

/// Removes a file that was not finished.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(internal)?
}

async fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::create_dir_all(dir).await?;
    tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await?;
    Ok(())
}

const STAMP: &str = "%Y%m%dT%H%M%SZ";

fn file_name(at: DateTime<Utc>) -> String {
    format!("{}.db.gz", at.format(STAMP))
}

/// When a copy was made, if `name` is one of ours.
pub fn taken_at(name: &str) -> Option<DateTime<Utc>> {
    let stamp = name.strip_suffix(".age").unwrap_or(name);
    let stamp = stamp.strip_suffix(".db.gz")?;
    let at = chrono::NaiveDateTime::parse_from_str(stamp, STAMP).ok()?;
    // Rules out other spellings of the same time.
    (at.format(STAMP).to_string() == stamp).then(|| at.and_utc())
}

fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

/// Compress `from` into `to`; returns the compressed size.
fn compress(mut from: impl Read, to: &Path) -> Result<u64> {
    let mut gz = flate2::write::GzEncoder::new(private_file(to)?, flate2::Compression::default());
    std::io::copy(&mut from, &mut gz)?;
    let file = gz.finish()?;
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

/// Run `turaes copy-db` as the app's user and compress what it prints.
fn copy_as_app(app: &str, state: &Path, database: &Path, to: &Path) -> Result<u64> {
    let exe = std::env::current_exe()?;
    // The kernel adds this after an update replaced the running file.
    let exe = exe.to_string_lossy();
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
    let mut child = Command::new("systemd-run")
        .args(["--quiet", "--collect", "--wait", "--pipe"])
        .arg(format!("--uid={app}"))
        .arg(format!("--gid={app}"))
        .arg(format!("--description=turaes backup of {app}"))
        .arg(format!("--property=ReadWritePaths={}", state.display()))
        .arg(format!("--property=RuntimeMaxSec={COPY_TIMEOUT}"))
        .args([
            "--property=ProtectSystem=strict",
            "--property=ProtectHome=yes",
            "--property=PrivateTmp=yes",
            "--property=PrivateNetwork=yes",
            "--property=PrivateDevices=yes",
            "--property=NoNewPrivileges=yes",
            "--property=UMask=0077",
            "--property=Nice=10",
        ])
        .args([exe, "copy-db", "--database"])
        .arg(database)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| internal(format!("systemd-run: {e}")))?;
    let out = child.stdout.take().ok_or_else(|| internal("no output"))?;
    let size = compress(out, to);
    let done = child.wait_with_output()?;
    if !done.status.success() {
        let why = String::from_utf8_lossy(&done.stderr);
        let why = why.trim();
        let why = why.strip_prefix("fatal: internal error: ").unwrap_or(why);
        let why: String = why.chars().take(500).collect();
        return Err(internal(if why.is_empty() {
            format!("the copy stopped ({})", done.status)
        } else {
            why
        }));
    }
    size
}

/// Make a checked copy of a database that may be in use.
async fn copy_database(from: &Path, to: &Path) -> Result<()> {
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{ConnectOptions, Connection};
    let options = |path: &Path| {
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(false)
            .busy_timeout(Duration::from_secs(15))
            .disable_statement_logging()
    };
    let cannot = |e: sqlx::Error| internal(format!("cannot copy {}: {e}", from.display()));
    let mut live = options(from).connect().await.map_err(cannot)?;
    let quoted = to.to_string_lossy().replace('\'', "''");
    sqlx::query(sqlx::AssertSqlSafe(format!("VACUUM INTO '{quoted}'")))
        .execute(&mut live)
        .await
        .map_err(cannot)?;
    live.close().await.map_err(cannot)?;

    let mut copy = options(to)
        .read_only(true)
        .connect()
        .await
        .map_err(internal)?;
    let check: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut copy)
        .await
        .map_err(internal)?;
    let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_schema WHERE type = 'table'")
        .fetch_one(&mut copy)
        .await
        .map_err(internal)?;
    copy.close().await.map_err(internal)?;
    if check != "ok" {
        return Err(internal(format!("the database is damaged: {check}")));
    }
    // An empty file would otherwise replace good copies over time.
    if tables == 0 {
        return Err(internal("the database has no tables"));
    }
    Ok(())
}

/// `turaes copy-db`: print a checked copy. Runs as the app's user.
pub async fn print_copy(database: &Path) -> Result<()> {
    let tmp = Partial(std::env::temp_dir().join(format!("turaes-copy-{}.db", std::process::id())));
    copy_database(database, &tmp.0).await?;
    let mut out = std::io::stdout().lock();
    std::io::copy(&mut std::fs::File::open(&tmp.0)?, &mut out)?;
    out.flush()?;
    Ok(())
}

/// Parse an age public key of either kind: post-quantum, or the classic one
/// that most installed versions of age make.
pub fn recipient(key: &str) -> Result<Box<dyn age::Recipient>> {
    let key = key.trim();
    if let Ok(key) = key.parse::<age::pq::Recipient>() {
        return Ok(Box::new(key));
    }
    #[allow(deprecated)]
    let classic = key.parse::<age::x25519::Recipient>();
    match classic {
        Ok(key) => Ok(Box::new(key)),
        Err(_) => Err(internal("not an age public key")),
    }
}

/// Encrypt `from` so that only the holder of the private key can read it.
fn encrypt(from: &Path, to: &Path, key: &str) -> Result<()> {
    let key = recipient(key)?;
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(key.as_ref())).map_err(internal)?;
    let mut out = encryptor.wrap_output(private_file(to)?).map_err(internal)?;
    std::io::copy(&mut std::fs::File::open(from)?, &mut out)?;
    out.finish()?;
    Ok(())
}

/// Returns false when R2 already has newer copies and does not want this one.
async fn send(mut client: Client, token: &str, app: &str, path: &Path, key: &str) -> Result<bool> {
    let mut name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut encrypted = None;
    if !key.is_empty() {
        name.push_str(".age");
        let to = path.with_file_name(format!(".{name}.part"));
        let (from, out, key) = (path.to_path_buf(), to.clone(), key.to_string());
        encrypted = Some(Partial(to));
        blocking(move || encrypt(&from, &out, &key)).await?;
    }
    let source = encrypted.as_ref().map_or(path, |p| p.0.as_path());
    let size = tokio::fs::metadata(source).await?.len();
    let sha256 = crate::r2::hash_file(source).await?;
    let file = tokio::fs::File::open(source).await?;
    let first = pb::BackupPart {
        agent_token: token.to_string(),
        app_name: app.to_string(),
        name,
        size,
        sha256,
        data: Vec::new(),
    };
    let parts = futures::stream::unfold((Some(first), file), |(first, mut file)| async move {
        if let Some(first) = first {
            return Some((first, (None, file)));
        }
        let mut data = vec![0; CHUNK];
        // A short file is noticed by the receiver, which knows size and hash.
        let n = file.read(&mut data).await.unwrap_or(0);
        data.truncate(n);
        let part = pb::BackupPart {
            data,
            ..Default::default()
        };
        (n > 0).then_some((part, (None, file)))
    });
    match client.store_backup(parts).await {
        Ok(_) => Ok(true),
        Err(e) if e.code() == tonic::Code::FailedPrecondition => Ok(false),
        Err(e) => Err(internal(e.message())),
    }
}

/// SHA-256 while writing, for the receiving side.
pub struct Receiver {
    file: tokio::fs::File,
    hasher: Sha256,
    size: u64,
}

impl Receiver {
    pub async fn create(path: &Path) -> Result<Self> {
        let path = path.to_path_buf();
        let file = blocking(move || Ok(private_file(&path)?)).await?;
        Ok(Self {
            file: tokio::fs::File::from_std(file),
            hasher: Sha256::new(),
            size: 0,
        })
    }

    pub async fn write(&mut self, data: &[u8]) -> Result<u64> {
        use tokio::io::AsyncWriteExt;
        self.hasher.update(data);
        self.size += data.len() as u64;
        self.file.write_all(data).await?;
        Ok(self.size)
    }

    /// Returns the size and hash of everything written.
    pub async fn finish(mut self) -> Result<(u64, String)> {
        use tokio::io::AsyncWriteExt;
        self.file.flush().await?;
        let hash = self.hasher.finalize();
        let hex = hash.iter().map(|b| format!("{b:02x}")).collect();
        Ok((self.size, hex))
    }
}
