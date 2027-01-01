//! Service-account ownership: decide whether an existing system account was
//! created by turaes for a given app before the app is allowed to run as it.
//!
//! Kept free of I/O (except the directory probe) so the decision is unit
//! tested without root or a real passwd database.

use std::path::Path;

use crate::runtime::AppSpec;

/// GECOS marker written on accounts turaes creates (`useradd --comment`).
pub fn owner_marker(spec: &AppSpec) -> String {
    format!("turaes app {}", spec.name)
}

/// The fields of one `getent passwd` line that the ownership check reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswdEntry {
    /// Login name.
    pub name: String,
    /// Numeric uid.
    pub uid: u32,
    /// GECOS / comment field.
    pub gecos: String,
    /// Home directory.
    pub home: String,
}

impl PasswdEntry {
    /// Parse `name:pw:uid:gid:gecos:home:shell`.
    pub fn parse(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.trim_end_matches(['\n', '\r']).split(':').collect();
        if fields.len() != 7 {
            return None;
        }
        Some(Self {
            name: fields[0].to_string(),
            uid: fields[2].parse().ok()?,
            gecos: fields[4].to_string(),
            home: fields[5].to_string(),
        })
    }
}

/// Whether an existing account may run this app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    /// Created by turaes for this app; safe to reuse.
    Managed,
    /// Anything else; the deploy must refuse.
    Foreign,
}

/// Decide whether an existing account belongs to this app.
///
/// Current turaes stamps the GECOS marker. Older releases set only
/// `--home-dir {state_dir}` and left GECOS empty, so that exact shape is also
/// accepted. Distro accounts that happen to live in `/var/lib/<name>`
/// (`landscape`, `colord`) carry a GECOS description and stay foreign.
pub fn user_ownership(entry: &PasswdEntry, spec: &AppSpec) -> Ownership {
    if entry.uid == 0 {
        return Ownership::Foreign;
    }
    let marked = entry.gecos == owner_marker(spec);
    let legacy = entry.gecos.is_empty() && entry.home == spec.state_dir;
    if marked || legacy {
        Ownership::Managed
    } else {
        Ownership::Foreign
    }
}

pub(crate) fn dir_has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str) -> AppSpec {
        AppSpec {
            name: name.into(),
            slot: None,
            binary_path: format!("/tmp/{name}"),
            installed_path: format!("/var/lib/turaes/bin/{name}"),
            args: None,
            port: 8000,
            state_dir: format!("/var/lib/{name}"),
            env_file: None,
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

    fn entry(line: &str) -> PasswdEntry {
        PasswdEntry::parse(line).expect("valid passwd line")
    }

    #[test]
    fn parses_getent_line() {
        let e = entry("beruang:x:998:998:turaes app beruang:/var/lib/beruang:/usr/sbin/nologin\n");
        assert_eq!(e.name, "beruang");
        assert_eq!(e.uid, 998);
        assert_eq!(e.gecos, "turaes app beruang");
        assert_eq!(e.home, "/var/lib/beruang");
    }

    #[test]
    fn rejects_malformed_lines() {
        assert!(PasswdEntry::parse("").is_none());
        assert!(PasswdEntry::parse("root:x:0:0:root:/root").is_none());
        assert!(PasswdEntry::parse("root:x:zero:0:root:/root:/bin/bash").is_none());
    }

    #[test]
    fn marker_gecos_is_managed() {
        let e = entry("beruang:x:998:998:turaes app beruang:/somewhere/else:/usr/sbin/nologin");
        assert_eq!(user_ownership(&e, &spec("beruang")), Ownership::Managed);
    }

    #[test]
    fn legacy_account_with_state_home_is_managed() {
        // Shape written by turaes before the GECOS marker existed.
        let e = entry("beruang:x:998:998::/var/lib/beruang:/usr/sbin/nologin");
        assert_eq!(user_ownership(&e, &spec("beruang")), Ownership::Managed);
    }

    #[test]
    fn root_is_foreign() {
        let e = entry("root:x:0:0:root:/root:/bin/bash");
        assert_eq!(user_ownership(&e, &spec("root")), Ownership::Foreign);
    }

    #[test]
    fn uid_zero_is_foreign_even_when_marked() {
        let e = entry("toor:x:0:0:turaes app toor:/var/lib/toor:/bin/sh");
        assert_eq!(user_ownership(&e, &spec("toor")), Ownership::Foreign);
    }

    #[test]
    fn distro_accounts_are_foreign() {
        for line in [
            "postgres:x:114:120:PostgreSQL administrator,,,:/var/lib/postgresql:/bin/bash",
            "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin",
            "sshd:x:105:65534::/run/sshd:/usr/sbin/nologin",
            // Home matches the state dir, but the distro set a description.
            "colord:x:112:118:colord colour management daemon,,,:/var/lib/colord:/usr/sbin/nologin",
        ] {
            let e = entry(line);
            assert_eq!(
                user_ownership(&e, &spec(&e.name)),
                Ownership::Foreign,
                "{line}"
            );
        }
    }

    #[test]
    fn marker_for_another_app_is_foreign() {
        let e = entry("shared:x:998:998:turaes app other:/var/lib/other:/usr/sbin/nologin");
        assert_eq!(user_ownership(&e, &spec("shared")), Ownership::Foreign);
    }

    #[test]
    fn populated_dir_detection() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!dir_has_entries(dir.path()));
        assert!(!dir_has_entries(&dir.path().join("missing")));
        std::fs::write(dir.path().join("f"), "x").unwrap();
        assert!(dir_has_entries(dir.path()));
    }
}
