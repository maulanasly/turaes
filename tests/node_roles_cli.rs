//! Agents and edges hold no dashboard settings, so a release build must not
//! demand a JWT secret or sign-in allowlist from them. The gates only exist in
//! release builds: run with `cargo test --release` to exercise them.

use std::process::Command;

#[test]
fn agent_starts_without_dashboard_settings() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_turaes"))
        .args(["agent", "--token", "t", "--name", "w1"])
        .args([
            "--control",
            "http://127.0.0.1:1",
            "--http",
            "http://127.0.0.1:1",
        ])
        .env_clear()
        .current_dir(dir.path())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    // Nothing listens there: getting as far as the connection is the point.
    assert!(!out.status.success());
    assert!(
        !err.contains("jwt_secret") && !err.contains("allowed_github_ids"),
        "{err}"
    );
}
