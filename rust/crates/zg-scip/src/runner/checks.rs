//! The mandatory runbook checks (DD R3/R4/R5): the failure predicate, the
//! doc-set check, and the compiler-identity check. These are the gate
//! conditions from the de-risk spike — they are not optional.

use std::{collections::BTreeSet, path::Path};

use ignore::WalkBuilder;

use crate::{ScipError, proto::Index, symbol::ParsedSymbol};

use super::process::ProcessOutcome;

/// Error markers observed in real scip-java failure modes, each verified
/// absent from every healthy spike run log (6 logs, zero hits). Matched as
/// case-sensitive substrings over the full streams (R3).
pub const FAILURE_MARKERS: [&str; 4] = [
    // stderr only, exit may be 0
    "No SCIP shards found",
    // Maven compile failures: stdout
    "BUILD FAILURE",
    "[ERROR]",
    "error: cannot find symbol",
];

/// The R3 failure predicate: a run fails when the exit status is non-zero,
/// or the `.scip` output is missing, or any marker appears in stdout OR
/// stderr.
///
/// # Errors
///
/// [`ScipError::RunTimedOut`] on a timed-out run; [`ScipError::RunFailed`]
/// for every other failure shape, with the reason naming what failed.
pub fn evaluate_failure_predicate(
    root: &Path,
    outcome: &ProcessOutcome,
    scip_path: &Path,
) -> Result<(), ScipError> {
    if outcome.timed_out {
        return Err(ScipError::RunTimedOut {
            worktree: root.to_owned(),
        });
    }
    if outcome.exit_code != Some(0) {
        return Err(ScipError::RunFailed {
            worktree: root.to_owned(),
            reason: format!(
                "scip-java exited with {:?}; stdout tail: {:?}; stderr tail: {:?}",
                outcome.exit_code,
                tail(&outcome.stdout),
                tail(&outcome.stderr)
            ),
        });
    }
    if !scip_path.exists() {
        return Err(ScipError::RunFailed {
            worktree: root.to_owned(),
            reason: "scip-java exited 0 but produced no index.scip".to_owned(),
        });
    }
    for stream in [&outcome.stdout, &outcome.stderr] {
        for marker in FAILURE_MARKERS {
            if stream.contains(marker) {
                return Err(ScipError::RunFailed {
                    worktree: root.to_owned(),
                    reason: format!("scip-java output contained the failure marker {marker:?}"),
                });
            }
        }
    }
    Ok(())
}

fn tail(text: &str) -> String {
    const MAX: usize = 512;
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= MAX {
        return text.to_owned();
    }
    let mut truncated: String = chars[chars.len() - MAX..].iter().collect();
    truncated.insert(0, '…');
    truncated
}

/// The R4 doc-set report. `missing` fails the run; `extra` is a warning.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DocSetReport {
    pub missing: Vec<String>,
    pub extra: Vec<String>,
}

impl DocSetReport {
    /// A bounded sample for error messages.
    #[must_use]
    pub fn summary(&self) -> Vec<String> {
        const MAX: usize = 5;
        let mut sample: Vec<String> = self
            .missing
            .iter()
            .chain(self.extra.iter())
            .take(MAX)
            .cloned()
            .collect();
        let total = self.missing.len() + self.extra.len();
        if total > MAX {
            sample.push(format!("… and {} more", total - MAX));
        }
        sample
    }
}

impl DocSetReport {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.missing.is_empty()
    }
}

/// The expected document set (DD R4): one gitignore-blind recursive walk
/// (Maven `target/` is gitignored everywhere, so default settings would
/// silently kill the generated-sources arm), no symlink following, and
/// component predicates that make nested modules work from the reactor
/// root. Expected = `src/**`-component `*.java` files minus
/// `src/test/resources` sequences, plus `target/generated-sources`
/// sequences.
///
/// # Errors
///
/// Propagates io errors from the walk.
pub fn expected_document_set(root: &Path) -> Result<BTreeSet<String>, std::io::Error> {
    let mut expected = BTreeSet::new();
    for entry in WalkBuilder::new(root)
        .git_ignore(false)
        .ignore(false)
        .parents(false)
        // Machine-global excludes (core.excludesFile) and .git/info/exclude
        // would silently kill the generated-sources arm exactly like a
        // repo-local .gitignore would (R#N1 / finding M1).
        .git_global(false)
        .git_exclude(false)
        .follow_links(false)
        .build()
    {
        let entry = entry.map_err(std::io::Error::other)?;
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .unwrap_or_else(|_| unreachable!("walk entries are under the root"));
        let path_string = relative.to_string_lossy().replace('\\', "/");
        // Case-sensitive on purpose: the policy walk targets `*.java`
        // sources; a case-insensitive match would over-include (R4).
        #[allow(clippy::case_sensitive_file_extension_comparisons)]
        if !path_string.ends_with(".java") {
            continue;
        }
        let components: Vec<&str> = path_string.split('/').collect();
        // Resource trees are copied verbatim, never compiled — the
        // `src/<scope>/resources` window excludes them. A compiled
        // package literally named `resources` under a source root stays
        // expected; the adversarial package-named-`src` over-match is a
        // documented residual.
        if has_embedded_resources(&components) {
            continue;
        }
        let under_src = components.contains(&"src");
        let under_generated = has_sequence(&components, &["target", "generated-sources"]);
        if under_src || under_generated {
            // scip-java writes documents from javac's ANALYZE event; a
            // .java file with NOTHING outside comments and whitespace
            // compiles but produces no event, so requiring a document
            // for it can never be satisfied. Lexical
            // comment-strip only — no Java parsing; any content at all
            // keeps the file REQUIRED, fail-closed toward the existing
            // contract. A leading UTF-8 BOM counts as content.
            let bytes = std::fs::read(entry.path());
            let required = match bytes {
                Ok(bytes) => java_has_code_content(&bytes),
                // unreadable: fail-closed, keep REQUIRED (the doc-set
                // gate then fails loudly rather than silently skipping)
                Err(_) => true,
            };
            if required {
                expected.insert(path_string);
            } else {
                tracing::debug!(
                    path = %path_string,
                    "excluding declaration-less .java from the expected set"
                );
            }
        }
    }
    Ok(expected)
}

/// True when the bytes contain any character outside whitespace and
/// Java comments (`//` line, `/* */` block). False means the file is
/// comments/whitespace-only — the declaration-less class scip-java
/// writes no document for. Lexical scan only: string literals need no
/// special handling because a comments-only file cannot contain one
/// outside a comment; any doubt stays REQUIRED (fail-closed).
fn java_has_code_content(bytes: &[u8]) -> bool {
    let mut chars = bytes.iter().copied();
    while let Some(c) = chars.next() {
        match c {
            b'/' => match chars.next() {
                Some(b'/') => {
                    for c2 in chars.by_ref() {
                        // Java accepts CR, LF and CRLF as line
                        // terminators: a bare CR must also end the
                        // comment, or `// header\rclass App {}` would
                        // consume the declaration as comment text
                        if c2 == b'\r' || c2 == b'\n' {
                            break;
                        }
                    }
                }
                Some(b'*') => {
                    let mut prev = 0u8;
                    for c2 in chars.by_ref() {
                        if prev == b'*' && c2 == b'/' {
                            break;
                        }
                        prev = c2;
                    }
                }
                _ => return true,
            },
            c if c.is_ascii_whitespace() => {}
            _ => return true,
        }
    }
    false
}

fn has_sequence(components: &[&str], sequence: &[&str]) -> bool {
    components
        .windows(sequence.len())
        .any(|window| window == sequence)
}

/// True when the path contains a `src/<scope>/resources` component window:
/// Maven's resource trees are DIRECT children of the src scope (siblings
/// of `java`), copied verbatim without compiling, so their `.java` files
/// can never appear in the index. The WINDOW shape — not "any resources
/// after src" — is load-bearing: a compiled Java package literally named
/// `resources` under a source root (`src/main/java/com/example/resources/`)
/// must stay in the expected set. A compiled package literally named
/// `src` re-triggering the window is an owner-dispositioned residual
/// (bounded warning-path consequence; the complete fix needs pom.xml
/// parsing, tracked in the design record's residuals section).
fn has_embedded_resources(components: &[&str]) -> bool {
    components
        .windows(3)
        .any(|window| window[0] == "src" && window[2] == "resources")
}

/// Compares the index's documents against the expected set.
#[must_use]
pub fn check_doc_set(index: &Index, expected: &BTreeSet<String>) -> DocSetReport {
    let indexed: BTreeSet<&str> = index
        .documents
        .iter()
        .map(|document| document.relative_path.as_str())
        .collect();
    DocSetReport {
        missing: expected
            .iter()
            .filter(|path| !indexed.contains(path.as_str()))
            .cloned()
            .collect(),
        extra: indexed
            .into_iter()
            .filter(|path| !expected.contains(*path))
            .map(str::to_owned)
            .collect(),
    }
}

/// The observed JDK majors in the index: every symbol whose package name is
/// `jdk` (e.g. `scip-java maven jdk 25 java/util/Set#`).
#[must_use]
pub fn observed_jdk_majors(index: &Index) -> Vec<u32> {
    let mut majors: BTreeSet<u32> = BTreeSet::new();
    let mut visit = |symbol: &str| {
        if let Some(major) = ParsedSymbol::parse(symbol).jdk_major() {
            majors.insert(major);
        }
    };
    for document in &index.documents {
        for information in &document.symbols {
            visit(&information.symbol);
        }
        for occurrence in &document.occurrences {
            visit(&occurrence.symbol);
        }
    }
    for information in &index.external_symbols {
        visit(&information.symbol);
    }
    majors.into_iter().collect()
}

/// The R5 compiler-identity check: with an expected toolchain major
/// supplied, the index's JDK set must contain it, else the run is
/// toolchain-bypassed and the artifact is never served. An empty observed
/// set with an expected value fails closed (identity unverifiable). Without
/// an expected value the observed set is recorded and the check passes.
///
/// # Errors
///
/// [`ScipError::ToolchainBypassed`] when the artifact must not be served.
pub fn check_compiler_identity(
    index: &Index,
    expected: Option<u32>,
    worktree: &Path,
) -> Result<Vec<u32>, ScipError> {
    let observed = observed_jdk_majors(index);
    let Some(expected) = expected else {
        return Ok(observed);
    };
    if !observed.contains(&expected) {
        return Err(ScipError::ToolchainBypassed {
            expected,
            observed: observed.clone(),
            worktree: worktree.to_owned(),
        });
    }
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Document, Occurrence, SymbolInformation};
    use std::{fs, path::PathBuf};
    use tempfile::TempDir;

    fn outcome(exit_code: Option<i32>, stdout: &str, stderr: &str) -> ProcessOutcome {
        ProcessOutcome {
            exit_code,
            timed_out: false,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        }
    }

    /// The axis-4a no-shards failure text, quoted from the spike's
    /// `run-axis4a-forkconflict-app.err`: exit may be 0 and the signal
    /// appears on stderr only.
    const NO_SHARDS_STDERR: &str = "error: No SCIP shards found. This typically means that \
        `scip-java` is unable to automatically index this codebase. If you are using Gradle or \
        Maven, please report an issue to https://github.com/scip-code/scip-java and include \
        steps to reproduce.";

    /// Healthy-run stderr noise (every spike run): JVM Unsafe warnings that
    /// must not trip the marker scan.
    const HEALTHY_STDERR: &str = "WARNING: A terminally deprecated method in sun.misc.Unsafe \
        has been called\nWARNING: sun.misc.Unsafe::objectFieldOffset has been called\n\
        Picked up JAVA_TOOL_OPTIONS: -Xmx1024m";

    fn scip_file(dir: &TempDir, bytes: &[u8]) -> PathBuf {
        let path = dir.path().join("index.tmp.scip");
        fs::write(&path, bytes).expect("write scip");
        path
    }

    #[test]
    fn check_failure_predicate_stderr_only_marker() {
        let dir = TempDir::new().expect("tempdir");
        let scip_path = scip_file(&dir, b"valid index");
        // exit 0, healthy stdout, the no-shards marker on stderr only
        let failed = evaluate_failure_predicate(
            Path::new("/wt"),
            &outcome(Some(0), "[INFO] BUILD SUCCESS", NO_SHARDS_STDERR),
            &scip_path,
        );
        match failed {
            Err(ScipError::RunFailed { reason, .. }) => {
                assert!(reason.contains("No SCIP shards found"), "{reason}");
            }
            other => panic!("expected RunFailed, got {other:?}"),
        }
    }

    #[test]
    fn check_failure_predicate_stdout_markers() {
        let dir = TempDir::new().expect("tempdir");
        // a stale index file exists, so only the marker scan catches this
        let scip_path = scip_file(&dir, b"stale index from a previous run");
        let quarkus_stdout = "[ERROR] COMPILATION ERROR : \n[ERROR] /repo/Foo.java:[9,18] \
            error: cannot find symbol\n[INFO] BUILD FAILURE\n";
        for stdout in [quarkus_stdout, "[ERROR] something failed"] {
            let failed = evaluate_failure_predicate(
                Path::new("/wt"),
                &outcome(Some(0), stdout, HEALTHY_STDERR),
                &scip_path,
            );
            assert!(failed.is_err(), "stdout {stdout:?} must fail the predicate");
        }
    }

    #[test]
    fn check_failure_predicate_missing_index() {
        let dir = TempDir::new().expect("tempdir");
        let missing = dir.path().join("index.tmp.scip");
        // exit 0, no markers — and this job's unique tmp path never
        // existed, so a stale sibling cannot satisfy the predicate
        let failed = evaluate_failure_predicate(
            Path::new("/wt"),
            &outcome(Some(0), "[INFO] BUILD SUCCESS", HEALTHY_STDERR),
            &missing,
        );
        match failed {
            Err(ScipError::RunFailed { reason, .. }) => {
                assert!(reason.contains("no index.scip"), "{reason}");
            }
            other => panic!("expected RunFailed, got {other:?}"),
        }
    }

    #[test]
    fn check_failure_predicate_passes_healthy_run() {
        let dir = TempDir::new().expect("tempdir");
        let scip_path = scip_file(&dir, b"valid index");
        evaluate_failure_predicate(
            Path::new("/wt"),
            &outcome(
                Some(0),
                "[INFO] BUILD SUCCESS\n[INFO] Total time: 17.7 s",
                HEALTHY_STDERR,
            ),
            &scip_path,
        )
        .expect("healthy run passes");
        // the Maven toolchain-bypass warning is the compiler-identity
        // check's domain, not a failure marker
        evaluate_failure_predicate(
            Path::new("/wt"),
            &outcome(
                Some(0),
                "[WARNING] Toolchains are ignored, 'executable' parameter is set\n\
                 [INFO] BUILD SUCCESS",
                HEALTHY_STDERR,
            ),
            &scip_path,
        )
        .expect("toolchain warning alone must not fail the predicate");
    }

    #[test]
    fn check_failure_predicate_nonzero_exit_and_timeout() {
        let dir = TempDir::new().expect("tempdir");
        let scip_path = scip_file(&dir, b"partial");
        match evaluate_failure_predicate(
            Path::new("/wt"),
            &outcome(Some(1), "[INFO] BUILD FAILURE", ""),
            &scip_path,
        ) {
            Err(ScipError::RunFailed { reason, .. }) => {
                assert!(reason.contains("exited with Some(1)"), "{reason}");
            }
            other => panic!("expected RunFailed, got {other:?}"),
        }
        let timed_out = ProcessOutcome {
            exit_code: None,
            timed_out: true,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(matches!(
            evaluate_failure_predicate(Path::new("/wt"), &timed_out, &scip_path),
            Err(ScipError::RunTimedOut { .. })
        ));
    }

    fn write_tree(root: &Path, files: &[(&str, &str)]) {
        for (path, contents) in files {
            let full = root.join(path);
            fs::create_dir_all(full.parent().expect("parent")).expect("create_dir_all");
            fs::write(full, contents).expect("write");
        }
    }

    #[test]
    fn check_docset_excludes_declaration_less_java() {
        // scip-java writes no document for a .java file whose content is
        // only comments and whitespace (no javac ANALYZE event): the
        // walk must not require one. Every
        // content-bearing file stays required (fail-closed), so the
        // expected set keeps the ordinary class, the package-info and
        // the import-only file, and drops only the comment-only and
        // empty files.
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("repo");
        write_tree(
            &root,
            &[
                ("src/main/java/com/example/App.java", "class App {}\n"),
                (
                    "src/main/java/com/example/Commented.java",
                    "// fully commented out\n/* nothing else */\n",
                ),
                // CR-only line terminator: Java accepts a bare CR, so
                // the comment must END at it and the class stays
                // REQUIRED (the LF-only scan consumed the declaration)
                (
                    "src/main/java/com/example/CrOnly.java",
                    "// header\rclass CrOnly {}\r",
                ),
                // CRLF comment-only file stays declaration-less
                (
                    "src/main/java/com/example/CrlfCommented.java",
                    "// fully commented out\r\n/* nothing else */\r\n",
                ),
                ("src/main/java/com/example/Empty.java", ""),
                (
                    "src/main/java/com/example/package-info.java",
                    "/** package docs */\npackage com.example;\n",
                ),
                (
                    "src/main/java/com/example/ImportsOnly.java",
                    "import java.util.List;\n",
                ),
            ],
        );
        let expected = expected_document_set(&root).expect("walk");
        assert!(expected.contains("src/main/java/com/example/App.java"));
        assert!(expected.contains("src/main/java/com/example/package-info.java"));
        assert!(expected.contains("src/main/java/com/example/ImportsOnly.java"));
        assert!(
            !expected.contains("src/main/java/com/example/Commented.java"),
            "a comments-only file is declaration-less and not required"
        );
        assert!(
            expected.contains("src/main/java/com/example/CrOnly.java"),
            "a bare CR ends a line comment: the class after it stays required"
        );
        assert!(
            !expected.contains("src/main/java/com/example/CrlfCommented.java"),
            "a CRLF comments-only file is declaration-less and not required"
        );
        assert!(
            !expected.contains("src/main/java/com/example/Empty.java"),
            "an empty file is declaration-less and not required"
        );
    }

    #[test]
    fn check_docset_generated_sources_and_test_resources() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("repo");
        // .gitignore ignores target/: a gitignore-respecting walk would
        // silently drop the generated-sources arm (the R#N1 defect)
        write_tree(
            &root,
            &[
                (".gitignore", "target/\n"),
                ("src/main/java/com/example/App.java", "class App {}\n"),
                (
                    "src/test/java/com/example/AppTest.java",
                    "class AppTest {}\n",
                ),
                (
                    "src/test/resources/fixtures/Sample.java",
                    "// resource fixture, never compiled\nclass Sample {}\n",
                ),
                (
                    "target/generated-sources/annotations/com/example/Generated.java",
                    "// MapStruct output\nclass Generated {}\n",
                ),
                ("README.md", "not java\n"),
            ],
        );
        let expected = expected_document_set(&root).expect("walk");
        assert_eq!(
            expected,
            BTreeSet::from([
                "src/main/java/com/example/App.java".to_owned(),
                "src/test/java/com/example/AppTest.java".to_owned(),
                "target/generated-sources/annotations/com/example/Generated.java".to_owned(),
            ])
        );

        // healthy index: all expected docs present
        let healthy = index_with_docs([
            "src/main/java/com/example/App.java",
            "src/test/java/com/example/AppTest.java",
            "target/generated-sources/annotations/com/example/Generated.java",
        ]);
        let report = check_doc_set(&healthy, &expected);
        assert!(report.passed(), "{report:?}");
        assert!(report.extra.is_empty());

        // axis-2 shape: the naive expected set (src only) would miss the
        // MapStruct-generated doc; with the amended set, an index missing
        // it fails
        let missing_generated = index_with_docs([
            "src/main/java/com/example/App.java",
            "src/test/java/com/example/AppTest.java",
        ]);
        let report = check_doc_set(&missing_generated, &expected);
        assert!(!report.passed());
        assert_eq!(
            report.missing,
            vec!["target/generated-sources/annotations/com/example/Generated.java".to_owned()]
        );
    }

    #[test]
    fn check_docset_excludes_all_resource_trees() {
        // ANY src/<scope>/resources tree is copied verbatim, never compiled —
        // a .java fixture under src/main/resources must not fail a healthy
        // index; generalizes the test-resources
        // exclusion of the adopted policy).
        let dir = tempfile::TempDir::new().expect("tempdir");
        let root = dir.path().join("repo");
        write_tree(
            &root,
            &[
                ("src/main/java/com/example/App.java", "class App {}\n"),
                (
                    "src/main/resources/templates/Sample.java",
                    "// template\nclass Sample {}\n",
                ),
                (
                    "src/it/resources/it/Sample.java",
                    "// integration\nclass It {}\n",
                ),
                (
                    "module-a/src/main/resources/x/T.java",
                    "// template\nclass T {}\n",
                ),
                // a compiled Java PACKAGE literally named resources stays
                // in the expected set — the windowed predicate must not
                // over-match it
                (
                    "src/main/java/com/example/resources/Thing.java",
                    "package com.example.resources;\n",
                ),
            ],
        );
        let expected = expected_document_set(&root).expect("walk");
        assert_eq!(
            expected,
            BTreeSet::from([
                "src/main/java/com/example/App.java".to_owned(),
                "src/main/java/com/example/resources/Thing.java".to_owned(),
            ])
        );
    }

    #[test]
    fn check_docset_ignores_machine_global_excludes() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("repo");
        write_tree(
            &root,
            &[
                ("src/main/java/com/example/App.java", "class App {}\n"),
                (
                    "target/generated-sources/annotations/Gen.java",
                    "// generated\nclass Gen {}\n",
                ),
            ],
        );
        // a real git repo whose local exclude ignores target/: with
        // git_exclude left at its default, the walk silently drops the
        // generated-sources arm
        let git = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(&root)
            .output()
            .expect("git init");
        assert!(git.status.success(), "git init failed: {git:?}");
        let info = root.join(".git/info");
        std::fs::create_dir_all(&info).expect("info dir");
        std::fs::write(info.join("exclude"), "target/\n").expect("exclude file");

        let expected = expected_document_set(&root).expect("walk");
        assert!(
            expected.contains("target/generated-sources/annotations/Gen.java"),
            "the .git/info/exclude entry must not kill the generated-sources arm: {expected:?}"
        );
    }

    #[test]
    fn check_docset_nested_modules_and_slash_separators() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("reactor");
        write_tree(
            &root,
            &[
                ("module-a/src/main/java/A.java", "class A {}\n"),
                (
                    "module-a/src/test/resources/T.java",
                    "// excluded\nclass T {}\n",
                ),
                (
                    "module-a/target/generated-sources/x/B.java",
                    "// generated\nclass Gen {}\n",
                ),
                ("module-b/src/main/java/C.java", "class C {}\n"),
            ],
        );
        let expected = expected_document_set(&root).expect("walk");
        assert_eq!(
            expected,
            BTreeSet::from([
                "module-a/src/main/java/A.java".to_owned(),
                "module-a/target/generated-sources/x/B.java".to_owned(),
                "module-b/src/main/java/C.java".to_owned(),
            ])
        );
    }

    #[test]
    fn check_docset_extra_indexed_docs_warn_not_fail() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("repo");
        write_tree(&root, &[("src/main/java/A.java", "class A {}\n")]);
        let expected = expected_document_set(&root).expect("walk");
        // scip-java indexed a test-annotation-processor output outside the
        // policy-fixed expected set: recorded, not fatal
        let index = index_with_docs([
            "src/main/java/A.java",
            "target/generated-test-sources/test-annotations/T.java",
        ]);
        let report = check_doc_set(&index, &expected);
        assert!(report.passed(), "extras must not fail the run: {report:?}");
        assert_eq!(
            report.extra,
            vec!["target/generated-test-sources/test-annotations/T.java".to_owned()]
        );
    }

    fn index_with_docs<'a>(paths: impl IntoIterator<Item = &'a str>) -> Index {
        Index {
            metadata: None,
            documents: paths
                .into_iter()
                .map(|path| Document {
                    relative_path: path.to_owned(),
                    occurrences: vec![],
                    symbols: vec![],
                    language: "java".into(),
                    position_encoding: 0,
                })
                .collect(),
            external_symbols: vec![],
        }
    }

    fn index_with_symbols<'a>(symbols: impl IntoIterator<Item = &'a str>) -> Index {
        let mut index = index_with_docs(["src/main/java/A.java"]);
        index.documents[0].symbols = symbols
            .into_iter()
            .map(|symbol| SymbolInformation {
                symbol: symbol.to_owned(),
                documentation: vec![],
                relationships: vec![],
                kind: 7,
                display_name: String::new(),
                enclosing_symbol: String::new(),
            })
            .collect();
        index.documents[0].occurrences = index.documents[0]
            .symbols
            .iter()
            .map(|information| Occurrence {
                range: vec![],
                symbol: information.symbol.clone(),
                symbol_roles: 0,
                enclosing_range: vec![],
                typed_range: None,
                typed_enclosing_range: None,
            })
            .collect();
        index
    }

    #[test]
    fn check_compiler_identity_toolchain_bypassed() {
        // axis-3 shape: repo toolchains require JDK 17, the scip-java shim
        // exec'd bare javac from PATH (JDK 25) and the build showed
        // `BUILD SUCCESS` — only the index symbols expose the bypass
        let index = index_with_symbols([
            "scip-java maven maven/com.example/app 1.0.0 com/example/App#",
            "scip-java maven jdk 25 java/util/Set#",
            "scip-java maven jdk 25 java/lang/String#",
        ]);
        match check_compiler_identity(&index, Some(17), Path::new("/repo")) {
            Err(ScipError::ToolchainBypassed {
                expected, observed, ..
            }) => {
                assert_eq!(expected, 17);
                assert_eq!(observed, vec![25]);
            }
            other => panic!("expected ToolchainBypassed, got {other:?}"),
        }
        // the matching expectation passes and returns the observed set
        assert_eq!(
            check_compiler_identity(&index, Some(25), Path::new("/repo")).expect("pass"),
            vec![25]
        );
    }

    #[test]
    fn check_compiler_identity_empty_set_fails_closed() {
        // no jdk-package symbols at all: identity unverifiable → not served
        let index =
            index_with_symbols(["scip-java maven maven/com.example/app 1.0.0 com/example/App#"]);
        match check_compiler_identity(&index, Some(17), Path::new("/repo")) {
            Err(ScipError::ToolchainBypassed { observed, .. }) => {
                assert!(observed.is_empty(), "{observed:?}");
            }
            other => panic!("expected ToolchainBypassed, got {other:?}"),
        }
    }

    #[test]
    fn check_compiler_identity_no_expected_passes() {
        let index = index_with_symbols(["scip-java maven jdk 25 java/util/Set#"]);
        let observed = check_compiler_identity(&index, None, Path::new("/repo")).expect("pass");
        assert_eq!(observed, vec![25]);

        // multiple JDK majors record; containment governs
        let index = index_with_symbols([
            "scip-java maven jdk 17 java/util/List#",
            "scip-java maven jdk 25 java/util/Set#",
        ]);
        let observed = check_compiler_identity(&index, Some(17), Path::new("/repo")).expect("pass");
        assert_eq!(observed, vec![17, 25]);
    }

    #[test]
    fn check_docset_ignores_dot_ignore_and_parent_gitignore() {
        // Two more of the five ignore doors: a root `.ignore` file and
        // a PARENT-directory .gitignore would each silently kill the
        // generated-sources arm if the walk respected them (the
        // .gitignore and .git/info/exclude doors are covered by the
        // cells above). The root is a real git repo so the gitignore
        // machinery is armed; the walk root is `repo`, and `parents`
        // must stop it from ever consulting the parent's ignore file.
        let dir = TempDir::new().expect("tempdir");
        let parent = dir.path().join("parent");
        let root = parent.join("repo");
        write_tree(&parent, &[(".gitignore", "target/\n")]);
        write_tree(
            &root,
            &[
                (".ignore", "target/\n"),
                ("src/main/java/com/example/App.java", "class App {}\n"),
                (
                    "target/generated-sources/annotations/com/example/Gen.java",
                    "// generated\nclass Gen {}\n",
                ),
            ],
        );
        let git = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(&root)
            .output()
            .expect("git init");
        assert!(git.status.success(), "git init failed: {git:?}");

        let expected = expected_document_set(&root).expect("walk");
        assert_eq!(
            expected,
            BTreeSet::from([
                "src/main/java/com/example/App.java".to_owned(),
                "target/generated-sources/annotations/com/example/Gen.java".to_owned(),
            ]),
            "the root .ignore and the parent .gitignore must not kill the generated-sources arm"
        );
    }
}
