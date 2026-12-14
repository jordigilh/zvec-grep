//! Size- and age-based log rotation for the resident daemon's output.
//!
//! One rotation mechanism serves both daemon logs: the tracing `server.log`
//! and the per-request `requests.log` (issue #114). Rotation is bounded by
//! the configured size (`max_bytes` per file, `keep` backups — a file is
//! rotated before a record would push it past the limit, so only a single
//! record larger than `max_bytes` itself can overshoot) and by age
//! (`max_age`, measured from a file's first record and persisted across
//! restarts in a `.since` sidecar): backups whose every record is older than
//! the window are deleted on open, on rotation, and — because a resident
//! daemon that never fills a file never rotates — on a time-gated re-check
//! while writing. The configured limits keep both logs' combined footprint
//! around 120 MB under defaults; see `docs/06-server.md` for the exact
//! semantics and bounds.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use zg_engine::config::DaemonLogOptions;

/// Name of the daemon's tracing log.
pub const SERVER_LOG: &str = "server.log";
/// Name of the daemon's per-request tool-call log (issue #114).
pub const REQUEST_LOG: &str = "requests.log";

#[derive(Clone)]
pub struct RollingLog(Arc<Mutex<LogFile>>);

struct LogFile {
    path: PathBuf,
    file: Option<File>,
    bytes: u64,
    options: DaemonLogOptions,
    /// When the next age-window prune may run on the append path. A resident
    /// daemon that never fills a file never rotates, so the window is also
    /// re-checked while writing — at most once per half window.
    next_prune: SystemTime,
    /// When this active file started accumulating records. Records are
    /// expired by accumulation age, not by the last write: a file receiving
    /// a small daily write would otherwise refresh its mtime forever and
    /// keep its oldest records indefinitely. The rotation stamps each
    /// backup's mtime with this moment, so a backup is pruned once every
    /// record in it is at least `max_age` old. The value persists in a
    /// `.since` sidecar across restarts; the file's last write is the
    /// fallback when no sidecar exists (a fresh install).
    active_since: SystemTime,
    /// The record boundary to restore before any further append, set when a
    /// partial write could not be truncated back. While set, every append
    /// first attempts recovery (truncate, then rotate); if recovery fails,
    /// the append is rejected rather than landing after the partial line.
    corrupt_boundary: Option<u64>,
}

/// How often the append path re-checks the age window.
fn prune_interval(max_age: Duration) -> Duration {
    max_age / 2
}

impl RollingLog {
    /// Opens the daemon's tracing log (`daemon/logs/server.log`).
    ///
    /// # Errors
    /// Returns directory, permission, or file I/O errors.
    pub fn open(home: &Path, options: DaemonLogOptions) -> io::Result<Self> {
        Self::open_named(home, SERVER_LOG, options)
    }

    /// Opens a named log under `daemon/logs/`, pruning backups beyond the
    /// configured size retention and age window.
    ///
    /// # Errors
    /// Returns directory, permission, or file I/O errors.
    pub fn open_named(home: &Path, name: &str, options: DaemonLogOptions) -> io::Result<Self> {
        let directory = home.join("daemon").join("logs");
        fs::create_dir_all(&directory)?;
        private_directory(&directory)?;
        let path = directory.join(name);
        Self::open_at(&path, options, SystemTime::now())
    }

    /// Opens a log at an exact path with an injectable clock, so the
    /// age-window behavior is testable deterministically.
    fn open_at(path: &Path, options: DaemonLogOptions, now: SystemTime) -> io::Result<Self> {
        prune_backups(path, &options, now)?;
        let file = open_active(path)?;
        let metadata = file.metadata()?;
        let bytes = metadata.len();
        let modified = metadata.modified().ok().unwrap_or(now);
        // The accumulation clock persists in a `.since` sidecar so repeated
        // restarts cannot keep resetting it (a daily write plus a daily
        // restart would otherwise refresh the fallback signal — the last
        // write's mtime — forever). Without a sidecar, the file's last write
        // is the best available signal, and the sidecar is (re)written with
        // the derived value so later restarts preserve it. For an already
        // aged file this also seeds the prune schedule as due, so the first
        // write rotates the aged file out instead of refreshing it.
        let active_since = read_since(path)
            .or(if bytes > 0 { Some(modified) } else { None })
            .unwrap_or(now);
        // A sidecar that cannot be (re)written degrades restart resilience
        // — later restarts fall back to the last write's mtime — never
        // correctness; the failure is loud.
        if let Err(error) = write_since(path, active_since) {
            tracing::warn!(
                %error,
                "unable to persist the daemon log age basis; restart resilience degraded"
            );
        }
        let aged = now
            .duration_since(active_since)
            .is_ok_and(|age| age >= options.max_age);
        let mut log = LogFile {
            path: path.to_owned(),
            file: Some(file),
            bytes,
            next_prune: if aged && bytes > 0 {
                now
            } else {
                now + prune_interval(options.max_age)
            },
            active_since,
            corrupt_boundary: None,
            options,
        };
        // An aged active file is rotated out at open, not only on the next
        // append: an idle daemon that never receives another call must not
        // keep records past the window (restart-time expiry, append-
        // independent). Best effort: a FAILED startup rotation must not
        // fail the open — returning an error would leave the daemon with
        // no request log and no maintenance task, so the aged clear-text
        // records would stay on disk until a successful restart. The
        // failure is warned about here (open_at holds no log lock yet, and
        // the warning writes through the SERVER log, a different
        // RollingLog), the opened log keeps the aged clock, and both the
        // next append and the scheduled maintenance retry the rotation
        // (the append path surfaces that retry's failure).
        if aged && bytes > 0 {
            let (rotation, _) = log.rotate();
            if let Err(error) = rotation {
                tracing::warn!(
                    %error,
                    "daemon log startup rotation failed; maintenance will retry"
                );
            }
        }
        Ok(Self(Arc::new(Mutex::new(log))))
    }

    /// Creates a writer buffering one complete record before rotation, so a
    /// rotated file never ends mid-record.
    #[must_use]
    pub fn writer(&self) -> LogWriter {
        LogWriter {
            log: self.clone(),
            buffer: Vec::new(),
        }
    }

    /// Appends one complete record. The record is buffered by the writer and
    /// flushed as a unit; see [`LogWriter`].
    ///
    /// A poisoned lock fails closed — records are dropped with a warning
    /// until restart — while [`Self::path`] recovers: a path read cannot
    /// corrupt state, but writing through a panic-torn file handle could.
    ///
    /// Warnings are emitted only after the lock is released: the daemon's
    /// tracing subscriber writes through a `RollingLog` itself, and an event
    /// raised inside the lock would re-enter the non-reentrant mutex from
    /// the writer's drop and deadlock the emitting thread.
    ///
    /// # Errors
    /// Returns I/O errors from writing or rotating.
    pub fn append(&self, record: &[u8]) -> io::Result<()> {
        let outcome = {
            let mut log = self
                .0
                .lock()
                .map_err(|_| io::Error::other("daemon log lock poisoned"))?;
            log.write_record(record)
        };
        if let Some(error) = outcome.prune_warning {
            tracing::warn!(%error, "daemon log age-window prune failed");
        }
        outcome.result
    }

    /// Path of the active log file.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        match self.0.lock() {
            Ok(log) => log.path.clone(),
            Err(poisoned) => poisoned.into_inner().path.clone(),
        }
    }

    /// Append-independent maintenance: rotates an aged active file out and
    /// prunes expired backups, without waiting for the next append. The
    /// daemon runs this on a schedule for the request log, so an idle log
    /// still expires its records (issue #114). Errors and warnings are
    /// reported like appends: the result is returned, warnings are emitted
    /// outside the lock.
    ///
    /// # Errors
    /// Returns I/O errors from rotating or reopening the active file.
    pub fn maintain(&self) -> io::Result<()> {
        let outcome = {
            let mut log = self
                .0
                .lock()
                .map_err(|_| io::Error::other("daemon log lock poisoned"))?;
            log.maintain_locked()
        };
        if let Some(error) = outcome.prune_warning {
            tracing::warn!(%error, "daemon log age-window prune failed");
        }
        outcome.result
    }

    /// How often [`Self::maintain`] should run: half the age window, with a
    /// floor so short test windows still schedule.
    #[must_use]
    pub fn maintenance_interval(&self) -> Duration {
        prune_interval(self.options().max_age).max(Duration::from_secs(60))
    }

    fn options(&self) -> DaemonLogOptions {
        match self.0.lock() {
            Ok(log) => log.options,
            Err(poisoned) => poisoned.into_inner().options,
        }
    }
}

pub struct LogWriter {
    log: RollingLog,
    buffer: Vec<u8>,
}

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let record = std::mem::take(&mut self.buffer);
        self.log.append(&record)
    }
}

impl Drop for LogWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// The result of one append, with any warning that must be emitted only
/// after the log lock is released. Tracing must never run while the mutex
/// is held: the daemon's tracing subscriber writes through a `RollingLog`
/// itself, and re-entering the non-reentrant mutex from the writer's drop
/// would deadlock the emitting thread.
struct RecordOutcome {
    result: io::Result<()>,
    prune_warning: Option<io::Error>,
}

impl RecordOutcome {
    fn ok() -> Self {
        Self {
            result: Ok(()),
            prune_warning: None,
        }
    }

    fn failed(error: io::Error) -> Self {
        Self {
            result: Err(error),
            prune_warning: None,
        }
    }
}

impl LogFile {
    /// The write outcome plus any warning that must be emitted only after
    /// the log lock is released (see [`RollingLog::append`]).
    fn write_record(&mut self, record: &[u8]) -> RecordOutcome {
        // A previous partial write could not be rolled back: recover first
        // (truncate to the boundary, else rotate the corrupt file aside) and
        // reject the append if recovery fails — never land a record after a
        // partial line.
        if let Some(boundary) = self.corrupt_boundary
            && let Err(error) = self.recover(boundary)
        {
            return RecordOutcome::failed(error);
        }
        if self.file.is_none() {
            let file = match open_active(&self.path) {
                Ok(file) => file,
                Err(error) => return RecordOutcome::failed(error),
            };
            let metadata = match file.metadata() {
                Ok(metadata) => metadata,
                Err(error) => return RecordOutcome::failed(error),
            };
            self.bytes = metadata.len();
            // The accumulation clock comes from the sidecar, as at open;
            // the last write is the fallback.
            self.active_since = read_since(&self.path)
                .unwrap_or_else(|| metadata.modified().unwrap_or(SystemTime::now()));
            self.file = Some(file);
        }
        let mut outcome = RecordOutcome::ok();
        let now = SystemTime::now();
        // An empty file has no records to expire, and its accumulation
        // clock may be stale (a rotation that left it empty, or a stale
        // sidecar): the clock restarts when the first record lands, so a
        // fresh record in an empty file is never rotated out by a stale
        // clock. A non-empty aged file still rotates below.
        if self.bytes == 0 {
            self.active_since = now;
            let sidecar = since_path(&self.path);
            if write_since(&self.path, now).is_err() {
                // The update failed. Removing the sidecar makes a restart
                // fall back to the file's mtime, which the write below
                // refreshes; only a NotFound removal proves the sidecar
                // was absent in the first place (a restart then also
                // falls back to mtime). Any other removal failure — a
                // read-only sidecar, a directory without search permission
                // (where `exists()` itself returns false on the metadata
                // error) — leaves a possibly-stale sidecar in place:
                // appending now would let the next restart load the stale
                // timestamp and expire this fresh record, so the append is
                // rejected to surface the failure immediately.
                match fs::remove_file(&sidecar) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => {
                        return RecordOutcome::failed(io::Error::other(
                            "daemon log age sidecar is unwritable and cannot be removed",
                        ));
                    }
                }
            }
        }
        // Records are expired by accumulation age, not by the last write: a
        // file that has been receiving small daily writes would refresh its
        // mtime forever and keep its oldest records indefinitely. The check
        // is an in-memory comparison, so it runs on every write.
        if self.bytes > 0
            && now
                .duration_since(self.active_since)
                .is_ok_and(|age| age >= self.options.max_age)
        {
            let rotation = self.rotate();
            Self::apply(rotation, &mut outcome);
        }
        // A resident daemon that never fills a file never rotates, so the
        // age window is also re-checked on a schedule — at most once per
        // half window — to shed expired backups. Prune failures are
        // reported as warnings after the lock is released, never as failed
        // appends, and the schedule advances so one bad directory does not
        // retry on every write.
        if now >= self.next_prune {
            self.next_prune = now + prune_interval(self.options.max_age);
            if let Err(error) = prune_backups(&self.path, &self.options, now) {
                outcome.prune_warning = Some(error);
            }
        }
        // Rotate before the incoming record would push the file past the
        // size limit, so a file never exceeds `max_bytes` unless a single
        // record is itself larger (such a record is still written — dropping
        // records is worse — and the post-write rotation moves it aside).
        if self.bytes > 0 && self.bytes.saturating_add(record.len() as u64) > self.options.max_bytes
        {
            let rotation = self.rotate();
            Self::apply(rotation, &mut outcome);
        }
        if self.bytes >= self.options.max_bytes {
            let rotation = self.rotate();
            Self::apply(rotation, &mut outcome);
        }
        if outcome.result.is_ok() {
            let write = self
                .file
                .as_mut()
                .ok_or_else(|| io::Error::other("daemon log is closed"))
                .and_then(|file| file.write_all(record));
            match write {
                Ok(()) => {
                    self.bytes = self.bytes.saturating_add(record.len() as u64);
                }
                Err(error) => {
                    // Roll the partial write back to the record boundary: a
                    // truncated line would corrupt the JSONL for every
                    // consumer, and the next append must start clean.
                    let boundary = self.bytes;
                    let truncated = self
                        .file
                        .as_ref()
                        .is_some_and(|file| file.set_len(boundary).is_ok());
                    if !truncated {
                        // The rollback failed: try to rotate the corrupt
                        // file aside right now. If that also fails, remember
                        // the boundary so the next append recovers before
                        // writing instead of landing after the partial line.
                        let (rotation, _) = self.rotate();
                        if rotation.is_err() {
                            self.corrupt_boundary = Some(boundary);
                        }
                    }
                    outcome.result = Err(error);
                }
            }
        }
        if outcome.result.is_ok() && self.bytes >= self.options.max_bytes {
            let rotation = self.rotate();
            Self::apply(rotation, &mut outcome);
        }
        outcome
    }

    /// Restores a clean record boundary after a partial write that could
    /// not be truncated: try the truncation again (only when the file is
    /// longer than the boundary — extending a shorter file with zero bytes
    /// would corrupt the JSONL), then rotate the corrupt file aside.
    /// Recovery success clears the corrupt state; failure is returned so
    /// the caller rejects the append.
    fn recover(&mut self, boundary: u64) -> io::Result<()> {
        let recovered = self.file.as_ref().is_some_and(|file| {
            file.metadata()
                .is_ok_and(|metadata| metadata.len() > boundary)
                && file.set_len(boundary).is_ok()
        });
        if recovered {
            self.bytes = boundary;
            self.corrupt_boundary = None;
            return Ok(());
        }
        let (rotation, _) = self.rotate();
        rotation?;
        self.corrupt_boundary = None;
        Ok(())
    }

    /// Folds a rotation result into the running outcome: a failed rotation
    /// fails the append (the file state is uncertain), while the rotation's
    /// own prune warning is deferred alongside any other.
    fn apply(rotation: (io::Result<()>, Option<io::Error>), outcome: &mut RecordOutcome) {
        let (rotation, prune_warning) = rotation;
        if outcome.result.is_ok() {
            outcome.result = rotation;
        }
        if outcome.prune_warning.is_none() {
            outcome.prune_warning = prune_warning;
        }
    }

    /// The append-independent half of [`Self::write_record`]'s gate: rotate
    /// an aged active file out and prune expired backups plus the byte
    /// budget.
    fn maintain_locked(&mut self) -> RecordOutcome {
        let mut outcome = RecordOutcome::ok();
        let now = SystemTime::now();
        if self.bytes > 0
            && now
                .duration_since(self.active_since)
                .is_ok_and(|age| age >= self.options.max_age)
        {
            let rotation = self.rotate();
            Self::apply(rotation, &mut outcome);
        }
        if let Err(error) = prune_backups(&self.path, &self.options, now) {
            outcome.prune_warning = Some(error);
        }
        outcome
    }

    /// Rotates the active file to the newest backup. Returns the rotation
    /// result plus a prune warning that the caller must emit only after the
    /// log lock is released.
    ///
    /// The rotated backup's mtime is stamped with the active file's
    /// accumulation start, so the backup is pruned once its oldest record
    /// is at least `max_age` old — newer records in it may be pruned early,
    /// the conservative direction for a retention window. The last write's
    /// mtime would understate the age of the older records.
    fn rotate(&mut self) -> (io::Result<()>, Option<io::Error>) {
        self.file.take();
        let now = SystemTime::now();
        let active_since = self.active_since;
        let rotation = (|| -> io::Result<()> {
            if self.options.keep == 0 {
                fs::remove_file(&self.path)?;
            } else {
                // Move existing backups from oldest to newest without iterating a
                // potentially huge configured retention value.
                let mut backups = numbered_backups(&self.path)?;
                backups.sort_unstable_by(|left, right| right.cmp(left));
                for index in backups {
                    let source = backup_path(&self.path, index);
                    if index >= self.options.keep {
                        fs::remove_file(source)?;
                    } else {
                        fs::rename(source, backup_path(&self.path, index + 1))?;
                    }
                }
                let backup = backup_path(&self.path, 1);
                fs::rename(&self.path, &backup)?;
                // Stamp the backup with the accumulation start. Best effort:
                // the filesystem mtime only affects when the prune fires,
                // never correctness.
                let _ = fs::OpenOptions::new()
                    .append(true)
                    .open(&backup)
                    .and_then(|file| file.set_modified(active_since));
            }
            Ok(())
        })();
        // The age-window prune is housekeeping around the rotation, not part
        // of it: a failed prune must not fail the append that triggered the
        // rotation (the record is either already written or about to be).
        // A sidecar persistence failure is reported the same way — loudly,
        // after the lock — because losing the age basis degrades restart
        // resilience, never correctness.
        let prune_warning = rotation
            .is_ok()
            .then(|| {
                prune_backups(&self.path, &self.options, now).and(write_since(&self.path, now))
            })
            .and_then(std::result::Result::err);
        let reopened = open_active(&self.path).and_then(|file| {
            self.bytes = file.metadata()?.len();
            self.file = Some(file);
            Ok(())
        });
        // The fresh active file starts a new accumulation clock only when
        // the rotation actually succeeded and the fresh file reopened (the
        // sidecar write above persists it; its failure rides the warning
        // channel). A FAILED rotation keeps the old clock: resetting it
        // would let the un-rotated records silently outlive the window.
        // A successful rotation also clears any corrupt boundary: the
        // corrupt file has been moved aside and the fresh active is clean.
        if rotation.is_ok() && reopened.is_ok() {
            self.active_since = now;
            self.corrupt_boundary = None;
        }
        (rotation.and(reopened), prune_warning)
    }
}

/// Sidecar holding the active file's accumulation start (unix millis), so
/// repeated restarts cannot keep resetting the age clock to the last write.
fn since_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".since");
    PathBuf::from(name)
}

fn read_since(path: &Path) -> Option<SystemTime> {
    let text = fs::read_to_string(since_path(path)).ok()?;
    let millis = text.trim().parse::<u64>().ok()?;
    UNIX_EPOCH.checked_add(Duration::from_millis(millis))
}

fn write_since(path: &Path, since: SystemTime) -> io::Result<()> {
    let millis = since
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    fs::write(since_path(path), millis.to_string())
}

fn numbered_backups(path: &Path) -> io::Result<Vec<u64>> {
    let mut backups = Vec::new();
    for entry in fs::read_dir(
        path.parent()
            .ok_or_else(|| io::Error::other("log has no parent"))?,
    )? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(suffix) = name.strip_prefix(&backup_prefix(path)) else {
            continue;
        };
        if !suffix
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_digit() && *byte != b'0')
            || !suffix.bytes().all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        if let Ok(index) = suffix.parse::<u64>() {
            backups.push(index);
        }
    }
    Ok(backups)
}

fn backup_prefix(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("server.log");
    format!("{name}.")
}

fn backup_path(path: &Path, index: u64) -> PathBuf {
    path.with_file_name(format!("{}{index}", backup_prefix(path)))
}

/// Drops backups beyond the size retention, outside the age window, and
/// beyond the byte budget (`keep × max_bytes` across all backups, oldest
/// dropped first). The budget makes the combined size cap hold even when
/// individual records are larger than `max_bytes`: a record too large to
/// fit the backup budget is rotated into a backup and then immediately
/// expired by it — such a record exists transiently but is not retained.
/// The age check uses the backup's modification time (the file's
/// accumulation start, stamped at rotation), so an old backup of a busy log
/// still ages out once the window passes.
fn prune_backups(path: &Path, options: &DaemonLogOptions, now: SystemTime) -> io::Result<()> {
    let mut indexes = numbered_backups(path)?;
    // Oldest (highest index) first for both the retention pass and the
    // budget pass.
    indexes.sort_unstable_by(|left, right| right.cmp(left));
    for &index in &indexes {
        let backup = backup_path(path, index);
        let expired = index > options.keep
            || fs::metadata(&backup)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= options.max_age);
        if expired {
            fs::remove_file(backup)?;
        }
    }
    // Byte budget: the retained backups together may not exceed
    // `keep × max_bytes`, with the newest backup (index 1) always retained
    // so a single record larger than the whole budget still survives until
    // the next rotation displaces it. Newest first; older backups are the
    // first to be dropped.
    indexes.sort_unstable();
    let budget = options.max_bytes.saturating_mul(options.keep.max(1));
    let mut total = 0_u64;
    for &index in &indexes {
        let backup = backup_path(path, index);
        let Some(metadata) = fs::metadata(&backup).ok() else {
            continue;
        };
        let size = metadata.len();
        if index != 1 && total.saturating_add(size) > budget {
            fs::remove_file(backup)?;
        } else {
            total = total.saturating_add(size);
        }
    }
    Ok(())
}

fn open_active(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn private_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(max_bytes: u64, keep: u64) -> DaemonLogOptions {
        DaemonLogOptions {
            max_bytes,
            keep,
            debug: false,
            max_age: DAEMON_TEST_MAX_AGE,
            requests: true,
        }
    }

    /// A window no record can outlive in tests unless injected.
    const DAEMON_TEST_MAX_AGE: Duration = Duration::from_secs(3600);

    fn write(log: &RollingLog, record: &str) {
        log.append(record.as_bytes()).expect("write record");
    }

    #[test]
    fn rotates_complete_utf8_records_and_bounds_backups() {
        let home = tempfile::tempdir().expect("home");
        let record = "日志0\n";
        let log = RollingLog::open(home.path(), options(record.len() as u64, 2)).expect("log");
        for index in 0..5 {
            write(&log, &format!("日志{index}\n"));
        }
        let path = home.path().join("daemon").join("logs").join("server.log");
        assert_eq!(fs::read(&path).expect("active log"), b"");
        assert_eq!(
            fs::read(backup_path(&path, 1)).expect("newest"),
            "日志4\n".as_bytes()
        );
        assert_eq!(
            fs::read(backup_path(&path, 2)).expect("older"),
            "日志3\n".as_bytes()
        );
        assert!(!backup_path(&path, 3).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [path.clone(), backup_path(&path, 1), backup_path(&path, 2)] {
                assert_eq!(
                    fs::metadata(path).expect("metadata").permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }

    #[test]
    fn restart_rotates_oversized_file_and_prunes_reduced_retention() {
        let home = tempfile::tempdir().expect("home");
        let path = home.path().join("daemon").join("logs").join("server.log");
        let first = RollingLog::open(home.path(), options(100, 5)).expect("first log");
        write(&first, "old record\n");
        drop(first);
        fs::write(&path, "existing oversized record\n").expect("existing log");
        for index in 1..=5 {
            fs::write(backup_path(&path, index), "backup\n").expect("backup");
        }
        let second = RollingLog::open(home.path(), options(20, 2)).expect("second log");
        assert!(!backup_path(&path, 3).exists());
        write(&second, "new\n");
        assert_eq!(fs::read_to_string(&path).expect("active"), "new\n");
        assert_eq!(
            fs::read_to_string(backup_path(&path, 1)).expect("newest"),
            "existing oversized record\n"
        );
        assert_eq!(
            fs::read_to_string(backup_path(&path, 2)).expect("older"),
            "backup\n"
        );
    }

    #[test]
    fn zero_retention_discards_old_records() {
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open(home.path(), options(1, 0)).expect("log");
        write(&log, "old\n");
        let path = home.path().join("daemon").join("logs").join("server.log");
        assert_eq!(fs::read(&path).expect("active log"), b"");
        assert!(!backup_path(&path, 1).exists());
    }

    #[test]
    fn a_named_log_lives_beside_the_server_log() {
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(home.path(), REQUEST_LOG, options(1024, 2)).expect("log");
        write(&log, "{\"tool\":\"search\"}\n");
        let directory = home.path().join("daemon").join("logs");
        assert_eq!(
            fs::read_to_string(directory.join(REQUEST_LOG)).expect("request log"),
            "{\"tool\":\"search\"}\n"
        );
        assert!(!directory.join(SERVER_LOG).exists());
        assert_eq!(log.path(), directory.join(REQUEST_LOG));
    }

    #[test]
    fn backups_outside_the_age_window_are_pruned_on_open() {
        let home = tempfile::tempdir().expect("home");
        let path = home.path().join("daemon").join("logs").join("server.log");
        fs::create_dir_all(path.parent().expect("logs directory")).expect("directory");
        // A backup written "two days ago", inside the size retention but
        // outside a one-hour window.
        fs::write(backup_path(&path, 1), "aged\n").expect("aged backup");
        fs::write(backup_path(&path, 2), "fresh\n").expect("fresh backup");
        let old = SystemTime::now() - Duration::from_hours(48);
        fs::OpenOptions::new()
            .append(true)
            .open(backup_path(&path, 1))
            .expect("open aged backup")
            .set_modified(old)
            .expect("age the backup");

        let window = Duration::from_hours(1);
        // The injected clock runs half a window ahead, so the window
        // arithmetic — not just the mtime — decides: the aged backup is 48.5
        // hours old at the injected now, the fresh one 30 minutes.
        let opened = RollingLog::open_at(
            &path,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: window,
                requests: true,
            },
            SystemTime::now() + window / 2,
        )
        .expect("log");
        assert!(
            !backup_path(&path, 1).exists(),
            "the aged backup must be pruned inside the window"
        );
        assert!(
            backup_path(&path, 2).exists(),
            "the fresh backup must survive the window"
        );
        drop(opened);
    }

    #[test]
    fn the_age_window_is_rechecked_while_writing() {
        let home = tempfile::tempdir().expect("home");
        let path = home.path().join("daemon").join("logs").join("server.log");
        fs::create_dir_all(path.parent().expect("logs directory")).expect("directory");
        // A backup 35 days old, inside the size retention (keep 5) but
        // outside a 30-day window. The log is opened with a clock 40 days in
        // the past, so the open-time prune fails safe on the negative age
        // and keeps it; only the append-path re-check with the real clock
        // can remove it — the quiet-daemon case the window exists for.
        let aged = SystemTime::now() - Duration::from_hours(24 * 35);
        fs::write(backup_path(&path, 1), "aged\n").expect("aged backup");
        fs::OpenOptions::new()
            .append(true)
            .open(backup_path(&path, 1))
            .expect("open aged backup")
            .set_modified(aged)
            .expect("age the backup");
        let past = SystemTime::now() - Duration::from_hours(24 * 40);
        let log = RollingLog::open_at(
            &path,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
            past,
        )
        .expect("log");
        assert!(
            backup_path(&path, 1).exists(),
            "the open-time prune must fail safe on a backwards clock"
        );
        write(&log, "new record\n");
        assert!(
            !backup_path(&path, 1).exists(),
            "the append-path re-check must shed the expired backup"
        );
    }

    /// No tracing event may be emitted while the log lock is held: the
    /// daemon's tracing subscriber writes through a `RollingLog` itself, so
    /// an event inside the lock would re-enter the non-reentrant mutex from
    /// the writer's drop and deadlock the emitting thread. The probe writer
    /// try-locks the log on every event — a held lock fails the assertion
    /// instead of hanging the test.
    #[test]
    fn warnings_are_not_emitted_while_the_log_lock_is_held() {
        struct Probe {
            log: RollingLog,
            observed: Arc<std::sync::atomic::AtomicBool>,
        }
        impl std::io::Write for Probe {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                assert!(
                    self.log.0.try_lock().is_ok(),
                    "tracing event emitted while the log lock is held"
                );
                self.observed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let home = tempfile::tempdir().expect("home");
        let path = home.path().join("daemon").join("logs").join("server.log");
        fs::create_dir_all(path.parent().expect("logs directory")).expect("directory");
        // Open with a past clock so the append-path re-check fires on the
        // first write.
        let past = SystemTime::now() - Duration::from_hours(24 * 50);
        let log = RollingLog::open_at(
            &path,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
            past,
        )
        .expect("log");
        // After the open, sabotage the prune: a directory at an index beyond
        // `keep` is expired by retention, so the prune attempts to remove it
        // and fails on EISDIR — producing the warning the probe must observe
        // outside the lock.
        fs::create_dir_all(backup_path(&path, 6)).expect("sabotaged backup");
        let probe_log = log.clone();
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_writer = Arc::clone(&observed);
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || {
                let log = probe_log.clone();
                let observed = Arc::clone(&observed_writer);
                Probe { log, observed }
            })
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _default = tracing::subscriber::set_default(subscriber);
        // If the warning were emitted inside the lock, the probe would
        // panic; reaching the end proves the deferral, and the observed flag
        // proves the warning was emitted at all.
        write(&log, "record\n");
        assert!(
            observed.load(std::sync::atomic::Ordering::SeqCst),
            "the probe must have observed the prune warning"
        );
    }

    /// The accumulation clock persists across restarts (a `.since` sidecar),
    /// so a daily write plus a daily restart cannot keep resetting it — the
    /// repeated-restart case: without persistence, each restart reset the
    /// clock to the last write's mtime and the oldest record survived
    /// indefinitely.
    #[test]
    fn the_accumulation_clock_survives_repeated_restarts() {
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("log");
        write(&log, "record 1\n");
        drop(log);
        // A restart happens; the file's last write is seconds old, but the
        // sidecar remembers the accumulation start. Rewind it past the
        // window to simulate a file that has been accumulating for 40 days
        // across many restarts.
        let path = home.path().join("daemon").join("logs").join("server.log");
        let aged = SystemTime::now() - Duration::from_hours(24 * 40);
        write_since(&path, aged).expect("rewind the accumulation clock");
        let reopened = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("reopened log");
        write(&reopened, "record 2\n");
        // The sidecar's clock (not the fresh mtime) decides: the file
        // rotates out and the new record lands fresh.
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "record 2\n",
            "the persisted accumulation clock must rotate the aged file"
        );
        assert!(!backup_path(&path, 1).exists());
        // A further restart keeps the fresh clock: the sidecar was rewritten
        // at the rotation.
        drop(reopened);
        let again = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("second restart");
        write(&again, "record 3\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "record 2\nrecord 3\n",
            "a fresh accumulation clock must not rotate"
        );
    }

    /// A file is rotated before an incoming record would push it past
    /// `max_bytes`, so the runtime footprint is bounded by the configured
    /// limits — only a single record larger than `max_bytes` itself can
    /// overshoot (the runtime-cap finding: write-then-rotate let a backup
    /// exceed its limit by a full record).
    #[test]
    fn a_file_rotates_before_a_record_would_exceed_the_size_limit() {
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 12,
                keep: 2,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("log");
        // Each record is 4 bytes; the limit is 12, so a file holds at most
        // three records.
        for index in 0..5 {
            write(&log, &format!("{index:03}\n"));
        }
        let path = home.path().join("daemon").join("logs").join("server.log");
        let active = fs::read(&path).expect("active log");
        assert!(
            active.len() <= 12,
            "the active file must never exceed max_bytes: {} bytes",
            active.len()
        );
        assert_eq!(active.len(), 8, "two records remain active");
        // The rotation fired at exactly the limit: the backup holds three
        // records and no file ever exceeded 12 bytes.
        let backup = fs::read(backup_path(&path, 1)).expect("rotated log");
        assert_eq!(
            backup.len(),
            12,
            "the backup holds exactly one limit's worth"
        );
        assert!(!backup_path(&path, 2).exists());
    }

    /// A corrupt boundary (a partial write that could not be truncated) is
    /// recovered before any further append: the truncation is retried, and
    /// if the handle is gone the corrupt file is rotated aside.
    #[test]
    fn a_corrupt_boundary_is_recovered_before_the_next_append() {
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("log");
        write(&log, "record 1\n");
        write(&log, "record 2\n");
        let path = home.path().join("daemon").join("logs").join("server.log");
        // Simulate a partial write that could not be rolled back: the
        // boundary points at the end of record 1.
        log.0.lock().expect("log lock").corrupt_boundary = Some("record 1\n".len() as u64);
        write(&log, "record 3\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "record 1\nrecord 3\n",
            "recovery must truncate to the boundary before appending"
        );
        // With the handle closed, recovery rotates the corrupt file aside
        // and the record lands in a fresh file.
        log.0.lock().expect("log lock").corrupt_boundary = Some(0);
        log.0.lock().expect("log lock").file = None;
        write(&log, "record 4\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "record 4\n",
            "recovery must rotate the corrupt file aside when truncation is impossible"
        );
    }

    /// The backup byte budget makes the combined size cap hold even for
    /// oversized records (each one larger than `max_bytes`): they are
    /// written intact, rotated into backups, and then expired by the budget
    /// — oldest first, newest retained — so the retained backups never
    /// exceed `keep × max_bytes`. Also covers the non-divisible case (a
    /// record that crosses the limit mid-file).
    #[test]
    fn oversized_records_are_expired_by_the_backup_byte_budget() {
        let home = tempfile::tempdir().expect("home");
        let max_bytes = 8_u64;
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes,
                keep: 2,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("log");
        // Each record is 13 bytes (larger than max_bytes=8, smaller than
        // the backup budget keep × max_bytes = 16): the pre-write rotation
        // cannot help (bytes == 0 skips it), the record is written intact,
        // and the post-write rotation moves it to a backup. The budget
        // retains the newest and expires the older ones (13 + 13 > 16).
        let record = "0123456789ab\n";
        for _ in 0..3 {
            write(&log, record);
        }
        let path = home.path().join("daemon").join("logs").join("server.log");
        let mut retained: Vec<u64> = Vec::new();
        for index in 1..=3 {
            if let Ok(bytes) = fs::read(backup_path(&path, index)) {
                retained.push(bytes.len() as u64);
            }
        }
        let total: u64 = retained.iter().sum();
        assert!(
            total <= max_bytes * 2,
            "retained backups ({retained:?}) must stay within keep x max_bytes"
        );
        assert_eq!(
            retained,
            vec![record.len() as u64],
            "exactly the newest oversized record fits the budget; the older ones expire"
        );
        // A record larger than the whole budget survives as the newest
        // backup (always retained) but is expired as soon as a later
        // rotation displaces it: write another record and the 21-byte
        // backup no longer fits alongside the newest.
        write(&log, "0123456789abcdefghij\n"); // 21 bytes > budget(16)
        assert_eq!(
            fs::read(backup_path(&path, 1))
                .expect("newest oversized backup")
                .len(),
            21,
            "the newest backup is always retained"
        );
        write(&log, record);
        assert!(
            fs::read(backup_path(&path, 2)).ok().is_none(),
            "a displaced backup larger than the budget is expired, not retained"
        );
    }

    /// The non-divisible rotation case: records that do not evenly divide
    /// `max_bytes` (5-byte records against a 12-byte limit) still never let
    /// a file exceed the limit — the pre-write rotation fires when the
    /// incoming record would cross it, mid-file.
    #[test]
    fn a_non_divisible_record_still_never_exceeds_the_size_limit() {
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 12,
                keep: 2,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("log");
        for index in 0..5 {
            write(&log, &format!("{index:04}\n")); // 5 bytes each; 12/5 is not integral
        }
        let path = home.path().join("daemon").join("logs").join("server.log");
        let active = fs::read(&path).expect("active log");
        assert!(
            active.len() <= 12,
            "the active file must never exceed max_bytes: {} bytes",
            active.len()
        );
        for index in 1..=2 {
            if let Ok(backup) = fs::read(backup_path(&path, index)) {
                assert!(
                    backup.len() <= 12,
                    "backup {index} must never exceed max_bytes: {} bytes",
                    backup.len()
                );
            }
        }
    }

    /// The first record landing in an empty file restarts the accumulation
    /// clock: a stale clock (from the rotation that left the file empty, or
    /// a stale sidecar) must not rotate a seconds-old record out on the
    /// next append — the weekend-gap-with-short-window case.
    #[test]
    fn a_first_record_into_an_empty_file_is_not_expired_by_a_stale_clock() {
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24),
                requests: true,
            },
        )
        .expect("log");
        // The empty active file carries a stale clock (a rotation left it
        // empty "40 days ago" via the sidecar).
        let path = home.path().join("daemon").join("logs").join("server.log");
        write_since(&path, SystemTime::now() - Duration::from_hours(24 * 40)).expect("stale clock");
        log.0.lock().expect("log lock").active_since =
            SystemTime::now() - Duration::from_hours(24 * 40);
        write(&log, "fresh record\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "fresh record\n",
            "the first record into an empty file restarts the clock and is kept"
        );
        // The second write also lands normally (the clock is now fresh).
        write(&log, "second record\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "fresh record\nsecond record\n"
        );
    }

    /// A stale sidecar that can be read but not updated must not re-age a
    /// fresh record after a restart: when the empty-file clock restart
    /// cannot persist `now` to the sidecar, the stale sidecar is removed so
    /// a reopen falls back to the file's mtime — fresh after the write —
    /// instead of the stale timestamp.
    #[cfg(unix)]
    #[test]
    fn an_unwritable_stale_sidecar_cannot_reage_a_fresh_record_after_restart() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24),
                requests: true,
            },
        )
        .expect("log");
        let path = home.path().join("daemon").join("logs").join("server.log");
        let sidecar = since_path(&path);
        // The empty file carries a stale, READ-ONLY sidecar: readable (so a
        // restart would load it) but not writable (so the clock restart
        // cannot update it).
        write_since(&path, SystemTime::now() - Duration::from_hours(24 * 40)).expect("stale clock");
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o444)).expect("read-only");
        log.0.lock().expect("log lock").active_since =
            SystemTime::now() - Duration::from_hours(24 * 40);
        write(&log, "fresh record\n");
        assert!(
            !sidecar.exists(),
            "the unwritable stale sidecar must be removed, not left in place"
        );
        // Restart: reopen reads no sidecar and falls back to the mtime the
        // write just refreshed, so the fresh record survives the next
        // append instead of being rotated out by the stale timestamp.
        drop(log);
        let reopened = RollingLog::open_at(
            &path,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24),
                requests: true,
            },
            SystemTime::now(),
        )
        .expect("reopen");
        write(&reopened, "second record\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "fresh record\nsecond record\n",
            "the restart must not re-age the fresh record via a stale sidecar"
        );
    }

    /// A stale sidecar that can be neither updated nor removed (read-only
    /// file in a read-only directory) must REJECT the append: writing the
    /// record anyway would let the next restart load the stale timestamp
    /// and expire it. Once the directory is writable again, the removal
    /// path recovers and appends succeed.
    #[cfg(unix)]
    #[test]
    fn a_stale_sidecar_that_cannot_be_updated_or_removed_rejects_the_append() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24),
                requests: true,
            },
        )
        .expect("log");
        let directory = home.path().join("daemon").join("logs");
        let path = directory.join(SERVER_LOG);
        let sidecar = since_path(&path);
        // A stale, read-only sidecar inside a read-only directory.
        write_since(&path, SystemTime::now() - Duration::from_hours(24 * 40)).expect("stale clock");
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o444))
            .expect("read-only sidecar");
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).expect("read-only dir");
        log.0.lock().expect("log lock").active_since =
            SystemTime::now() - Duration::from_hours(24 * 40);
        log.append(b"fresh record\n")
            .expect_err("an unremovable stale sidecar must reject the append");
        // With the directory writable again the removal path recovers and
        // the append lands (the read-only sidecar is removed).
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).expect("writable dir");
        write(&log, "fresh record\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "fresh record\n"
        );
        assert!(!sidecar.exists(), "the stale sidecar must be gone");
    }

    /// A directory that loses search permission makes every sidecar
    /// operation fail with a metadata/permission error — including
    /// `exists()`, which returns FALSE on the error (the Rust contract),
    /// so the previous `exists()`-based benign check wrongly proceeded.
    /// Only a `NotFound` removal proves the sidecar absent; any other
    /// removal failure must reject the append, because a stale sidecar
    /// may survive and re-age the fresh record after a restart.
    #[cfg(unix)]
    #[test]
    fn a_sidecar_in_a_directory_without_search_permission_rejects_the_append() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24),
                requests: true,
            },
        )
        .expect("log");
        let directory = home.path().join("daemon").join("logs");
        let path = directory.join(SERVER_LOG);
        // A stale sidecar, then a directory without the search bit: the
        // open log handle still writes (no path resolution), but every
        // sidecar operation fails with a permission error.
        write_since(&path, SystemTime::now() - Duration::from_hours(24 * 40)).expect("stale clock");
        log.0.lock().expect("log lock").active_since =
            SystemTime::now() - Duration::from_hours(24 * 40);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o600))
            .expect("no search permission");
        log.append(b"fresh record\n")
            .expect_err("an unverifiable sidecar state must reject the append");
        // With the directory searchable and writable again, the clock
        // restart persists and appends succeed.
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).expect("searchable dir");
        write(&log, "fresh record\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "fresh record\n"
        );
    }

    /// A FAILED startup rotation must not fail the open: returning an error
    /// would leave the daemon without a request log and without the
    /// maintenance task, so the aged records would stay on disk until a
    /// successful restart. The opened log keeps the aged clock, and the
    /// next maintenance pass retries the rotation.
    #[cfg(unix)]
    #[test]
    fn a_failed_startup_rotation_keeps_the_log_open_for_maintenance() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().expect("home");
        let directory = home.path().join("daemon").join("logs");
        fs::create_dir_all(&directory).expect("directory");
        let path = directory.join(SERVER_LOG);
        // Seed an aged active file: records plus a sidecar 40 days old,
        // against a 24-hour window.
        fs::write(&path, "old record\n").expect("aged file");
        write_since(&path, SystemTime::now() - Duration::from_hours(24 * 40)).expect("stale clock");
        // A read-only directory makes the startup rotation's rename fail.
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).expect("read-only dir");
        let log = RollingLog::open_at(
            &path,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24),
                requests: true,
            },
            SystemTime::now(),
        )
        .expect("a failed startup rotation must keep the log open");
        // The rotation genuinely failed: the aged records are still in the
        // active file (the test would otherwise also pass if the startup
        // rotation had silently succeeded), and the in-memory clock stays
        // aged so maintenance retries.
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "old record\n",
            "the failed startup rotation must leave the aged records in place"
        );
        // The aged records are still there (the rotation failed) and the
        // clock is still aged, so maintenance retries the rotation once
        // the directory is writable again.
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).expect("writable dir");
        log.maintain().expect("maintenance retries the rotation");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "",
            "the aged file must be rotated out by the maintenance retry"
        );
    }

    /// A FAILED rotation must not reset the accumulation clock: resetting it
    /// would let the un-rotated records silently outlive the age window.
    /// The rotation is made to fail with a read-only logs directory; the
    /// next append (directory writable again) must still rotate the aged
    /// file out, which only holds if the clock was preserved.
    #[cfg(unix)]
    #[test]
    fn a_failed_rotation_preserves_the_accumulation_clock() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().expect("home");
        let directory = home.path().join("daemon").join("logs");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24),
                requests: true,
            },
        )
        .expect("log");
        write(&log, "record 1\n");
        // Age the file past the window, then make the directory read-only
        // so the age rotation's rename fails and the append is rejected.
        log.0.lock().expect("log lock").active_since =
            SystemTime::now() - Duration::from_hours(24 * 40);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).expect("read-only");
        log.append(b"record 2\n")
            .expect_err("a failed rotation must reject the append");
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).expect("writable");
        // The clock was preserved: this append still sees the aged file and
        // rotates it out (the backup, stamped with the accumulation start,
        // is pruned at once). Under a clock reset the file would just keep
        // accumulating and both records would survive here.
        write(&log, "record 2\n");
        assert_eq!(
            fs::read_to_string(directory.join(SERVER_LOG)).expect("active log"),
            "record 2\n",
            "the aged file must be rotated out on the append after the failure"
        );
    }

    /// The combined footprint of BOTH daemon logs stays within the budget:
    /// the daemon opens `server.log` and `requests.log` with the same
    /// `DaemonLogOptions` (one `log_options` value in `runtime.rs`), and
    /// `daemon_log_options_from` clamps `keep x (max_bytes + 1)` to the
    /// 150 MB per-log budget — so the combined bound is twice that, the
    /// 300 MB cap of #114. This test pins the invariant at test scale:
    /// both logs under one options value, records large enough to force
    /// repeated rotation, and the sum over EVERY log file (actives and
    /// backups of both logs; `.since` sidecars excluded) stays within
    /// `2 x (keep + 1) x max_bytes`. Without the backup byte budget the
    /// oversized backups alone push the total past the cap.
    #[test]
    fn both_logs_combined_stay_within_the_configured_budget() {
        let home = tempfile::tempdir().expect("home");
        // Test scale: 50-byte files with 3 backups and 60-byte records
        // (each oversized on its own), so the count retention alone would
        // keep 180 backup bytes against a 150-byte budget.
        let test_options = options(50, 3);
        let server = RollingLog::open_named(home.path(), SERVER_LOG, test_options).expect("log");
        let requests = RollingLog::open_named(home.path(), REQUEST_LOG, test_options).expect("log");
        let record = format!("{}\n", "x".repeat(59));
        for _ in 0..8 {
            write(&server, &record);
            write(&requests, &record);
        }
        let directory = home.path().join("daemon").join("logs");
        let mut total = 0_u64;
        for entry in fs::read_dir(&directory).expect("logs directory") {
            let entry = entry.expect("entry");
            if entry.file_name().to_string_lossy().ends_with(".since") {
                continue;
            }
            total += entry.metadata().expect("metadata").len();
        }
        let cap = 2 * (test_options.keep + 1) * test_options.max_bytes;
        assert!(
            total <= cap,
            "combined footprint of both logs ({total} bytes) must stay within 2 x (keep + 1) x max_bytes ({cap})"
        );
    }

    /// Append-independent expiry: an idle active file past the window is
    /// rotated out by `maintain`, without any append arriving. The aged
    /// clock is set in memory (the sidecar path is covered by the restart
    /// tests); `maintain` is what a running daemon's schedule calls.
    #[test]
    fn an_idle_aged_active_file_expires_via_maintenance() {
        let home = tempfile::tempdir().expect("home");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("log");
        write(&log, "idle record\n");
        // Age the in-memory accumulation clock past the window, as a
        // running daemon would after 40 quiet days, and expire without an
        // append.
        log.0.lock().expect("log lock").active_since =
            SystemTime::now() - Duration::from_hours(24 * 40);
        log.maintain().expect("maintenance");
        let path = home.path().join("daemon").join("logs").join("server.log");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "",
            "maintain must rotate the aged active file without an append"
        );
        // A fresh clock does not rotate: write and maintain again.
        write(&log, "fresh record\n");
        log.maintain().expect("maintenance");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "fresh record\n",
            "a fresh accumulation clock must not rotate"
        );
    }

    /// An unavailable sidecar degrades restart resilience to the last-write
    /// mtime — loudly, never silently — and the log keeps working.
    #[test]
    fn an_unavailable_sidecar_degrades_loudly_to_the_mtime_fallback() {
        let home = tempfile::tempdir().expect("home");
        let directory = home.path().join("daemon").join("logs");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("log");
        write(&log, "record 1\n");
        // Make the sidecar unreadable (a directory where the file is
        // expected) and unwritable (the logs directory read-only): the read
        // falls back to mtime and the write failure is reported.
        let path = directory.join("server.log");
        let sidecar = since_path(&path);
        fs::remove_file(&sidecar).expect("remove the sidecar");
        fs::create_dir_all(&sidecar).expect("sidecar becomes a directory");
        let reopened = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("log opens despite the unavailable sidecar");
        // The fallback (mtime) is recent, so no rotation fires and the
        // append proceeds normally.
        write(&reopened, "record 2\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "record 1\nrecord 2\n"
        );
    }

    #[test]
    fn an_aged_active_file_is_rotated_out_after_a_restart() {
        let home = tempfile::tempdir().expect("home");
        let directory = home.path().join("daemon").join("logs");
        fs::create_dir_all(&directory).expect("directory");
        let path = directory.join("server.log");
        // An active file last written 40 days ago, well under the size cap.
        // The log is opened through the PRODUCTION path (open_named, real
        // clock) — a restart — so the prune gate is seeded half a window
        // ahead; only the aged-file seeding can make the first write rotate.
        fs::write(&path, "records from a quiet month\n").expect("aged active log");
        let aged = SystemTime::now() - Duration::from_hours(24 * 40);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open active log")
            .set_modified(aged)
            .expect("age the active log");
        let log = RollingLog::open_named(
            home.path(),
            SERVER_LOG,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
        )
        .expect("log");
        write(&log, "fresh record\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "fresh record\n",
            "the first write after the restart must land in a fresh file"
        );
        assert!(
            !backup_path(&path, 1).exists(),
            "the rotated-out aged file must be pruned"
        );
    }

    #[test]
    fn a_file_receiving_regular_writes_still_expires_its_oldest_records() {
        let home = tempfile::tempdir().expect("home");
        let directory = home.path().join("daemon").join("logs");
        fs::create_dir_all(&directory).expect("directory");
        let path = directory.join("server.log");
        // CodeRabbit's major: a small daily write refreshes the file's mtime
        // forever, so an inactivity window never fires and the first record
        // survives indefinitely. The accumulation clock does not refresh on
        // writes: seed a NON-EMPTY file (the first record into an empty file
        // legitimately restarts the clock), age its accumulation clock past
        // the 30-day window, and the next write — even though the file's
        // mtime is seconds old — rotates the file out.
        let log = RollingLog::open_at(
            &path,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
            SystemTime::now(),
        )
        .expect("log");
        write(&log, "record 1\n");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "record 1\n",
            "the first record lands in the empty file"
        );
        // Age the accumulation clock past the window, as 30+ days of small
        // daily writes would.
        log.0.lock().expect("log lock").active_since =
            SystemTime::now() - Duration::from_hours(24 * 50);
        write(&log, "record 2\n");
        // The accumulation age (50 days) exceeds the window even though the
        // file's mtime is fresh: the file rotates out, the backup is stamped
        // with the accumulation start and immediately expires, and the
        // second record lands in a fresh file.
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "record 2\n",
            "the second write must land in a fresh file"
        );
        assert!(
            !backup_path(&path, 1).exists(),
            "the rotated file, stamped with its accumulation start, must be pruned"
        );
    }

    #[test]
    fn an_aged_active_file_is_rotated_out_on_the_next_write() {
        let home = tempfile::tempdir().expect("home");
        let path = home.path().join("daemon").join("logs").join("server.log");
        fs::create_dir_all(path.parent().expect("logs directory")).expect("directory");
        // An active file last written 40 days ago, well under the size cap:
        // without the age window it would never rotate, and its clear-text
        // records would persist indefinitely. The open-time clock is in the
        // past so the append-path re-check fires on the first write.
        fs::write(&path, "records from a quiet month\n").expect("aged active log");
        let aged = SystemTime::now() - Duration::from_hours(24 * 40);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open active log")
            .set_modified(aged)
            .expect("age the active log");
        let past = SystemTime::now() - Duration::from_hours(24 * 50);
        let log = RollingLog::open_at(
            &path,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_hours(24 * 30),
                requests: true,
            },
            past,
        )
        .expect("log");
        write(&log, "fresh record\n");
        // The aged content is gone (rotated to .1, whose preserved mtime the
        // prune immediately expires); the fresh record is the only content.
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "fresh record\n"
        );
        assert!(
            !backup_path(&path, 1).exists(),
            "the rotated-out aged file must be pruned, not retained"
        );
    }

    #[test]
    fn the_age_window_never_drops_the_active_log() {
        let home = tempfile::tempdir().expect("home");
        let path = home.path().join("daemon").join("logs").join("server.log");
        fs::create_dir_all(path.parent().expect("logs directory")).expect("directory");
        fs::write(&path, "active record\n").expect("active log");
        let stale = SystemTime::now() - Duration::from_hours(240);
        RollingLog::open_at(
            &path,
            DaemonLogOptions {
                max_bytes: 1024,
                keep: 5,
                debug: false,
                max_age: Duration::from_secs(3600),
                requests: true,
            },
            stale,
        )
        .expect("log opens even when the active file predates the window");
        assert_eq!(
            fs::read_to_string(&path).expect("active log"),
            "active record\n"
        );
    }
}
