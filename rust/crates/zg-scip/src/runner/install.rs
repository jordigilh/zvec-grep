//! The pinned scip-java install (DD R1): v0.14.2, verified by sha256
//! before first use; a binary that fails verification is never executed.

use std::{
    io::Read,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use crate::ScipError;

/// The pinned scip-java version.
pub const SCIP_JAVA_VERSION: &str = "0.14.2";
/// The GitHub release digest of the pinned `scip-java-v0.14.2` asset
/// (digest `sha256:6620a8f2…86dc`; the issue's pin is its 40-hex prefix).
pub const SCIP_JAVA_SHA256: &str =
    "6620a8f2af822ccfa23fbf8a852560edd05c3834dc8cf779ca507abce71586dc";
/// The pinned release asset URL.
pub const SCIP_JAVA_URL: &str =
    "https://github.com/scip-code/scip-java/releases/download/v0.14.2/scip-java-v0.14.2";

/// A downloader: production fetches the release URL; tests serve fixture
/// bytes. The daemon wires its own HTTP client in 3.3.3/3.3.4.
pub trait Downloader: Send + Sync {
    /// Fetches `url` and writes the bytes to `destination`.
    ///
    /// # Errors
    ///
    /// Propagates io errors from the transport or the write.
    fn download(&self, url: &str, destination: &Path) -> Result<(), std::io::Error>;
}

/// A pinned release artifact to install and verify.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedArtifact {
    pub version: String,
    pub url: String,
    pub sha256: String,
}

impl PinnedArtifact {
    /// The scip-java v0.14.2 pin (DD R1).
    #[must_use]
    pub fn scip_java() -> Self {
        Self {
            version: SCIP_JAVA_VERSION.to_owned(),
            url: SCIP_JAVA_URL.to_owned(),
            sha256: SCIP_JAVA_SHA256.to_owned(),
        }
    }

    /// The on-disk binary name for this pin.
    #[must_use]
    pub fn file_stem(&self) -> String {
        format!("scip-java-v{}", self.version)
    }
}

/// Lowercase hex of a digest (sha2 0.11's `Array` output has no `LowerHex`;
/// it does implement `AsRef<[u8]>`).
pub(crate) fn hex_lower(bytes: impl AsRef<[u8]>) -> String {
    let mut out = String::with_capacity(bytes.as_ref().len() * 2);
    for byte in bytes.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Lowercase hex sha256 of the file at `path`.
///
/// # Errors
///
/// Propagates io errors from reading.
pub fn sha256_of(path: &Path) -> Result<String, std::io::Error> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_lower(hasher.finalize()))
}

/// Verifies the sha256 of the file at `path` against `expected`.
///
/// # Errors
///
/// [`ScipError::InstallFailed`] when the file is missing or the digest does
/// not match.
pub fn verify_digest(path: &Path, expected: &str) -> Result<(), ScipError> {
    let digest = sha256_of(path).map_err(|error| ScipError::InstallFailed {
        reason: format!("cannot read {}: {error}", path.display()),
    })?;
    if digest != expected {
        return Err(ScipError::InstallFailed {
            reason: format!(
                "sha256 mismatch for {}: expected {expected}, found {digest}",
                path.display()
            ),
        });
    }
    Ok(())
}

/// Verifies the file at `path` against the scip-java v0.14.2 pin.
///
/// # Errors
///
/// See [`verify_digest`].
pub fn verify_pinned(path: &Path) -> Result<(), ScipError> {
    verify_digest(path, SCIP_JAVA_SHA256)
}

/// Ensures the pinned artifact exists under `cache_dir`, downloading it via
/// `downloader` when missing, and returns its path. Verification runs on
/// every call — a corrupt cache cannot silently serve, a corrupt cached
/// copy self-heals through the verified re-download, a failed download
/// leaves no partial file behind, crash-leaked `.download-*` temps are
/// swept on entry, and a per-artifact lock serializes concurrent installs.
///
/// # Errors
///
/// [`ScipError::InstallFailed`] when the download or verification fails.
pub fn ensure_installed(
    cache_dir: &Path,
    artifact: &PinnedArtifact,
    downloader: &dyn Downloader,
) -> Result<PathBuf, ScipError> {
    std::fs::create_dir_all(cache_dir).map_err(ScipError::Io)?;
    // Serialize installs of the same artifact: two concurrent jobs must
    // not both download 84 MB and race the rename. The holder writes its
    // uuid into the lock; the release removes the file only when the
    // uuid still matches, so a slow holder never deletes a successor's
    // live lock. A crash-leaked lock ages out inside
    // acquire_install_lock (bounded residual: a stolen lock means a
    // duplicate verified download, never an unverified binary).
    let holder = uuid::Uuid::new_v4().to_string();
    let (lock_handle, lock_path) = acquire_install_lock(cache_dir, &artifact.file_stem(), &holder)?;
    let result = ensure_installed_locked(cache_dir, artifact, downloader);
    // Close the handle BEFORE removing the path: unlinking an open file
    // fails on filesystems without POSIX semantics, and the ownership
    // check makes the late removal safe — a successor's fresh lock holds a
    // different uuid and is left in place.
    drop(lock_handle);
    release_install_lock(&lock_path, &holder);
    result
}

fn ensure_installed_locked(
    cache_dir: &Path,
    artifact: &PinnedArtifact,
    downloader: &dyn Downloader,
) -> Result<PathBuf, ScipError> {
    let binary_path = cache_dir.join(artifact.file_stem());
    if binary_path.exists() {
        match verify_digest(&binary_path, &artifact.sha256) {
            Ok(()) => return Ok(binary_path),
            // A corrupt cache (truncated write, bit rot) self-heals through
            // the verified re-download instead of wedging every future
            // job. A failed removal is logged, not fatal: the fall-through
            // rename surfaces the real error if the stale file truly
            // cannot be replaced.
            Err(_) => {
                if let Err(error) = std::fs::remove_file(&binary_path) {
                    tracing::warn!(
                        error = %error,
                        "removing a corrupt cached binary failed; attempting the verified re-download anyway"
                    );
                }
            }
        }
    }
    sweep_stale_downloads(
        cache_dir,
        &artifact.file_stem(),
        std::time::Duration::from_mins(15),
    );
    let temp_path = cache_dir.join(format!(
        "{}.download-{}",
        artifact.file_stem(),
        uuid::Uuid::new_v4()
    ));
    let result = downloader
        .download(&artifact.url, &temp_path)
        .and_then(|()| verify_digest(&temp_path, &artifact.sha256).map_err(std::io::Error::other));
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(ScipError::InstallFailed {
            reason: format!("installing {}: {error}", artifact.url),
        });
    }
    if let Err(error) = make_executable(&temp_path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp_path, &binary_path) {
        // The post-verify steps can fail (permissions, a Windows rename
        // over an existing target); the temp must not survive them
        //.
        let _ = std::fs::remove_file(&temp_path);
        return Err(ScipError::Io(error));
    }
    Ok(binary_path)
}

/// One install at a time per artifact: create-new success is the mutex;
/// the holder's uuid is written into the file so the release can prove
/// ownership. A stale lock (crashed holder) ages out after 15 minutes and
/// is retried.
fn acquire_install_lock(
    cache_dir: &Path,
    file_stem: &str,
    holder: &str,
) -> Result<(std::fs::File, PathBuf), ScipError> {
    let lock_path = cache_dir.join(format!("{file_stem}.lock"));
    let stale_after = std::time::Duration::from_mins(15);
    let mut started = std::time::Instant::now();
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(mut file) => {
                use std::io::Write;
                if let Err(error) = file.write_all(holder.as_bytes()) {
                    let _ = std::fs::remove_file(&lock_path);
                    return Err(ScipError::Io(error));
                }
                return Ok((file, lock_path));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if started.elapsed() > stale_after {
                    let _ = std::fs::remove_file(&lock_path);
                    // ONE-SHOT: re-arm the full window so a successor that
                    // grabs the lock after this steal is respected for
                    // another complete stale period — without the reset,
                    // every later iteration would delete each fresh lock
                    // every 100 ms and mutual exclusion would collapse
                    //.
                    started = std::time::Instant::now();
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(error) => return Err(ScipError::Io(error)),
        }
    }
}

/// Releases the lock when its content still names this holder. The
/// ownership check and the removal are not atomic: a holder whose install
/// exceeded the 15-minute stale threshold can read its own uuid, lose the
/// lock to a successor's steal-and-recreate, and remove the successor's
/// live file — a narrow interleaving whose consequence is bounded (a
/// duplicate sha256-verified download, never an unverified binary; a
/// documented residual). Short of that interleaving, a successor's
/// freshly created lock is never deleted by a slow predecessor's exit
/// path.
fn release_install_lock(lock_path: &Path, holder: &str) {
    let owned = std::fs::read_to_string(lock_path).is_ok_and(|content| content.trim() == holder);
    if owned {
        let _ = std::fs::remove_file(lock_path);
    }
}

/// Removes crash-leaked partial downloads for this artifact — but only
/// ones older than `max_age`: a live installer's active `.download-*` temp
/// is fresh, and removing its pathname would break the writer's rename
/// even though the open handle keeps working. Crash leftovers age out like
/// the targetroot and tmp sweeps.
fn sweep_stale_downloads(cache_dir: &Path, file_stem: &str, max_age: std::time::Duration) {
    let prefix = format!("{file_stem}.download-");
    let cutoff = std::time::SystemTime::now()
        .checked_sub(max_age)
        .unwrap_or(std::time::UNIX_EPOCH);
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified < cutoff)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), ScipError> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path)
        .map_err(ScipError::Io)?
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).map_err(ScipError::Io)?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), ScipError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BytesDownloader {
        bytes: &'static [u8],
        calls: AtomicUsize,
    }

    impl BytesDownloader {
        fn new(bytes: &'static [u8]) -> Self {
            Self {
                bytes,
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl Downloader for BytesDownloader {
        fn download(&self, _url: &str, destination: &Path) -> Result<(), std::io::Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::fs::write(destination, self.bytes)
        }
    }

    fn pin_for(bytes: &'static [u8]) -> PinnedArtifact {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        PinnedArtifact {
            version: "test".into(),
            url: "fixture://scip-java".into(),
            sha256: hex_lower(hasher.finalize()),
        }
    }

    #[test]
    fn install_pin_verification() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let good = dir.path().join("good");
        std::fs::write(&good, b"pinned bytes").expect("write");
        let pin = pin_for(b"pinned bytes");
        verify_digest(&good, &pin.sha256).expect("matching digest verifies");

        let bad = dir.path().join("bad");
        std::fs::write(&bad, b"other bytes").expect("write");
        match verify_digest(&bad, &pin.sha256) {
            Err(ScipError::InstallFailed { reason }) => {
                assert!(reason.contains("sha256 mismatch"), "{reason}");
            }
            other => panic!("expected InstallFailed, got {other:?}"),
        }

        // the real pin rejects arbitrary bytes and the message names the pin
        match verify_pinned(&bad) {
            Err(ScipError::InstallFailed { reason }) => {
                assert!(reason.contains(SCIP_JAVA_SHA256), "{reason}");
            }
            other => panic!("expected InstallFailed, got {other:?}"),
        }
    }

    #[test]
    fn ensure_installed_downloads_verifies_and_caches() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let pin = pin_for(b"pinned bytes");
        let downloader = BytesDownloader::new(b"pinned bytes");

        let path = ensure_installed(dir.path(), &pin, &downloader).expect("install");
        assert_eq!(path, dir.path().join("scip-java-vtest"));
        assert_eq!(downloader.calls(), 1);
        assert_eq!(std::fs::read(&path).expect("read"), b"pinned bytes");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o755, 0o755);
        }

        // a second call serves the verified cache without downloading
        let again = ensure_installed(dir.path(), &pin, &downloader).expect("install again");
        assert_eq!(again, path);
        assert_eq!(downloader.calls(), 1);
    }

    #[test]
    fn release_install_lock_owns_only_its_own_lock() {
        // The release must never delete a successor's live lock: a slow
        // holder finishing after a stale-steal only removes the file when
        // its own uuid still names it.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let ours = dir.path().join("our.lock");
        std::fs::write(&ours, "holder-a").expect("write");
        release_install_lock(&ours, "holder-a");
        assert!(!ours.exists(), "our own lock is removed");

        let theirs = dir.path().join("their.lock");
        std::fs::write(&theirs, "holder-b").expect("write");
        release_install_lock(&theirs, "holder-a");
        assert!(theirs.exists(), "a successor's live lock is left in place");
    }

    #[test]
    fn ensure_installed_sweeps_crash_leaked_downloads() {
        // A crash between the download and the rename leaks a
        // `.download-<uuid>` temp; the next install sweeps it.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let pin = pin_for(b"pinned bytes");
        let leaked = dir.path().join(format!(
            "{}.download-{}",
            pin.file_stem(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&leaked, b"partial download").expect("write leaked temp");
        // age the leaked temp past the sweep threshold (the sweep is
        // age-gated so a live installer's fresh download is never removed)
        let touched = std::process::Command::new("touch")
            .arg("-t")
            .arg("202001010000")
            .arg(&leaked)
            .status()
            .expect("touch");
        assert!(touched.success(), "touching the leaked temp failed");
        // a fresh sibling must survive the sweep — a live installer's
        // active download is never removed
        let fresh = dir.path().join(format!(
            "{}.download-{}",
            pin.file_stem(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&fresh, b"active download").expect("write fresh temp");
        let downloader = BytesDownloader::new(b"pinned bytes");
        let path = ensure_installed(dir.path(), &pin, &downloader).expect("install");
        assert!(path.exists());
        assert!(
            !leaked.exists(),
            "the aged crash-leaked partial download is swept on entry"
        );
        assert!(
            fresh.exists(),
            "a live installer's fresh download survives the sweep"
        );
    }

    #[test]
    fn ensure_installed_rejects_wrong_bytes_and_cleans_up() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let pin = pin_for(b"pinned bytes");
        let downloader = BytesDownloader::new(b"corrupted download");
        match ensure_installed(dir.path(), &pin, &downloader) {
            Err(ScipError::InstallFailed { reason }) => {
                assert!(reason.contains("sha256 mismatch"), "{reason}");
            }
            other => panic!("expected InstallFailed, got {other:?}"),
        }
        // the partial download must not linger
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover partial download: {leftovers:?}"
        );
    }

    #[test]
    fn ensure_installed_heals_a_corrupt_cache() {
        // A corrupt cached binary must self-heal through the verified
        // re-download instead of wedging every future job.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let pin = pin_for(b"pinned bytes");
        let binary_path = dir.path().join(pin.file_stem());
        std::fs::write(&binary_path, b"stale corrupt cache").expect("write");
        let downloader = BytesDownloader::new(b"pinned bytes");
        let path = ensure_installed(dir.path(), &pin, &downloader).expect("install heals");
        assert_eq!(path, binary_path);
        assert_eq!(downloader.calls(), 1, "the corrupt cache was re-downloaded");
        assert_eq!(
            std::fs::read(&binary_path).expect("read"),
            b"pinned bytes",
            "the cache now holds the verified artifact"
        );

        // a verified cache still serves without downloading
        let again = ensure_installed(dir.path(), &pin, &downloader).expect("install again");
        assert_eq!(again, binary_path);
        assert_eq!(downloader.calls(), 1);
    }

    #[test]
    fn release_install_lock_degrades_safely_on_unreadable_content() {
        // The release's ownership check READS the lock file; a holder
        // that crashed mid-write, or a foreign tool, can leave non-UTF8
        // garbage — or a directory — at the lock path. The check must
        // degrade to "not mine": never panic, never remove a file whose
        // content it could not verify. (The mismatched-uuid shape is
        // covered by release_install_lock_owns_only_its_own_lock; this
        // cell covers the read-FAILURE arm.)
        let dir = tempfile::TempDir::new().expect("tempdir");
        let garbage = dir.path().join("scip-java-vtest.lock");
        std::fs::write(&garbage, [0xff, 0xfe, 0x00, 0xd8]).expect("write garbage");
        release_install_lock(&garbage, "holder-a");
        assert!(
            garbage.exists(),
            "an unreadable lock is left in place, not removed"
        );

        let as_dir = dir.path().join("scip-java-vother.lock");
        std::fs::create_dir(&as_dir).expect("mkdir at the lock path");
        release_install_lock(&as_dir, "holder-a");
        assert!(
            as_dir.is_dir(),
            "a lock path that cannot be read is left untouched"
        );
    }
}
