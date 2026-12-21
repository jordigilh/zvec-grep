//! Daemon lifecycle and loopback HTTP host.
//!
//! The daemon owns one reusable `ZvecGrep` instance. It exposes the selected agent or
//! full MCP toolset at `/mcp`, a health probe, a local shutdown endpoint, and a
//! concurrency-safe stdio bootstrap proxy.

mod authentication;
mod controller;
mod request_log;
pub use authentication::resolve_token;
mod http_client;
mod job_scheduler;
mod mcp_sessions;
pub mod rolling_log;
mod runtime;
mod stdio;
mod workspace_runtime;

use std::{
    fmt,
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

pub use controller::{
    DaemonInstanceRecord, DaemonStatus, start_server, stop_server, stop_server_with_token,
};
pub use stdio::run_stdio_bridge;
use thiserror::Error;
use zg_engine::ErrorReport;
use zg_engine::ZvecGrep;
pub use zg_transport_mcp::McpToolset;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:7999";
const WATCHER_IDLE_TIMEOUT_SECONDS_ENV: &str = "ZVEC_GREP_WATCHER_IDLE_TIMEOUT_SECONDS";
const MAX_TIMER_DELAY_SECONDS: u64 = 2_147_483_647 / 1_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListenAddress {
    value: String,
    socket: SocketAddr,
}

impl ListenAddress {
    #[must_use]
    pub fn socket_addr(&self) -> SocketAddr {
        self.socket
    }

    #[must_use]
    pub fn server_url(&self) -> String {
        format!("http://{}/mcp", self.socket)
    }
}

impl Default for ListenAddress {
    fn default() -> Self {
        Self::from_str(DEFAULT_LISTEN).expect("the default daemon address must be valid")
    }
}

impl fmt::Display for ListenAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.value)
    }
}

impl FromStr for ListenAddress {
    type Err = DaemonError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        let normalized = value
            .split_once(':')
            .filter(|(host, _)| host.eq_ignore_ascii_case("localhost"))
            .map_or_else(|| value.to_owned(), |(_, port)| format!("127.0.0.1:{port}"));
        let socket = normalized
            .parse::<SocketAddr>()
            .map_err(|_| DaemonError::InvalidListen(value.to_owned()))?;
        if !socket.ip().is_loopback() || socket.port() == 0 {
            return Err(DaemonError::InvalidListen(value.to_owned()));
        }
        Ok(Self {
            value: socket.to_string(),
            socket,
        })
    }
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub listen: ListenAddress,
    pub home: PathBuf,
    /// None reuses an existing daemon profile and defaults new daemons to agent.
    pub mcp_toolset: Option<McpToolset>,
    pub token_file: Option<PathBuf>,
}

impl ServerConfig {
    #[must_use]
    pub const fn new(listen: ListenAddress, home: PathBuf) -> Self {
        Self {
            listen,
            home,
            mcp_toolset: None,
            token_file: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error(transparent)]
    Engine(#[from] zg_engine::EngineError),
    #[error("invalid daemon listen address {0:?}; expected a loopback host and non-zero port")]
    InvalidListen(String),
    #[error("cannot determine zvec-grep home; pass --home or set ZVEC_GREP_HOME")]
    MissingHome,
    #[error("cannot start the resident daemon: {message}")]
    StartupPreflight { message: String },
    #[error("zvec-grep server is already running with PID {pid}")]
    AlreadyRunning { pid: u32 },
    #[error(
        "legacy zvec-grep daemon (PID {pid}) has no daemonProtocolVersion and cannot serve this client; run `zg --server on` with the same --home to replace it"
    )]
    LegacyDaemon { pid: u32 },
    #[error(
        "zvec-grep daemon (PID {pid}) uses daemonProtocolVersion {actual}, but this client requires {expected}; use a compatible client or explicitly stop the daemon before restarting"
    )]
    ProtocolMismatch {
        pid: u32,
        actual: u32,
        expected: u32,
    },
    #[error("server shutdown request failed with HTTP {status}; daemon was not terminated")]
    ShutdownRejected { status: u16 },
    #[error(
        "zvec-grep server is already running with MCP toolset {active:?}; run `zg --server off` before changing toolsets"
    )]
    ToolsetMismatch { active: String },
    #[error("server address {0} is already in use")]
    AddressInUse(String),
    #[error("timed out waiting for zvec-grep server to {action}")]
    Timeout { action: &'static str },
    #[error("daemon process exited before becoming ready; see {log_path}")]
    ChildExited { log_path: PathBuf },
    #[error("refusing to stop the current process as a daemon")]
    RefuseCurrentProcess,
    #[error("zvec-grep server instance changed while stopping; refusing to signal PID {pid}")]
    InstanceChanged { pid: u32 },
    #[error(
        "cannot verify daemon process identity for PID {pid}: the OS start time does not match the instance record; refusing to stop the process"
    )]
    ProcessIdentityMismatch { pid: u32 },
    #[error(
        "cannot identify a unique healthy daemon at {address}; no shutdown request was sent\nhome: {home}\nlock path checked: {lock_path}\nprobed URL: {probed_url}"
    )]
    UnverifiedEndpoint {
        address: String,
        home: PathBuf,
        lock_path: PathBuf,
        probed_url: String,
    },
    #[error("invalid daemon instance record at {0}")]
    InvalidRecord(PathBuf),
    #[error(
        "ZVEC_GREP_WATCHER_IDLE_TIMEOUT_SECONDS must be an integer between 0 and 2147483; 0 disables idle watcher eviction"
    )]
    InvalidWatcherIdleTimeout,
    #[error("daemon I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("daemon state serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("daemon HTTP server failed: {0}")]
    Http(#[from] axum::Error),
    #[error("daemon MCP stdio bridge failed: {0}")]
    McpBridge(String),
    #[error(
        "resident daemon is not ready\nhome: {home}\nlock path checked: {lock_path}\nprobed URL: {probed_url}\nhint: verify --home or ZVEC_GREP_HOME matches the daemon deployment; a service-managed daemon (for example a launchd job) may use a different home"
    )]
    NotReady {
        home: PathBuf,
        lock_path: PathBuf,
        probed_url: String,
    },
    #[error("resident daemon request failed:\n{report}\nretryable: {retryable}")]
    Remote {
        report: Box<ErrorReport>,
        retryable: bool,
    },
}

/// Resolves the daemon home without changing process-global state.
///
/// # Errors
///
/// Returns [`DaemonError::MissingHome`] when neither an explicit value nor a
/// platform home environment variable is available.
pub fn resolve_home(explicit: Option<PathBuf>) -> Result<PathBuf, DaemonError> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(path) = std::env::var_os("ZVEC_GREP_HOME") {
        return Ok(PathBuf::from(path));
    }
    let user_home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    user_home
        .map(|path| PathBuf::from(path).join(".zvec-grep"))
        .ok_or(DaemonError::MissingHome)
}

/// Returns the path of the daemon instance lock consulted for a home.
///
/// Failure diagnostics name this path so a home mismatch between a client and
/// a service-managed daemon deployment is immediately visible.
#[must_use]
pub fn instance_lock_path(home: &std::path::Path) -> PathBuf {
    controller::instance_path(home)
}

/// Builds the not-ready diagnostic from the status that was just consulted.
fn not_ready_error(home: &std::path::Path, status: &DaemonStatus) -> DaemonError {
    let lock_path = instance_lock_path(home);
    let probed_url = status.server_url.clone().unwrap_or_else(|| {
        if lock_path.exists() {
            "none (daemon record exists at the lock path but no live daemon was identified)"
                .to_owned()
        } else {
            "none (no daemon instance record at the lock path)".to_owned()
        }
    });
    DaemonError::NotReady {
        home: home.to_owned(),
        lock_path,
        probed_url,
    }
}

/// Returns current daemon status for a home directory.
///
/// # Errors
///
/// Returns an I/O error when the instance record or health endpoint cannot be
/// inspected safely.
pub async fn server_status(home: &std::path::Path) -> Result<DaemonStatus, DaemonError> {
    controller::server_status(home).await
}

/// Executes one typed engine command through the resident daemon's local
/// administration endpoint. The command and reply are the same DTOs used by
/// direct mode, which keeps CLI behavior independent of the MCP tool profile.
///
/// # Errors
///
/// Returns [`DaemonError`] when the daemon is unavailable, the loopback HTTP
/// exchange fails, the reply is malformed, or the remote engine call fails.
pub async fn execute_command(
    home: &std::path::Path,
    command: zg_daemon_protocol::DaemonCommand,
) -> Result<zg_daemon_protocol::DaemonReply, DaemonError> {
    let status = server_status(home).await?;
    if !status.ready {
        return Err(not_ready_error(home, &status));
    }
    let mut url = status
        .server_url
        .clone()
        .ok_or_else(|| not_ready_error(home, &status))?;
    if let Some(prefix) = url.strip_suffix("/mcp") {
        url = format!("{prefix}/admin/execute");
    } else {
        return Err(DaemonError::McpBridge(
            "daemon published an invalid server URL".to_owned(),
        ));
    }
    let body = serde_json::to_vec(&command)?;
    let reply = http_client::post_json(&url, body).await?;
    match serde_json::from_slice::<zg_daemon_protocol::ExecutionResult>(&reply)? {
        zg_daemon_protocol::ExecutionResult::Success(reply) => Ok(reply),
        zg_daemon_protocol::ExecutionResult::Failure(error) => Err(DaemonError::Remote {
            report: Box::new(error.report),
            retryable: error.retryable,
        }),
    }
}

/// Executes an index operation while forwarding live progress snapshots.
/// # Errors
/// Returns connection, protocol, or indexing errors, including a truncated stream.
pub async fn index_with_progress(
    home: &std::path::Path,
    request: zg_engine::api::index::IndexOptions,
    reporter: &zg_engine::api::index::progress::IndexProgressReporter,
) -> Result<zg_engine::api::index::IndexResult, DaemonError> {
    let status = server_status(home).await?;
    if !status.ready {
        return Err(not_ready_error(home, &status));
    }
    let url = status
        .server_url
        .clone()
        .ok_or_else(|| not_ready_error(home, &status))?;
    let prefix = url
        .strip_suffix("/mcp")
        .ok_or_else(|| DaemonError::McpBridge("daemon published an invalid server URL".into()))?;
    let result = http_client::post_index_stream(
        &format!("{prefix}/admin/index"),
        serde_json::to_vec(&request)?,
        reporter,
    )
    .await?;
    match result {
        zg_daemon_protocol::ExecutionResult::Success(zg_daemon_protocol::DaemonReply::Index(
            result,
        )) => Ok(*result),
        zg_daemon_protocol::ExecutionResult::Success(_) => Err(DaemonError::McpBridge(
            "daemon returned a reply other than index".into(),
        )),
        zg_daemon_protocol::ExecutionResult::Failure(error) => Err(DaemonError::Remote {
            report: Box::new(error.report),
            retryable: error.retryable,
        }),
    }
}

fn configured_watcher_idle_timeout() -> Result<Option<Duration>, DaemonError> {
    configured_watcher_idle_timeout_value(std::env::var_os(WATCHER_IDLE_TIMEOUT_SECONDS_ENV))
}

fn configured_watcher_idle_timeout_value(
    configured: Option<std::ffi::OsString>,
) -> Result<Option<Duration>, DaemonError> {
    let Some(configured) = configured else {
        return Ok(Some(
            workspace_runtime::WorkspaceRuntimeManager::DEFAULT_IDLE_TTL,
        ));
    };
    let configured = configured
        .to_str()
        .ok_or(DaemonError::InvalidWatcherIdleTimeout)?
        .trim();
    if configured.is_empty() {
        return Ok(Some(
            workspace_runtime::WorkspaceRuntimeManager::DEFAULT_IDLE_TTL,
        ));
    }
    if !configured.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(DaemonError::InvalidWatcherIdleTimeout);
    }
    let seconds = configured
        .parse::<u64>()
        .map_err(|_| DaemonError::InvalidWatcherIdleTimeout)?;
    if seconds > MAX_TIMER_DELAY_SECONDS {
        return Err(DaemonError::InvalidWatcherIdleTimeout);
    }
    Ok((seconds != 0).then(|| Duration::from_secs(seconds)))
}

/// Runs the resident HTTP daemon until local shutdown or an OS termination
/// signal, then releases its instance record.
///
/// # Errors
///
/// Returns lifecycle, bind, state-file, or HTTP server errors.
pub async fn run_server(config: ServerConfig, engine: Arc<ZvecGrep>) -> Result<(), DaemonError> {
    runtime::run_server(config, engine, |_| Ok(())).await
}

/// Runs the daemon and initializes its logging after acquiring the instance record.
///
/// # Errors
///
/// Returns lifecycle, logging, bind, state-file, or HTTP server errors.
pub async fn run_server_with_logging(
    config: ServerConfig,
    engine: Arc<ZvecGrep>,
    init_logging: impl FnOnce(&Path) -> Result<(), DaemonError>,
) -> Result<(), DaemonError> {
    runtime::run_server(config, engine, init_logging).await
}

#[must_use]
pub const fn default_stop_timeout() -> Duration {
    Duration::from_secs(30)
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, str::FromStr, time::Duration};

    use super::{
        ListenAddress, configured_watcher_idle_timeout_value,
        workspace_runtime::WorkspaceRuntimeManager,
    };

    fn daemon_record_json(url: &str, listen: &str) -> serde_json::Value {
        serde_json::json!({
            "pid": std::process::id(),
            "hostname": sysinfo::System::host_name().unwrap_or_default(),
            "instanceToken": uuid::Uuid::new_v4(),
            "startedAt": 1_u64,
            "updatedAt": 1_u64,
            "serverUrl": url,
            "listen": listen,
            "ready": true,
            "mcpToolset": "full",
            "daemonProtocolVersion": 1,
        })
    }

    #[tokio::test]
    async fn not_ready_error_names_home_lock_and_url_without_a_record() {
        let home = tempfile::tempdir().expect("temp home");
        let error = super::execute_command(
            home.path(),
            zg_daemon_protocol::DaemonCommand::Info(zg_engine::api::info::InfoOptions::default()),
        )
        .await
        .expect_err("no daemon is running for an empty home");
        let message = error.to_string();
        assert!(message.contains("resident daemon is not ready"));
        assert!(
            message.contains(&format!("home: {}", home.path().display())),
            "the consulted home must be named: {message}"
        );
        let lock = super::instance_lock_path(home.path());
        assert!(
            message.contains(lock.to_string_lossy().as_ref()),
            "the lock path checked must be named: {message}"
        );
        assert!(
            message.contains("none (no daemon instance record at the lock path"),
            "an absent record must be stated explicitly: {message}"
        );
        assert!(
            message.contains("ZVEC_GREP_HOME"),
            "the hint must point at home mismatches: {message}"
        );
    }

    #[tokio::test]
    async fn not_ready_error_distinguishes_a_stale_record_from_no_record() {
        let home = tempfile::tempdir().expect("temp home");
        let daemon_dir = home.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon directory");
        // A record whose owner has exited is the common leftover after a
        // crash; it must be described as a stale record, not as absent.
        // PID 99999999 exceeds macOS's pid ceiling, so it cannot be alive.
        let mut record = daemon_record_json("http://127.0.0.1:59999/mcp", "127.0.0.1:59999");
        record["pid"] = serde_json::json!(999_999_999);
        std::fs::write(
            daemon_dir.join("instance.lock"),
            serde_json::to_string(&record).expect("record json"),
        )
        .expect("write record");

        let error = super::execute_command(
            home.path(),
            zg_daemon_protocol::DaemonCommand::Info(zg_engine::api::info::InfoOptions::default()),
        )
        .await
        .expect_err("the recorded daemon owner is dead");
        let message = error.to_string();
        assert!(
            message.contains(
                "daemon record exists at the lock path but no live daemon was identified"
            ),
            "a stale record must be distinguished from an absent one: {message}"
        );
    }

    #[tokio::test]
    async fn not_ready_error_names_the_probed_url_for_an_unhealthy_record() {
        let home = tempfile::tempdir().expect("temp home");
        // Own the probe endpoint: a listener that answers /healthz with a
        // non-200 response, so the record is live but never healthy.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("probe listener");
        let port = listener.local_addr().expect("probe address").port();
        let responder = std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                use std::io::Write;
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let url = format!("http://127.0.0.1:{port}/mcp");
        let listen = format!("127.0.0.1:{port}");

        let daemon_dir = home.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon directory");
        let record = daemon_record_json(&url, &listen);
        std::fs::write(
            daemon_dir.join("instance.lock"),
            serde_json::to_string(&record).expect("record json"),
        )
        .expect("write record");

        let error = super::execute_command(
            home.path(),
            zg_daemon_protocol::DaemonCommand::Info(zg_engine::api::info::InfoOptions::default()),
        )
        .await
        .expect_err("the recorded daemon is not reachable");
        let message = error.to_string();
        assert!(
            message.contains(&url),
            "the probed URL must be named: {message}"
        );
        assert!(
            message.contains(&format!("home: {}", home.path().display())),
            "the consulted home must be named: {message}"
        );
        assert!(
            message.contains(
                super::instance_lock_path(home.path())
                    .to_string_lossy()
                    .as_ref(),
            ),
            "the lock path checked must be named: {message}"
        );
        drop(responder);
    }

    #[tokio::test]
    async fn unverified_endpoint_error_names_home_and_lock_path() {
        // A localhost record whose both loopback probes answer non-200 must
        // report the home and the lock path, not only the address (#101).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("probe listener");
        let port = listener.local_addr().expect("probe address").port();
        let responder = std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                use std::io::Write;
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let home = tempfile::tempdir().expect("temp home");
        let daemon_dir = home.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon directory");
        let record = daemon_record_json(
            &format!("http://127.0.0.1:{port}/mcp"),
            &format!("localhost:{port}"),
        );
        std::fs::write(
            daemon_dir.join("instance.lock"),
            serde_json::to_string(&record).expect("record json"),
        )
        .expect("write record");

        let error = super::execute_command(
            home.path(),
            zg_daemon_protocol::DaemonCommand::Info(zg_engine::api::info::InfoOptions::default()),
        )
        .await
        .expect_err("the endpoint cannot be verified");
        let message = error.to_string();
        assert!(
            message.contains(&format!("localhost:{port}")),
            "the unverified address must be named: {message}"
        );
        assert!(
            message.contains(&format!("probed URL: http://127.0.0.1:{port}/mcp")),
            "the probed URL must be named: {message}"
        );
        assert!(
            message.contains(&format!("home: {}", home.path().display())),
            "the consulted home must be named: {message}"
        );
        assert!(
            message.contains(
                super::instance_lock_path(home.path())
                    .to_string_lossy()
                    .as_ref(),
            ),
            "the lock path checked must be named: {message}"
        );
        drop(responder);
    }

    #[test]
    fn listen_address_accepts_only_loopback() {
        assert!(ListenAddress::from_str("127.0.0.1:7999").is_ok());
        assert!(ListenAddress::from_str("localhost:7999").is_ok());
        assert!(ListenAddress::from_str("LOCALHOST:7999").is_ok());
        assert!(ListenAddress::from_str("[::1]:7999").is_ok());
        assert!(ListenAddress::from_str("0.0.0.0:7999").is_err());
        assert!(ListenAddress::from_str("127.0.0.1:0").is_err());
    }

    #[test]
    fn watcher_idle_timeout_matches_node_environment_semantics() {
        assert_eq!(
            configured_watcher_idle_timeout_value(None).expect("default timeout"),
            Some(WorkspaceRuntimeManager::DEFAULT_IDLE_TTL)
        );
        assert_eq!(
            configured_watcher_idle_timeout_value(Some(OsString::from(" 15 ")))
                .expect("configured timeout"),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            configured_watcher_idle_timeout_value(Some(OsString::from("0")))
                .expect("disabled timeout"),
            None
        );
        for invalid in ["-1", "1.5", "2147484", "seconds"] {
            assert!(
                configured_watcher_idle_timeout_value(Some(OsString::from(invalid))).is_err(),
                "{invalid} must be rejected"
            );
        }
    }
}
