//! The daemon's per-request tool-call log (issue #114).
//!
//! [`RequestLog`] implements [`RequestRecorder`] for the MCP server: one
//! JSONL record per `tools/call`, written through the rotated
//! [`RollingLog`](crate::rolling_log::RollingLog) so the size and age bounds
//! apply. A write failure is a `warn!`, never a failed tool call, and an
//! unopenable log leaves the daemon serving without request records rather
//! than refusing to start.

use std::{io, path::Path};

use tracing::warn;
use zg_engine::config::DaemonLogOptions;
use zg_transport_mcp::{RequestRecord, RequestRecorder};

pub(crate) struct RequestLog {
    log: crate::rolling_log::RollingLog,
}

impl RequestLog {
    /// Opens `daemon/logs/requests.log` with the daemon's rotation bounds.
    ///
    /// # Errors
    /// Returns directory, permission, or file I/O errors.
    pub(crate) fn open(home: &Path, options: DaemonLogOptions) -> io::Result<Self> {
        Ok(Self {
            log: crate::rolling_log::RollingLog::open_named(
                home,
                crate::rolling_log::REQUEST_LOG,
                options,
            )?,
        })
    }

    /// Append-independent maintenance: expires an aged active file and
    /// prunes backups without waiting for the next tool call, so an idle
    /// daemon still sheds old records within the window.
    ///
    /// # Errors
    /// Returns I/O errors from rotating the active file.
    pub(crate) fn maintain(&self) -> io::Result<()> {
        self.log.maintain()
    }

    /// How often [`Self::maintain`] should run.
    #[must_use]
    pub(crate) fn maintenance_interval(&self) -> std::time::Duration {
        self.log.maintenance_interval()
    }
}

impl RequestRecorder for RequestLog {
    fn record(&self, record: &RequestRecord) {
        let mut line = match serde_json::to_string(record) {
            Ok(line) => line,
            Err(error) => {
                warn!(%error, "unable to serialize the daemon request record");
                return;
            }
        };
        line.push('\n');
        if let Err(error) = self.log.append(line.as_bytes()) {
            warn!(%error, "unable to append the daemon request record");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(tool: &str, arg: &str) -> RequestRecord {
        RequestRecord {
            schema_version: zg_transport_mcp::REQUEST_RECORD_SCHEMA_VERSION,
            ts_ms: 1_768_000_000_000,
            tool: tool.to_owned(),
            root: Some("/repo".to_owned()),
            arg: Some(arg.to_owned()),
            latency_ms: 12,
            is_error: false,
            error: None,
            result_count: Some(3),
            freshness: Some("fresh".to_owned()),
            response_chars: 2048,
        }
    }

    #[test]
    fn records_are_queryable_jsonl_lines() {
        let home = tempfile::tempdir().expect("home");
        let log = RequestLog::open(home.path(), DaemonLogOptions::default()).expect("log");
        log.record(&record("zvec_grep_search", "workflow discovery"));
        log.record(&record("zvec_grep_rg", "TODO"));
        let path = home
            .path()
            .join("daemon")
            .join("logs")
            .join(crate::rolling_log::REQUEST_LOG);
        let text = std::fs::read_to_string(path).expect("request log");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(lines[0]).expect("jsonl record");
        assert_eq!(first["tool"], "zvec_grep_search");
        assert_eq!(first["arg"], "workflow discovery");
        assert_eq!(first["root"], "/repo");
        assert_eq!(first["result_count"], 3);
        assert_eq!(first["freshness"], "fresh");
        assert_eq!(first["schema_version"], 1);
        assert_eq!(first["ts_ms"], 1_768_000_000_000_i64);
        // The documented example query stays working: distinct roots by call.
        let roots: std::collections::HashSet<String> = lines
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|value| value["root"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(roots, std::collections::HashSet::from(["/repo".to_owned()]));
    }

    #[test]
    fn rotation_keeps_records_complete() {
        let home = tempfile::tempdir().expect("home");
        // The limit is sized from the records the test WRITES (two per
        // file), never from a different, smaller record: a limit sized
        // from `record("t", "q")` holds only one written record per file,
        // so the test would not exercise multi-record rotation at all.
        let max_bytes = record("zvec_grep_search", "query 0").to_json_len() as u64 * 2;
        let log = RequestLog::open(
            home.path(),
            DaemonLogOptions {
                max_bytes,
                keep: 2,
                debug: false,
                max_age: std::time::Duration::from_secs(3600),
                requests: true,
            },
        )
        .expect("log");
        for index in 0..5 {
            log.record(&record("zvec_grep_search", &format!("query {index}")));
        }
        let directory = home.path().join("daemon").join("logs");
        let active = std::fs::read_to_string(directory.join(crate::rolling_log::REQUEST_LOG))
            .expect("active log");
        let backup = std::fs::read_to_string(
            directory.join(format!("{}.1", crate::rolling_log::REQUEST_LOG)),
        )
        .expect("rotated log");
        let oldest = std::fs::read_to_string(
            directory.join(format!("{}.2", crate::rolling_log::REQUEST_LOG)),
        )
        .expect("second rotated log");
        // Every line in every file is a complete JSON record: rotation
        // happens between records, never inside one. A file is rotated
        // before a record would push it past the limit, so two whole
        // records fit per file. The line counts pin the layout — under a
        // write-then-rotate order (or a limit that holds only one record
        // per file) these counts change and the assertions fail.
        for text in [&active, &backup, &oldest] {
            for line in text.lines() {
                assert!(serde_json::from_str::<serde_json::Value>(line).is_ok());
            }
        }
        assert_eq!(active.lines().count(), 1);
        assert_eq!(backup.lines().count(), 2);
        assert_eq!(oldest.lines().count(), 2);
        assert!(active.contains("query 4"));
        assert!(backup.contains("query 3") && backup.contains("query 2"));
        assert!(oldest.contains("query 1") && oldest.contains("query 0"));
    }

    /// Serde length of one record, so the rotation test can size files in
    /// whole records.
    trait ToJsonLen {
        fn to_json_len(&self) -> usize;
    }
    impl ToJsonLen for RequestRecord {
        fn to_json_len(&self) -> usize {
            serde_json::to_string(self).expect("serialize record").len() + 1
        }
    }

    #[test]
    fn a_status_call_without_arguments_still_records() {
        let mut bare = record("zvec_grep_server_status", "");
        bare.arg = None;
        bare.root = None;
        bare.latency_ms = 0;
        let home = tempfile::tempdir().expect("home");
        let log = RequestLog::open(home.path(), DaemonLogOptions::default()).expect("log");
        log.record(&bare);
        let path = home
            .path()
            .join("daemon")
            .join("logs")
            .join(crate::rolling_log::REQUEST_LOG);
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("request log"))
                .expect("jsonl record");
        assert_eq!(value["tool"], "zvec_grep_server_status");
        assert!(value["arg"].is_null());
        assert!(value["root"].is_null());
    }
}
