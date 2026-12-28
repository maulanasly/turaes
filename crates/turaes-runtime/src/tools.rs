//! Absolute paths for every system tool turaes executes.
//!
//! The control plane runs as root, and app binaries used to be installed into a
//! `PATH` directory (`/usr/local/bin`, which precedes `/usr/bin`). A bare
//! `Command::new("systemctl")` would then resolve to whatever an app named
//! `systemctl` had installed. Absolute paths remove `PATH` from the trust
//! chain entirely, regardless of where `runtime.bin_dir` points.
//!
//! Paths target the supported hosts (Ubuntu 22.04+, Debian 12+), which are
//! all merged-`/usr`. Tools that also run on macOS dev boxes (`kill`, `df`,
//! `tail`, `openssl`, `ssh`) use locations that exist on both.

/// systemd service manager.
pub const SYSTEMCTL: &str = "/usr/bin/systemctl";
/// systemd journal reader.
pub const JOURNALCTL: &str = "/usr/bin/journalctl";
/// shadow-utils account creation.
pub const USERADD: &str = "/usr/sbin/useradd";
/// NSS lookups (`getent passwd <user>`).
pub const GETENT: &str = "/usr/bin/getent";
/// File ownership changes.
pub const CHOWN: &str = "/usr/bin/chown";
/// Signals for the embedded supervisor (`/bin` exists on macOS and Linux).
pub const KILL: &str = "/bin/kill";
/// Disk usage for `turaes doctor`.
pub const DF: &str = "/bin/df";
/// Log tailing for `proc` apps.
pub const TAIL: &str = "/usr/bin/tail";
/// Certificate inspection for `turaes doctor`.
pub const OPENSSL: &str = "/usr/bin/openssl";
/// Node bootstrap transport.
pub const SSH: &str = "/usr/bin/ssh";
/// Node bootstrap file copy.
pub const SCP: &str = "/usr/bin/scp";
/// Known-hosts maintenance for node bootstrap.
pub const SSH_KEYGEN: &str = "/usr/bin/ssh-keygen";

/// Every tool path, for tests and diagnostics.
pub const ALL: &[&str] = &[
    SYSTEMCTL, JOURNALCTL, USERADD, GETENT, CHOWN, KILL, DF, TAIL, OPENSSL, SSH, SCP, SSH_KEYGEN,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_path_is_absolute() {
        for tool in ALL {
            assert!(
                std::path::Path::new(tool).is_absolute(),
                "{tool} must be absolute"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn portable_tools_exist_on_dev_hosts() {
        // kill/tail back the proc runtime, which also runs on macOS dev boxes.
        for tool in [KILL, TAIL] {
            assert!(std::path::Path::new(tool).exists(), "{tool} is missing");
        }
    }
}
