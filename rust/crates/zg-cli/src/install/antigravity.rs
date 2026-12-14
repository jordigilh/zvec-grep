use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};

use super::{
    AgentInstallResult, AgentOptions, InstallError, McpInstallTransport, atomic_write,
    ensure_newline, guidance_body, home_dir, jsonc_remove_path, jsonc_set_path, object_field_mut,
    parse_jsonc_object_options, read_if_exists, remove_jsonc_container, resolve_atomic_target,
    resolve_server_url, stdio_args,
};

const MANAGED_KEY: &str = "x-zvec-grep-managed";
const GUIDANCE_START: &str = "<!-- ZVEC_GREP_AGY_START -->";
const GUIDANCE_END: &str = "<!-- ZVEC_GREP_AGY_END -->";

pub(super) fn config_path() -> PathBuf {
    home_dir().join(".gemini/config/mcp_config.json")
}

fn is_managed(server: &Value) -> bool {
    server.get(MANAGED_KEY).and_then(Value::as_bool) == Some(true)
}

pub(super) fn install(options: &AgentOptions) -> Result<AgentInstallResult, InstallError> {
    let path = config_path();
    let body = guidance_body(
        "zvec_grep_search",
        "zvec_grep_rg",
        false,
        "\nUse the tool names below with `call_mcp_tool` on the `zvec_grep` server when tools are lazy-loaded.\n",
    );
    let block = format!("{GUIDANCE_START}\n{body}\n{GUIDANCE_END}");
    update_files(Some(&block), || install_server(&path, options))?;
    Ok(AgentInstallResult {
        config_path: Some(path),
        config_note: None,
    })
}

fn install_server(path: &Path, options: &AgentOptions) -> Result<(), InstallError> {
    let source = read_if_exists(path)?;
    let source = if source.trim().is_empty() {
        "{}\n"
    } else {
        &source
    };
    let mut root = parse_jsonc_object_options(path, source, "Antigravity", true)?;
    super::check_jsonc_server_keys(path, source, "mcpServers", "zvec_grep")?;
    let servers = object_field_mut(&mut root, "mcpServers", false, path)?;
    let current = servers.get("zvec_grep");
    let managed = current.filter(|server| is_managed(server));
    if current.is_some() && managed.is_none() && !options.force {
        return Err(InstallError::Message(format!(
            "Existing unmanaged zvec_grep MCP server found in {}. Re-run with --force to replace it for Antigravity.",
            path.display()
        )));
    }
    let existing = managed.and_then(Value::as_object);
    let server = server_settings(existing, options)?;
    let mut next = source.to_owned();
    if let Some(existing) = existing {
        for key in existing.keys().filter(|key| !server.contains_key(*key)) {
            next = jsonc_remove_path(&next, &["mcpServers", "zvec_grep", key])?;
        }
        for (key, value) in &server {
            if existing.get(key) != Some(value) {
                next = jsonc_set_path(&next, &["mcpServers", "zvec_grep", key], value)?;
            }
        }
    } else {
        next = jsonc_set_path(source, &["mcpServers", "zvec_grep"], &Value::Object(server))?;
    }
    if next != source {
        parse_jsonc_object_options(path, &next, "Antigravity", true)?;
        atomic_write(path, &ensure_newline(next))?;
    }
    Ok(())
}

fn server_settings(
    existing: Option<&Map<String, Value>>,
    options: &AgentOptions,
) -> Result<Map<String, Value>, InstallError> {
    let mut server = existing.cloned().unwrap_or_default();
    // Upstream's preserve_order build uses shift_remove; this fork's serde_json
    // keeps keys sorted, where remove is the order-preserving equivalent.
    match options.transport {
        McpInstallTransport::Stdio => {
            for key in ["serverUrl", "url", "headers", "oauth", "authProviderType"] {
                server.remove(key);
            }
            server.insert("command".to_owned(), json!("zg"));
            server.insert("args".to_owned(), json!(stdio_args(options.toolset)));
        }
        McpInstallTransport::Http => {
            let url = resolve_server_url()?;
            let prior_url = server.get("serverUrl").or_else(|| server.get("url"));
            if prior_url.and_then(Value::as_str) != Some(url.as_str()) {
                for key in ["headers", "oauth", "authProviderType"] {
                    server.remove(key);
                }
            }
            for key in ["command", "args", "cwd", "env", "url"] {
                server.remove(key);
            }
            server.insert("serverUrl".to_owned(), json!(url));
        }
    }
    server.insert("timeoutSeconds".to_owned(), json!(options.timeout_seconds));
    server.insert(MANAGED_KEY.to_owned(), json!(true));
    Ok(server)
}

pub(super) fn uninstall() -> Result<(), InstallError> {
    update_files(None, || {
        remove_jsonc_container(
            &config_path(),
            "Antigravity",
            is_managed,
            "mcpServers",
            true,
        )
    })
}

fn update_files(
    block: Option<&str>,
    write_config: impl FnOnce() -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let path = resolve_atomic_target(&home_dir().join(".gemini/AGENTS.md"), &mut HashSet::new())?;
    let original = match fs::read_to_string(&path) {
        Ok(source) => Some(source),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    let source = original.as_deref().unwrap_or_default();
    let next = updated_guidance(source, block).ok_or_else(|| {
        InstallError::Message(format!(
            "Unpaired zvec-grep guidance markers in {}",
            path.display()
        ))
    })?;
    if next == source {
        return write_config();
    }
    private_atomic_write(&path, &next)?;
    inject_test_user_edit(&path)?;
    if let Err(err) = write_config() {
        // Roll back only while the file is still the exact write this install
        // made; a concurrent user save must never be clobbered by the rollback.
        let outcome = restore_written_guidance(&path, &next, original.as_deref());
        return Err(rollback_message(err, &path, outcome));
    }
    Ok(())
}

/// Simulates a concurrent user save replacing the guidance file after this
/// install wrote it, through the same rename-replacement path an editor uses.
/// `ZVEC_GREP_TEST_USER_EDIT_AFTER_GUIDANCE` names the file to copy over the
/// guidance target; any I/O failure aborts the install rather than skipping
/// the edit. The hook is unconditional (not `cfg(test)`) because the
/// regression tests exercise the compiled binary.
fn inject_test_user_edit(path: &Path) -> Result<(), InstallError> {
    let Some(edit) = std::env::var_os("ZVEC_GREP_TEST_USER_EDIT_AFTER_GUIDANCE") else {
        return Ok(());
    };
    // A sibling temp keeps the final rename on the same filesystem, and the
    // copy preserves the user file's permission bits for the replacement.
    let temp = path.with_extension("zvec-test-edit.tmp");
    let edit = (|| -> Result<(), InstallError> {
        fs::copy(&edit, &temp)?;
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if edit.is_err() && temp.exists() {
        let _ = fs::remove_file(&temp);
    }
    edit
}

/// How a guidance rollback ended. `salvaged` names the sibling holding a
/// concurrent same-inode save (or a file that could not be re-verified or
/// unlinked) that was preserved instead of silently discarded; it is `None`
/// in the common no-race case.
#[derive(Debug, Eq, PartialEq)]
enum GuidanceOutcome {
    /// The pre-install guidance is back (or the created file is gone).
    Restored { salvaged: Option<PathBuf> },
    /// The file was not the install's write; it was left untouched. A
    /// recovery sibling was retained when a replaced file was recovered
    /// there instead of returned to its path.
    Foreign {
        retained: Option<PathBuf>,
        salvaged: Option<PathBuf>,
    },
    /// The restore could not complete or was not attempted. Without a
    /// retained sibling the published file still holds the verified
    /// pre-rollback content; with one, that content is preserved at the
    /// named sibling instead. `prepared` names the sibling holding the
    /// pre-install content when preparation succeeded but publication
    /// failed.
    FailedRestoration {
        retained: Option<PathBuf>,
        prepared: Option<PathBuf>,
    },
}

/// Rolls the guidance file back to its pre-install state without letting a
/// concurrent user save be clobbered.
///
/// Every rollback first steals the published file with an atomic rename to a
/// uniquely named sibling, so every later decision is content-bound to an
/// exclusively held object instead of a pathname. The stolen object is
/// verified byte-for-byte against the install's own write (`next`): a foreign
/// file — including one holding a concurrent in-place save made through the
/// same inode — mismatches and is returned to its vacated path through an
/// atomic no-replace `hard_link`, never overwritten. A verified object
/// doubles as the on-disk recovery copy of the content it holds; it is
/// unlinked only after its bytes are no longer at risk of losing their name
/// (published back, superseded by a newer user save, or replaced by the
/// restored content). On uninstall the verified `next` carries the user's
/// notes outside the managed block, and on install every user note is also
/// in the restore target, so no branch can lose user-owned bytes.
///
/// The restored content is prepared in a fresh sibling and published with
/// `hard_link` (metadata-only, fails with `AlreadyExists` when the vacated
/// path has been reoccupied), so the published file is never written in
/// place and an occupied path is never clobbered. A torn write can only tear
/// the private preparation file, never the published file. Editors that save
/// by rename-replacement — the norm — are fully protected at every step. For
/// a save held through an editor's long-lived descriptor, every site that
/// discards the stolen inode without publishing it back first re-reads it
/// one final time ([`discard_stolen`]): a save detectable at that re-read is
/// preserved at the named sibling and reported, never dropped silently. The
/// one irreducible residual is such a save landing between that final
/// re-read and the unlink — a microsecond window no OS lock can close
/// against a cooperative editor. Deliberate ownership-judgment asymmetry: an
/// *initial* read failure judges a file foreign (never proven ours), while a
/// re-read failure after verification keeps the file as a salvage sibling
/// (proven ours moments ago). On filesystems without hard-link support
/// (FAT/exFAT) every
/// publish degrades to a retained sibling or a truthful failure report,
/// never a clobber.
///
/// A process kill can leave named artifacts only: a `.zvec-grep-recovery`
/// sibling and possibly an atomic-write `*.{pid}.{uuid}.tmp` scratch from an
/// interrupted preparation (both uuid-named, never un-named data). Kill
/// windows leave either a vacant path with the content preserved at the
/// named sibling, or two identical names briefly during a publish commit.
/// The tests' `assert_no_recovery_sibling` filter sees only the
/// `.zvec-grep-recovery` class; the `.tmp` scratch is outside its scope.
///
/// The helper never converts the install's config error into a different
/// error class: every outcome is reported to the caller for messaging.
fn restore_written_guidance(path: &Path, next: &str, original: Option<&str>) -> GuidanceOutcome {
    let Some(original) = original else {
        return remove_created_file(path, next, &unique_recovery_sibling(path));
    };
    let stolen = unique_recovery_sibling(path);
    match fs::rename(path, &stolen) {
        Ok(()) => settle_stolen_original(path, &stolen, next, original),
        Err(error) if error.kind() == io::ErrorKind::NotFound => GuidanceOutcome::Foreign {
            retained: None,
            salvaged: None,
        },
        Err(_) => GuidanceOutcome::FailedRestoration {
            retained: None,
            prepared: None,
        },
    }
}

/// The result of the final, content-bound decision to drop the stolen
/// guidance file's name after its content is no longer needed at that name.
#[derive(Debug, Eq, PartialEq)]
enum Salvage {
    /// Still byte-identical to the install's write; unlinked (common case).
    Removed,
    /// A concurrent same-inode save landed in the rollback window; the bytes
    /// are preserved at the named sibling.
    Salvaged(PathBuf),
    /// The re-read failed, so continued ownership cannot be proven; the
    /// bytes are preserved at the named sibling.
    Unverified(PathBuf),
    /// Verified as the install's write, but the unlink failed; the name
    /// survives at the sibling.
    RemoveFailed(PathBuf),
}

/// The `salvaged` datum a [`GuidanceOutcome`] reports for a kept
/// [`Salvage`] result.
fn salvage_of(discarded: Salvage) -> Option<PathBuf> {
    match discarded {
        Salvage::Removed => None,
        Salvage::Salvaged(kept) | Salvage::Unverified(kept) | Salvage::RemoveFailed(kept) => {
            Some(kept)
        }
    }
}

/// Simulates a concurrent same-inode editor save (through a long-lived
/// descriptor) landing in the verify→unlink window, for the rollback
/// regression tests. `ZVEC_GREP_TEST_LATE_INODE_SAVE` names a file whose
/// bytes are written through an opened write handle to the stolen
/// path right before the final re-read. Unlike
/// `ZVEC_GREP_TEST_USER_EDIT_AFTER_GUIDANCE` — which runs before
/// `write_config` and may abort the install — this hook is best-effort and
/// never fails the rollback: any hook error leaves the bytes equal to the
/// install's write, which reads back as [`Salvage::Removed`]. The hook is
/// unconditional (not `cfg(test)`) because the regression tests exercise
/// the compiled binary; the seeded file's mode must stay owner-writable or
/// the hook's write fails silently.
fn inject_test_late_inode_save(stolen: &Path) {
    use std::io::Write as _;
    let Some(edit) = std::env::var_os("ZVEC_GREP_TEST_LATE_INODE_SAVE") else {
        return;
    };
    let Ok(bytes) = fs::read(&edit) else {
        return;
    };
    let Ok(mut file) = fs::OpenOptions::new().write(true).open(stolen) else {
        return;
    };
    let _ = file.write_all(&bytes);
    let _ = file.set_len(bytes.len() as u64);
}

/// The final decision before dropping the stolen guidance file's name. The
/// bytes are re-read one last time after the test hook so a concurrent
/// same-inode save that landed since verification — or any file that can no
/// longer be proven to be this install's write — is preserved at the named
/// sibling instead of silently unlinked.
fn discard_stolen(stolen: &Path, next: &str) -> Salvage {
    inject_test_late_inode_save(stolen);
    match fs::read(stolen) {
        Ok(bytes) if bytes == next.as_bytes() => match fs::remove_file(stolen) {
            Ok(()) => Salvage::Removed,
            Err(_) => Salvage::RemoveFailed(stolen.to_path_buf()),
        },
        Ok(_) => Salvage::Salvaged(stolen.to_path_buf()),
        Err(_) => Salvage::Unverified(stolen.to_path_buf()),
    }
}

/// Decides the fate of a stolen pre-existing guidance file. The verified
/// object prepares the restored content in a fresh sibling and publishes it
/// with an atomic no-replace link; every failure retains the bytes under a
/// known name and reports truthfully.
fn settle_stolen_original(
    path: &Path,
    stolen: &Path,
    next: &str,
    original: &str,
) -> GuidanceOutcome {
    settle_stolen_original_with_perm_copy(path, stolen, next, original, |path, permissions| {
        fs::set_permissions(path, permissions.clone())
    })
}

/// [`settle_stolen_original`] with an injectable permission-copy step for
/// the rollback fault-injection test.
fn settle_stolen_original_with_perm_copy(
    path: &Path,
    stolen: &Path,
    next: &str,
    original: &str,
    perm_copy: impl Fn(&Path, &fs::Permissions) -> io::Result<()>,
) -> GuidanceOutcome {
    match fs::read(stolen) {
        Ok(bytes) if bytes == next.as_bytes() => {
            // Verified installer content: prepare and publish the restore.
        }
        Ok(_) => return return_stolen(path, stolen),
        Err(_) => {
            return GuidanceOutcome::Foreign {
                retained: Some(stolen.to_path_buf()),
                salvaged: None,
            };
        }
    }
    let restored = unique_recovery_sibling(path);
    if prepare_restored_file_via(&restored, stolen, original, perm_copy).is_err() {
        // The published file was never touched. If preparation got far
        // enough to create the sibling, it holds the pre-install content
        // and must stay named — never deleted un-named. Try to hand the
        // verified content back; whoever reoccupied the vacated path in
        // the meantime keeps their file either way.
        let prepared = fs::symlink_metadata(&restored).is_ok().then_some(restored);
        return match fs::hard_link(stolen, path) {
            Ok(()) => {
                let _ = fs::remove_file(stolen);
                GuidanceOutcome::FailedRestoration {
                    retained: None,
                    prepared,
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let salvaged = salvage_of(discard_stolen(stolen, next));
                match prepared {
                    Some(restored) => GuidanceOutcome::Foreign {
                        retained: Some(restored),
                        salvaged,
                    },
                    None => GuidanceOutcome::Foreign {
                        retained: None,
                        salvaged,
                    },
                }
            }
            Err(_) => GuidanceOutcome::FailedRestoration {
                retained: Some(stolen.to_path_buf()),
                prepared,
            },
        };
    }
    match fs::hard_link(&restored, path) {
        Ok(()) => {
            let _ = fs::remove_file(&restored);
            GuidanceOutcome::Restored {
                salvaged: salvage_of(discard_stolen(stolen, next)),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // A newer user save occupies the vacated path: keep theirs and
            // keep the restored pre-install content at the named sibling.
            GuidanceOutcome::Foreign {
                retained: Some(restored),
                salvaged: salvage_of(discard_stolen(stolen, next)),
            }
        }
        Err(_) => match fs::hard_link(stolen, path) {
            Ok(()) => {
                let _ = fs::remove_file(stolen);
                GuidanceOutcome::FailedRestoration {
                    retained: None,
                    prepared: Some(restored),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                GuidanceOutcome::Foreign {
                    retained: Some(restored),
                    salvaged: salvage_of(discard_stolen(stolen, next)),
                }
            }
            Err(_) => GuidanceOutcome::FailedRestoration {
                retained: Some(stolen.to_path_buf()),
                prepared: Some(restored),
            },
        },
    }
}

/// Returns a stolen foreign file to its vacated path with an atomic
/// no-replace link; a reoccupied path keeps its current file and the stolen
/// bytes stay named at the sibling.
fn return_stolen(path: &Path, stolen: &Path) -> GuidanceOutcome {
    match fs::hard_link(stolen, path) {
        Ok(()) => {
            let _ = fs::remove_file(stolen);
            GuidanceOutcome::Foreign {
                retained: None,
                salvaged: None,
            }
        }
        Err(_) => GuidanceOutcome::Foreign {
            retained: Some(stolen.to_path_buf()),
            salvaged: None,
        },
    }
}

/// Writes the restored content to a fresh uniquely named file, private
/// from its first byte: the scratch is created never wider than 0o600 on
/// Unix (umask may only narrow it further). The stolen object's permission
/// bits are then copied for exact-mode parity as a hard step — a copy
/// failure is an error, and the restored file is never published with an
/// unverified mode. The prepared sibling is never deleted un-named on
/// failure: it holds the pre-install content and is reported by name.
fn prepare_restored_file_via(
    restored: &Path,
    stolen: &Path,
    original: &str,
    perm_copy: impl Fn(&Path, &fs::Permissions) -> io::Result<()>,
) -> Result<(), InstallError> {
    private_atomic_write(restored, original)?;
    let metadata = fs::metadata(stolen).map_err(InstallError::Io)?;
    perm_copy(restored, &metadata.permissions()).map_err(InstallError::Io)
}

/// [`atomic_write`](super::atomic_write)'s discipline with a scratch that is
/// private from creation:
/// on Unix the scratch is opened with mode 0o600, and umask can only narrow
/// it, so a sibling holding the user's pre-install content is never
/// group- or other-readable before the parity permission copy runs.
/// A best-effort permission copy from the target runs before publication
/// (deliberately weaker than `atomic_write`'s hard `?` — the content is
/// already safely private at 0600, so a mode-copy failure must not abort
/// the write). The scratch's kill-window survivor class and uuid naming
/// match [`atomic_write`](super::atomic_write)'s (install.rs) — that
/// shared helper and its consumers stay untouched.
fn private_atomic_write(path: &Path, content: &str) -> Result<(), InstallError> {
    use std::io::Write as _;
    let target = resolve_atomic_target(path, &mut HashSet::new())?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = target.with_file_name(format!(
        "{}.{}.{}.tmp",
        target.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let result = (|| -> Result<(), io::Error> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        // Best-effort permission parity before publication: the content is
        // already safely private (0600), so a copy failure must not abort
        // the write. Deliberately weaker than `atomic_write`'s hard `?`.
        if let Ok(metadata) = fs::metadata(&target) {
            let _ = fs::set_permissions(&temporary, metadata.permissions());
        }
        fs::rename(&temporary, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(InstallError::Io)
}

/// Renames the created guidance file to a unique sibling so its fate is
/// decided on an exclusively held object, then settles the stolen file.
/// A vanished file is the rollback's goal state, so it counts as restored.
fn remove_created_file(path: &Path, next: &str, stolen_path: &Path) -> GuidanceOutcome {
    if let Err(error) = fs::rename(path, stolen_path) {
        return if error.kind() == io::ErrorKind::NotFound {
            GuidanceOutcome::Restored { salvaged: None }
        } else {
            // The file still sits untouched at the published path.
            GuidanceOutcome::FailedRestoration {
                retained: None,
                prepared: None,
            }
        };
    }
    settle_stolen_file(path, stolen_path, next)
}

/// Decides the fate of the stolen file: our own write is deleted after the
/// content-bound read; a concurrent replacement is returned to its vacant
/// path, or retained as the named recovery copy when a newer save already
/// occupies it; unreadable content is kept rather than judged. A
/// concurrent same-inode save landing between the initial verification and
/// the discard — or a discard that cannot proceed — is preserved at the
/// named sibling and reported as `salvaged`.
fn settle_stolen_file(path: &Path, stolen_path: &Path, next: &str) -> GuidanceOutcome {
    match fs::read(stolen_path) {
        Ok(bytes) if bytes == next.as_bytes() => match discard_stolen(stolen_path, next) {
            Salvage::Removed => GuidanceOutcome::Restored { salvaged: None },
            Salvage::Salvaged(kept) | Salvage::Unverified(kept) => GuidanceOutcome::Restored {
                salvaged: Some(kept),
            },
            Salvage::RemoveFailed(kept) => GuidanceOutcome::FailedRestoration {
                retained: Some(kept),
                prepared: None,
            },
        },
        Ok(_) => return_stolen(path, stolen_path),
        Err(_) => GuidanceOutcome::Foreign {
            retained: Some(stolen_path.to_path_buf()),
            salvaged: None,
        },
    }
}

/// A unique rollback sibling, following the same pid+uuid discipline as the
/// `atomic_write` temp names in install.rs. Uniqueness matters because a
/// retained recovery copy must never be overwritten by a later rollback.
fn unique_recovery_sibling(path: &Path) -> PathBuf {
    let name = path.file_name().map_or_else(
        || "guidance".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    path.with_file_name(format!(
        "{}.{}.{}.zvec-grep-recovery",
        name,
        std::process::id(),
        uuid::Uuid::new_v4(),
    ))
}

/// The install error a rollback outcome reports; the config error's cause
/// always stays first and the error class is never converted beyond the
/// established Message re-wrap. A salvage sentence is appended to the same
/// "Additionally" segment whenever `salvaged` names a kept sibling: one
/// clause truthful for every kept sub-case (a concurrent save, an
/// unverifiable re-read, or a failed unlink).
fn rollback_message(err: InstallError, path: &Path, outcome: GuidanceOutcome) -> InstallError {
    let (base, salvaged) = match outcome {
        GuidanceOutcome::Restored { salvaged } => (None, salvaged),
        GuidanceOutcome::Foreign {
            retained: None,
            salvaged,
        } => (
            Some(format!(
                "Additionally, {} changed or was removed after install; keeping the current file",
                path.display()
            )),
            salvaged,
        ),
        GuidanceOutcome::Foreign {
            retained: Some(kept),
            salvaged,
        } => (
            Some(format!(
                "Additionally, {} changed or was removed after install; keeping the current file; the superseded file was kept at {}",
                path.display(),
                kept.display()
            )),
            salvaged,
        ),
        GuidanceOutcome::FailedRestoration {
            retained: None,
            prepared: None,
        } => (
            Some(format!(
                "Additionally, restoration of {} failed; the guidance file was left as this operation last wrote it",
                path.display()
            )),
            None,
        ),
        GuidanceOutcome::FailedRestoration {
            retained: Some(kept),
            prepared: None,
        } => (
            Some(format!(
                "Additionally, restoration of {} failed; the zvec-grep guidance was kept at {}",
                path.display(),
                kept.display()
            )),
            None,
        ),
        GuidanceOutcome::FailedRestoration {
            retained: None,
            prepared: Some(kept),
        } => (
            Some(format!(
                "Additionally, restoration of {} failed; the pre-install guidance was kept at {}",
                path.display(),
                kept.display()
            )),
            None,
        ),
        GuidanceOutcome::FailedRestoration {
            retained: Some(next_copy),
            prepared: Some(original_copy),
        } => (
            Some(format!(
                "Additionally, restoration of {} failed; the zvec-grep guidance was kept at {}; the pre-install guidance was kept at {}",
                path.display(),
                next_copy.display(),
                original_copy.display()
            )),
            None,
        ),
    };
    let salvage = salvaged.as_ref().map(|kept| {
        format!(
            "the guidance this install wrote could not be cleanly discarded and was kept at {}",
            kept.display()
        )
    });
    match (base, salvage) {
        (None, None) => err,
        (None, Some(salvage)) => InstallError::Message(format!("{err}\nAdditionally, {salvage}")),
        (Some(base), None) => InstallError::Message(format!("{err}\n{base}")),
        (Some(base), Some(salvage)) => InstallError::Message(format!("{err}\n{base}; {salvage}")),
    }
}

fn updated_guidance(source: &str, block: Option<&str>) -> Option<String> {
    let (bom, text) = source
        .strip_prefix('\u{feff}')
        .map_or(("", source), |s| ("\u{feff}", s));
    let mut result = String::from(bom);
    let mut replacement = block.map(|block| format!("{block}\n"));
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        match line.trim() {
            GUIDANCE_START if !inside => {
                if let Some(block) = replacement.take() {
                    result.push_str(&block);
                }
                inside = true;
            }
            GUIDANCE_END if inside => inside = false,
            GUIDANCE_START | GUIDANCE_END => return None,
            _ if !inside => result.push_str(line),
            _ => {}
        }
    }
    if let Some(block) = replacement {
        result.insert_str(bom.len(), &block);
    }
    (!inside).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guidance_file() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("guidance directory");
        let path = directory.path().join("AGENTS.md");
        (directory, path)
    }

    fn assert_no_recovery_sibling(directory: &Path) {
        let strays = fs::read_dir(directory)
            .expect("directory listing")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains("zvec-grep-recovery")
            })
            .count();
        assert_eq!(strays, 0, "no recovery sibling may survive");
    }

    #[test]
    fn a_foreign_edit_is_left_alone() {
        let (directory, path) = guidance_file();
        fs::write(&path, "USER EDIT\n").expect("user save");
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(
            outcome,
            GuidanceOutcome::Foreign {
                retained: None,
                salvaged: None
            }
        );
        assert_eq!(fs::read_to_string(&path).expect("kept"), "USER EDIT\n");
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn an_owned_write_is_restored_via_a_fresh_file() {
        let (directory, path) = guidance_file();
        fs::write(&path, "installer write\n").expect("install write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("user mode");
        }
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(outcome, GuidanceOutcome::Restored { salvaged: None });
        assert_eq!(fs::read_to_string(&path).expect("restored"), "original\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "the restored file keeps the user's mode"
            );
        }
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_file_the_install_created_is_removed() {
        let (directory, path) = guidance_file();
        fs::write(&path, "installer write").expect("install write");
        let outcome = restore_written_guidance(&path, "installer write", None);
        assert_eq!(outcome, GuidanceOutcome::Restored { salvaged: None });
        assert!(!path.exists());
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_vanished_created_file_is_already_rolled_back() {
        let (directory, path) = guidance_file();
        let outcome = restore_written_guidance(&path, "installer write", None);
        assert_eq!(outcome, GuidanceOutcome::Restored { salvaged: None });
        assert!(!path.exists());
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_stolen_replacement_returns_to_its_vacant_path() {
        // The steal has happened: the replaced file sits in the sibling while
        // the original path is vacant, so settle must hand it back.
        let (directory, path) = guidance_file();
        let stolen = unique_recovery_sibling(&path);
        fs::write(&stolen, "USER SAVE\n").expect("stolen replacement");
        let outcome = settle_stolen_file(&path, &stolen, "installer write");
        assert_eq!(
            outcome,
            GuidanceOutcome::Foreign {
                retained: None,
                salvaged: None
            }
        );
        assert_eq!(fs::read_to_string(&path).expect("returned"), "USER SAVE\n");
        assert!(!stolen.exists());
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn an_occupied_path_retains_the_stolen_replacement() {
        let (directory, path) = guidance_file();
        fs::write(&path, "NEWER SAVE\n").expect("newer save at the path");
        let stolen = unique_recovery_sibling(&path);
        fs::write(&stolen, "STOLEN SAVE\n").expect("stolen replacement");
        let outcome = settle_stolen_file(&path, &stolen, "installer write");
        assert_eq!(
            outcome,
            GuidanceOutcome::Foreign {
                retained: Some(stolen.clone()),
                salvaged: None
            }
        );
        assert_eq!(
            fs::read_to_string(&path).expect("current kept"),
            "NEWER SAVE\n"
        );
        assert_eq!(
            fs::read_to_string(&stolen).expect("retained"),
            "STOLEN SAVE\n"
        );
        let _ = fs::remove_file(&stolen);
        drop(directory);
    }

    #[test]
    fn non_utf8_content_is_foreign_and_kept() {
        let (directory, path) = guidance_file();
        fs::write(&path, [0xff, 0xfe, 0x00]).expect("binary user save");
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(
            outcome,
            GuidanceOutcome::Foreign {
                retained: None,
                salvaged: None
            }
        );
        assert_eq!(fs::read(&path).expect("kept"), [0xff, 0xfe, 0x00]);
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_missing_file_cannot_be_restored_or_recreated() {
        let (directory, path) = guidance_file();
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(
            outcome,
            GuidanceOutcome::Foreign {
                retained: None,
                salvaged: None
            }
        );
        assert!(!path.exists());
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn every_outcome_reports_its_own_message() {
        let path = Path::new("AGENTS.md");
        let err = InstallError::Message("config failed".into());
        let restored = rollback_message(err, path, GuidanceOutcome::Restored { salvaged: None });
        let text = format!("{restored}");
        assert_eq!(text, "config failed");

        let err = InstallError::Message("config failed".into());
        let foreign = rollback_message(
            err,
            path,
            GuidanceOutcome::Foreign {
                retained: None,
                salvaged: None,
            },
        );
        let text = format!("{foreign}");
        assert!(text.contains("changed or was removed after install; keeping the current file"));

        let err = InstallError::Message("config failed".into());
        let kept = unique_recovery_sibling(path);
        let foreign = rollback_message(
            err,
            path,
            GuidanceOutcome::Foreign {
                retained: Some(kept.clone()),
                salvaged: None,
            },
        );
        let text = format!("{foreign}");
        assert!(text.contains("the superseded file was kept at"));
        assert!(text.contains(kept.to_string_lossy().as_ref()));

        let err = InstallError::Message("config failed".into());
        let failed = rollback_message(
            err,
            path,
            GuidanceOutcome::FailedRestoration {
                retained: None,
                prepared: None,
            },
        );
        let text = format!("{failed}");
        assert!(text.contains("restoration of AGENTS.md failed"));
        assert!(text.contains("left as this operation last wrote it"));

        let err = InstallError::Message("config failed".into());
        let kept = unique_recovery_sibling(path);
        let failed = rollback_message(
            err,
            path,
            GuidanceOutcome::FailedRestoration {
                retained: Some(kept.clone()),
                prepared: None,
            },
        );
        let text = format!("{failed}");
        assert!(text.contains("restoration of AGENTS.md failed"));
        assert!(text.contains("the zvec-grep guidance was kept at"));
        assert!(text.contains(kept.to_string_lossy().as_ref()));

        let err = InstallError::Message("config failed".into());
        let kept = unique_recovery_sibling(path);
        let failed = rollback_message(
            err,
            path,
            GuidanceOutcome::FailedRestoration {
                retained: None,
                prepared: Some(kept.clone()),
            },
        );
        let text = format!("{failed}");
        assert!(text.contains("restoration of AGENTS.md failed"));
        assert!(text.contains("the pre-install guidance was kept at"));
        assert!(text.contains(kept.to_string_lossy().as_ref()));

        let err = InstallError::Message("config failed".into());
        let next_copy = unique_recovery_sibling(path);
        let original_copy = unique_recovery_sibling(path);
        let failed = rollback_message(
            err,
            path,
            GuidanceOutcome::FailedRestoration {
                retained: Some(next_copy.clone()),
                prepared: Some(original_copy.clone()),
            },
        );
        let text = format!("{failed}");
        assert!(text.contains("restoration of AGENTS.md failed"));
        assert!(text.contains("the zvec-grep guidance was kept at"));
        assert!(text.contains(next_copy.to_string_lossy().as_ref()));
        assert!(text.contains("the pre-install guidance was kept at"));
        assert!(text.contains(original_copy.to_string_lossy().as_ref()));
    }

    #[test]
    fn a_save_arriving_during_restore_is_never_clobbered() {
        // The steal has happened: the verified install write sits at the
        // sibling while a NEWER user save occupies the vacated path. The
        // publish must refuse to replace it and must keep the pre-install
        // content at the named sibling instead.
        let (directory, path) = guidance_file();
        let next = "installer write\n";
        let original = "original\n";
        let stolen = unique_recovery_sibling(&path);
        fs::write(&stolen, next).expect("verified install write");
        fs::write(&path, "NEWER SAVE\n").expect("newer user save");
        let outcome = settle_stolen_original(&path, &stolen, next, original);
        let GuidanceOutcome::Foreign {
            retained: Some(kept),
            salvaged: None,
        } = outcome
        else {
            panic!("occupied publish must retain the restore: {outcome:?}");
        };
        assert_eq!(
            fs::read_to_string(&path).expect("user save kept"),
            "NEWER SAVE\n"
        );
        assert_eq!(fs::read_to_string(&kept).expect("kept original"), original);
        assert!(!stolen.exists(), "the verified install write is consumed");
        let _ = fs::remove_file(&kept);
        drop(directory);
    }

    #[test]
    #[cfg(unix)]
    fn a_failed_preparation_keeps_the_stolen_file_named_and_intact() {
        // Fault injection: after the steal, a read-only parent makes both the
        // restored-file preparation and the return of the stolen file fail.
        // The published path was never written, so nothing can be torn: the
        // verified content survives at the named sibling and is reported.
        // (Publishing is a metadata-only hard_link, so a torn write can only
        // ever tear the private preparation file; a portable mid-write tear
        // injection does not exist, structurally there is nothing to tear.)
        use std::os::unix::fs::PermissionsExt;
        let (directory, path) = guidance_file();
        let next = "USER NOTES\nblock\n";
        fs::write(&path, next).expect("verified write");
        let stolen = unique_recovery_sibling(&path);
        fs::rename(&path, &stolen).expect("steal");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o555))
            .expect("read-only parent");
        if fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(directory.path().join("probe"))
            .is_ok()
        {
            // The chmod does not constrain this user (for example a rootful
            // container); the fault cannot be injected here.
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("writable again");
            return;
        }
        let outcome = settle_stolen_original(&path, &stolen, next, "original\n");
        assert_eq!(
            outcome,
            GuidanceOutcome::FailedRestoration {
                retained: Some(stolen.clone()),
                prepared: None
            }
        );
        assert_eq!(fs::read_to_string(&stolen).expect("intact"), next);
        assert!(!path.exists(), "the published path was never written");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
            .expect("writable again");
        fs::remove_file(&stolen).expect("drop retained sibling");
        let _ = fs::remove_file(directory.path().join("probe"));
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_failed_permission_copy_never_publishes_an_unverified_mode() {
        // The parity permission copy fails after the pre-install content is
        // already on disk. Nothing may be published with an unverified mode;
        // the prepared sibling must survive and be reported with its
        // content identity, and the verified guidance returns to the path.
        let (directory, path) = guidance_file();
        let next = "USER NOTES\nblock\n";
        let original = "USER NOTES\nblock\noriginal lines\n";
        fs::write(&path, next).expect("verified write");
        let stolen = unique_recovery_sibling(&path);
        fs::rename(&path, &stolen).expect("steal");
        let outcome =
            settle_stolen_original_with_perm_copy(&path, &stolen, next, original, |_, _| {
                Err(io::Error::other("copy failed"))
            });
        let GuidanceOutcome::FailedRestoration {
            retained: None,
            prepared: Some(kept),
        } = outcome
        else {
            panic!("failed parity copy must retain the prepared sibling: {outcome:?}");
        };
        assert_eq!(fs::read_to_string(&path).expect("guidance back"), next);
        assert_eq!(fs::read_to_string(&kept).expect("kept original"), original);
        #[cfg(unix)]
        {
            // perm_copy failed, so the sibling still has its creation-private
            // mode: no group or other bit can have appeared.
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&kept)
                .expect("kept metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "unverified sibling must stay private");
        }
        assert!(!stolen.exists(), "the verified content is back at the path");
        let _ = fs::remove_file(&kept);
        drop(directory);
    }

    #[test]
    #[cfg(unix)]
    fn a_prepared_sibling_is_never_group_or_world_readable() {
        // open(2) applies mode & ~umask, and umask can only clear bits, so
        // the umask-independent invariant of private_atomic_write is that no
        // group or other permission bit can ever appear — the exact
        // not-world-readable property the permissions review asked for.
        use std::os::unix::fs::PermissionsExt;
        let (directory, _path) = guidance_file();
        let target = directory.path().join("prepared");
        private_atomic_write(&target, "original\n").expect("prepare");
        let mode = fs::metadata(&target)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "group and other bits must never appear");
        drop(directory);
    }

    #[test]
    #[cfg(unix)]
    fn an_unlinkable_stolen_created_file_stays_named_and_fails_truthfully() {
        // Fault injection mirroring a_failed_preparation_…: a read-only
        // parent makes the unlink fail after the content-bound read
        // verified the file as the install's own write. settle_stolen_file
        // must report FailedRestoration naming the retained sibling — the
        // deliberate divergence from the Some-original branch, which folds
        // a failed unlink into Restored{salvaged}.
        use std::os::unix::fs::PermissionsExt;
        let (directory, path) = guidance_file();
        let next = "installer write\n";
        fs::write(&path, next).expect("install write");
        let stolen = unique_recovery_sibling(&path);
        fs::rename(&path, &stolen).expect("steal");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o555))
            .expect("read-only parent");
        if fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(directory.path().join("probe"))
            .is_ok()
        {
            // The chmod does not constrain this user (for example a rootful
            // container); the fault cannot be injected here.
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
                .expect("writable again");
            return;
        }
        let outcome = settle_stolen_file(&path, &stolen, next);
        assert_eq!(
            outcome,
            GuidanceOutcome::FailedRestoration {
                retained: Some(stolen.clone()),
                prepared: None
            }
        );
        assert_eq!(fs::read_to_string(&stolen).expect("intact"), next);
        assert!(!path.exists(), "the created file stays off its path");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))
            .expect("writable again");
        fs::remove_file(&stolen).expect("drop retained sibling");
        let _ = fs::remove_file(directory.path().join("probe"));
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_still_owned_stolen_file_is_discarded() {
        let (directory, path) = guidance_file();
        let stolen = unique_recovery_sibling(&path);
        fs::write(&stolen, "installer write\n").expect("verified write");
        assert_eq!(
            discard_stolen(&stolen, "installer write\n"),
            Salvage::Removed
        );
        assert!(!stolen.exists());
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_late_same_inode_save_is_salvaged_not_dropped() {
        let (directory, path) = guidance_file();
        let stolen = unique_recovery_sibling(&path);
        fs::write(&stolen, "installer write\n").expect("verified write");
        // The same-inode save an editor's long-lived descriptor makes after
        // verification but before the unlink.
        fs::write(&stolen, "USER LATE SAVE\n").expect("late save");
        assert_eq!(
            discard_stolen(&stolen, "installer write\n"),
            Salvage::Salvaged(stolen.clone())
        );
        assert_eq!(
            fs::read_to_string(&stolen).expect("salvaged"),
            "USER LATE SAVE\n"
        );
        let _ = fs::remove_file(&stolen);
        drop(directory);
    }

    #[test]
    fn an_unverifiable_stolen_file_is_kept() {
        let (directory, path) = guidance_file();
        let stolen = unique_recovery_sibling(&path);
        fs::write(&stolen, "installer write\n").expect("verified write");
        // The re-read must fail: a directory cannot be read as a file.
        fs::remove_file(&stolen).expect("clear the name");
        fs::create_dir(&stolen).expect("unreadable object");
        assert_eq!(
            discard_stolen(&stolen, "installer write\n"),
            Salvage::Unverified(stolen.clone())
        );
        assert!(stolen.is_dir(), "the unverified object is kept");
        fs::remove_dir(&stolen).expect("drop kept object");
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn salvage_sentences_report_every_kept_sibling() {
        let path = Path::new("AGENTS.md");
        let err = InstallError::Message("config failed".into());
        let kept = unique_recovery_sibling(path);
        let restored = rollback_message(
            err,
            path,
            GuidanceOutcome::Restored {
                salvaged: Some(kept.clone()),
            },
        );
        let text = format!("{restored}");
        assert_eq!(
            text,
            format!(
                "config failed\nAdditionally, the guidance this install wrote could not be cleanly discarded and was kept at {}",
                kept.display()
            )
        );

        let err = InstallError::Message("config failed".into());
        let foreign = rollback_message(
            err,
            path,
            GuidanceOutcome::Foreign {
                retained: None,
                salvaged: Some(kept.clone()),
            },
        );
        let text = format!("{foreign}");
        assert_eq!(
            text,
            format!(
                "config failed\nAdditionally, AGENTS.md changed or was removed after install; keeping the current file; the guidance this install wrote could not be cleanly discarded and was kept at {}",
                kept.display()
            )
        );

        let err = InstallError::Message("config failed".into());
        let retained = unique_recovery_sibling(path);
        let foreign = rollback_message(
            err,
            path,
            GuidanceOutcome::Foreign {
                retained: Some(retained.clone()),
                salvaged: Some(kept.clone()),
            },
        );
        let text = format!("{foreign}");
        assert_eq!(
            text,
            format!(
                "config failed\nAdditionally, AGENTS.md changed or was removed after install; keeping the current file; the superseded file was kept at {}; the guidance this install wrote could not be cleanly discarded and was kept at {}",
                retained.display(),
                kept.display()
            )
        );
    }
}
