//! SCIP proto → SQLite ingestion (DD R9). Runs entirely without a JVM; the
//! caller is responsible for keeping it inside `spawn_blocking` (R#F5).

use std::{
    collections::{BTreeSet, HashMap},
    io::Read,
    path::Path,
};

use prost::Message;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::{
    ScipError,
    proto::{self, Index, SymbolInformation},
    symbol::{ParsedSymbol, constructor_class_symbol},
};

/// Key/value rows recorded in the served SQLite's `meta` table: the durable
/// `(worktree, HEAD sha, language)` key plus the indexer tool identity.
pub const META_SCHEMA_VERSION: &str = "1";
pub const META_KEY_SCHEMA_VERSION: &str = "schema_version";
pub const META_KEY_WORKTREE: &str = "worktree";
pub const META_KEY_HEAD_SHA: &str = "head_sha";
pub const META_KEY_LANGUAGE: &str = "language";
pub const META_KEY_CREATED_AT: &str = "created_at_unix";
pub const META_KEY_TOOL_NAME: &str = "tool_name";
pub const META_KEY_TOOL_VERSION: &str = "tool_version";
pub const META_KEY_PROJECT_ROOT: &str = "project_root";
/// The JDK majors observed in the indexed artifact (comma-joined), so a
/// later lookup can enforce the CURRENT toolchain expectation against a
/// cached artifact.
pub const META_KEY_OBSERVED_JDK: &str = "observed_jdk";

/// Options for one conversion.
#[derive(Clone, Debug)]
pub struct ConvertOptions {
    /// Canonical worktree path (R7 key component).
    pub worktree: String,
    /// HEAD sha captured when the job started executing (R7).
    pub head_sha: String,
    /// Language key (R7).
    pub language: String,
    /// Unix seconds; recorded for eviction and diagnostics.
    pub created_at_unix: u64,
    /// The JDK majors observed in the index (R5's compiler-identity
    /// receipt), persisted so a later lookup can enforce the CURRENT
    /// toolchain expectation against this cached artifact.
    pub observed_jdk: Vec<u32>,
}

/// Row counts of a completed conversion.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConvertStats {
    pub documents: usize,
    pub symbols: usize,
    pub definitions: usize,
    pub occurrences: usize,
    pub relationships: usize,
    pub external_symbols: usize,
    pub constructor_aliases: usize,
}

pub const SCHEMA_SQL: &str = "\
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE symbols (
    id INTEGER PRIMARY KEY,
    symbol TEXT NOT NULL UNIQUE,
    display_name TEXT,
    kind INTEGER,
    documentation TEXT,
    is_local INTEGER NOT NULL DEFAULT 0,
    is_external INTEGER NOT NULL DEFAULT 0,
    manager TEXT,
    package_name TEXT,
    version TEXT
);
CREATE TABLE documents (
    id INTEGER PRIMARY KEY,
    relative_path TEXT NOT NULL UNIQUE,
    language TEXT,
    position_encoding INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE definitions (
    document_id INTEGER NOT NULL,
    symbol_id INTEGER NOT NULL,
    start_line INTEGER NOT NULL,
    start_character INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    end_character INTEGER NOT NULL,
    roles INTEGER NOT NULL,
    -- The full range is in the key: a whole-declaration definition and a
    -- name-token definition emitted at the same start are distinct rows,
    -- and only truly identical rows dedup; roles stays in the key because
    -- the real corpus emits duplicate (symbol, document, range)
    -- definition rows with DIFFERING roles.
    PRIMARY KEY (document_id, start_line, start_character, end_line, end_character, symbol_id, roles)
) WITHOUT ROWID;
CREATE TABLE occurrences (
    symbol_id INTEGER NOT NULL,
    document_id INTEGER NOT NULL,
    start_line INTEGER NOT NULL,
    start_character INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    end_character INTEGER NOT NULL,
    roles INTEGER NOT NULL DEFAULT 0,
    enc_start_line INTEGER,
    enc_start_character INTEGER,
    enc_end_line INTEGER,
    enc_end_character INTEGER
);
CREATE INDEX occurrences_by_symbol ON occurrences (symbol_id, document_id, start_line, start_character);
CREATE TABLE relationships (
    symbol_id INTEGER NOT NULL,
    related_symbol_id INTEGER NOT NULL,
    is_reference INTEGER NOT NULL,
    is_implementation INTEGER NOT NULL,
    is_type_definition INTEGER NOT NULL,
    is_definition INTEGER NOT NULL,
    PRIMARY KEY (symbol_id, related_symbol_id)
) WITHOUT ROWID;
CREATE TABLE constructor_alias (
    method_symbol_id INTEGER PRIMARY KEY,
    class_symbol_id INTEGER NOT NULL
);
CREATE VIEW union_occurrences AS
SELECT COALESCE(ca.class_symbol_id, o.symbol_id) AS union_symbol_id,
       o.symbol_id, o.document_id, o.start_line, o.start_character,
       o.end_line, o.end_character, o.roles,
       o.enc_start_line, o.enc_start_character, o.enc_end_line, o.enc_end_character
FROM occurrences o
LEFT JOIN constructor_alias ca ON ca.method_symbol_id = o.symbol_id;
";

/// Decodes a `.scip` file into an [`Index`].
///
/// # Errors
///
/// [`ScipError::Io`] when the file cannot be read;
/// [`ScipError::Decode`] when the payload is not a valid SCIP index.
pub fn decode_index(path: &Path) -> Result<Index, ScipError> {
    let mut file = std::fs::File::open(path)?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)?;
    Index::decode(buffer.as_slice()).map_err(|error| ScipError::Decode(error.to_string()))
}

/// Converts a decoded [`Index`] into the SQLite artifact at `sqlite_path`.
/// The path must not already exist: the runner converts into a `.tmp`
/// sibling and renames it over the served path (R6); converting over a
/// served artifact in place would expose a partially written index.
///
/// # Errors
///
/// [`ScipError::Io`] (`AlreadyExists`) when the target exists;
/// [`ScipError::Sqlite`] on schema/insert failures.
pub fn convert(
    index: &Index,
    sqlite_path: &Path,
    options: &ConvertOptions,
) -> Result<ConvertStats, ScipError> {
    // Atomic reservation: create_new fails if the target exists, so the
    // "must not already exist" invariant is enforced, not advisory, and
    // the error cleanup below can only ever delete a file this call
    // created.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(sqlite_path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                ScipError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "refusing to overwrite existing artifact {}",
                        sqlite_path.display()
                    ),
                ))
            } else {
                ScipError::Io(error)
            }
        })?;
    let result = convert_into_new_file(index, sqlite_path, options);
    if result.is_err() {
        // A partially built artifact must not linger: a failed conversion
        // removes its own partial output on every error path.
        let _ = std::fs::remove_file(sqlite_path);
    }
    result
}

fn convert_into_new_file(
    index: &Index,
    sqlite_path: &Path,
    options: &ConvertOptions,
) -> Result<ConvertStats, ScipError> {
    let mut connection = Connection::open(sqlite_path).map_err(ScipError::from)?;
    connection
        .execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")
        .map_err(ScipError::from)?;
    connection
        .execute_batch(SCHEMA_SQL)
        .map_err(ScipError::from)?;
    let stats = write_index(&mut connection, index, options)?;
    Ok(stats)
}

impl From<rusqlite::Error> for ScipError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.to_string())
    }
}

/// Assigns explicit symbol rowids, keeping the interning map in sync.
struct Interner {
    map: HashMap<String, i64>,
    next_id: i64,
}

impl Interner {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            next_id: 0,
        }
    }

    /// Interns `symbol` if new and returns its rowid.
    fn intern(&mut self, symbol: &str) -> i64 {
        if let Some(id) = self.map.get(symbol) {
            return *id;
        }
        self.next_id += 1;
        self.map.insert(symbol.to_owned(), self.next_id);
        self.next_id
    }

    fn get(&self, symbol: &str) -> Option<i64> {
        self.map.get(symbol).copied()
    }

    fn is_new(&self, symbol: &str) -> bool {
        !self.map.contains_key(symbol)
    }
}

/// The ingest passes, in order: documents → symbol information →
/// relationships → occurrences/definitions/aliases → meta. Each pass
/// prepares its own statements; all rows carry explicit ids from the
/// interner; everything lands in ONE transaction (finding m8: a crash
/// between two transactions could leave a meta-less artifact).
fn write_index(
    connection: &mut Connection,
    index: &Index,
    options: &ConvertOptions,
) -> Result<ConvertStats, ScipError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(ScipError::from)?;
    let mut stats = ConvertStats::default();
    let mut interner = Interner::new();

    let document_ids = insert_documents(&transaction, index, &mut stats)?;
    insert_symbol_information(
        &transaction,
        index,
        &document_ids,
        &mut interner,
        &mut stats,
    )?;
    insert_relationships(
        &transaction,
        index,
        &document_ids,
        &mut interner,
        &mut stats,
    )?;
    insert_occurrences(
        &transaction,
        index,
        &document_ids,
        &mut interner,
        &mut stats,
    )?;
    insert_meta(&transaction, index, options)?;

    transaction.commit().map_err(ScipError::from)?;
    Ok(stats)
}

fn insert_meta(
    transaction: &Transaction<'_>,
    index: &Index,
    options: &ConvertOptions,
) -> Result<(), ScipError> {
    let tool_info = index.metadata.as_ref().and_then(|m| m.tool_info.as_ref());
    let mut rows: Vec<(&str, String)> = vec![
        (META_KEY_SCHEMA_VERSION, META_SCHEMA_VERSION.to_owned()),
        (META_KEY_WORKTREE, options.worktree.clone()),
        (META_KEY_HEAD_SHA, options.head_sha.clone()),
        (META_KEY_LANGUAGE, options.language.clone()),
        (META_KEY_CREATED_AT, options.created_at_unix.to_string()),
    ];
    if let Some(tool_info) = tool_info {
        rows.push((META_KEY_TOOL_NAME, tool_info.name.clone()));
        rows.push((META_KEY_TOOL_VERSION, tool_info.version.clone()));
    }
    if let Some(metadata) = &index.metadata {
        rows.push((META_KEY_PROJECT_ROOT, metadata.project_root.clone()));
    }
    if !options.observed_jdk.is_empty() {
        let majors: Vec<String> = options.observed_jdk.iter().map(u32::to_string).collect();
        rows.push((META_KEY_OBSERVED_JDK, majors.join(",")));
    }
    let mut statement = transaction
        .prepare("INSERT INTO meta (key, value) VALUES (?, ?)")
        .map_err(ScipError::from)?;
    for (key, value) in rows {
        statement
            .execute(rusqlite::params![key, value])
            .map_err(ScipError::from)?;
    }
    Ok(())
}

fn insert_documents<'a>(
    transaction: &Transaction<'_>,
    index: &'a Index,
    stats: &mut ConvertStats,
) -> Result<HashMap<&'a str, i64>, ScipError> {
    let mut statement = transaction
        .prepare(
            "INSERT INTO documents (id, relative_path, language, position_encoding) VALUES (?, ?, ?, ?)",
        )
        .map_err(ScipError::from)?;
    let mut document_ids: HashMap<&str, i64> = HashMap::new();
    for (position, document) in index.documents.iter().enumerate() {
        let document_id = i64::try_from(position).unwrap_or(i64::MAX) + 1;
        statement
            .execute(rusqlite::params![
                document_id,
                document.relative_path,
                document.language,
                document.position_encoding,
            ])
            .map_err(ScipError::from)?;
        document_ids.insert(document.relative_path.as_str(), document_id);
        stats.documents += 1;
    }
    Ok(document_ids)
}

/// Inserts one symbols row, interning the symbol. `information` is `None`
/// for occurrence/relationship symbols that carry no `SymbolInformation`
/// entry — they get metadata-free rows (R9). A symbol appearing in BOTH a
/// document's symbols and `external_symbols` keeps its first-seen metadata
/// and gains the external flag: the two lists are not guaranteed disjoint.
/// `scope` is the containing document's id: `local <id>`
/// symbols are only meaningful inside one document (scip-java restarts the
/// counter per file), so locals intern and store document-scoped —
/// `local 0#<document id>` and `local 0#<other document id>` are distinct
/// rows.
fn insert_symbol_row(
    statement: &mut rusqlite::Statement,
    interner: &mut Interner,
    raw_symbol: &str,
    scope: Option<i64>,
    information: Option<&SymbolInformation>,
    is_external: bool,
    stats: &mut ConvertStats,
) -> Result<(), ScipError> {
    let stored = scope_local(raw_symbol, scope);
    if !interner.is_new(&stored) {
        return Ok(());
    }
    let id = interner.intern(&stored);
    let parsed = ParsedSymbol::parse(raw_symbol);
    statement
        .execute(rusqlite::params![
            id,
            stored,
            information.and_then(|info| non_empty(&info.display_name)),
            information.map(|info| info.kind),
            information.and_then(|info| joined(&info.documentation)),
            i64::from(parsed.is_local),
            i64::from(is_external),
            parsed.manager,
            parsed.package_name,
            parsed.version,
        ])
        .map_err(ScipError::from)?;
    stats.symbols += 1;
    if is_external {
        stats.external_symbols += 1;
    }
    Ok(())
}

/// Locals are document-scoped (`local <id>#<document id>`); every other
/// symbol is stored verbatim. `None` means no document scope (external
/// symbols, relationship class targets). The scope is the compact
/// document id, not the path — the P1 ceiling rejects path-suffixed
/// locals (each document's locals would repeat the full path per row).
fn scope_local(symbol: &str, scope: Option<i64>) -> String {
    match (symbol.starts_with("local "), scope) {
        (true, Some(document_id)) => format!("{symbol}#{document_id}"),
        _ => symbol.to_owned(),
    }
}

fn insert_symbol_information(
    transaction: &Transaction<'_>,
    index: &Index,
    document_ids: &HashMap<&str, i64>,
    interner: &mut Interner,
    stats: &mut ConvertStats,
) -> Result<(), ScipError> {
    let mut statement = transaction
        .prepare(
            "INSERT INTO symbols (id, symbol, display_name, kind, documentation, is_local, is_external, manager, package_name, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .map_err(ScipError::from)?;
    for document in &index.documents {
        let scope = document_ids.get(document.relative_path.as_str()).copied();
        for information in &document.symbols {
            insert_symbol_row(
                &mut statement,
                interner,
                &information.symbol,
                scope,
                Some(information),
                false,
                stats,
            )?;
        }
    }
    // A symbol in BOTH a document's symbols and external_symbols keeps its
    // document metadata and gains the external flag — the lists are not
    // guaranteed disjoint.
    let mut flag_statement = transaction
        .prepare("UPDATE symbols SET is_external = 1 WHERE id = ? AND is_external = 0")
        .map_err(ScipError::from)?;
    for information in &index.external_symbols {
        // Locals are never external; external symbols carry no document
        // scope.
        let stored = scope_local(&information.symbol, None);
        if !interner.is_new(&stored) {
            let id = interner
                .get(&stored)
                .unwrap_or_else(|| unreachable!("a non-new symbol is interned"));
            if flag_statement
                .execute(rusqlite::params![id])
                .map_err(ScipError::from)?
                > 0
            {
                stats.external_symbols += 1;
            }
            continue;
        }
        insert_symbol_row(
            &mut statement,
            interner,
            &information.symbol,
            None,
            Some(information),
            true,
            stats,
        )?;
    }
    Ok(())
}

/// Collects one `SymbolInformation`'s relationships into the OR-merge map,
/// interning metadata-free rows for targets that lack their own entries.
/// `scope` is the containing document's path: local subjects and targets
/// intern document-scoped.
fn collect_relationship(
    information: &SymbolInformation,
    scope: Option<i64>,
    interner: &mut Interner,
    symbol_statement: &mut rusqlite::Statement,
    merged: &mut HashMap<(i64, i64), [bool; 4]>,
    stats: &mut ConvertStats,
) -> Result<(), ScipError> {
    let subject = interner
        .get(&scope_local(&information.symbol, scope))
        .unwrap_or_else(|| unreachable!("document and external symbols are interned above"));
    for relationship in &information.relationships {
        insert_symbol_row(
            symbol_statement,
            interner,
            &relationship.symbol,
            scope,
            None,
            false,
            stats,
        )?;
        let related = interner
            .get(&scope_local(&relationship.symbol, scope))
            .unwrap_or_else(|| unreachable!("just interned"));
        let entry = merged.entry((subject, related)).or_insert([false; 4]);
        entry[0] |= relationship.is_reference;
        entry[1] |= relationship.is_implementation;
        entry[2] |= relationship.is_type_definition;
        entry[3] |= relationship.is_definition;
    }
    Ok(())
}

fn insert_relationships(
    transaction: &Transaction<'_>,
    index: &Index,
    document_ids: &HashMap<&str, i64>,
    interner: &mut Interner,
    stats: &mut ConvertStats,
) -> Result<(), ScipError> {
    let mut symbol_statement = transaction
        .prepare(
            "INSERT INTO symbols (id, symbol, display_name, kind, documentation, is_local, is_external, manager, package_name, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .map_err(ScipError::from)?;
    let mut relationship_statement = transaction
        .prepare(
            "INSERT INTO relationships (symbol_id, related_symbol_id, is_reference, is_implementation, is_type_definition, is_definition) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .map_err(ScipError::from)?;
    // scip-java can emit the same (subject, related) pair from several
    // documents with DIFFERING flags: OR-merge them instead of first-wins
    // dropping the later sets.
    // External symbols' relationships are collected too — the schema
    // allows relationships on `external_symbols` entries and dropping
    // them would silently under-serve find-references.
    let mut merged: HashMap<(i64, i64), [bool; 4]> = HashMap::new();
    for document in &index.documents {
        let scope = document_ids.get(document.relative_path.as_str()).copied();
        for information in &document.symbols {
            collect_relationship(
                information,
                scope,
                interner,
                &mut symbol_statement,
                &mut merged,
                stats,
            )?;
        }
    }
    for information in &index.external_symbols {
        collect_relationship(
            information,
            None,
            interner,
            &mut symbol_statement,
            &mut merged,
            stats,
        )?;
    }
    for (
        (subject, related),
        [
            is_reference,
            is_implementation,
            is_type_definition,
            is_definition,
        ],
    ) in merged
    {
        relationship_statement
            .execute(rusqlite::params![
                subject,
                related,
                i64::from(is_reference),
                i64::from(is_implementation),
                i64::from(is_type_definition),
                i64::from(is_definition),
            ])
            .map_err(ScipError::from)?;
        stats.relationships += 1;
    }
    Ok(())
}

/// Dedups truly identical definition occurrences so a duplicate emitter
/// cannot fail the conversion; duplicates are counted and warned. The key
/// matches the table's PRIMARY KEY exactly — the full range plus roles —
/// so near-duplicates (same start, different end) are preserved as
/// distinct rows, never dropped.
struct DefinitionDedup {
    seen: BTreeSet<(i64, i32, i32, i32, i32, i64, i32)>,
    duplicates: usize,
}

impl DefinitionDedup {
    fn new() -> Self {
        Self {
            seen: BTreeSet::new(),
            duplicates: 0,
        }
    }

    /// Records one definition; `false` means an exact duplicate.
    fn record(
        &mut self,
        document_id: i64,
        range: crate::proto::SourceRange,
        symbol_id: i64,
        roles: i32,
    ) -> bool {
        if self.seen.insert((
            document_id,
            range.start_line,
            range.start_character,
            range.end_line,
            range.end_character,
            symbol_id,
            roles,
        )) {
            true
        } else {
            self.duplicates += 1;
            false
        }
    }

    fn warn(&self) {
        if self.duplicates > 0 {
            tracing::warn!(
                count = self.duplicates,
                "dropped duplicate definition occurrences"
            );
        }
    }
}

fn insert_occurrences(
    transaction: &Transaction<'_>,
    index: &Index,
    document_ids: &HashMap<&str, i64>,
    interner: &mut Interner,
    stats: &mut ConvertStats,
) -> Result<(), ScipError> {
    let mut symbol_statement = transaction
        .prepare(
            "INSERT INTO symbols (id, symbol, display_name, kind, documentation, is_local, is_external, manager, package_name, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .map_err(ScipError::from)?;
    let mut occurrence_statement = transaction
        .prepare(
            "INSERT INTO occurrences (symbol_id, document_id, start_line, start_character, end_line, end_character, roles, enc_start_line, enc_start_character, enc_end_line, enc_end_character) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .map_err(ScipError::from)?;
    let mut definition_statement = transaction
        .prepare(
            "INSERT INTO definitions (document_id, symbol_id, start_line, start_character, end_line, end_character, roles) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .map_err(ScipError::from)?;
    // One occurrence per constructor call site: dedup to one alias per
    // method symbol (R9).
    let mut alias_pending: BTreeSet<(i64, String)> = BTreeSet::new();
    // Rangeless occurrences are unsendable; a non-zero count warns so the
    // silent-drop class is observable.
    let mut rangeless = 0usize;
    let mut definitions = DefinitionDedup::new();

    for document in &index.documents {
        let document_id = document_ids
            .get(document.relative_path.as_str())
            .copied()
            .unwrap_or_else(|| unreachable!("every document has an id"));
        let scope = Some(document_id);
        for occurrence in &document.occurrences {
            // Occurrence symbols may lack SymbolInformation entries; they
            // are interned with metadata-free rows. Locals intern
            // document-scoped (the counter restarts per file).
            let stored = scope_local(&occurrence.symbol, scope);
            insert_symbol_row(
                &mut symbol_statement,
                interner,
                &occurrence.symbol,
                scope,
                None,
                false,
                stats,
            )?;
            let symbol_id = interner
                .get(&stored)
                .unwrap_or_else(|| unreachable!("occurrence symbols are interned"));
            let Some(range) = occurrence.resolved_range() else {
                // An occurrence without a usable range cannot be served;
                // counted and warned below so the drop is never silent
                //.
                rangeless += 1;
                continue;
            };
            let enclosing = occurrence.resolved_enclosing_range();
            occurrence_statement
                .execute(rusqlite::params![
                    symbol_id,
                    document_id,
                    range.start_line,
                    range.start_character,
                    range.end_line,
                    range.end_character,
                    occurrence.symbol_roles,
                    enclosing.map(|r| r.start_line),
                    enclosing.map(|r| r.start_character),
                    enclosing.map(|r| r.end_line),
                    enclosing.map(|r| r.end_character),
                ])
                .map_err(ScipError::from)?;
            stats.occurrences += 1;
            if occurrence.symbol_roles & proto::SYMBOL_ROLE_DEFINITION != 0
                && definitions.record(document_id, range, symbol_id, occurrence.symbol_roles)
            {
                definition_statement
                    .execute(rusqlite::params![
                        document_id,
                        symbol_id,
                        range.start_line,
                        range.start_character,
                        range.end_line,
                        range.end_character,
                        occurrence.symbol_roles,
                    ])
                    .map_err(ScipError::from)?;
                stats.definitions += 1;
            }
            if occurrence.symbol.contains("`<init>`(")
                && let Some(class_symbol) = constructor_class_symbol(&occurrence.symbol)
            {
                // One alias per constructor method symbol, deduped from
                // the per-call-site occurrences
                // .
                alias_pending.insert((symbol_id, class_symbol));
            }
        }
    }

    insert_constructor_aliases(transaction, &alias_pending, interner, stats)?;
    if rangeless > 0 {
        tracing::warn!(
            count = rangeless,
            "dropped occurrences without a usable source range"
        );
    }
    definitions.warn();
    Ok(())
}

/// One alias row per constructor method symbol (deduped from the per-call
/// -site occurrences), interning the class symbol when needed (R9).
fn insert_constructor_aliases(
    transaction: &Transaction<'_>,
    alias_pending: &BTreeSet<(i64, String)>,
    interner: &mut Interner,
    stats: &mut ConvertStats,
) -> Result<(), ScipError> {
    let mut symbol_statement = transaction
        .prepare(
            "INSERT INTO symbols (id, symbol, display_name, kind, documentation, is_local, is_external, manager, package_name, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .map_err(ScipError::from)?;
    let mut alias_statement = transaction
        .prepare("INSERT INTO constructor_alias (method_symbol_id, class_symbol_id) VALUES (?, ?)")
        .map_err(ScipError::from)?;
    for (method_symbol_id, class_symbol) in alias_pending {
        insert_symbol_row(
            &mut symbol_statement,
            interner,
            class_symbol,
            None,
            None,
            false,
            stats,
        )?;
        let class_id = interner
            .get(class_symbol)
            .unwrap_or_else(|| unreachable!("just interned"));
        alias_statement
            .execute(rusqlite::params![method_symbol_id, class_id])
            .map_err(ScipError::from)?;
        stats.constructor_aliases += 1;
    }
    Ok(())
}
fn non_empty(value: &str) -> Option<&str> {
    if value.is_empty() { None } else { Some(value) }
}

fn joined(values: &[String]) -> Option<String> {
    if values.is_empty() {
        None
    } else {
        Some(values.join("\n"))
    }
}

/// Reads a `meta` value from a served artifact. `None` when the file or key
/// is absent (the caller decides whether that means "not indexed" or
/// "flushing"). An unreadable-but-present artifact (corrupt, truncated,
/// wrong schema) is ALSO `None` — regeneration self-heals it — but is
/// warned first so the class is observable. Opens read-only: the read
/// path must never materialize a placeholder artifact.
#[must_use]
pub fn read_meta(sqlite_path: &Path, key: &str) -> Option<String> {
    // Open failures are silent: the absent-artifact case is the common
    // "not indexed" path. Corruption surfaces at the query below (SQLite
    // opens lazily), where it is warned so the class is observable.
    let connection =
        Connection::open_with_flags(sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    match connection.query_row("SELECT value FROM meta WHERE key = ?", [key], |row| {
        row.get::<_, String>(0)
    }) {
        Ok(value) => Some(value),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(error) => {
            tracing::warn!(
                error = %error,
                path = %sqlite_path.display(),
                "reading meta from a served artifact failed; treating as not indexed"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{
        Document, Metadata, MultiLineRange, Occurrence, Relationship, SingleLineRange, ToolInfo,
        occurrence::TypedRange,
    };
    use tempfile::TempDir;

    const PKG: &str = "scip-java maven maven/com.example/app 1.0.0 ";

    fn single_line(line: i32, start: i32, end: i32) -> TypedRange {
        TypedRange::SingleLine(SingleLineRange {
            line,
            start_character: start,
            end_character: end,
        })
    }

    fn occurrence(symbol: &str, line: i32, start: i32, end: i32, roles: i32) -> Occurrence {
        Occurrence {
            range: vec![],
            symbol: symbol.to_owned(),
            symbol_roles: roles,
            enclosing_range: vec![],
            typed_range: Some(single_line(line, start, end)),
            typed_enclosing_range: None,
        }
    }

    fn fixture_index() -> Index {
        let class_symbol = format!("{PKG}com/example/Greeter#");
        let init_symbol = format!("{PKG}com/example/Greeter#`<init>`().");
        let greet_symbol = format!("{PKG}com/example/Greeter#greet().");
        let string_symbol = "scip-java maven jdk 25 java/lang/String#".to_owned();
        Index {
            metadata: Some(Metadata {
                tool_info: Some(ToolInfo {
                    name: "scip-java".into(),
                    version: "0.14.2".into(),
                }),
                project_root: "file:///repo".into(),
            }),
            documents: vec![Document {
                relative_path: "src/main/java/com/example/Greeter.java".into(),
                occurrences: vec![
                    occurrence(&class_symbol, 2, 13, 20, proto::SYMBOL_ROLE_DEFINITION),
                    occurrence(&init_symbol, 2, 13, 20, proto::SYMBOL_ROLE_DEFINITION),
                    occurrence(&greet_symbol, 3, 11, 17, proto::SYMBOL_ROLE_DEFINITION),
                    occurrence(&string_symbol, 3, 11, 17, 0),
                    // duplicate (symbol, document, range) pair with a
                    // different role: both must survive (R#D-new-1)
                    occurrence(&string_symbol, 3, 11, 17, proto::SYMBOL_ROLE_DEFINITION),
                ],
                symbols: vec![
                    SymbolInformation {
                        symbol: class_symbol,
                        documentation: vec!["A greeter.".into()],
                        relationships: vec![Relationship {
                            symbol: "scip-java maven jdk 25 java/lang/Object#".into(),
                            is_reference: false,
                            is_implementation: true,
                            is_type_definition: false,
                            is_definition: false,
                        }],
                        kind: 7,
                        display_name: "Greeter".into(),
                        enclosing_symbol: String::new(),
                    },
                    SymbolInformation {
                        symbol: init_symbol,
                        documentation: vec![],
                        relationships: vec![],
                        kind: 9,
                        display_name: "<init>".into(),
                        enclosing_symbol: String::new(),
                    },
                    SymbolInformation {
                        symbol: greet_symbol,
                        documentation: vec![],
                        relationships: vec![],
                        kind: 26,
                        display_name: "greet".into(),
                        enclosing_symbol: String::new(),
                    },
                ],
                language: "java".into(),
                position_encoding: 0,
            }],
            external_symbols: vec![SymbolInformation {
                symbol: string_symbol,
                documentation: vec![],
                relationships: vec![],
                kind: 7,
                display_name: "String".into(),
                enclosing_symbol: String::new(),
            }],
        }
    }

    fn options() -> ConvertOptions {
        ConvertOptions {
            worktree: "/repo".into(),
            head_sha: "abc123".into(),
            language: "java".into(),
            created_at_unix: 1_800_000_000,
            observed_jdk: vec![],
        }
    }

    fn convert_fixture(dir: &TempDir) -> (String, ConvertStats) {
        let index = fixture_index();
        let sqlite_path = dir.path().join("java.sqlite");
        let stats = convert(&index, &sqlite_path, &options()).expect("convert");
        (sqlite_path.to_string_lossy().into_owned(), stats)
    }

    fn scalar(connection: &Connection, sql: &str) -> i64 {
        connection
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .expect("scalar")
    }

    #[test]
    fn ingest_locals_are_document_scoped() {
        // scip-java restarts the local counter per document: two files can
        // both emit `local 0`. Locals intern and store document-scoped so
        // the second file's rows are distinct, not merged into the first
        // file's symbol.
        let mut index = fixture_index();
        let mut doc_a = index.documents[0].clone();
        doc_a.relative_path = "src/main/java/com/example/A.java".into();
        doc_a.symbols = vec![SymbolInformation {
            symbol: "local 0".into(),
            documentation: vec![],
            relationships: vec![],
            kind: 61,
            display_name: "args".into(),
            enclosing_symbol: String::new(),
        }];
        doc_a.occurrences = vec![Occurrence {
            range: vec![],
            symbol: "local 0".into(),
            symbol_roles: proto::SYMBOL_ROLE_DEFINITION,
            enclosing_range: vec![],
            typed_range: Some(single_line(3, 37, 41)),
            typed_enclosing_range: None,
        }];
        let mut doc_b = doc_a.clone();
        doc_b.relative_path = "src/main/java/com/example/B.java".into();
        index.documents = vec![doc_a, doc_b];
        index.external_symbols.clear();

        let dir = TempDir::new().expect("tempdir");
        let sqlite_path = dir.path().join("java.sqlite");
        let stats = convert(&index, &sqlite_path, &options()).expect("convert");
        assert_eq!(stats.symbols, 2, "two documents' locals are two rows");
        let connection = Connection::open(&sqlite_path).expect("open");
        let rows: Vec<(String, i64)> = connection
            .prepare("SELECT symbol, is_local FROM symbols ORDER BY symbol")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(
            rows,
            vec![("local 0#1".to_owned(), 1), ("local 0#2".to_owned(), 1),]
        );
        // each document's definition points at its own local
        let def_counts: Vec<(String, i64)> = connection
            .prepare(
                "SELECT d.relative_path, COUNT(*) FROM definitions \
                 JOIN documents d ON d.id = definitions.document_id \
                 GROUP BY d.relative_path ORDER BY d.relative_path",
            )
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(
            def_counts,
            vec![
                ("src/main/java/com/example/A.java".to_owned(), 1),
                ("src/main/java/com/example/B.java".to_owned(), 1),
            ]
        );
    }

    #[test]
    fn ingest_counts_and_positions_exact() {
        let dir = TempDir::new().expect("tempdir");
        let (path, stats) = convert_fixture(&dir);
        let connection = Connection::open(&path).expect("open");
        assert_eq!(stats.documents, 1);
        // 3 document symbols + the String external + the Object relationship target
        assert_eq!(scalar(&connection, "SELECT COUNT(*) FROM symbols"), 5);
        assert_eq!(stats.occurrences, 5);
        // class, init, greet, and the duplicate-role String definition
        assert_eq!(scalar(&connection, "SELECT COUNT(*) FROM definitions"), 4);
        assert_eq!(
            scalar(
                &connection,
                "SELECT COUNT(*) FROM occurrences WHERE start_line = 3 AND start_character = 11 AND end_character = 17"
            ),
            3
        );
        let (line, start, end): (i64, i64, i64) = connection
            .query_row(
                "SELECT d.start_line, d.start_character, d.end_character FROM definitions d \
                 JOIN symbols s ON s.id = d.symbol_id WHERE s.symbol LIKE '%com/example/Greeter#'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("definition row");
        assert_eq!((line, start, end), (2, 13, 20));
    }

    #[test]
    fn ingest_duplicate_occurrence_rows_survive() {
        let dir = TempDir::new().expect("tempdir");
        let (path, _) = convert_fixture(&dir);
        let connection = Connection::open(&path).expect("open");
        // the String symbol has two occurrence rows at the same range with
        // different roles; a clustered PK would have dropped one
        let rows: Vec<i64> = connection
            .prepare(
                "SELECT o.roles FROM occurrences o JOIN symbols s ON s.id = o.symbol_id \
                 WHERE s.symbol LIKE '%java/lang/String#' ORDER BY o.roles",
            )
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(rows, vec![0, i64::from(proto::SYMBOL_ROLE_DEFINITION)]);
    }

    #[test]
    fn ingest_relationships_carry_all_flags() {
        let dir = TempDir::new().expect("tempdir");
        let (path, _) = convert_fixture(&dir);
        let connection = Connection::open(&path).expect("open");
        let (is_reference, is_implementation, is_type_definition, is_definition): (
            i64,
            i64,
            i64,
            i64,
        ) = connection
            .query_row(
                "SELECT r.is_reference, r.is_implementation, r.is_type_definition, r.is_definition \
                 FROM relationships r JOIN symbols s ON s.id = r.symbol_id \
                 WHERE s.symbol LIKE '%com/example/Greeter#'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("relationship row");
        assert_eq!(
            (
                is_reference,
                is_implementation,
                is_type_definition,
                is_definition
            ),
            (0, 1, 0, 0)
        );
    }

    #[test]
    fn ingest_relationship_flags_or_merge_across_documents() {
        // The same (subject, related) pair emitted from two documents with
        // DIFFERING flags merges, not first-wins.
        let mut index = fixture_index();
        let mut second = index.documents[0].clone();
        second.relative_path = "src/main/java/com/example/Other.java".into();
        second.occurrences = vec![];
        second.symbols = vec![SymbolInformation {
            symbol: format!("{PKG}com/example/Greeter#"),
            documentation: vec![],
            // the mirror flags: is_reference only
            relationships: vec![Relationship {
                symbol: "scip-java maven jdk 25 java/lang/Object#".into(),
                is_reference: true,
                is_implementation: false,
                is_type_definition: false,
                is_definition: false,
            }],
            kind: 7,
            display_name: "Greeter".into(),
            enclosing_symbol: String::new(),
        }];
        index.documents.push(second);

        let dir = TempDir::new().expect("tempdir");
        let sqlite_path = dir.path().join("java.sqlite");
        let stats = convert(&index, &sqlite_path, &options()).expect("convert");
        assert_eq!(stats.relationships, 1, "one merged pair, not two rows");
        let (is_reference, is_implementation): (i64, i64) = Connection::open(&sqlite_path)
            .expect("open")
            .query_row(
                "SELECT r.is_reference, r.is_implementation \
                 FROM relationships r JOIN symbols s ON s.id = r.symbol_id \
                 WHERE s.symbol LIKE '%com/example/Greeter#'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("merged row");
        assert_eq!((is_reference, is_implementation), (1, 1));
    }

    #[test]
    fn ingest_duplicate_identical_definitions_do_not_fail_convert() {
        // An index emitting the same definition occurrence twice must not
        // crash the conversion; the duplicate is dropped and counted
        //. A near-duplicate — same
        // start and roles, different end — is a distinct row, never
        // deduped.
        let mut index = fixture_index();
        let duplicate = index.documents[0].occurrences[0].clone();
        index.documents[0].occurrences.push(duplicate);
        let mut near = index.documents[0].occurrences[0].clone();
        if let Some(crate::proto::occurrence::TypedRange::SingleLine(range)) =
            near.typed_range.as_mut()
        {
            range.end_character += 5;
        }
        index.documents[0].occurrences.push(near);

        let dir = TempDir::new().expect("tempdir");
        let sqlite_path = dir.path().join("java.sqlite");
        let stats = convert(&index, &sqlite_path, &options()).expect("convert");
        assert_eq!(
            stats.definitions, 5,
            "exact duplicate deduped; near-duplicate preserved"
        );
        assert_eq!(
            scalar(
                &Connection::open(&sqlite_path).expect("open"),
                "SELECT COUNT(*) FROM definitions"
            ),
            5
        );
    }

    #[test]
    fn ingest_external_symbols_flagged() {
        let dir = TempDir::new().expect("tempdir");
        let (path, stats) = convert_fixture(&dir);
        assert_eq!(stats.external_symbols, 1);
        let connection = Connection::open(&path).expect("open");
        let external: i64 = connection
            .query_row(
                "SELECT is_external FROM symbols WHERE symbol LIKE '%java/lang/String#'",
                [],
                |row| row.get(0),
            )
            .expect("external row");
        assert_eq!(external, 1);
    }

    #[test]
    fn ingest_overlapping_external_symbol_gains_the_flag() {
        // A symbol in BOTH a document's symbols and external_symbols keeps
        // its document metadata and gains the external flag.
        let mut index = fixture_index();
        let greet = index.documents[0]
            .symbols
            .iter()
            .map(|information| information.symbol.clone())
            .find(|symbol| symbol.ends_with("greet()."))
            .expect("greet symbol");
        index.external_symbols.push(SymbolInformation {
            symbol: greet,
            documentation: vec![],
            relationships: vec![],
            kind: 26,
            display_name: "greet".into(),
            enclosing_symbol: String::new(),
        });
        let dir = TempDir::new().expect("tempdir");
        let sqlite_path = dir.path().join("java.sqlite");
        let stats = convert(&index, &sqlite_path, &options()).expect("convert");
        // String (a plain external) + the greet overlap
        assert_eq!(stats.external_symbols, 2);
        assert_eq!(
            scalar(
                &Connection::open(&sqlite_path).expect("open"),
                "SELECT COUNT(*) FROM symbols WHERE is_external = 1"
            ),
            2
        );
        // the document metadata survives
        let display: String = Connection::open(&sqlite_path)
            .expect("open")
            .query_row(
                "SELECT display_name FROM symbols WHERE symbol LIKE '%greet().'",
                [],
                |row| row.get(0),
            )
            .expect("display name");
        assert_eq!(display, "greet");
    }

    #[test]
    fn ingest_union_view_both_directions() {
        let dir = TempDir::new().expect("tempdir");
        let (path, stats) = convert_fixture(&dir);
        assert_eq!(stats.constructor_aliases, 1);
        let connection = Connection::open(&path).expect("open");
        // class -> its own occurrences plus the <init> occurrences
        let class_union_rows: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM union_occurrences u JOIN symbols s ON s.id = u.union_symbol_id \
                 WHERE s.symbol LIKE '%com/example/Greeter#'",
                [],
                |row| row.get(0),
            )
            .expect("union rows");
        assert_eq!(class_union_rows, 2);
        // init -> still resolvable on its own symbol
        let init_rows: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM union_occurrences u JOIN symbols s ON s.id = u.symbol_id \
                 WHERE s.symbol LIKE '%com/example/Greeter#`<init>`().'",
                [],
                |row| row.get(0),
            )
            .expect("init rows");
        assert_eq!(init_rows, 1);
        // constructor -> alias -> class union: a CONSTRUCTOR lookup
        // resolves through constructor_alias and returns the class's
        // occurrences via the union — the adapter path the both-directions
        // claim names (OCR r2: previously only the constructor's own row
        // was checked)
        let via_alias: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM union_occurrences u \
                 JOIN constructor_alias ca ON ca.class_symbol_id = u.union_symbol_id \
                 JOIN symbols ctor ON ctor.id = ca.method_symbol_id \
                 WHERE ctor.symbol LIKE '%com/example/Greeter#`<init>`().'",
                [],
                |row| row.get(0),
            )
            .expect("constructor-anchored union rows");
        assert_eq!(
            via_alias, 2,
            "a constructor lookup must return the class's occurrences through the union"
        );
    }

    #[test]
    fn ingest_meta_records_key() {
        let dir = TempDir::new().expect("tempdir");
        let (path, _) = convert_fixture(&dir);
        assert_eq!(
            read_meta(Path::new(&path), META_KEY_HEAD_SHA).as_deref(),
            Some("abc123")
        );
        assert_eq!(
            read_meta(Path::new(&path), META_KEY_WORKTREE).as_deref(),
            Some("/repo")
        );
        assert_eq!(
            read_meta(Path::new(&path), META_KEY_LANGUAGE).as_deref(),
            Some("java")
        );
        assert_eq!(
            read_meta(Path::new(&path), META_KEY_TOOL_VERSION).as_deref(),
            Some("0.14.2")
        );
        assert_eq!(read_meta(Path::new(&path), "missing"), None);
        // the file-absent half of the None contract (n11): a read-only
        // open of a missing artifact errors rather than materializing one
        assert_eq!(
            read_meta(&dir.path().join("absent.sqlite"), META_KEY_HEAD_SHA),
            None
        );
        assert!(!dir.path().join("absent.sqlite").exists());
    }

    #[test]
    fn ingest_size_under_ceiling() {
        // synthetic corpus: thousands of occurrences whose symbol strings
        // repeat (what interning must collapse) plus thousands of distinct
        // symbols; the interned DB stays a small multiple of the distinct
        // symbol count, not of the occurrence count.
        let mut index = fixture_index();
        let mut document = index.documents[0].clone();
        document.relative_path = "src/main/java/com/example/Big.java".into();
        document.occurrences = (0..2_000)
            .map(|i| {
                occurrence(
                    "scip-java maven jdk 25 java/util/List#get().",
                    10 + i,
                    0,
                    8,
                    0,
                )
            })
            .chain((0..2_000).map(|i| {
                occurrence(
                    &format!("{PKG}com/example/Greeter#method{i}()."),
                    10,
                    0,
                    8,
                    0,
                )
            }))
            .collect();
        index.documents = vec![document];

        let dir = TempDir::new().expect("tempdir");
        let sqlite_path = dir.path().join("big.sqlite");
        let stats = convert(&index, &sqlite_path, &options()).expect("convert");
        assert_eq!(stats.occurrences, 4_000);
        let size = std::fs::metadata(&sqlite_path).expect("metadata").len();
        // ~4k distinct symbols and 4k occurrence rows in two indexes: a few
        // hundred KB. A non-interned layout would exceed 1 MB (4k rows ×
        // ~110-byte symbol strings in two indexes).
        assert!(size < 2 * 1024 * 1024, "sqlite size {size}");
    }

    #[test]
    fn convert_refuses_existing_file_for_atomic_swap() {
        let dir = TempDir::new().expect("tempdir");
        let sqlite_path = dir.path().join("java.sqlite");
        std::fs::write(&sqlite_path, b"existing").expect("write");
        let result = convert(&fixture_index(), &sqlite_path, &options());
        match result {
            Err(ScipError::Io(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            }
            other => panic!("expected AlreadyExists, got {other:?}"),
        }
    }

    #[test]
    fn ingest_degenerate_multi_line_range_and_cross_encoding_dedup() {
        // A multi_line_range spanning zero lines (start_line == end_line)
        // is degenerate but valid per the schema's consumer-MUST; the
        // ingest must land it in occurrences exactly like its
        // single-line spelling (the proto.rs cell covers only the
        // DECODE; every other ingest cell uses single-line ranges).
        // The same definition emitted once in each encoding resolves to
        // one identical definitions PRIMARY KEY: the dedup must collapse
        // the pair (a raw-form-based dedup would collide on the PK and
        // fail the whole conversion), while a genuinely multi-line
        // definition survives as its own row.
        let mut index = fixture_index();
        let class_symbol = format!("{PKG}com/example/Greeter#");
        let string_symbol = "scip-java maven jdk 25 java/lang/String#".to_owned();

        // zero-line multi-line reference: lands in occurrences verbatim
        index.documents[0].occurrences.push(Occurrence {
            range: vec![],
            symbol: string_symbol,
            symbol_roles: 0,
            enclosing_range: vec![],
            typed_range: Some(TypedRange::MultiLine(MultiLineRange {
                start_line: 7,
                start_character: 3,
                end_line: 7,
                end_character: 9,
            })),
            typed_enclosing_range: None,
        });
        // the class definition re-emitted in degenerate multi-line form —
        // identical resolved range to its single-line spelling above
        index.documents[0].occurrences.push(Occurrence {
            range: vec![],
            symbol: class_symbol.clone(),
            symbol_roles: proto::SYMBOL_ROLE_DEFINITION,
            enclosing_range: vec![],
            typed_range: Some(TypedRange::MultiLine(MultiLineRange {
                start_line: 2,
                start_character: 13,
                end_line: 2,
                end_character: 20,
            })),
            typed_enclosing_range: None,
        });
        // a genuinely multi-line whole-declaration definition: its own row
        index.documents[0].occurrences.push(Occurrence {
            range: vec![],
            symbol: class_symbol,
            symbol_roles: proto::SYMBOL_ROLE_DEFINITION,
            enclosing_range: vec![],
            typed_range: Some(TypedRange::MultiLine(MultiLineRange {
                start_line: 2,
                start_character: 13,
                end_line: 4,
                end_character: 1,
            })),
            typed_enclosing_range: None,
        });

        let dir = TempDir::new().expect("tempdir");
        let sqlite_path = dir.path().join("java.sqlite");
        let stats = convert(&index, &sqlite_path, &options()).expect("convert");
        // 5 baseline occurrences + the 3 added
        assert_eq!(stats.occurrences, 8);
        // 4 baseline definitions + the real multi-line declaration; the
        // degenerate re-emission deduped against its single-line twin
        assert_eq!(stats.definitions, 5);

        let connection = Connection::open(&sqlite_path).expect("open");
        // the zero-line multi-line range landed like a single-line row
        let degenerate: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM occurrences WHERE start_line = 7 \
                 AND start_character = 3 AND end_line = 7 AND end_character = 9",
                [],
                |row| row.get(0),
            )
            .expect("degenerate row");
        assert_eq!(degenerate, 1);
        // exactly one definition row at the single-line-equivalent range:
        // the cross-encoding pair collapsed
        let collapsed: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM definitions d JOIN symbols s ON s.id = d.symbol_id \
                 WHERE s.symbol LIKE '%com/example/Greeter#' AND d.start_line = 2 \
                 AND d.start_character = 13 AND d.end_line = 2 AND d.end_character = 20",
                [],
                |row| row.get(0),
            )
            .expect("collapsed row");
        assert_eq!(collapsed, 1);
        // the real multi-line definition survived as its own row
        let whole_decl: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM definitions d JOIN symbols s ON s.id = d.symbol_id \
                 WHERE s.symbol LIKE '%com/example/Greeter#' AND d.start_line = 2 \
                 AND d.end_line = 4",
                [],
                |row| row.get(0),
            )
            .expect("whole-declaration row");
        assert_eq!(whole_decl, 1);
    }

    /// P1 (DD D6): real-index perf probe against the spike's 29 MB
    /// `java-analysis-adapter/index.scip`. Not part of CI; run with
    /// `cargo test -p zg-scip -- --ignored probe_real_index_perf` and
    /// `ZG_SCIP_TEST_INDEX=/path/to/index.scip`.
    #[test]
    #[ignore = "set ZG_SCIP_TEST_INDEX to the spike's 29 MB index.scip"]
    fn probe_real_index_perf() {
        let path = std::env::var("ZG_SCIP_TEST_INDEX").expect("ZG_SCIP_TEST_INDEX");
        let dir = TempDir::new().expect("tempdir");
        let sqlite_path = match std::env::var("ZG_SCIP_TEST_SQLITE_OUT") {
            Ok(kept) => {
                let kept = std::path::PathBuf::from(kept);
                let _ = std::fs::remove_file(&kept);
                kept
            }
            Err(_) => dir.path().join("probe.sqlite"),
        };
        let start = std::time::Instant::now();
        let index = decode_index(Path::new(&path)).expect("decode");
        let decode_elapsed = start.elapsed();
        let start = std::time::Instant::now();
        let stats = convert(
            &index,
            &sqlite_path,
            &ConvertOptions {
                worktree: "/probe".into(),
                head_sha: "probe".into(),
                language: "java".into(),
                created_at_unix: 0,
                observed_jdk: vec![],
            },
        )
        .expect("convert");
        let convert_elapsed = start.elapsed();
        let sqlite_size = std::fs::metadata(&sqlite_path).expect("metadata").len();
        let scip_size = std::fs::metadata(&path).expect("metadata").len();
        println!(
            "P1: decode {decode_elapsed:?}, convert {convert_elapsed:?}, \
             docs {}, occurrences {}, symbols {}, relationships {}, aliases {}, \
             .scip {scip_size} bytes -> sqlite {sqlite_size} bytes",
            stats.documents,
            stats.occurrences,
            stats.symbols,
            stats.relationships,
            stats.constructor_aliases,
        );
        assert!(
            convert_elapsed.as_secs_f64() < 5.0,
            "conversion took {convert_elapsed:?} (target ~2s)"
        );
        assert!(
            sqlite_size <= 20 * 1024 * 1024,
            "sqlite is {sqlite_size} bytes (ceiling 20 MB)"
        );
        assert_proto_receipts(&sqlite_path, &stats);
    }

    /// Executed proto receipts over the real artifact: the decoded metadata
    /// must carry the real indexer's identity and project root, the
    /// deprecated `enclosing_range` field (tag 7) must produce non-NULL
    /// enc_* columns, and the hand-tagged `SymbolInformation` fields must
    /// decode non-default — a wrong tag would silently decode all of these
    /// to defaults.
    fn assert_proto_receipts(sqlite_path: &Path, stats: &ConvertStats) {
        let connection = rusqlite::Connection::open(sqlite_path).expect("open probe artifact");
        let project_root: String = connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?",
                [META_KEY_PROJECT_ROOT],
                |row| row.get(0),
            )
            .expect("project_root decoded");
        assert!(
            project_root.contains("spikes"),
            "decoded project_root must be the spike repo: {project_root:?}"
        );
        let tool_name: String = connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?",
                [META_KEY_TOOL_NAME],
                |row| row.get(0),
            )
            .expect("tool name decoded");
        assert_eq!(tool_name, "scip-java");
        let count = |sql: &str| {
            connection
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .expect("count query")
        };
        assert!(
            count("SELECT COUNT(*) FROM occurrences WHERE enc_start_line IS NOT NULL") > 0,
            "the deprecated enclosing_range field (tag 7) must decode on the real index"
        );
        assert!(
            count("SELECT COUNT(*) FROM symbols WHERE is_local = 1") > 0,
            "local symbols (tag 8 enclosing + the local scheme) must decode on the real index"
        );
        assert!(
            count("SELECT COUNT(*) FROM symbols WHERE display_name IS NOT NULL") > 0,
            "display_name (tag 6) must decode"
        );
        assert!(
            count("SELECT COUNT(*) FROM symbols WHERE kind IS NOT NULL") > 0,
            "kind (tag 5) must decode"
        );
        assert!(
            count("SELECT COUNT(*) FROM symbols WHERE kind = 7") > 0,
            "kind must decode non-default values (Class = 7 on the real corpus) — \
             a wrong tag decodes silently to the default 0"
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM documents"),
            i64::try_from(stats.documents).unwrap_or(i64::MAX),
            "Document decode (relative_path tag 1) yields the exact doc set"
        );
    }
}
