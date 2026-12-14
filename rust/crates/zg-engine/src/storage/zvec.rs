//! Shared zvec initialization and collection operations.
use std::{collections::HashMap, path::Path, sync::OnceLock};
use zvec_rust::{
    Collection, CollectionOptions, CollectionSchema, DataType, Doc, FieldSchema, IndexParams,
};

use crate::{EngineError, EngineResult};

pub(super) const WRITE_BATCH: usize = 1024;
static INITIALIZED: OnceLock<Result<(), String>> = OnceLock::new();

pub(super) fn initialize() -> EngineResult<()> {
    match INITIALIZED.get_or_init(|| zvec_rust::initialize(None).map_err(|error| error.to_string()))
    {
        Ok(()) => Ok(()),
        Err(message) => Err(EngineError::storage_failure(format!(
            "cannot initialize zvec: {message}"
        ))),
    }
}

pub(super) fn fts_params(fts: &crate::domain::FtsConfig) -> EngineResult<IndexParams> {
    fts.validate()?;
    let filters: Vec<_> = fts.filters.iter().map(String::as_str).collect();
    let extra = serde_json::to_string(&fts.extra_params)
        .map_err(|error| EngineError::internal(error.to_string()))?;
    IndexParams::fts(Some(&fts.tokenizer), Some(&filters), Some(&extra)).map_err(|error| {
        EngineError::invalid_argument(format!("invalid FTS configuration: {error}"))
    })
}

pub(crate) fn validate_fts(fts: &crate::domain::FtsConfig) -> EngineResult<()> {
    if fts.tokenizer == "jieba" {
        if let Some(dir) = fts
            .extra_params
            .get("jieba_dict_dir")
            .and_then(serde_json::Value::as_str)
        {
            require_absolute_dictionary_path("jieba_dict_dir", dir)?;
        }
        if let Some(paths) = fts
            .extra_params
            .get("user_dict_path")
            .and_then(serde_json::Value::as_str)
        {
            // cppjieba accepts either delimiter between user dictionary files.
            for path in paths.split(['|', ';']) {
                require_absolute_dictionary_path("user_dict_path", path)?;
            }
        }
    }
    initialize()?;
    super::fts_validation::validate_text_index(&fts_params(fts)?).map_err(|error| {
        EngineError::invalid_argument(format!("invalid FTS configuration: {error}"))
    })
}

fn require_absolute_dictionary_path(parameter: &str, path: &str) -> EngineResult<()> {
    if !path.is_empty() && !Path::new(path).is_absolute() {
        return Err(EngineError::invalid_argument(format!(
            "Jieba parameter '{parameter}' requires an absolute path, got '{path}'"
        )));
    }
    Ok(())
}

/// How many lock-refusal retries a collection open may make while the native
/// engine finishes releasing a collection's lock. The C library releases the
/// lock when the handle closes, but on macOS the release can be observed a
/// beat after `zvec_collection_close` returns, so an immediate reopen of the
/// same path intermittently fails with "Can't lock". Only that refusal is
/// retried, and the backoff stays small: the sequence is ~80ms per collection
/// (a full `IndexStore::open` opens four), which keeps a genuinely live
/// handle's refusal prompt. This is deliberate blocking I/O on the refusal
/// path of an already-synchronous storage layer: `IndexStore::open` runs
/// synchronously from async callers and performs other blocking file I/O
/// directly, and the retry is reached only when a collection lock is
/// contended — never on the happy path.
const LOCK_RELEASE_RETRIES: u32 = 10;

/// Test-only, path-scoped observability of the retry loop, so the positive
/// retry test releases its holder exactly when *its own* open starts retrying
/// (never when an unrelated test's open does), and the budget override cannot
/// leak past the test.
#[cfg(test)]
#[derive(Default)]
pub(super) struct RetryObserver {
    pub(super) attempts: std::sync::atomic::AtomicU32,
    /// 0 keeps the production budget.
    pub(super) budget: std::sync::atomic::AtomicU32,
}

#[cfg(test)]
type RetrySlot = (std::path::PathBuf, std::sync::Arc<RetryObserver>);

#[cfg(test)]
static RETRY_OBSERVER: std::sync::Mutex<Vec<RetrySlot>> = std::sync::Mutex::new(Vec::new());

/// Installs the observer for `path` and removes it on drop (also on panic).
#[cfg(test)]
#[must_use = "the observer is removed when the guard drops"]
pub(super) struct RetryGuard(std::path::PathBuf);

#[cfg(test)]
impl Drop for RetryGuard {
    fn drop(&mut self) {
        RETRY_OBSERVER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(path, _)| *path != self.0);
    }
}

#[cfg(test)]
pub(super) fn observe_retries(path: &Path, observer: std::sync::Arc<RetryObserver>) -> RetryGuard {
    RETRY_OBSERVER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((path.to_path_buf(), observer));
    RetryGuard(path.to_path_buf())
}

#[cfg(test)]
fn retry_observer(path: &Path) -> Option<std::sync::Arc<RetryObserver>> {
    RETRY_OBSERVER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .rev()
        .find(|(observed, _)| observed == path)
        .map(|(_, observer)| std::sync::Arc::clone(observer))
}

pub(super) fn open_collection(
    path: &Path,
    schema: &CollectionSchema,
    read_only: bool,
) -> EngineResult<Collection> {
    let text = native_path(path)?;
    let mut options = native(CollectionOptions::new(), "configure collection")?;
    native(
        options.set_read_only(read_only),
        "set collection access mode",
    )?;
    // Capture the intent once: a failed create may leave the directory behind,
    // and the reported operation must stay the one that was attempted.
    let existed = path.exists();
    #[cfg(test)]
    let observer = retry_observer(path);
    #[cfg(test)]
    let budget = observer.as_ref().map_or(LOCK_RELEASE_RETRIES, |observer| {
        match observer.budget.load(std::sync::atomic::Ordering::SeqCst) {
            0 => LOCK_RELEASE_RETRIES,
            override_budget => override_budget,
        }
    });
    #[cfg(not(test))]
    let budget = LOCK_RELEASE_RETRIES;
    let mut attempt = 0;
    loop {
        // Re-evaluate per attempt: a create race the retry is meant to absorb
        // usually leaves the directory behind, and the next attempt must open
        // it rather than create it again.
        let path_exists = path.exists();
        let result = if path_exists {
            Collection::open(text, Some(&options))
        } else if read_only {
            return Err(EngineError::not_found(format!(
                "index collection does not exist: {}",
                path.display()
            )));
        } else {
            Collection::create_and_open(text, schema, Some(&options))
        };
        match result {
            Err(error) if attempt < budget && error.message.contains("Can't lock") => {
                // Bounded, capped backoff: 2ms, 4ms, … up to 10ms per try.
                attempt += 1;
                #[cfg(test)]
                if let Some(observer) = &observer {
                    observer
                        .attempts
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                std::thread::sleep(std::time::Duration::from_millis(
                    u64::from(attempt.min(5)) * 2,
                ));
            }
            other => {
                return native(
                    other,
                    &format!(
                        "{} collection {}",
                        if existed { "open" } else { "create" },
                        path.display()
                    ),
                );
            }
        }
    }
}

fn native_path(path: &Path) -> EngineResult<&str> {
    // zvec rejects the `?` in Windows verbatim prefixes. Simplify only when
    // the regular path identifies the same location; retain internal paths.
    #[cfg(windows)]
    let path = dunce::simplified(path);
    path.to_str().ok_or_else(|| {
        EngineError::invalid_argument(format!(
            "zvec storage path must be UTF-8: {}",
            path.display()
        ))
    })
}

pub(super) fn scalar(
    schema: &mut CollectionSchema,
    name: &str,
    data_type: DataType,
    nullable: bool,
    indexed: bool,
) -> EngineResult<()> {
    let mut field = native(
        FieldSchema::new(name, data_type, nullable, 0),
        "define scalar field",
    )?;
    if indexed {
        native(
            field.set_index_params(&native(
                IndexParams::invert(true, false),
                "define scalar index",
            )?),
            "attach scalar index",
        )?;
    }
    native(schema.add_field(&field), "add scalar field")
}

pub(super) fn wildcard_string(
    schema: &mut CollectionSchema,
    name: &str,
    nullable: bool,
) -> EngineResult<()> {
    let mut field = native(
        FieldSchema::new(name, DataType::String, nullable, 0),
        "define indexed path string",
    )?;
    native(
        field.set_index_params(&native(
            IndexParams::invert(false, true),
            "define path string index",
        )?),
        "attach path string index",
    )?;
    native(schema.add_field(&field), "add indexed path string")
}

pub(super) fn fetch_map(
    collection: &Collection,
    keys: &[String],
) -> EngineResult<HashMap<String, Doc>> {
    let mut result = HashMap::with_capacity(keys.len());
    for batch in keys.chunks(WRITE_BATCH) {
        let refs = batch.iter().map(String::as_str).collect::<Vec<_>>();
        for doc in native(
            collection.fetch_with_options(&refs, None, false),
            "fetch stored records",
        )? {
            result.insert(doc_key(&doc)?.to_owned(), doc);
        }
    }
    Ok(result)
}

pub(super) fn write_docs(
    collection: &Collection,
    docs: &[Doc],
    operation: &str,
) -> EngineResult<()> {
    for batch in docs.chunks(WRITE_BATCH) {
        let refs = batch.iter().collect::<Vec<_>>();
        let result = native(collection.upsert(&refs), operation)?;
        if result.results.len() != batch.len()
            || result.error_count != 0
            || result.success_count != u64::try_from(batch.len()).unwrap_or(u64::MAX)
            || result.results.iter().any(|status| !status.success)
        {
            let detail = result
                .results
                .iter()
                .find(|status| !status.success)
                .map_or_else(
                    || "incomplete write result".to_owned(),
                    |status| format!("{}: {}", status.code, status.message),
                );
            return Err(EngineError::storage_failure(format!(
                "{operation}: {detail}"
            )));
        }
    }
    Ok(())
}

pub(super) fn u32_field(doc: &Doc, name: &str) -> EngineResult<u32> {
    native(doc.get_u32(name), "read numeric field")?.ok_or_else(|| corrupt("missing numeric field"))
}

pub(super) fn doc_key(doc: &Doc) -> EngineResult<&str> {
    doc.get_pk()
        .ok_or_else(|| corrupt("stored record has no primary key"))
}

pub(super) fn string_field(doc: &Doc, field: &str) -> EngineResult<String> {
    native(doc.get_string(field), "read stored field")?
        .ok_or_else(|| corrupt(format!("stored field {field} is missing")))
}

pub(super) fn corrupt(message: impl std::fmt::Display) -> EngineError {
    EngineError::storage_failure(message.to_string())
}
#[track_caller]
pub(super) fn native<T>(result: zvec_rust::Result<T>, operation: &str) -> EngineResult<T> {
    result.map_err(|error| EngineError::storage_failure(format!("zvec {operation}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_schema() -> CollectionSchema {
        let mut schema = CollectionSchema::new("retry_probe").expect("schema");
        scalar(&mut schema, "id", DataType::String, false, true).expect("field");
        schema
    }

    /// The close→open lock retry (a) is bounded for a genuinely live handle,
    /// (b) retries the exact budget, and (c) actually reopens when the holder
    /// releases while the retries are running — so the test fails if the retry
    /// loop is removed.
    #[test]
    fn a_live_native_handle_is_refused_within_the_retry_budget() {
        initialize().expect("initialize zvec");
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("collection");
        let schema = minimal_schema();
        // Hold a handle outside the engine's own registry, like another
        // process or a leaked handle would.
        let _held = Collection::create_and_open(path.to_str().expect("utf-8 path"), &schema, None)
            .expect("create held collection");
        let observer = std::sync::Arc::new(RetryObserver::default());
        let _observer_guard = observe_retries(&path, std::sync::Arc::clone(&observer));
        let started = std::time::Instant::now();
        let Err(blocked) = open_collection(&path, &schema, false) else {
            panic!("a live native handle blocks a second open");
        };
        // Pin the exact refusal the production guard matches: if the native
        // text drifts, the retry becomes dead code and this fails.
        assert!(
            blocked.message().contains("Can't lock"),
            "the refusal names the native lock: {}",
            blocked.message()
        );
        assert_eq!(
            observer.attempts.load(std::sync::atomic::Ordering::SeqCst),
            LOCK_RELEASE_RETRIES,
            "the bounded refusal consumes exactly the retry budget"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the retry budget is bounded: {:?}",
            started.elapsed()
        );

        // Positive case: the holder releases exactly when this path's own
        // retry loop starts (path-scoped observer), so only a working retry
        // can reopen — no wall-clock race against the budget.
        let second = directory.path().join("collection-retry");
        let held = Collection::create_and_open(second.to_str().expect("utf-8 path"), &schema, None)
            .expect("create second held collection");
        let observer = std::sync::Arc::new(RetryObserver::default());
        observer
            .budget
            .store(1_000, std::sync::atomic::Ordering::SeqCst);
        let _observer_guard = observe_retries(&second, std::sync::Arc::clone(&observer));
        let releaser_observer = std::sync::Arc::clone(&observer);
        let releaser = std::thread::spawn(move || {
            // The budget override makes this observation guaranteed to happen
            // long before the retries run out, even on a loaded runner. The
            // spin is bounded so a broken retry loop fails the test instead of
            // hanging it.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while releaser_observer
                .attempts
                .load(std::sync::atomic::Ordering::SeqCst)
                == 0
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            drop(held);
        });
        let started = std::time::Instant::now();
        let reopened = open_collection(&second, &schema, false)
            .expect("the retry reopens once the holder releases");
        let latency = started.elapsed();
        assert!(
            observer.attempts.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "the open must have retried, not failed fast"
        );
        assert!(
            latency < std::time::Duration::from_secs(30),
            "the positive case stays bounded: {latency:?}"
        );
        releaser.join().expect("releaser thread");
        drop(reopened);
    }

    /// Validates the production phenomenon the retry exists for: closing a
    /// collection and reopening the same path immediately must succeed. The
    /// native lock-release lag is platform- and load-dependent, so on a
    /// platform that never exhibits it this test passes without exercising the
    /// retry; the regression guard for the retry itself is the live-handle
    /// test above.
    #[test]
    fn an_immediate_reopen_after_close_succeeds() {
        initialize().expect("initialize zvec");
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("collection");
        let schema = minimal_schema();
        Collection::create_and_open(path.to_str().expect("utf-8 path"), &schema, None)
            .expect("create collection")
            .close()
            .expect("close collection");
        let observer = std::sync::Arc::new(RetryObserver::default());
        let _observer_guard = observe_retries(&path, std::sync::Arc::clone(&observer));
        for iteration in 0..50 {
            // Each open immediately follows the previous close.
            open_collection(&path, &schema, false)
                .unwrap_or_else(|error| {
                    panic!("iteration {iteration}: immediate reopen failed: {error}")
                })
                .close()
                .expect("close reopened collection");
        }
        // Surface whether this platform exhibited the lag; not asserted,
        // because the lag is not reproducible on every platform.
        println!(
            "immediate reopen retries observed: {}",
            observer.attempts.load(std::sync::atomic::Ordering::SeqCst)
        );
    }
}
