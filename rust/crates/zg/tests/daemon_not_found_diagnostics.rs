//! Business-level checks for daemon-not-found diagnostics (#101): when the
//! CLI cannot find or reach the resident daemon, the operator-facing output
//! must name the home that was consulted, the lock path that was checked, and
//! the URL that was probed, so a home mismatch with a service-managed
//! deployment is immediately visible.

use std::{
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

use tempfile::TempDir;

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_zg"))
}

/// Reproduces the #101 deployment mismatch: a live daemon answers on its URL
/// for its own home, while this client consults a different home whose lock
/// path has no record. Both status and index must report the consulted home,
/// lock path, and absent probe target — not the live daemon's facts.
#[test]
fn diagnostics_name_the_consulted_home_even_when_a_daemon_answers_elsewhere() {
    let daemon_home = TempDir::new().expect("daemon home");
    let client_home = TempDir::new().expect("client home with no daemon record");

    // Reserve a port, start the daemon on it, and wait for readiness.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve a port");
    let port = listener.local_addr().expect("port").port();
    drop(listener);
    let listen = format!("127.0.0.1:{port}");
    struct Daemon<'a> {
        binary: PathBuf,
        home: &'a std::path::Path,
    }
    impl Drop for Daemon<'_> {
        fn drop(&mut self) {
            let _ = Command::new(&self.binary)
                .args(["--server", "off", "--home"])
                .arg(self.home)
                .output();
        }
    }
    let daemon = Daemon {
        binary: binary(),
        home: daemon_home.path(),
    };
    let started = Command::new(binary())
        .args(["--server", "on", "--listen", &listen, "--home"])
        .arg(daemon_home.path())
        .output()
        .expect("daemon starts");
    assert!(
        started.status.success(),
        "daemon start failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let ready = Command::new(binary())
            .args(["--server", "status", "--check-ready", "--home"])
            .arg(daemon_home.path())
            .output()
            .expect("daemon readiness probe");
        if ready.status.success() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "daemon never became ready: {}",
            String::from_utf8_lossy(&ready.stderr)
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // A daemon is now live and answering on `listen`, but the client consults
    // a different home: status must report stopped for the consulted home.
    let status = Command::new(binary())
        .args(["--server", "status", "--home"])
        .arg(client_home.path())
        .output()
        .expect("client status runs");
    assert!(status.status.success());
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("Server: stopped"),
        "the consulted home has no daemon: {stdout}"
    );
    assert!(
        stdout.contains(&format!("Home: {}", client_home.path().display())),
        "the consulted home must be named, not the daemon's: {stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "Lock: {} (not found)",
            client_home
                .path()
                .join("daemon")
                .join("instance.lock")
                .display()
        )),
        "the consulted lock path must be named: {stdout}"
    );
    assert!(
        !stdout.contains(&listen),
        "a daemon answering elsewhere must not be reported as this home's: {stdout}"
    );

    // Indexing in server mode must fail naming the consulted home, even
    // though a daemon answers on the documented URL.
    let root = TempDir::new().expect("empty workspace root");
    let index = Command::new(binary())
        .args(["--index", "--mode", "server", "--home"])
        .arg(client_home.path())
        .arg(root.path())
        .output()
        .expect("index run executes");
    assert!(
        !index.status.success(),
        "indexing must not silently use the other home's daemon"
    );
    let stderr = String::from_utf8_lossy(&index.stderr);
    assert!(
        stderr.contains(&format!("home: {}", client_home.path().display())),
        "the consulted home must be named: {stderr}"
    );
    assert!(
        stderr.contains(
            &client_home
                .path()
                .join("daemon")
                .join("instance.lock")
                .display()
                .to_string()
        ),
        "the consulted lock path must be named: {stderr}"
    );
    drop(daemon);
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
