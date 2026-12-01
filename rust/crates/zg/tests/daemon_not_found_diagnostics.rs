//! Business-level checks for daemon-not-found diagnostics (#101): when the
//! CLI cannot find or reach the resident daemon, the operator-facing output
//! must name the home that was consulted, the lock path that was checked, and
//! the URL that was probed, so a home mismatch with a service-managed
//! deployment is immediately visible.

use std::process::Command;

use tempfile::TempDir;

fn binary() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_zg"))
}

#[test]
fn server_status_names_home_lock_and_url_when_stopped() {
    let home = TempDir::new().expect("isolated daemon home");
    let output = Command::new(binary())
        .args(["--server", "status", "--home"])
        .arg(home.path())
        .output()
        .expect("server status runs");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Server: stopped"),
        "unexpected status output: {stdout}"
    );
    assert!(
        stdout.contains(&format!("Home: {}", home.path().display())),
        "the consulted home must be named: {stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "Lock: {} (not found)",
            home.path().join("daemon").join("instance.lock").display()
        )),
        "the lock path checked must be named: {stdout}"
    );
    assert!(
        stdout.contains("Probed URL: none (no daemon instance record at the lock path)"),
        "an absent probe target must be stated explicitly: {stdout}"
    );
}

#[test]
fn index_mode_server_failure_names_home_lock_and_url() {
    let home = TempDir::new().expect("isolated daemon home");
    let root = TempDir::new().expect("empty workspace root");
    let output = Command::new(binary())
        .args(["--index", "--mode", "server", "--home"])
        .arg(home.path())
        .arg(root.path())
        .output()
        .expect("index run executes");
    assert!(
        !output.status.success(),
        "indexing in server mode without a daemon must fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("resident daemon is not ready"),
        "unexpected failure: {stderr}"
    );
    assert!(
        stderr.contains(&format!("home: {}", home.path().display())),
        "the consulted home must be named: {stderr}"
    );
    assert!(
        stderr.contains(
            home.path()
                .join("daemon")
                .join("instance.lock")
                .to_string_lossy()
                .as_ref()
        ),
        "the lock path checked must be named: {stderr}"
    );
    assert!(
        stderr.contains("none (no daemon instance record at the lock path"),
        "an absent probe target must be stated explicitly: {stderr}"
    );
}
