//! SSH bootstrap: install and start the turaes agent on a fresh node.
//!
//! The control plane pushes its own binary, writes `/etc/turaes/agent.env` +
//! `turaes-agent.service`, and starts the unit. Uses the system `ssh`/`scp`
//! with a temporary private key (0600).

use std::ffi::OsString;
use std::path::Path;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use turaes_core::{Error, Result};

/// The systemd unit installed on the node.
pub const AGENT_UNIT: &str = "[Unit]\n\
Description=turaes agent (control-plane managed)\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
EnvironmentFile=/etc/turaes/agent.env\n\
ExecStart=/usr/local/bin/turaes agent\n\
Restart=always\n\
RestartSec=5\n\
\n\
[Install]\n\
WantedBy=multi-user.target\n";

/// Everything needed to bootstrap a node.
#[derive(Debug, Clone)]
pub struct BootstrapPlan {
    /// SSH host.
    pub host: String,
    /// SSH port.
    pub port: u16,
    /// SSH user.
    pub user: String,
    /// SSH private key (PEM, decrypted).
    pub key_pem: String,
    /// Node name (agent identity).
    pub name: String,
    /// Node address advertised to the control plane.
    pub address: String,
    /// Control-plane gRPC URL, e.g. `http://10.0.0.2:9443`.
    pub control_url: String,
    /// Control-plane HTTP URL, e.g. `http://10.0.0.2:8787`.
    pub http_url: String,
    /// Shared join token.
    pub token: String,
}

impl BootstrapPlan {
    /// The `agent.env` written on the node.
    pub fn env_file(&self) -> String {
        format!(
            "TURAES_CONTROL_URL={}\n\
             TURAES_CONTROL_HTTP={}\n\
             TURAES_AGENT_TOKEN={}\n\
             TURAES_AGENT_NAME={}\n\
             TURAES_AGENT_ADDRESS={}\n\
             TURAES_RUNTIME_DRIVER=systemd\n\
             TURAES_LOG=info\n",
            self.control_url, self.http_url, self.token, self.name, self.address
        )
    }

    /// Re-check every value that reaches the ssh/scp argv or the remote
    /// script. The API validates on write, but rows can predate that (or be
    /// written by other paths), so the bootstrap refuses to trust them.
    pub fn validate(&self) -> Result<()> {
        validate_host("ssh host", &self.host)?;
        validate_ssh_user(&self.user)?;
        validate_server_name(&self.name)?;
        validate_host("address", &self.address)?;
        for (what, value) in [
            ("control url", &self.control_url),
            ("http url", &self.http_url),
            ("join token", &self.token),
        ] {
            if value.is_empty() || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(Error::BadRequest(format!(
                    "{what} must be non-empty with no whitespace or control characters"
                )));
            }
        }
        Ok(())
    }

    /// The remote install script. Errors if a heredoc payload could close
    /// its heredoc early (which would turn the rest into shell commands).
    ///
    /// `restart`, not `enable --now`: on a re-bootstrap the agent is already
    /// running, and `--now` would leave the old process up with the old binary
    /// and a token the control plane has just unbound.
    pub fn script(&self) -> Result<String> {
        let env = self.env_file();
        ensure_heredoc_safe(&env, ENV_EOF)?;
        ensure_heredoc_safe(AGENT_UNIT, UNIT_EOF)?;
        Ok(format!(
            "set -e\n\
             install -m 0755 /tmp/turaes-agent-bin /usr/local/bin/turaes\n\
             rm -f /tmp/turaes-agent-bin\n\
             mkdir -p /etc/turaes\n\
             umask 077\n\
             cat > /etc/turaes/agent.env <<'{ENV_EOF}'\n{env}{ENV_EOF}\n\
             chmod 0600 /etc/turaes/agent.env\n\
             umask 022\n\
             cat > /etc/systemd/system/turaes-agent.service <<'{UNIT_EOF}'\n{AGENT_UNIT}{UNIT_EOF}\n\
             systemctl daemon-reload\n\
             systemctl enable turaes-agent\n\
             systemctl restart turaes-agent\n\
             sleep 1\n\
             systemctl is-active turaes-agent\n"
        ))
    }

    /// `user@host` for scp, bracketing IPv6 literals so the `:path` suffix
    /// is unambiguous.
    fn scp_target(&self, path: &str) -> String {
        if self.host.contains(':') {
            format!("{}@[{}]:{path}", self.user, self.host)
        } else {
            format!("{}@{}:{path}", self.user, self.host)
        }
    }
}

const ENV_EOF: &str = "TURAES_ENV";
const UNIT_EOF: &str = "TURAES_UNIT";

fn ensure_heredoc_safe(payload: &str, terminator: &str) -> Result<()> {
    if payload.lines().any(|l| l.trim() == terminator) {
        return Err(Error::BadRequest(format!(
            "bootstrap payload contains the heredoc terminator {terminator}"
        )));
    }
    Ok(())
}

/// POSIX-portable login name: `[a-z_][a-z0-9_-]*`, at most 32 bytes.
pub fn validate_ssh_user(user: &str) -> Result<()> {
    let mut chars = user.chars();
    let ok = user.len() <= 32
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if ok {
        Ok(())
    } else {
        Err(Error::BadRequest(
            "ssh_user must match [a-z_][a-z0-9_-]* (max 32 characters)".into(),
        ))
    }
}

/// An IP literal or an RFC 1123 hostname. Rejects anything ssh could parse
/// as an option (leading '-') or that could break a shell line.
pub fn validate_host(what: &str, host: &str) -> Result<()> {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    let ok = !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    if ok {
        Ok(())
    } else {
        Err(Error::BadRequest(format!(
            "{what} must be a hostname or IP address"
        )))
    }
}

/// Server names are slugs: they become the agent identity and land in
/// `agent.env`, so keep them to `[a-z0-9-]`, max 64.
pub fn validate_server_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err(Error::BadRequest(
            "server name must be a lowercase slug of a-z, 0-9 and '-'".into(),
        ))
    }
}

/// Validate a server registration (API and CLI) before it is stored.
pub fn validate_server_input(
    name: &str,
    address: &str,
    ssh_host: Option<&str>,
    ssh_user: Option<&str>,
    ssh_port: Option<i64>,
) -> Result<()> {
    validate_server_name(name)?;
    validate_host("address", address)?;
    if let Some(host) = ssh_host.filter(|h| !h.is_empty()) {
        validate_host("ssh_host", host)?;
    }
    if let Some(user) = ssh_user.filter(|u| !u.is_empty()) {
        validate_ssh_user(user)?;
    }
    if let Some(port) = ssh_port {
        if !(1..=65535).contains(&port) {
            return Err(Error::BadRequest(
                "ssh_port must be between 1 and 65535".into(),
            ));
        }
    }
    Ok(())
}

/// Options shared by ssh and scp. The port flag differs (`-p` vs `-P`).
fn common_opts(key: &Path) -> Vec<OsString> {
    vec![
        "-i".into(),
        key.as_os_str().to_owned(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
    ]
}

/// ssh argv. The user goes through `-l` and `--` ends option parsing, so the
/// destination can never be read as an option even if validation regressed.
fn ssh_args(key: &Path, plan: &BootstrapPlan, remote_cmd: &str) -> Vec<OsString> {
    let mut args = common_opts(key);
    args.extend([
        "-p".into(),
        plan.port.to_string().into(),
        "-l".into(),
        plan.user.clone().into(),
        "--".into(),
        plan.host.clone().into(),
        remote_cmd.into(),
    ]);
    args
}

fn scp_args(key: &Path, exe: &Path, plan: &BootstrapPlan) -> Vec<OsString> {
    let mut args = common_opts(key);
    args.extend([
        "-P".into(),
        plan.port.to_string().into(),
        "--".into(),
        exe.as_os_str().to_owned(),
        plan.scp_target("/tmp/turaes-agent-bin").into(),
    ]);
    args
}

/// Run the bootstrap over SSH. Returns the remote stdout on success.
pub async fn run(plan: &BootstrapPlan) -> Result<String> {
    plan.validate()?;
    let script = plan.script()?;

    let key_path = std::env::temp_dir().join(format!("turaes-bootstrap-{}", uuid::Uuid::new_v4()));
    write_private_key(&key_path, &plan.key_pem)
        .await
        .map_err(|e| Error::Internal(format!("failed to write temp key: {e}")))?;

    let result = run_inner(plan, &key_path, &script).await;
    let _ = tokio::fs::remove_file(&key_path).await;
    result
}

/// Create the key file owner-only from the first syscall; write-then-chmod
/// leaves the private key readable by others in between.
async fn write_private_key(path: &Path, pem: &str) -> std::io::Result<()> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path).await?;
    file.write_all(pem.as_bytes()).await?;
    file.flush().await?;
    Ok(())
}

/// Warn when connecting to a host with no pinned key: `accept-new` trusts
/// pre-seeded `~/.ssh/known_hosts` entries, so operators can pin keys ahead
/// of time — but a first connection is pure TOFU and should be noticed.
fn warn_if_tofu(host: &str) {
    let known = std::process::Command::new(turaes_runtime::tools::SSH_KEYGEN)
        .arg("-F")
        .arg(host)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !known {
        tracing::warn!(
            host,
            "no pinned SSH host key found; trusting the presented key on first use (TOFU). \
             Pre-seed ~/.ssh/known_hosts to pin it"
        );
    }
}

async fn run_inner(plan: &BootstrapPlan, key_path: &Path, script: &str) -> Result<String> {
    let exe = std::env::current_exe()
        .map_err(|e| Error::Internal(format!("cannot locate own binary: {e}")))?;
    warn_if_tofu(&plan.host);

    // 1. Push the control-plane binary.
    let scp = Command::new(turaes_runtime::tools::SCP)
        .args(scp_args(key_path, &exe, plan))
        .output()
        .await
        .map_err(|e| Error::Internal(format!("failed to run scp: {e}")))?;
    if !scp.status.success() {
        return Err(Error::Internal(format!(
            "scp failed: {}",
            String::from_utf8_lossy(&scp.stderr).trim()
        )));
    }

    // 2. Install binary, write env + unit, start the service.
    let mut child = Command::new(turaes_runtime::tools::SSH)
        .args(ssh_args(key_path, plan, "bash -s"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| Error::Internal(format!("failed to run ssh: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .await
            .map_err(|e| Error::Internal(format!("failed to send script: {e}")))?;
        drop(stdin);
    }

    let output = child
        .wait_with_output()
        .await
        .map_err(|e| Error::Internal(format!("ssh wait failed: {e}")))?;
    if !output.status.success() {
        return Err(Error::Internal(format!(
            "remote setup failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> BootstrapPlan {
        BootstrapPlan {
            host: "10.0.0.9".into(),
            port: 22,
            user: "root".into(),
            key_pem: "KEY".into(),
            name: "worker-1".into(),
            address: "10.0.0.9".into(),
            control_url: "http://10.0.0.2:9443".into(),
            http_url: "http://10.0.0.2:8787".into(),
            token: "secret".into(),
        }
    }

    #[test]
    fn env_file_has_expected_keys() {
        let env = plan().env_file();
        assert!(env.contains("TURAES_CONTROL_URL=http://10.0.0.2:9443"));
        assert!(env.contains("TURAES_CONTROL_HTTP=http://10.0.0.2:8787"));
        assert!(env.contains("TURAES_AGENT_NAME=worker-1"));
        assert!(env.contains("TURAES_RUNTIME_DRIVER=systemd"));
    }

    #[test]
    fn ssh_user_validator() {
        for ok in ["root", "deploy", "_svc", "ops-user_2", &"a".repeat(32)] {
            assert!(validate_ssh_user(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-oProxyCommand=x",
            "Root",
            "1user",
            "user name",
            "user@host",
            "user\nx",
            &"a".repeat(33),
        ] {
            assert!(validate_ssh_user(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn host_validator() {
        for ok in [
            "10.0.0.9",
            "::1",
            "fe80::1",
            "node-1.internal",
            "Worker1.example.com",
        ] {
            assert!(validate_host("host", ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-oProxyCommand=touch /tmp/x",
            "host name",
            "host\nTURAES_ENV",
            "a..b",
            "-lead.example.com",
            "trail-.example.com",
            "x;rm -rf /",
            "user@host",
            &"a".repeat(64),
        ] {
            assert!(validate_host("host", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn server_name_validator() {
        for ok in ["worker-1", "w1", "edge"] {
            assert!(validate_server_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-w",
            "w-",
            "Worker",
            "w_1",
            "w 1",
            "w\nTURAES_ENV",
            "a.b",
        ] {
            assert!(validate_server_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn plan_validation_rejects_injected_values() {
        let mut p = plan();
        p.name = "x\nTURAES_ENV\ntouch /tmp/pwned".into();
        assert!(p.validate().is_err());

        let mut p = plan();
        p.token = "tok\nTURAES_ENV".into();
        assert!(p.validate().is_err());

        let mut p = plan();
        p.host = "-oProxyCommand=sh".into();
        assert!(p.validate().is_err());

        assert!(plan().validate().is_ok());
    }

    #[test]
    fn heredoc_terminator_in_payload_is_refused() {
        assert!(ensure_heredoc_safe("A=1\nTURAES_ENV\nB=2\n", ENV_EOF).is_err());
        assert!(ensure_heredoc_safe("A=TURAES_ENV\n", ENV_EOF).is_ok());
        // Bypassing validate() still cannot smuggle the terminator through.
        let mut p = plan();
        p.address = "TURAES_ENV".into();
        // `TURAES_AGENT_ADDRESS=TURAES_ENV` is not a terminator line.
        assert!(p.script().is_ok());
        p.token = "x\nTURAES_ENV".into();
        assert!(p.script().is_err());
    }

    #[test]
    fn script_closes_each_heredoc_once() {
        let script = plan().script().unwrap();
        assert_eq!(script.lines().filter(|l| *l == ENV_EOF).count(), 1);
        assert_eq!(script.lines().filter(|l| *l == UNIT_EOF).count(), 1);
        assert!(script.contains("<<'TURAES_ENV'\nTURAES_CONTROL_URL="));
        // A re-bootstrap must replace the running agent process.
        assert!(script.contains("systemctl restart turaes-agent\n"));
    }

    fn strs(args: Vec<OsString>) -> Vec<String> {
        args.into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn ssh_destination_follows_double_dash() {
        let key = Path::new("/tmp/key");
        let args = strs(ssh_args(key, &plan(), "bash -s"));
        let dd = args.iter().position(|a| a == "--").expect("-- present");
        assert_eq!(args[dd + 1], "10.0.0.9");
        assert_eq!(args[dd + 2], "bash -s");
        let l = args.iter().position(|a| a == "-l").unwrap();
        assert_eq!(args[l + 1], "root");
        // Even a hostile host string stays a positional argument.
        let mut evil = plan();
        evil.host = "-oProxyCommand=sh".into();
        let args = strs(ssh_args(key, &evil, "bash -s"));
        let dd = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[dd + 1], "-oProxyCommand=sh");
        assert!(args[..dd].iter().all(|a| !a.contains("ProxyCommand")));
    }

    #[test]
    fn scp_destination_never_starts_with_dash() {
        let key = Path::new("/tmp/key");
        let exe = Path::new("/usr/local/bin/turaes");
        let args = strs(scp_args(key, exe, &plan()));
        let dd = args.iter().position(|a| a == "--").expect("-- present");
        assert_eq!(args[dd + 1], "/usr/local/bin/turaes");
        assert_eq!(args[dd + 2], "root@10.0.0.9:/tmp/turaes-agent-bin");
        assert!(!args[dd + 2].starts_with('-'));

        let mut v6 = plan();
        v6.host = "fe80::1".into();
        let args = strs(scp_args(key, exe, &v6));
        assert_eq!(args.last().unwrap(), "root@[fe80::1]:/tmp/turaes-agent-bin");
    }

    #[tokio::test]
    async fn temp_key_is_owner_only_from_creation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        write_private_key(&path, "PEM").await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "PEM");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // create_new: never follows or reuses a pre-planted file.
        assert!(write_private_key(&path, "PEM").await.is_err());
    }

    #[test]
    fn unit_runs_agent_with_env_file() {
        assert!(AGENT_UNIT.contains("EnvironmentFile=/etc/turaes/agent.env"));
        assert!(AGENT_UNIT.contains("ExecStart=/usr/local/bin/turaes agent"));
    }
}
