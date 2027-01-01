//! Guards for user-supplied strings that end up inside generated systemd
//! units and environment files.
//!
//! systemd ends a directive at a raw newline even inside quotes, joins a line
//! ending in `\` with the next one, and treats leading `+ ! - @ : |` on an
//! `ExecStart=` executable as privilege/behavior modifiers. Any of those lets
//! an app field smuggle directives (or root execution) into the unit, so the
//! API, the manifest and the renderer all run these checks.

use crate::error::{Error, Result};

/// Characters systemd strips off the front of an `ExecStart=` executable and
/// interprets as modifiers (`+` = full privileges, `!` = skip `User=`, ...).
pub const EXEC_PREFIXES: &[char] = &['+', '!', '-', '@', ':', '|'];

fn invalid(field: &str, detail: impl Into<String>) -> Error {
    Error::FieldValidation {
        field: field.into(),
        detail: detail.into(),
    }
}

/// Reject ASCII control characters (0x00-0x1F, 0x7F): newline, carriage
/// return, tab, NUL and friends.
pub fn reject_control_chars(field: &str, value: &str) -> Result<()> {
    if value.chars().any(|c| c.is_ascii_control()) {
        return Err(invalid(
            field,
            "must not contain control characters (newline, carriage return, tab, NUL)",
        ));
    }
    Ok(())
}

/// A raw directive value (`WorkingDirectory=`, flat `ExecStart=` args): no
/// control characters and no trailing backslash, which systemd would read as
/// a line continuation swallowing the next directive.
pub fn check_directive_value(field: &str, value: &str) -> Result<()> {
    reject_control_chars(field, value)?;
    if value.trim_end().ends_with('\\') {
        return Err(invalid(field, "must not end with a backslash"));
    }
    Ok(())
}

/// Flat `args` appended verbatim to `ExecStart=`. On top of the directive
/// rules, a lone `;` token would start a second command line whose executable
/// could carry a privilege prefix; `\;` passes a literal semicolon instead.
pub fn check_exec_args(field: &str, value: &str) -> Result<()> {
    check_directive_value(field, value)?;
    if value.split_whitespace().any(|token| token == ";") {
        return Err(invalid(
            field,
            "must not contain a lone ';' (systemd command separator); write '\\;' for a literal semicolon",
        ));
    }
    Ok(())
}

/// The executable of an argv `command` (`command[0]`).
pub fn check_executable(field: &str, value: &str) -> Result<()> {
    reject_control_chars(field, value)?;
    if value.starts_with(EXEC_PREFIXES) {
        return Err(invalid(
            field,
            "the executable must not start with '+', '!', '-', '@', ':' or '|' (systemd privilege prefixes); use a path like /usr/bin/app",
        ));
    }
    Ok(())
}

/// Every element of an argv `command`: control characters are rejected in all
/// of them, and `command[0]` must also be a plain executable.
pub fn check_command(field: &str, argv: &[String]) -> Result<()> {
    if let Some(first) = argv.first() {
        check_executable(field, first)?;
    }
    for arg in argv {
        reject_control_chars(field, arg)?;
    }
    Ok(())
}

/// Environment values are written double-quoted, so newlines, quotes and
/// backslashes survive. Only NUL is impossible: systemd stops reading the
/// file at the first NUL byte, silently dropping every later variable.
pub fn check_env_value(field: &str, value: &str) -> Result<()> {
    if value.contains('\0') {
        return Err(invalid(field, "must not contain a NUL character"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_rejected() {
        for bad in ["a\nb", "a\rb", "a\tb", "a\0b", "a\x1bb", "a\x7fb"] {
            assert!(reject_control_chars("args", bad).is_err(), "{bad:?}");
        }
        reject_control_chars("args", "--port ${PORT} 100%").unwrap();
    }

    #[test]
    fn directive_values_cannot_continue_lines() {
        assert!(check_directive_value("workdir", "/srv/app\\").is_err());
        assert!(check_directive_value("workdir", "/srv/app\\ ").is_err());
        check_directive_value("workdir", "/srv/a\\b").unwrap();
    }

    #[test]
    fn args_reject_lone_semicolon() {
        assert!(check_exec_args("args", "x ; +/bin/sh").is_err());
        check_exec_args("args", "-exec rm {} \\;").unwrap();
        check_exec_args("args", "a;b").unwrap();
    }

    #[test]
    fn executable_rejects_systemd_prefixes() {
        for bad in [
            "+/bin/sh",
            "!/bin/sh",
            "!!/bin/sh",
            "-/bin/sh",
            "@/bin/sh",
            ":/bin/sh",
            "|sh",
        ] {
            assert!(check_executable("command", bad).is_err(), "{bad}");
        }
        check_executable("command", "/usr/bin/python3").unwrap();
        check_executable("command", "python3").unwrap();
    }

    #[test]
    fn command_checks_every_element() {
        let argv = vec!["/bin/echo".to_string(), "x\nUser=root".to_string()];
        assert!(check_command("command", &argv).is_err());
        let argv = vec!["/bin/echo".to_string(), "-n".to_string()];
        check_command("command", &argv).unwrap();
    }

    #[test]
    fn env_values_only_reject_nul() {
        check_env_value("value", "line1\nline2 \"q\" \\ $HOME").unwrap();
        assert!(check_env_value("value", "a\0b").is_err());
    }
}
