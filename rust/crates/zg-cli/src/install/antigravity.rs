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

use std::io::{Read, Seek, SeekFrom};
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
    atomic_write(&path, &next)?;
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

/// How a guidance rollback ended.
#[derive(Debug, Eq, PartialEq)]
enum GuidanceOutcome {
    /// The pre-install guidance is back (or the created file is gone).
    Restored,
    /// The file was not the install's write; it was left untouched. A
    /// recovery sibling was retained when a replaced file was recovered
    /// there instead of returned to its path.
    Foreign { retained: Option<PathBuf> },
    /// The restore could not complete or was not attempted; the guidance
    /// file was left exactly as this operation last wrote it.
    FailedRestoration,
    /// The restore and its recovery write both failed; the file may be torn.
    /// The safety copy of the pre-restore content was kept.
    Damaged { backup: PathBuf },
}

/// Rolls the guidance file back to its pre-install state without letting a
/// concurrent user save be clobbered.
///
/// Ownership is proven by reading the file's bytes through a read-write
/// handle, bound to the opened file across POSIX renames and Windows
/// replacements; a rename-replacement is never reachable by the restore
/// write. The proof is byte-wise, so a non-UTF-8 user replacement simply
/// mismatches. A verified on-disk copy of the current content (which on
/// uninstall carries the user's notes outside the managed block) is written
/// to a uniquely named sibling before any destructive write: without the
/// copy the restore is not attempted, and a process kill mid-write leaves
/// the content recoverable from that sibling, which a `Damaged` outcome
/// retains and names. A failed restore is repaired by re-writing the
/// verified content from memory, and a created file is removed through a
/// steal-inspect-decide rename dance: the file is renamed to a unique
/// sibling first, so the removal decision is bound to a verified,
/// exclusively-held object rather than a pathname; a replaced file is
/// returned to its path via an atomic no-replace link, or retained in the
/// sibling instead of being deleted; a kill there leaves at worst a vacant
/// path with the content preserved at the named sibling.
///
/// The helper never converts the install's config error into a different
/// error class: every outcome is reported to the caller for messaging.
fn restore_written_guidance(path: &Path, next: &str, original: Option<&str>) -> GuidanceOutcome {
    restore_written_guidance_via(
        path,
        next,
        original,
        io::Write::write_all,
        io::Write::write_all,
    )
}

/// [`restore_written_guidance`] with injectable write steps for the rollback
/// fault-injection tests. The production path passes `write_all` twice.
#[allow(clippy::too_many_lines, reason = "the safety-copy walk is one story")]
fn restore_written_guidance_via(
    path: &Path,
    next: &str,
    original: Option<&str>,
    restore_write: impl Fn(&mut fs::File, &[u8]) -> io::Result<()>,
    recovery_write: impl Fn(&mut fs::File, &[u8]) -> io::Result<()>,
) -> GuidanceOutcome {
    let Some(original) = original else {
        return remove_created_file(path, next, &unique_recovery_sibling(path));
    };
    let Ok(mut file) = fs::OpenOptions::new().read(true).write(true).open(path) else {
        return GuidanceOutcome::Foreign { retained: None };
    };
    let mut current = Vec::new();
    if file.read_to_end(&mut current).is_err() || current != next.as_bytes() {
        return GuidanceOutcome::Foreign { retained: None };
    }
    // The verified `next` may carry user notes outside the managed block
    // (the uninstall flow), and it is the only on-disk instance: keep a
    // durable, uniquely named copy before any destructive write. Without
    // the copy, do not attempt the restore.
    let safety = unique_recovery_sibling(path);
    if atomic_write(&safety, next).is_err() {
        return GuidanceOutcome::FailedRestoration;
    }
    let restored = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| restore_write(&mut file, original.as_bytes()))
        .and_then(|()| file.set_len(original.len() as u64));
    if restored.is_ok() {
        let _ = fs::remove_file(&safety);
        return GuidanceOutcome::Restored;
    }
    // The write stopped mid-content at position k: seek back and restore
    // the verified content from memory, so a partial restore never leaves
    // a torn mix behind when the recovery write succeeds.
    let recovered = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| recovery_write(&mut file, next.as_bytes()))
        .and_then(|()| file.set_len(next.len() as u64));
    if recovered.is_ok() {
        let _ = fs::remove_file(&safety);
        return GuidanceOutcome::FailedRestoration;
    }
    GuidanceOutcome::Damaged { backup: safety }
}

/// Renames the created guidance file to a unique sibling so its fate is
/// decided on an exclusively held object, then settles the stolen file.
/// A vanished file is the rollback's goal state, so it counts as restored.
fn remove_created_file(path: &Path, next: &str, stolen_path: &Path) -> GuidanceOutcome {
    if let Err(error) = fs::rename(path, stolen_path) {
        return if error.kind() == io::ErrorKind::NotFound {
            GuidanceOutcome::Restored
        } else {
            GuidanceOutcome::FailedRestoration
        };
    }
    settle_stolen_file(path, stolen_path, next)
}

/// Decides the fate of the stolen file: our own write is deleted after the
/// content-bound read; a concurrent replacement is returned to its vacant
/// path, or retained as the named recovery copy when a newer save already
/// occupies it; unreadable content is kept rather than judged.
fn settle_stolen_file(path: &Path, stolen_path: &Path, next: &str) -> GuidanceOutcome {
    match fs::read(stolen_path) {
        Ok(bytes) if bytes == next.as_bytes() => match fs::remove_file(stolen_path) {
            Ok(()) => GuidanceOutcome::Restored,
            Err(_) => GuidanceOutcome::FailedRestoration,
        },
        Ok(_) => {
            // hard_link never replaces an existing target (link(2) /
            // CreateHardLinkW fail with AlreadyExists), so the return of the
            // stolen file is a single atomic no-replace syscall: a save that
            // reaches the path in the meantime survives, and occupancy and
            // return are decided together. Hardlink-less filesystems and
            // permission errors alike degrade to retaining the sibling —
            // always the safe direction.
            match fs::hard_link(stolen_path, path) {
                Ok(()) => {
                    let _ = fs::remove_file(stolen_path);
                    GuidanceOutcome::Foreign { retained: None }
                }
                Err(_) => GuidanceOutcome::Foreign {
                    retained: Some(stolen_path.to_path_buf()),
                },
            }
        }
        Err(_) => GuidanceOutcome::Foreign {
            retained: Some(stolen_path.to_path_buf()),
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
/// established Message re-wrap.
fn rollback_message(err: InstallError, path: &Path, outcome: GuidanceOutcome) -> InstallError {
    match outcome {
        GuidanceOutcome::Restored => err,
        GuidanceOutcome::Foreign { retained: None } => InstallError::Message(format!(
            "{err}\nAdditionally, {} changed or was removed after install; keeping the current file",
            path.display()
        )),
        GuidanceOutcome::Foreign {
            retained: Some(kept),
        } => InstallError::Message(format!(
            "{err}\nAdditionally, {} changed or was removed after install; keeping the current file; the replaced file was kept at {}",
            path.display(),
            kept.display()
        )),
        GuidanceOutcome::FailedRestoration => InstallError::Message(format!(
            "{err}\nAdditionally, restoration of {} failed; the guidance file was left as this operation last wrote it",
            path.display()
        )),
        GuidanceOutcome::Damaged { backup } => InstallError::Message(format!(
            "{err}\nAdditionally, {} may have been partially written; a copy of the guidance before the failed restore was kept at {}",
            path.display(),
            backup.display()
        )),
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
        assert_eq!(outcome, GuidanceOutcome::Foreign { retained: None });
        assert_eq!(fs::read_to_string(&path).expect("kept"), "USER EDIT\n");
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn an_owned_write_is_restored_in_place() {
        let (directory, path) = guidance_file();
        fs::write(&path, "installer write\n").expect("install write");
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(outcome, GuidanceOutcome::Restored);
        assert_eq!(fs::read_to_string(&path).expect("restored"), "original\n");
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_file_the_install_created_is_removed() {
        let (directory, path) = guidance_file();
        fs::write(&path, "installer write").expect("install write");
        let outcome = restore_written_guidance(&path, "installer write", None);
        assert_eq!(outcome, GuidanceOutcome::Restored);
        assert!(!path.exists());
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_vanished_created_file_is_already_rolled_back() {
        let (directory, path) = guidance_file();
        let outcome = restore_written_guidance(&path, "installer write", None);
        assert_eq!(outcome, GuidanceOutcome::Restored);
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
        assert_eq!(outcome, GuidanceOutcome::Foreign { retained: None });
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
                retained: Some(stolen.clone())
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
        assert_eq!(outcome, GuidanceOutcome::Foreign { retained: None });
        assert_eq!(fs::read(&path).expect("kept"), [0xff, 0xfe, 0x00]);
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn a_missing_file_cannot_be_restored_or_recreated() {
        let (directory, path) = guidance_file();
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(outcome, GuidanceOutcome::Foreign { retained: None });
        assert!(!path.exists());
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }

    #[test]
    fn every_outcome_reports_its_own_message() {
        let path = Path::new("AGENTS.md");
        let err = InstallError::Message("config failed".into());
        let restored = rollback_message(err, path, GuidanceOutcome::Restored);
        let text = format!("{restored}");
        assert_eq!(text, "config failed");

        let err = InstallError::Message("config failed".into());
        let foreign = rollback_message(err, path, GuidanceOutcome::Foreign { retained: None });
        let text = format!("{foreign}");
        assert!(text.contains("changed or was removed after install; keeping the current file"));

        let err = InstallError::Message("config failed".into());
        let kept = unique_recovery_sibling(path);
        let foreign = rollback_message(
            err,
            path,
            GuidanceOutcome::Foreign {
                retained: Some(kept.clone()),
            },
        );
        let text = format!("{foreign}");
        assert!(text.contains("the replaced file was kept at"));
        assert!(text.contains(kept.to_string_lossy().as_ref()));

        let err = InstallError::Message("config failed".into());
        let failed = rollback_message(err, path, GuidanceOutcome::FailedRestoration);
        let text = format!("{failed}");
        assert!(text.contains("restoration of AGENTS.md failed"));
        assert!(text.contains("left as this operation last wrote it"));

        let err = InstallError::Message("config failed".into());
        let backup = unique_recovery_sibling(path);
        let damaged = rollback_message(
            err,
            path,
            GuidanceOutcome::Damaged {
                backup: backup.clone(),
            },
        );
        let text = format!("{damaged}");
        assert!(text.contains("may have been partially written"));
        assert!(text.contains("a copy of the guidance before the failed restore was kept at"));
        assert!(text.contains(backup.to_string_lossy().as_ref()));
    }

    #[test]
    fn a_torn_restore_with_a_failed_recovery_keeps_the_safety_copy() {
        use std::io::Write as _;
        let (directory, path) = guidance_file();
        let original = "line-a\nline-b\n";
        let next = "USER NOTES\nblock\n";
        fs::write(&path, next).expect("verified write");
        let restore_write = |file: &mut fs::File, data: &[u8]| {
            file.write_all(&data[..5])?;
            Err(io::Error::new(io::ErrorKind::FileTooLarge, "EFBIG-shaped"))
        };
        let recovery_write = |_: &mut fs::File, _: &[u8]| Err(io::Error::other("disk gone"));
        let outcome = restore_written_guidance_via(
            &path,
            next,
            Some(original),
            restore_write,
            recovery_write,
        );
        let GuidanceOutcome::Damaged { backup } = outcome else {
            panic!("torn restore with failed recovery must report Damaged: {outcome:?}");
        };
        // The set_len steps were skipped on Err: the file is the torn mix of
        // the restore prefix and the verified tail.
        let mut torn = original.as_bytes()[..5].to_vec();
        torn.extend_from_slice(&next.as_bytes()[5..]);
        assert_eq!(fs::read(&path).expect("torn file"), torn);
        // The user's notes remain recoverable from the safety copy.
        assert_eq!(fs::read_to_string(&backup).expect("safety copy"), next);
        let _ = fs::remove_file(&backup);
        drop(directory);
    }

    #[test]
    fn a_torn_restore_that_recovers_reports_it_and_cleans_up() {
        let (directory, path) = guidance_file();
        let original = "line-a\nline-b\n";
        let next = "USER NOTES\nblock\n";
        fs::write(&path, next).expect("verified write");
        let restore_write = |_: &mut fs::File, _: &[u8]| Err(io::Error::other("write failed"));
        let outcome = restore_written_guidance_via(
            &path,
            next,
            Some(original),
            restore_write,
            io::Write::write_all,
        );
        assert_eq!(outcome, GuidanceOutcome::FailedRestoration);
        assert_eq!(fs::read_to_string(&path).expect("recovered"), next);
        assert_no_recovery_sibling(directory.path());
        drop(directory);
    }
}
