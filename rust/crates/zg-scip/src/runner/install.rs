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
/// every call — a corrupt cache cannot silently serve — and a failed
/// download leaves no partial file behind.
///
/// # Errors
///
/// [`ScipError::InstallFailed`] when the download or verification fails.
pub fn ensure_installed(
    cache_dir: &Path,
    artifact: &PinnedArtifact,
    downloader: &dyn Downloader,
) -> Result<PathBuf, ScipError> {
    let binary_path = cache_dir.join(artifact.file_stem());
    if binary_path.exists() {
        match verify_digest(&binary_path, &artifact.sha256) {
            Ok(()) => return Ok(binary_path),
            // A corrupt cache (truncated write, bit rot) self-heals through
            // the verified re-download instead of wedging every future job
            // on InstallFailed (OCR round-1 finding on install.rs:134).
            Err(_) => {
                let _ = std::fs::remove_file(&binary_path);
            }
        }
    }
    std::fs::create_dir_all(cache_dir).map_err(ScipError::Io)?;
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
    make_executable(&temp_path)?;
    std::fs::rename(&temp_path, &binary_path).map_err(ScipError::Io)?;
    Ok(binary_path)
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
        // re-download instead of wedging every future job (OCR round-1
        // finding on install.rs:134).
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
}
