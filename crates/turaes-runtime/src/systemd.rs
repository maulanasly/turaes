//! systemd runtime: turaes generates a unit per application, matching the
//! hardened shape used by beruang and monthly-logs (`ProtectSystem=strict`,
//! `NoNewPrivileges`, `Restart=always`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::process::Command;

use turaes_core::{unitsafe, Error, Result};

use crate::identity::{dir_has_entries, owner_marker, user_ownership, Ownership, PasswdEntry};
use crate::runtime::{AppSpec, RunState, Runtime};

/// systemd-backed runtime.
#[derive(Debug, Clone)]
pub struct SystemdRuntime {
    /// Directory containing `.service` units.
    pub unit_dir: PathBuf,
    /// Directory where app binaries are installed.
    pub bin_dir: PathBuf,
    systemctl: PathBuf,
}

impl SystemdRuntime {
    /// Create a runtime rooted at the given directories.
    pub fn new(unit_dir: impl Into<PathBuf>, bin_dir: impl Into<PathBuf>) -> Self {
        Self {
            unit_dir: unit_dir.into(),
            bin_dir: bin_dir.into(),
            systemctl: crate::tools::SYSTEMCTL.into(),
        }
    }

    /// Absolute path to an app's unit file.
    pub fn unit_path(&self, spec: &AppSpec) -> PathBuf {
        self.unit_dir.join(spec.unit_name())
    }

    /// Create the service user, or verify that an existing account is one
    /// turaes created for this app. Reusing an arbitrary account (`root`,
    /// `postgres`, `www-data`) would run the app as that identity and hand it
    /// the state dir via `chown -R`.
    async fn ensure_user(&self, spec: &AppSpec) -> Result<()> {
        let user = spec.user();
        let lookup = Command::new(crate::tools::GETENT)
            .arg("passwd")
            .arg(&user)
            .output()
            .await
            .map_err(|e| Error::Internal(format!("failed to run getent: {e}")))?;
        // getent exits 2 when the key is absent; any other failure is a lookup
        // error, and treating it as "absent" would race useradd into a clash.
        match lookup.status.code() {
            Some(0) => {
                let line = String::from_utf8_lossy(&lookup.stdout);
                let entry =
                    PasswdEntry::parse(line.lines().next().unwrap_or("")).ok_or_else(|| {
                        Error::Internal(format!("unparseable passwd entry for '{user}'"))
                    })?;
                return match user_ownership(&entry, spec) {
                    Ownership::Managed => Ok(()),
                    Ownership::Foreign => Err(Error::Conflict(format!(
                        "service user '{user}' already exists and is not managed by turaes"
                    ))),
                };
            }
            Some(2) => {}
            _ => {
                return Err(Error::Internal(format!(
                    "failed to look up service user '{user}': {}",
                    String::from_utf8_lossy(&lookup.stderr).trim()
                )))
            }
        }
        // A brand-new user is about to receive `chown -R` over the state dir.
        // A populated dir with no matching account belongs to someone else
        // (`/var/lib/dpkg`, `/var/lib/systemd`), so refuse instead of
        // handing it over.
        if dir_has_entries(Path::new(&spec.state_dir)) {
            return Err(Error::Conflict(format!(
                "state directory '{}' already exists and is not managed by turaes",
                spec.state_dir
            )));
        }
        let output = Command::new(crate::tools::USERADD)
            .arg("--system")
            .arg("--no-create-home")
            .arg("--home-dir")
            .arg(&spec.state_dir)
            .arg("--shell")
            .arg("/usr/sbin/nologin")
            .arg("--comment")
            .arg(owner_marker(spec))
            .arg(&user)
            .output()
            .await
            .map_err(|e| Error::Internal(format!("failed to run useradd: {e}")))?;
        if !output.status.success() {
            return Err(Error::Internal(format!(
                "failed to create service user '{user}': {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    /// Give the service user ownership of its state directory and env file.
    /// A failed chown leaves the app unable to write its state, so the deploy
    /// fails here rather than at first write.
    async fn chown_state(&self, spec: &AppSpec) -> Result<()> {
        let user = spec.user();
        let owner = format!("{user}:{user}");
        let mut targets = vec![(true, spec.state_dir.as_str())];
        if let Some(env_file) = &spec.env_file {
            targets.push((false, env_file.as_str()));
        }
        for (recursive, path) in targets {
            let mut cmd = Command::new(crate::tools::CHOWN);
            if recursive {
                cmd.arg("-R");
            }
            let output = cmd
                .arg(&owner)
                .arg(path)
                .output()
                .await
                .map_err(|e| Error::Internal(format!("failed to run chown: {e}")))?;
            if !output.status.success() {
                return Err(Error::Internal(format!(
                    "chown {owner} {path} failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
        }
        Ok(())
    }

    async fn systemctl(&self, args: &[&str]) -> Result<()> {
        let output = Command::new(&self.systemctl)
            .args(args)
            .output()
            .await
            .map_err(|e| Error::Internal(format!("failed to run systemctl: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Error::Internal(format!(
                "systemctl {} failed: {}",
                args.join(" "),
                stderr.trim()
            )));
        }
        Ok(())
    }
}

/// An app's data is for that app: other users of the server cannot look in.
/// An existing directory keeps its mode, because an admin may have opened it on
/// purpose (nginx serving uploads, for one).
async fn create_state_dir(dir: &Path) -> Result<()> {
    if tokio::fs::try_exists(dir).await? {
        return Ok(());
    }
    tokio::fs::create_dir_all(dir).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o750)).await?;
    }
    Ok(())
}

/// systemd expands `%` specifiers in `ExecStart=`, paths and most other
/// directives (an unknown one makes the unit fail to load); `%%` is a literal.
/// `$` is deliberately left alone: `${PORT}`-style expansion in args is a
/// supported feature, and it only reads the unit's own environment.
fn escape_specifiers(value: &str) -> String {
    value.replace('%', "%%")
}

/// A plain directive value (paths, names). Values reaching the renderer
/// unvalidated (old DB rows, other callers) are refused, never emitted.
fn directive(field: &str, value: &str) -> Result<String> {
    unitsafe::check_directive_value(field, value)?;
    Ok(escape_specifiers(value))
}

/// Quote one argv element for `ExecStart` (whitespace splits unless quoted;
/// a bare `;` would be a command separator). Callers reject control
/// characters first: quotes do not stop a raw newline from ending the line.
fn quote_systemd_arg(arg: &str) -> String {
    let arg = escape_specifiers(arg);
    if arg.is_empty()
        || arg
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'\\' | b';'))
    {
        format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        arg
    }
}

/// The `ExecStart` program line for process apps (service/worker): either the
/// explicit argv array or the installed binary plus flat args.
fn exec_line(spec: &AppSpec) -> Result<String> {
    match &spec.command {
        Some(argv) => {
            if argv.is_empty() {
                return Err(Error::FieldValidation {
                    field: "command".into(),
                    detail: "must contain a non-empty executable and arguments".into(),
                });
            }
            unitsafe::check_command("command", argv)?;
            Ok(argv
                .iter()
                .map(|a| quote_systemd_arg(a))
                .collect::<Vec<_>>()
                .join(" "))
        }
        None => {
            unitsafe::check_executable("installed_path", &spec.installed_path)?;
            let mut line = quote_systemd_arg(&spec.installed_path);
            if let Some(args) = spec.args.as_deref() {
                // Flat args are systemd command-line syntax written by the
                // user (their own quoting), so they are checked, not quoted.
                unitsafe::check_exec_args("args", args)?;
                let args = args.trim();
                if !args.is_empty() {
                    line.push(' ');
                    line.push_str(&escape_specifiers(args));
                }
            }
            Ok(line)
        }
    }
}

/// The kernel drops everything that is not loopback, in both directions, so the
/// app needs nginx (or another app) on the same server to be reached.
fn network_limits(spec: &AppSpec) -> &'static str {
    if spec.local_only {
        "IPAddressDeny=any\nIPAddressAllow=localhost\n"
    } else {
        ""
    }
}

/// What a web app or background program has no use for. Kept out on purpose:
/// `ProcSubset=pid`, which hides the processor details that number-crunching
/// libraries pick their code by.
///
/// `MemoryDenyWriteExecute=` stops programs that compile code while running
/// (Node.js, Java), which is why this is a choice and not the default.
fn strict_limits(spec: &AppSpec) -> &'static str {
    if spec.strict {
        "UMask=0077\n\
         ProtectHome=true\n\
         PrivateDevices=true\n\
         ProtectKernelTunables=true\n\
         ProtectKernelModules=true\n\
         ProtectKernelLogs=true\n\
         ProtectControlGroups=true\n\
         ProtectClock=true\n\
         ProtectHostname=true\n\
         RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX\n\
         RestrictNamespaces=true\n\
         RestrictRealtime=true\n\
         RestrictSUIDSGID=true\n\
         LockPersonality=true\n\
         MemoryDenyWriteExecute=true\n\
         CapabilityBoundingSet=\n\
         SystemCallArchitectures=native\n\
         SystemCallFilter=@system-service\n\
         SystemCallFilter=~@privileged @resources\n\
         SystemCallErrorNumber=EPERM\n"
    } else {
        ""
    }
}

/// Render a hardened systemd unit for an app. Pure so it is trivially testable.
pub fn render_unit(spec: &AppSpec) -> Result<String> {
    let env_file = match spec.env_file.as_deref() {
        Some(p) => format!("EnvironmentFile={}\n", directive("env_file", p)?),
        None => String::new(),
    };
    let user = directive("user", &spec.user())?;
    let memory = spec
        .mem_limit_mb
        .map(|m| format!("MemoryMax={m}M\n"))
        .unwrap_or_default();
    let cpu = spec
        .cpu_quota_pct
        .map(|c| format!("CPUQuota={c}%\n"))
        .unwrap_or_default();
    let network = network_limits(spec);
    let strict = strict_limits(spec);
    Ok(format!(
        "[Unit]\n\
         Description=turaes-managed application ({name})\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         User={user}\n\
         Group={user}\n\
         WorkingDirectory={workdir}\n\
         {env_file}\
         Environment=PORT={port}\n\
         ExecStart={exec}\n\
         Restart=always\n\
         RestartSec=5\n\
         NoNewPrivileges=true\n\
         PrivateTmp=true\n\
         ProtectProc=invisible\n\
         ProtectSystem=strict\n\
         ReadWritePaths={state_dir}\n\
         {memory}\
         {cpu}\
         {network}\
         {strict}\
         TasksMax=512\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        name = directive("name", &spec.name)?,
        user = user,
        workdir = directive("workdir", &spec.working_dir())?,
        state_dir = directive("state_dir", &spec.state_dir)?,
        env_file = env_file,
        port = spec.port,
        exec = exec_line(spec)?,
        memory = memory,
        cpu = cpu,
        network = network,
        strict = strict,
    ))
}

/// Render the unit for a `static` app: the turaes binary itself serves the
/// synced public directory (`turaes serve-static`). Pure and testable.
pub fn render_static_unit(spec: &AppSpec, server_bin: &str) -> Result<String> {
    let user = directive("user", &spec.user())?;
    let memory = spec
        .mem_limit_mb
        .map(|m| format!("MemoryMax={m}M\n"))
        .unwrap_or_default();
    let cpu = spec
        .cpu_quota_pct
        .map(|c| format!("CPUQuota={c}%\n"))
        .unwrap_or_default();
    let network = network_limits(spec);
    let strict = strict_limits(spec);
    unitsafe::check_executable("server_bin", server_bin)?;
    let public_dir = spec.public_dir();
    unitsafe::reject_control_chars("publish_dir", &public_dir)?;
    Ok(format!(
        "[Unit]\n\
         Description=turaes-managed static site ({name})\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         User={user}\n\
         Group={user}\n\
         WorkingDirectory={workdir}\n\
         Environment=PORT={port}\n\
         ExecStart={server_bin} serve-static --dir {public_dir} --port {port}\n\
         Restart=always\n\
         RestartSec=5\n\
         NoNewPrivileges=true\n\
         PrivateTmp=true\n\
         ProtectProc=invisible\n\
         ProtectSystem=strict\n\
         ReadWritePaths={state_dir}\n\
         {memory}\
         {cpu}\
         {network}\
         {strict}\
         TasksMax=512\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        name = directive("name", &spec.name)?,
        user = user,
        workdir = directive("workdir", &spec.working_dir())?,
        port = spec.port,
        server_bin = quote_systemd_arg(server_bin),
        public_dir = quote_systemd_arg(&public_dir),
        state_dir = directive("state_dir", &spec.state_dir)?,
        memory = memory,
        cpu = cpu,
        network = network,
        strict = strict,
    ))
}

fn env_key_is_valid(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .enumerate()
            .all(|(i, c)| c.is_ascii_alphabetic() || c == '_' || (i > 0 && c.is_ascii_digit()))
}

/// Render an `EnvironmentFile` body from key/value pairs.
///
/// Values outside a conservative plain set are double-quoted. Inside double
/// quotes systemd keeps raw newlines (so PEM keys survive) and unescapes only
/// `\"`, `\\`, `` \` `` and `\$`; any other backslash stays literal. Escaping
/// exactly those four makes every value round-trip, including a trailing
/// backslash that would otherwise escape the closing quote.
pub fn render_env_file(env: &BTreeMap<String, String>) -> Result<String> {
    let mut out = String::new();
    for (k, v) in env {
        if !env_key_is_valid(k) {
            return Err(Error::FieldValidation {
                field: "key".into(),
                detail: format!(
                    "env key '{}' must match [A-Za-z_][A-Za-z0-9_]*",
                    k.escape_debug()
                ),
            });
        }
        // The value itself is never put in the message: env vars hold secrets.
        unitsafe::check_env_value(k, v)?;
        let plain = !v.is_empty()
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:@,+=%".contains(c));
        if plain {
            out.push_str(&format!("{k}={v}\n"));
        } else {
            let mut quoted = String::with_capacity(v.len() + 2);
            for c in v.chars() {
                if matches!(c, '"' | '\\' | '`' | '$') {
                    quoted.push('\\');
                }
                quoted.push(c);
            }
            out.push_str(&format!("{k}=\"{quoted}\"\n"));
        }
    }
    Ok(out)
}

/// Parse an `EnvironmentFile` body the way systemd does (`parse_env_file_internal`
/// in systemd's `env-file.c`): `#`/`;` comments, single quotes taken
/// literally, double quotes with `\" \\ \` \$` escapes and raw newlines,
/// backslash escapes and trailing-whitespace trimming in unquoted values.
/// The `proc` runtime uses it so both runtimes see identical environments.
pub fn parse_env_file(body: &str) -> BTreeMap<String, String> {
    #[derive(Clone, Copy, PartialEq)]
    enum S {
        PreKey,
        Key,
        PreValue,
        Value,
        ValueEscape,
        Single,
        Double,
        DoubleEscape,
        Comment,
        CommentEscape,
    }
    fn finish(
        map: &mut BTreeMap<String, String>,
        key: &mut String,
        value: &mut String,
        key_ws: Option<usize>,
        value_ws: Option<usize>,
    ) {
        if let Some(i) = key_ws {
            key.truncate(i);
        }
        if let Some(i) = value_ws {
            value.truncate(i);
        }
        map.insert(std::mem::take(key), std::mem::take(value));
    }
    let newline = |c: char| c == '\n' || c == '\r';
    let ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r');

    let mut map = BTreeMap::new();
    let mut state = S::PreKey;
    let (mut key, mut value) = (String::new(), String::new());
    let (mut key_ws, mut value_ws): (Option<usize>, Option<usize>) = (None, None);
    for c in body.chars() {
        match state {
            S::PreKey => {
                if c == '#' || c == ';' {
                    state = S::Comment;
                } else if !ws(c) {
                    state = S::Key;
                    key_ws = None;
                    key.push(c);
                }
            }
            S::Key => {
                if newline(c) {
                    state = S::PreKey;
                    key.clear();
                } else if c == '=' {
                    state = S::PreValue;
                    value_ws = None;
                } else {
                    if !ws(c) {
                        key_ws = None;
                    } else if key_ws.is_none() {
                        key_ws = Some(key.len());
                    }
                    key.push(c);
                }
            }
            S::PreValue => {
                if newline(c) {
                    state = S::PreKey;
                    finish(&mut map, &mut key, &mut value, key_ws, None);
                } else if c == '\'' {
                    state = S::Single;
                } else if c == '"' {
                    state = S::Double;
                } else if c == '\\' {
                    state = S::ValueEscape;
                } else if !ws(c) {
                    state = S::Value;
                    value.push(c);
                }
            }
            S::Value => {
                if newline(c) {
                    state = S::PreKey;
                    finish(&mut map, &mut key, &mut value, key_ws, value_ws);
                } else if c == '\\' {
                    state = S::ValueEscape;
                    value_ws = None;
                } else {
                    if !ws(c) {
                        value_ws = None;
                    } else if value_ws.is_none() {
                        value_ws = Some(value.len());
                    }
                    value.push(c);
                }
            }
            S::ValueEscape => {
                state = S::Value;
                if !newline(c) {
                    value.push(c);
                }
            }
            S::Single => {
                if c == '\'' {
                    state = S::PreValue;
                } else {
                    value.push(c);
                }
            }
            S::Double => {
                if c == '"' {
                    state = S::PreValue;
                } else if c == '\\' {
                    state = S::DoubleEscape;
                } else {
                    value.push(c);
                }
            }
            S::DoubleEscape => {
                state = S::Double;
                if matches!(c, '"' | '\\' | '`' | '$') {
                    value.push(c);
                } else if c != '\n' {
                    value.push('\\');
                    value.push(c);
                }
            }
            S::Comment => {
                if c == '\\' {
                    state = S::CommentEscape;
                } else if newline(c) {
                    state = S::PreKey;
                }
            }
            S::CommentEscape => {
                state = if newline(c) { S::PreKey } else { S::Comment };
            }
        }
    }
    match state {
        S::Value => finish(&mut map, &mut key, &mut value, key_ws, value_ws),
        S::PreValue | S::ValueEscape | S::Single | S::Double | S::DoubleEscape => {
            finish(&mut map, &mut key, &mut value, key_ws, None)
        }
        _ => {}
    }
    map
}

#[async_trait]
impl Runtime for SystemdRuntime {
    async fn apply(&self, spec: &AppSpec, env: &BTreeMap<String, String>) -> Result<()> {
        // Render first: a spec that would produce an unsafe unit or env file
        // fails before any binary, user or file is touched.
        let unit_body = if spec.kind == "static" {
            let server_bin = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| Error::Internal(format!("cannot locate turaes binary: {e}")))?;
            render_static_unit(spec, &server_bin)?
        } else {
            render_unit(spec)?
        };
        let env_body = render_env_file(env)?;

        // 0. Settle the service identity next, still before any write: a
        // refused account must not leave a fresh binary or state dir behind.
        self.ensure_user(spec).await?;

        // 1. State dir, before a static app is synced into it. Then materialize
        // the artifact: sync the publish dir for `static` apps,
        // install the binary otherwise (skipped for `command` apps, which
        // execute their argv in place). Installs are atomic (safe while the
        // old copy runs).
        create_state_dir(Path::new(&spec.state_dir)).await?;
        if spec.kind == "static" {
            let src = spec
                .publish_dir
                .as_deref()
                .ok_or_else(|| Error::Internal("static app spec is missing publish_dir".into()))?;
            crate::runtime::sync_dir(src, &spec.public_dir()).await?;
        } else if spec.command.is_none() {
            crate::runtime::install_binary(
                &spec.binary_path,
                &spec.installed_path,
                Some(&spec.user()),
            )
            .await?;
        }

        // 2. Env file.
        if let Some(env_file) = &spec.env_file {
            if let Some(parent) = Path::new(env_file).parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            crate::runtime::write_env_file(env_file, &env_body).await?;
        }
        self.chown_state(spec).await?;

        // 3. Unit file.
        tokio::fs::create_dir_all(&self.unit_dir).await?;
        tokio::fs::write(self.unit_path(spec), unit_body).await?;
        self.systemctl(&["daemon-reload"]).await?;
        Ok(())
    }

    // Enablement follows the running state, so a reboot brings back what was
    // running and nothing else: no stopped app, no drained slot.
    async fn start(&self, spec: &AppSpec) -> Result<()> {
        self.systemctl(&["enable", &spec.unit_name()]).await?;
        self.systemctl(&["start", &spec.unit_name()]).await
    }

    async fn stop(&self, spec: &AppSpec) -> Result<()> {
        self.systemctl(&["disable", "--now", &spec.unit_name()])
            .await
    }

    async fn restart(&self, spec: &AppSpec) -> Result<()> {
        self.systemctl(&["enable", &spec.unit_name()]).await?;
        self.systemctl(&["restart", &spec.unit_name()]).await
    }

    async fn remove(&self, spec: &AppSpec) -> Result<()> {
        let _ = self
            .systemctl(&["disable", "--now", &spec.unit_name()])
            .await;
        let _ = tokio::fs::remove_file(self.unit_path(spec)).await;
        let _ = self.systemctl(&["daemon-reload"]).await;
        Ok(())
    }

    async fn status(&self, spec: &AppSpec) -> Result<RunState> {
        let output = Command::new(&self.systemctl)
            .args(["is-active", &spec.unit_name()])
            .output()
            .await
            .map_err(|e| Error::Internal(format!("failed to run systemctl: {e}")))?;
        let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(match state.as_str() {
            "active" => RunState::Running,
            "activating" | "reloading" => RunState::Running,
            "inactive" | "deactivating" => RunState::Stopped,
            "failed" => RunState::Failed,
            _ => RunState::Unknown,
        })
    }

    async fn logs(&self, spec: &AppSpec, lines: usize) -> Result<String> {
        let output = Command::new(crate::tools::JOURNALCTL)
            .args([
                "-u",
                &spec.unit_name(),
                "-n",
                &lines.to_string(),
                "--no-pager",
                "-o",
                "short-iso",
            ])
            .output()
            .await
            .map_err(|e| Error::Internal(format!("failed to run journalctl: {e}")))?;
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    async fn port_taken(&self, spec: &AppSpec) -> bool {
        // Root is trusted: an app cannot become root to take a port.
        let Some(holder) = crate::ports::listener_uid(spec.port)
            .await
            .filter(|uid| *uid != 0)
        else {
            return false;
        };
        let user = spec.user();
        let lookup = Command::new(crate::tools::GETENT)
            .args(["passwd", &user])
            .output()
            .await;
        let own = lookup
            .ok()
            .and_then(|out| PasswdEntry::parse(&String::from_utf8_lossy(&out.stdout)));
        match own {
            Some(own) if own.uid != holder => {
                tracing::warn!(app = %spec.name, port = spec.port, holder_uid = holder, "another program holds the app's port");
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn new_state_dirs_are_private_and_existing_ones_keep_their_mode() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("lib/kas");
        let mode = |d: &Path| std::fs::metadata(d).unwrap().permissions().mode() & 0o777;
        create_state_dir(&dir).await.unwrap();
        assert_eq!(mode(&dir), 0o750);
        // Apps must still be able to pass through the directory above.
        assert_ne!(mode(dir.parent().unwrap()) & 0o001, 0);

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_state_dir(&dir).await.unwrap();
        assert_eq!(mode(&dir), 0o755);
    }

    fn spec() -> AppSpec {
        AppSpec {
            name: "beruang".into(),
            slot: None,
            binary_path: "/tmp/beruang-gateway".into(),
            installed_path: "/usr/local/bin/beruang-gateway".into(),
            args: None,
            port: 8000,
            state_dir: "/var/lib/beruang".into(),
            env_file: Some("/etc/beruang.env".into()),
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

    #[test]
    fn unit_contains_hardening_and_execstart() {
        let unit = render_unit(&spec()).unwrap();
        assert!(unit.contains("ExecStart=/usr/local/bin/beruang-gateway"));
        assert!(unit.contains("User=beruang"));
        assert!(unit.contains("EnvironmentFile=/etc/beruang.env"));
        assert!(unit.contains("Environment=PORT=8000"));
        assert!(unit.contains("ProtectSystem=strict"));
        assert!(unit.contains("ReadWritePaths=/var/lib/beruang"));
        assert!(unit.contains("WantedBy=multi-user.target"));
        assert!(unit.contains("ProtectProc=invisible"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn notices_another_users_program_on_the_port() {
        use std::os::unix::fs::MetadataExt;
        let me = std::fs::metadata("/proc/self").unwrap().uid();
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let rt = SystemdRuntime::new("/nonexistent", "/nonexistent");
        let mut s = spec();
        s.port = socket.local_addr().unwrap().port();
        // getent also looks users up by id.
        s.user = Some(me.to_string());
        assert!(!rt.port_taken(&s).await);
        s.user = Some("nobody".into());
        assert_eq!(rt.port_taken(&s).await, me != 0);
        drop(socket);
        assert!(!rt.port_taken(&s).await);
    }

    #[test]
    fn unit_renders_resource_limits() {
        let mut s = spec();
        s.mem_limit_mb = Some(512);
        s.cpu_quota_pct = Some(150);
        let unit = render_unit(&s).unwrap();
        assert!(unit.contains("MemoryMax=512M"));
        assert!(unit.contains("CPUQuota=150%"));
        assert!(unit.contains("TasksMax=512"));

        let bare = render_unit(&spec()).unwrap();
        assert!(!bare.contains("MemoryMax="));
        assert!(!bare.contains("CPUQuota="));
        assert!(bare.contains("TasksMax=512"));
    }

    #[test]
    fn local_only_apps_get_no_network_beyond_the_server() {
        let limits = "IPAddressDeny=any\nIPAddressAllow=localhost\n";
        let mut s = spec();
        assert!(!render_unit(&s).unwrap().contains("IPAddress"));
        s.local_only = true;
        assert!(render_unit(&s).unwrap().contains(limits));
        s.kind = "static".into();
        let unit = render_static_unit(&s, "/usr/local/bin/turaes").unwrap();
        assert!(unit.contains(limits));
    }

    #[test]
    fn strict_apps_get_the_whole_sandbox() {
        let mut s = spec();
        assert!(!render_unit(&s).unwrap().contains("SystemCallFilter"));
        s.strict = true;
        let service = render_unit(&s).unwrap();
        s.kind = "static".into();
        let site = render_static_unit(&s, "/usr/local/bin/turaes").unwrap();
        for unit in [service, site] {
            // One setting per line, all before the next section.
            let (body, _) = unit.split_once("[Install]").unwrap();
            for line in strict_limits(&s).lines() {
                assert!(
                    body.lines().any(|l| l == line),
                    "{line:?} missing in:\n{unit}"
                );
            }
            assert!(body.lines().any(|l| l == "TasksMax=512"));
        }
    }

    #[test]
    fn unit_renders_command_argv_quoted() {
        let mut s = spec();
        s.command = Some(vec![
            "/opt/venv/bin/python".into(),
            "-m".into(),
            "gunicorn".into(),
            "--bind".into(),
            "127.0.0.1:8000".into(),
        ]);
        let unit = render_unit(&s).unwrap();
        assert!(unit.contains("ExecStart=/opt/venv/bin/python -m gunicorn --bind 127.0.0.1:8000"));

        let mut s = spec();
        s.command = Some(vec!["/bin/echo".into(), "hello world".into()]);
        let unit = render_unit(&s).unwrap();
        assert!(unit.contains("ExecStart=/bin/echo \"hello world\""));
    }

    #[test]
    fn unit_renders_static_server() {
        let mut s = spec();
        s.kind = "static".into();
        let unit = render_static_unit(&s, "/usr/local/bin/turaes").unwrap();
        assert!(unit.contains(
            "ExecStart=/usr/local/bin/turaes serve-static --dir /var/lib/beruang/beruang/public --port 8000"
        ));
        assert!(unit.contains("Description=turaes-managed static site (beruang)"));
        assert!(unit.contains("TasksMax=512"));
    }

    #[test]
    fn unit_honors_workdir_override() {
        let mut s = spec();
        s.workdir = Some("/srv/beruang".into());
        let unit = render_unit(&s).unwrap();
        assert!(unit.contains("WorkingDirectory=/srv/beruang"));
    }

    #[test]
    fn unit_appends_args() {
        let mut s = spec();
        s.args = Some("--verbose --port 8000".into());
        let unit = render_unit(&s).unwrap();
        assert!(unit.contains("ExecStart=/usr/local/bin/beruang-gateway --verbose --port 8000"));
    }

    #[test]
    fn env_file_quotes_spaces() {
        let mut env = BTreeMap::new();
        env.insert("PLAIN".to_string(), "value".to_string());
        env.insert("SPACED".to_string(), "a b".to_string());
        let body = render_env_file(&env).unwrap();
        assert!(body.contains("PLAIN=value"));
        assert!(body.contains("SPACED=\"a b\""));
    }

    #[tokio::test]
    async fn only_running_units_are_enabled_at_boot() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls");
        let fake = dir.path().join("systemctl");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut rt = SystemdRuntime::new(dir.path(), dir.path());
        rt.systemctl = fake;

        rt.start(&spec()).await.unwrap();
        rt.restart(&spec()).await.unwrap();
        rt.stop(&spec()).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(log).unwrap(),
            "enable beruang.service\nstart beruang.service\n\
             enable beruang.service\nrestart beruang.service\n\
             disable --now beruang.service\n"
        );
    }

    fn field_of(err: Error) -> String {
        match err {
            Error::FieldValidation { field, .. } => field,
            other => panic!("expected a field validation error, got {other:?}"),
        }
    }

    #[test]
    fn newline_in_args_is_refused_at_render() {
        let mut s = spec();
        s.args = Some("x\nExecStartPre=+/bin/sh -c 'id > /root/pwn'".into());
        assert_eq!(field_of(render_unit(&s).unwrap_err()), "args");
        s.args = Some("x\rUser=root".into());
        assert_eq!(field_of(render_unit(&s).unwrap_err()), "args");
    }

    #[test]
    fn newline_in_command_is_refused_at_render() {
        let mut s = spec();
        s.command = Some(vec!["/bin/echo".into(), "hi\nUser=root".into()]);
        assert_eq!(field_of(render_unit(&s).unwrap_err()), "command");
        s.command = Some(vec!["/bin/echo\n".into()]);
        assert_eq!(field_of(render_unit(&s).unwrap_err()), "command");
    }

    #[test]
    fn newline_in_workdir_is_refused_at_render() {
        let mut s = spec();
        s.workdir = Some("/srv/x\nUser=root".into());
        assert_eq!(field_of(render_unit(&s).unwrap_err()), "workdir");
        let mut st = s.clone();
        st.kind = "static".into();
        assert_eq!(
            field_of(render_static_unit(&st, "/usr/local/bin/turaes").unwrap_err()),
            "workdir"
        );
    }

    #[test]
    fn trailing_backslash_cannot_continue_into_next_directive() {
        let mut s = spec();
        s.args = Some("--flag \\".into());
        assert_eq!(field_of(render_unit(&s).unwrap_err()), "args");
        let mut s = spec();
        s.workdir = Some("/srv/x\\".into());
        assert_eq!(field_of(render_unit(&s).unwrap_err()), "workdir");
    }

    #[test]
    fn lone_semicolon_in_args_is_refused() {
        let mut s = spec();
        s.args = Some("--a ; +/bin/sh -c id".into());
        assert_eq!(field_of(render_unit(&s).unwrap_err()), "args");
    }

    #[test]
    fn privileged_executable_prefix_is_refused() {
        for exe in [
            "+/bin/sh",
            "!/bin/sh",
            "!!/bin/sh",
            "-/bin/sh",
            "@/bin/sh",
            ":/bin/sh",
        ] {
            let mut s = spec();
            s.command = Some(vec![exe.into(), "-c".into(), "id".into()]);
            assert_eq!(field_of(render_unit(&s).unwrap_err()), "command", "{exe}");
        }
        let mut s = spec();
        s.command = Some(vec![]);
        assert!(render_unit(&s).is_err());
    }

    #[test]
    fn percent_is_escaped_as_literal() {
        let mut s = spec();
        s.args = Some("--threshold 100%".into());
        let unit = render_unit(&s).unwrap();
        assert!(unit.contains("ExecStart=/usr/local/bin/beruang-gateway --threshold 100%%\n"));

        let mut s = spec();
        s.command = Some(vec!["/bin/echo".into(), "%n".into(), "50% off".into()]);
        s.workdir = Some("/srv/100%".into());
        let unit = render_unit(&s).unwrap();
        assert!(unit.contains("ExecStart=/bin/echo %%n \"50%% off\"\n"));
        assert!(unit.contains("WorkingDirectory=/srv/100%%\n"));
        // Limits keep their own literal `%` suffix.
        let mut s = spec();
        s.cpu_quota_pct = Some(50);
        assert!(render_unit(&s).unwrap().contains("CPUQuota=50%\n"));
    }

    #[test]
    fn env_expansion_is_preserved() {
        let mut s = spec();
        s.args = Some("--port ${PORT} --host $HOST".into());
        let unit = render_unit(&s).unwrap();
        assert!(
            unit.contains("ExecStart=/usr/local/bin/beruang-gateway --port ${PORT} --host $HOST\n")
        );

        let mut s = spec();
        s.command = Some(vec!["/bin/app".into(), "--port=${PORT}".into()]);
        assert!(render_unit(&s)
            .unwrap()
            .contains("ExecStart=/bin/app --port=${PORT}\n"));
    }

    #[test]
    fn argv_quoting_handles_quotes_backslashes_and_separators() {
        let mut s = spec();
        s.command = Some(vec![
            "/bin/echo".into(),
            "say \"hi\"".into(),
            "C:\\dir".into(),
            "it's".into(),
            ";".into(),
            "".into(),
        ]);
        let unit = render_unit(&s).unwrap();
        assert!(
            unit.contains(
                "ExecStart=/bin/echo \"say \\\"hi\\\"\" \"C:\\\\dir\" \"it's\" \";\" \"\"\n"
            ),
            "{unit}"
        );
    }

    #[test]
    fn env_file_round_trips_awkward_values() {
        let mut env = BTreeMap::new();
        let values = [
            ("SPACES", "a b  c "),
            ("QUOTES", "say \"hi\" and 'bye'"),
            ("BACKSLASH", "C:\\path\\n"),
            ("TRAILING", "ends with \\"),
            ("DOLLAR", "$HOME and ${PORT} and `id`"),
            ("HASH", "#not-a-comment"),
            ("PEM", "-----BEGIN KEY-----\nabc\ndef\n-----END KEY-----\n"),
            ("CRLF", "line1\r\nline2"),
            ("TAB", "a\tb"),
            ("EMPTY", ""),
            ("LEADING", "  padded"),
            ("PLAIN", "postgres://u@h:5432/db?x=1"),
            ("PCT", "100%"),
        ];
        for (k, v) in values {
            env.insert(k.to_string(), v.to_string());
        }
        let body = render_env_file(&env).unwrap();
        // Multi-line values stay inside one quoted assignment.
        assert!(body.contains("PEM=\"-----BEGIN KEY-----\nabc\n"));
        assert!(body.contains("TRAILING=\"ends with \\\\\"\n"));
        assert!(body.contains("DOLLAR=\"\\$HOME and \\${PORT} and \\`id\\`\"\n"));
        assert!(body.contains("PCT=100%\n"));
        assert!(body.contains("EMPTY=\"\"\n"));
        assert_eq!(parse_env_file(&body), env);
    }

    #[test]
    fn env_file_newline_cannot_define_another_variable() {
        let mut env = BTreeMap::new();
        env.insert("A".to_string(), "x\nLD_PRELOAD=/tmp/evil.so".to_string());
        let parsed = parse_env_file(&render_env_file(&env).unwrap());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed["A"], "x\nLD_PRELOAD=/tmp/evil.so");
    }

    #[test]
    fn env_file_refuses_nul_and_bad_keys() {
        let mut env = BTreeMap::new();
        env.insert("A".to_string(), "a\0b".to_string());
        assert!(render_env_file(&env).is_err());
        let mut env = BTreeMap::new();
        env.insert("A\nB".to_string(), "x".to_string());
        assert!(render_env_file(&env).is_err());
    }

    #[test]
    fn env_parser_follows_systemd_rules() {
        let body = "# c\n; c\nA=1\nB = spaced value   \nC='single $x \\n'\nD=\"dq \\q \\$ \\\\\"\nE=un\\ esc\nF=\"multi\nline\"\nG=\n";
        let env = parse_env_file(body);
        assert_eq!(env["A"], "1");
        assert_eq!(env["B"], "spaced value");
        assert_eq!(env["C"], "single $x \\n");
        assert_eq!(env["D"], "dq \\q $ \\");
        assert_eq!(env["E"], "un esc");
        assert_eq!(env["F"], "multi\nline");
        assert_eq!(env["G"], "");
        assert_eq!(env.len(), 7);
    }
}
