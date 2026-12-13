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

use std::io::{Read, Seek, SeekFrom, Write};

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
        // Restore only while the file is still the exact write this install
        // made; a concurrent user save must never be clobbered by the rollback.
        if restore_written_guidance(&path, &next, original.as_deref()) == GuidanceRestore::Restored
        {
            return Err(err);
        }
        return Err(InstallError::Message(format!(
            "{err}\nAdditionally, {} changed or was removed after install; keeping the current file",
            path.display()
        )));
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

/// Whether a guidance rollback still owns the file it wrote.
#[derive(Debug, Eq, PartialEq)]
enum GuidanceRestore {
    Restored,
    NotOurs,
}

/// Restores the pre-install guidance only while the file is still the exact
/// write this install made, without letting a concurrent user save be
/// clobbered.
///
/// Ownership is proven by reading the file's bytes through a read-write
/// handle, which stays bound to the opened file across POSIX renames and
/// Windows replacements: a later rename-replacement lands on a different
/// file, and a restore through this handle can only hit the already-unlinked
/// inode. A metadata comparison narrows the window for same-file in-place
/// edits between the read and the restore. The proof is byte-wise: a user
/// file that is not byte-identical to the install's write — including a
/// non-UTF-8 file, which cannot be our `&str` write — is foreign.
///
/// The helper is infallible: every failure to prove ownership maps to
/// `NotOurs`. This includes an unopenable or unreadable file and even a
/// mid-restore I/O failure after ownership was proven; the install then
/// surfaces a recovery conflict instead of converting its config error into
/// a different error class.
fn restore_written_guidance(path: &Path, next: &str, original: Option<&str>) -> GuidanceRestore {
    let Ok(mut file) = fs::OpenOptions::new().read(true).write(true).open(path) else {
        return GuidanceRestore::NotOurs;
    };
    let mut current = Vec::new();
    if file.read_to_end(&mut current).is_err() || current != next.as_bytes() {
        return GuidanceRestore::NotOurs;
    }
    if let Some(original) = original {
        if !path_is_still_open_file(path, &file) {
            return GuidanceRestore::NotOurs;
        }
        // Restoring through the same handle cannot reach a replacement
        // that arrived after the checks; set_len after write truncates
        // the tail the install's write left behind.
        let restored = file
            .seek(SeekFrom::Start(0))
            .and_then(|_| file.write_all(original.as_bytes()))
            .and_then(|()| file.set_len(original.len() as u64))
            .is_ok();
        if restored {
            GuidanceRestore::Restored
        } else {
            GuidanceRestore::NotOurs
        }
    } else {
        // The install created this file. Removal by path cannot be made
        // content-conditional with std alone, so re-check immediately before
        // removing and keep the file on any doubt. Truncating through the
        // pinned handle with set_len(0) would close the window entirely, at
        // the cost of leaving a 0-byte file instead of an absent one.
        if !path_is_still_open_file(path, &file) {
            return GuidanceRestore::NotOurs;
        }
        match fs::remove_file(path) {
            Ok(()) => GuidanceRestore::Restored,
            Err(_) => GuidanceRestore::NotOurs,
        }
    }
}

/// Whether the path still maps to the file this handle holds, comparing the
/// metadata a same-inode in-place editor would change. Rename-replacements
/// are already caught by the byte comparison plus the pinned handle.
fn path_is_still_open_file(path: &Path, file: &fs::File) -> bool {
    match (fs::metadata(path), file.metadata()) {
        (Ok(path_meta), Ok(file_meta)) => {
            path_meta.len() == file_meta.len()
                && path_meta.modified().ok() == file_meta.modified().ok()
        }
        _ => false,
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

    #[test]
    fn a_foreign_edit_is_left_alone() {
        let (directory, path) = guidance_file();
        fs::write(&path, "USER EDIT\n").expect("user save");
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(outcome, GuidanceRestore::NotOurs);
        assert_eq!(fs::read_to_string(&path).expect("kept"), "USER EDIT\n");
        drop(directory);
    }

    #[test]
    fn an_owned_write_is_restored_in_place() {
        let (directory, path) = guidance_file();
        fs::write(&path, "installer write\n").expect("install write");
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(outcome, GuidanceRestore::Restored);
        assert_eq!(fs::read_to_string(&path).expect("restored"), "original\n");
        drop(directory);
    }

    #[test]
    fn a_file_the_install_created_is_removed() {
        let (directory, path) = guidance_file();
        fs::write(&path, "installer write").expect("install write");
        let outcome = restore_written_guidance(&path, "installer write", None);
        assert_eq!(outcome, GuidanceRestore::Restored);
        assert!(!path.exists());
        drop(directory);
    }

    #[test]
    fn non_utf8_content_is_foreign_and_kept() {
        let (directory, path) = guidance_file();
        fs::write(&path, [0xff, 0xfe, 0x00]).expect("binary user save");
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(outcome, GuidanceRestore::NotOurs);
        assert_eq!(fs::read(&path).expect("kept"), [0xff, 0xfe, 0x00]);
        drop(directory);
    }

    #[test]
    fn a_missing_file_cannot_be_restored_or_recreated() {
        let (directory, path) = guidance_file();
        let outcome = restore_written_guidance(&path, "installer write\n", Some("original\n"));
        assert_eq!(outcome, GuidanceRestore::NotOurs);
        assert!(!path.exists());
        drop(directory);
    }
}
