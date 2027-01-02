//! Command-line interface.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// turaes — a lightweight, self-hosted, Docker-less deployment platform.
#[derive(Debug, Parser)]
#[command(name = "turaes", version, about, long_about = None)]
pub struct Cli {
    /// Path to a TOML config file (defaults to embedded config + env overrides).
    #[arg(long, global = true, env = "TURAES_CONFIG")]
    pub config: Option<PathBuf>,

    /// Subcommand (defaults to `serve`).
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Available subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the API, dashboard and (optionally) the proxy.
    Serve,
    /// Apply database migrations and exit.
    Migrate,
    /// Print resolved configuration (secrets redacted) and capability checks.
    /// Exits non-zero when a check fails; `--json` emits machine output.
    Doctor {
        /// Emit the report (and check results) as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Take a timestamped SQLite snapshot into the backup dir (and prune), then
    /// copy it to R2 when R2 is configured.
    Backup {
        /// List the snapshots stored in R2 instead of taking one.
        #[arg(long)]
        list_remote: bool,
    },
    /// Restore the database from a snapshot file. Stop turaes first and pass
    /// `--force` to confirm.
    Restore {
        /// Snapshot file, or `r2:latest` / `r2:<name>` to download it from R2.
        file: PathBuf,
        /// Confirm turaes is stopped and the database may be replaced.
        #[arg(long)]
        force: bool,
    },
    /// Sealed secrets: per-app values plus rotation tooling (local database).
    Secrets {
        /// Which secrets operation to run.
        #[command(subcommand)]
        cmd: SecretsCommand,
        /// Organization id or slug to scope per-app operations to.
        #[arg(long, global = true)]
        org: Option<String>,
    },
    /// Delete artifact blobs no deployment references (plus stale uploads).
    Gc {
        /// Count and measure without deleting anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Serve a static directory on loopback (internal: supervision target for
    /// `static` apps; also handy for debugging).
    ServeStatic {
        /// Directory to serve.
        #[arg(long)]
        dir: PathBuf,
        /// Loopback port to bind.
        #[arg(long)]
        port: u16,
    },
    /// Print a checked copy of a SQLite database (internal: the agent runs this
    /// as the app's user).
    #[command(hide = true)]
    CopyDb {
        #[arg(long)]
        database: PathBuf,
    },
    /// Run a store that CI uploads builds to and a control plane fetches from.
    /// Needs no other configuration; put HTTPS in front of it.
    Builds {
        /// Where builds are kept.
        #[arg(
            long,
            env = "TURAES_BUILDS_DIR",
            default_value = "/var/lib/turaes-builds"
        )]
        dir: PathBuf,
        /// Listen address.
        #[arg(long, env = "TURAES_BUILDS_BIND", default_value = "127.0.0.1:8791")]
        bind: String,
        /// Public https:// URL, which upload tokens must name as audience.
        #[arg(long, env = "TURAES_BUILDS_URL")]
        url: String,
        /// SHA-256 (hex) of the token that may read builds.
        #[arg(long, env = "TURAES_BUILDS_READ_TOKEN_SHA256")]
        read_token_sha256: String,
        /// SHA-256 (hex) of the token that may change who uploads. Leave it
        /// out to allow only the sources given here.
        #[arg(long, env = "TURAES_BUILDS_ADMIN_TOKEN_SHA256", default_value = "")]
        admin_token_sha256: String,
        /// Who may upload: `app=owner/repo@branch:workflow.yml`, comma separated.
        #[arg(long, env = "TURAES_BUILDS_SOURCES", default_value = "")]
        sources: String,
    },
    /// Apply a `turaes.yaml` manifest: create or update the app, domains, env
    /// and health checks (config only; deploy separately).
    Apply {
        /// Manifest file (defaults to `./turaes.yaml`).
        #[arg(long, short = 'f')]
        file: Option<PathBuf>,
        /// Organization id or slug to apply into.
        #[arg(long, global = true)]
        org: Option<String>,
        /// Print the diff without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// One-shot app operations against the local database (bootstrap/ops; no
    /// HTTP auth required). Names are globally unique; `--org` scopes lookups
    /// to one organization (default `default`).
    App {
        /// Which app operation to run.
        #[command(subcommand)]
        cmd: AppCommand,
        /// Organization id or slug to scope the operation to.
        #[arg(long, global = true)]
        org: Option<String>,
        /// Emit list/show output as JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    /// Fleet node registry operations (local database; nodes are platform-global).
    Server {
        /// Which server operation to run.
        #[command(subcommand)]
        cmd: ServerCommand,
        /// Emit list output as JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    /// Run as a node agent: register with the control plane and heartbeat.
    Agent {
        /// Control-plane gRPC endpoint, e.g. http://10.0.0.2:9443 or https://… with TLS.
        #[arg(long, env = "TURAES_CONTROL_URL")]
        control: String,
        /// Control-plane HTTP base for artifacts, e.g. http://10.0.0.2:8787.
        #[arg(long, env = "TURAES_CONTROL_HTTP")]
        http: String,
        /// Shared join token.
        #[arg(long, env = "TURAES_AGENT_TOKEN")]
        token: String,
        /// Node name (unique in the fleet).
        #[arg(long, env = "TURAES_AGENT_NAME")]
        name: String,
        /// Reachable address advertised to the control plane.
        #[arg(long, env = "TURAES_AGENT_ADDRESS", default_value = "")]
        address: String,
        /// Heartbeat interval in seconds.
        #[arg(long, env = "TURAES_AGENT_INTERVAL", default_value_t = 15)]
        interval: u64,
        /// Where the agent keeps its issued token (0600). Re-registering a
        /// bound server name requires it.
        #[arg(
            long,
            env = "TURAES_AGENT_TOKEN_FILE",
            default_value = "/var/lib/turaes/agent.token"
        )]
        token_file: String,
        /// PEM CA bundle to trust for an https:// control plane with a
        /// private or self-signed certificate.
        #[arg(long, env = "TURAES_CONTROL_CA")]
        control_ca: Option<String>,
        /// Address visitors reach this node at. Used to say which DNS record a
        /// new domain needs, and to recognise a build store on this server.
        #[arg(long, env = "TURAES_AGENT_PUBLIC_ADDRESS", default_value = "")]
        public_address: String,
    },
    /// Run as a standalone Pingora edge that pulls routes from the control plane.
    /// Requires a build with `--features proxy`.
    Edge {
        /// Control-plane gRPC endpoint, e.g. http://10.0.0.2:9443 or https://… with TLS.
        #[arg(long, env = "TURAES_CONTROL_URL")]
        control: String,
        /// Edge token (must match TURAES_EDGE_TOKEN on the control plane; the
        /// agent join token is not accepted).
        #[arg(long, env = "TURAES_EDGE_TOKEN")]
        token: String,
        /// Longest time between refreshes in seconds. Changed routes arrive sooner.
        #[arg(long, default_value_t = 10)]
        interval: u64,
        /// PEM CA bundle to trust for an https:// control plane with a
        /// private or self-signed certificate.
        #[arg(long, env = "TURAES_CONTROL_CA")]
        control_ca: Option<String>,
    },
}

/// Sealed secrets: per-app values (manifest `secrets:` keys) and rotation.
#[derive(Debug, Subcommand)]
pub enum SecretsCommand {
    /// Re-seal every stored secret (app env vars, server SSH keys) with the
    /// primary cipher. Migrates legacy blobs; with TURAES_SECRET_PREVIOUS set,
    /// completes a rotation to the new secret.
    Reseal,
    /// Set a secret value (arg, `$KEY` env, or stdin when piped).
    Set {
        /// Application name.
        app: String,
        /// Secret key (`[A-Za-z_][A-Za-z0-9_]*`).
        key: String,
        /// Value (else read `$KEY` from the environment, else stdin).
        value: Option<String>,
    },
    /// Remove a secret value.
    Unset {
        /// Application name.
        app: String,
        /// Secret key.
        key: String,
    },
    /// List secret/env key names (values are never shown).
    List {
        /// Application name.
        app: String,
    },
}

/// Local (non-HTTP) server registry management.
#[derive(Debug, Subcommand)]
pub enum ServerCommand {
    /// Register a server.
    Add {
        /// Unique name.
        #[arg(long)]
        name: String,
        /// Reachable address (private IP in the VPC).
        #[arg(long)]
        address: String,
        /// SSH host for bootstrap.
        #[arg(long)]
        ssh_host: Option<String>,
        /// SSH port.
        #[arg(long)]
        ssh_port: Option<i64>,
        /// SSH user.
        #[arg(long)]
        ssh_user: Option<String>,
        /// Path to an SSH private key file (sealed at rest).
        #[arg(long)]
        ssh_key_file: Option<String>,
    },
    /// List servers.
    List,
    /// Remove a server by id or name.
    Remove {
        /// Server id or name.
        id: String,
    },
    /// Install + start the turaes agent on the node over SSH.
    Bootstrap {
        /// Server id or name.
        id: String,
    },
    /// Unbind the server's agent so a new agent may register under its name
    /// (e.g. after reinstalling a node by hand).
    ResetAgent {
        /// Server id or name.
        id: String,
    },
}

/// Local (non-HTTP) application management.
#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum AppCommand {
    /// List the backups of an app in R2, or download one.
    Backups {
        /// Application name; it may be deleted already.
        name: String,
        /// Copy to download: a name from the list, or `latest`.
        #[arg(long)]
        get: Option<String>,
        /// Where to put it (default: the copy's name, in this directory).
        #[arg(long, requires = "get")]
        to: Option<PathBuf>,
    },
    /// Register an application.
    Add {
        /// Lowercase slug (unit + install name).
        #[arg(long)]
        name: String,
        /// Absolute path to the prebuilt binary (service/binary; defaults to
        /// `command[0]` / `publish_dir` for command/static apps).
        #[arg(long)]
        binary: Option<String>,
        /// Exec argv for interpreted apps; repeat per element
        /// (`--command /opt/venv/bin/python --command worker.py`).
        #[arg(long)]
        command: Option<Vec<String>>,
        /// Working directory override.
        #[arg(long)]
        workdir: Option<String>,
        /// Source directory synced for `static` apps.
        #[arg(long)]
        publish_dir: Option<String>,
        /// `service` (default), `static`, or `worker`.
        #[arg(long, default_value = "service")]
        kind: String,
        /// Loopback port (required for service/static; omit or 0 for workers).
        #[arg(long)]
        port: Option<u16>,
        /// Primary hostname.
        #[arg(long)]
        domain: Option<String>,
        /// Health path.
        #[arg(long, default_value = "/health")]
        health: String,
        /// Metrics path.
        #[arg(long, default_value = "/metrics")]
        metrics: String,
        /// `systemd` or `proc`.
        #[arg(long, default_value = "systemd")]
        runtime: String,
        /// Extra ExecStart arguments.
        #[arg(long)]
        args: Option<String>,
    },
    /// Deploy (install + restart) an application by name.
    Deploy {
        /// Application name.
        name: String,
    },
    /// Roll back an application to its previous artifact.
    Rollback {
        /// Application name.
        name: String,
    },
    /// Deploy new builds from a build store by themselves. Without options,
    /// show what the app follows.
    Follow {
        /// Application name.
        name: String,
        /// Build store URL.
        #[arg(long, requires = "token_file")]
        url: Option<String>,
        /// File holding the read token.
        #[arg(long, requires = "url")]
        token_file: Option<PathBuf>,
        /// File holding the store's admin key. Saves it, so that the dashboard
        /// can set which repository uploads an app.
        #[arg(long, conflicts_with_all = ["url", "off"])]
        admin_token_file: Option<PathBuf>,
        /// Stop following.
        #[arg(long, conflicts_with = "url")]
        off: bool,
    },
    /// Remove an application: stop its runtime units and delete it.
    Remove {
        /// Application name.
        name: String,
    },
    /// List applications.
    List,
    /// Show an application's status and latest metrics/visitors.
    Show {
        /// Application name.
        name: String,
    },
}
