//! Affected test detection — map changed source files to relevant test specs.
//!
//! Three strategies, combined via noisy-OR over independent confidences:
//! 1. Naming convention (confidence 0.9): `src/auth.ts` → `src/auth.test.ts`;
//!    0.85 in a mirrored tree such as `tests/unit/src/auth.test.ts`
//! 2. Directory proximity (confidence 0.3): tests in sibling `__tests__/` directories
//! 3. Import-graph reverse-reachability (confidence 0.7 for a direct importer,
//!    less for each further hop): test files that transitively import the changed source. Opt-in via
//!    `find_affected_tests_with_graph` to avoid the per-call graph build cost
//!    on the heuristic-only path.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use crate::graph::{build_graph, has_inline_rust_tests, is_script, rust_crate_tests, rust_workspace_crates, ImportGraph, UNRESOLVED_ALIAS};
use crate::types::{AffectedTest, AffectedTestSignal, AffectedTestsSignalCoverage};

/// History-derived candidates for a single changed source file. Produced by a
/// [`HistorySignalProvider`] (today: a dashboard API client; in tests: a
/// stub) and consumed by the `coverage_history` / `failure_history`
/// strategies in `find_affected_tests_with_history`.
#[derive(Debug, Clone)]
pub struct HistoryCandidate {
    /// Test file path, relative to the project root (matching the format
    /// the other strategies emit).
    pub test_file: String,
}

/// Source of history-derived signals (coverage history and failure history)
/// for the `affected-tests` pipeline.
///
/// The trait is intentionally narrow: callers ask for candidates per
/// changed source file, and a `None` return communicates "this signal is
/// unavailable on this run" (e.g. the CLI is running without a Gaffer
/// connection). Empty `Some(vec![])` means "we looked, found nothing" —
/// a real signal, not a degraded one. That distinction lets us populate
/// [`AffectedTestsSignalCoverage::unavailable`] correctly so a coding-agent
/// caller can tell whether to trust an empty result set.
pub trait HistorySignalProvider {
    /// Test files that historically executed coverage on the changed source
    /// file. Returns `None` if the provider has no data available
    /// (degraded mode).
    fn coverage_history_candidates(&self, source_file: &str) -> Option<Vec<HistoryCandidate>>;

    /// Test files that have historically failed in commits where the changed
    /// source file was in the diff. Returns `None` if the provider has no
    /// data available (degraded mode).
    fn failure_history_candidates(&self, source_file: &str) -> Option<Vec<HistoryCandidate>>;
}

/// A null provider that returns `None` for both signals. Used by callers
/// that don't have a Gaffer connection or aren't ready to thread one
/// through — keeps the existing `find_affected_tests_with_graph` /
/// `find_affected_tests` entry points unchanged in behavior.
#[derive(Debug, Default)]
pub struct NoHistoryProvider;

impl HistorySignalProvider for NoHistoryProvider {
    fn coverage_history_candidates(&self, _source_file: &str) -> Option<Vec<HistoryCandidate>> {
        None
    }
    fn failure_history_candidates(&self, _source_file: &str) -> Option<Vec<HistoryCandidate>> {
        None
    }
}

/// Confidence assigned to `coverage_history` hits. Lower than naming
/// convention (0.9) and a direct import (0.7) because the granularity is
/// test-run-level not test-case-level — a coverage report records "this
/// run touched these lines" but doesn't slice down to which individual
/// test case did the touching. For E2E it's still the only signal that
/// can map server-route changes to specs that hit those routes by URL.
const COVERAGE_HISTORY_CONFIDENCE: f64 = 0.5;

/// Confidence assigned to `failure_history` hits. Lower than coverage
/// history because the correlation is statistical — a test that flaked
/// recently when this file was edited may or may not have actually
/// exercised it.
const FAILURE_HISTORY_CONFIDENCE: f64 = 0.4;

/// Maximum entries to scan per directory (prevents slow scans in large monorepos).
const DIR_ENTRY_LIMIT: usize = 1000;

/// Common test file suffixes/patterns by ecosystem.
/// Note: `_tests.rs` (plural) is NOT here — it produces false positives on
/// Rust source files like `affected_tests.rs` (a command, not a test). Cargo
/// integration tests are detected via the `/tests/` path component instead;
/// see `is_test_file`.
const TEST_SUFFIXES: &[&str] = &[
    ".test.ts", ".test.tsx", ".test.js", ".test.jsx", ".test.mjs",
    ".spec.ts", ".spec.tsx", ".spec.js", ".spec.jsx", ".spec.mjs",
    "_test.go",
    "_test.rs",
    "_test.py",
];

/// Confidence of a test that imports the changed file directly; each further hop multiplies it by the decay.
const GRAPH_CONFIDENCE: f64 = 0.7;
const GRAPH_HOP_DECAY: f64 = 0.85;
const GRAPH_CONFIDENCE_FLOOR: f64 = 0.3;

/// Confidence of an import-graph hit `depth` hops from the changed file (1 = imports it directly).
fn graph_confidence(depth: usize) -> f64 {
    let hops = i32::try_from(depth.saturating_sub(1)).unwrap_or(i32::MAX);
    (GRAPH_CONFIDENCE * GRAPH_HOP_DECAY.powi(hops)).max(GRAPH_CONFIDENCE_FLOOR)
}

/// Strategy of a test selected only because it imports, directly or not, through an alias gaffer
/// cannot resolve: it may depend on any changed script.
pub const UNRESOLVED_ALIAS_STRATEGY: &str = "unresolved_alias";

/// A test in the same Rust crate as the changed file: the crate compiles as one unit.
const SAME_CRATE_CONFIDENCE: f64 = 0.8;

/// Common test file prefixes (Python style).
const TEST_PREFIXES: &[&str] = &["test_"];

/// Sibling directory names that typically contain tests.
const TEST_DIR_NAMES: &[&str] = &["__tests__", "tests", "test", "spec"];

/// Scan for test files affected by the given changed source files.
/// Returns deduplicated results sorted by confidence (highest first).
pub fn find_affected_tests(project_root: &Path, changed_files: &[String]) -> Vec<AffectedTest> {
    let mut results: HashMap<String, AffectedTest> = HashMap::new();

    for source_file in changed_files {
        let source_path = project_root.join(source_file);

        // Skip if the input is already a test file
        if is_test_file(source_file) {
            continue;
        }

        // Strategy 1: Naming convention (confidence 0.9)
        for test in find_by_naming_convention(project_root, source_file, &source_path) {
            let key = test.test_file.clone();
            results.entry(key)
                .and_modify(|existing| {
                    if test.confidence > existing.confidence {
                        *existing = test.clone();
                    }
                })
                .or_insert(test);
        }

        // Strategy 2: Directory proximity (confidence 0.3)
        for test in find_by_directory_proximity(project_root, source_file, &source_path) {
            let key = test.test_file.clone();
            results.entry(key)
                .and_modify(|existing| {
                    if test.confidence > existing.confidence {
                        *existing = test.clone();
                    }
                })
                .or_insert(test);
        }
    }

    let mut affected: Vec<AffectedTest> = results.into_values().collect();
    sort_by_confidence(&mut affected);
    affected
}

/// Like `find_affected_tests`, plus a third strategy: build an import graph
/// of the project and include any test file that transitively imports a
/// changed source file (confidence falls with each hop). Results are unioned
/// across all three strategies via noisy-OR on the per-test-file confidence.
///
/// The graph build walks the project tree from scratch on every call.
pub fn find_affected_tests_with_graph(project_root: &Path, changed_files: &[String]) -> Vec<AffectedTest> {
    let mut hits: HashMap<String, Vec<AffectedTest>> = HashMap::new();
    apply_per_file_strategies(project_root, changed_files, &mut hits);
    // The graph build walks the entire project — skip it when there's nothing
    // for the BFS to start from. `apply_graph_strategy` already filters out
    // test-file inputs, so all-test-file inputs produce zero work there.
    if has_any_non_test_input(changed_files) {
        let (graph, _scanned) = build_graph(project_root);
        apply_graph_strategy(project_root, &graph, changed_files, &mut hits);
    }
    compose_results(hits)
}

/// Whether the input has at least one non-test file — i.e., a candidate for
/// graph-strategy lookup. The graph strategy bails on test-file inputs by
/// design (changing a test doesn't make other tests "affected"), so an
/// all-test-file input means the graph build is wasted work.
fn has_any_non_test_input(changed_files: &[String]) -> bool {
    changed_files.iter().any(|f| !is_test_file(f))
}

/// Result of `find_affected_tests_with_history`: the deduped affected list
/// plus signal-coverage metadata so callers can tell which strategies were
/// available on this run and which were skipped because their data source
/// was missing (degraded mode).
#[derive(Debug, Clone)]
pub struct AffectedTestsRun {
    pub affected: Vec<AffectedTest>,
    pub signals: AffectedTestsSignalCoverage,
}

/// History-aware variant of `find_affected_tests_with_graph`. Unions the
/// heuristic + (optional) graph strategies with `coverage_history` and
/// `failure_history` candidates from a [`HistorySignalProvider`].
///
/// The provider's `None` returns drive the `signals.unavailable` set, so
/// callers can distinguish "we ran every signal and found nothing" from
/// "we ran in degraded mode because Gaffer history wasn't reachable." For
/// the CLI use case this is what surfaces graph-only mode to coding-agent
/// consumers honestly.
///
/// When `use_graph` is false, only the heuristic + history strategies run.
/// When `use_graph` is true, the import-graph BFS runs in memory.
pub fn find_affected_tests_with_history(
    project_root: &Path,
    changed_files: &[String],
    history: &dyn HistorySignalProvider,
    use_graph: bool,
) -> AffectedTestsRun {
    let mut hits: HashMap<String, Vec<AffectedTest>> = HashMap::new();
    let mut attempted: Vec<String> = Vec::new();
    let mut unavailable: Vec<String> = Vec::new();

    apply_per_file_strategies(project_root, changed_files, &mut hits);
    attempted.push("naming_convention".to_string());
    attempted.push("directory_proximity".to_string());

    if use_graph && has_any_non_test_input(changed_files) {
        let (graph, _scanned) = build_graph(project_root);
        apply_graph_strategy(project_root, &graph, changed_files, &mut hits);
        attempted.push("import_graph".to_string());
    }

    // History-derived signals. `None` from the provider means the data
    // source is unavailable on this run — surface that to the caller via
    // `unavailable`. `Some(vec![])` means the provider looked and found
    // nothing, which is a real signal and counts as `attempted`.
    let mut coverage_history_seen = false;
    let mut coverage_history_unavailable = false;
    let mut failure_history_seen = false;
    let mut failure_history_unavailable = false;
    for source_file in changed_files {
        if is_test_file(source_file) {
            continue;
        }
        match find_by_coverage_history(source_file, history) {
            Some(hits_for_file) => {
                coverage_history_seen = true;
                for t in hits_for_file {
                    hits.entry(t.test_file.clone()).or_default().push(t);
                }
            }
            None => coverage_history_unavailable = true,
        }
        match find_by_failure_history(source_file, history) {
            Some(hits_for_file) => {
                failure_history_seen = true;
                for t in hits_for_file {
                    hits.entry(t.test_file.clone()).or_default().push(t);
                }
            }
            None => failure_history_unavailable = true,
        }
    }
    if coverage_history_seen {
        attempted.push("coverage_history".to_string());
    } else if coverage_history_unavailable {
        unavailable.push("coverage_history".to_string());
    }
    if failure_history_seen {
        attempted.push("failure_history".to_string());
    } else if failure_history_unavailable {
        unavailable.push("failure_history".to_string());
    }

    AffectedTestsRun {
        affected: compose_results(hits),
        signals: AffectedTestsSignalCoverage { attempted, unavailable },
    }
}

/// Strategies 1, 2, 4: heuristic naming-convention, directory-proximity, and
/// Rust inline self-test plus every test of the same crate and of the crates that depend on it. All cheap and per-file; every graph entry point
/// shares this step.
fn apply_per_file_strategies(
    project_root: &Path,
    changed_files: &[String],
    hits: &mut HashMap<String, Vec<AffectedTest>>,
) {
    let mut crates = None;
    for source_file in changed_files {
        let source_path = project_root.join(source_file);
        if is_test_file(source_file) {
            continue;
        }
        for t in find_by_naming_convention(project_root, source_file, &source_path) {
            hits.entry(t.test_file.clone()).or_default().push(t);
        }
        for t in find_by_directory_proximity(project_root, source_file, &source_path) {
            hits.entry(t.test_file.clone()).or_default().push(t);
        }
        // Rust files with `#[cfg(test)] mod tests` self-test: the file's own
        // unit tests run when you run `cargo test` for the crate. Surface the
        // file as its own test target. Confidence 0.9 — unambiguous when the
        // attribute is present.
        if source_file.ends_with(".rs") {
            if let Ok(source) = std::fs::read_to_string(&source_path) {
                if has_inline_rust_tests(&source) {
                    let t = AffectedTest {
                        test_file: source_file.clone(),
                        confidence: 0.9,
                        strategy: "rust_inline_tests".to_string(),
                        source_file: source_file.clone(),
                        signals: Vec::new(),
                    };
                    hits.entry(t.test_file.clone()).or_default().push(t);
                }
            }
            let crates = crates.get_or_insert_with(|| rust_workspace_crates(project_root));
            for test_file in rust_crate_tests(project_root, crates, source_file) {
                let t = AffectedTest {
                    test_file,
                    confidence: SAME_CRATE_CONFIDENCE,
                    strategy: "rust_same_crate".to_string(),
                    source_file: source_file.clone(),
                    signals: Vec::new(),
                };
                hits.entry(t.test_file.clone()).or_default().push(t);
            }
        }
    }
}

/// Strategy 3: import-graph reverse reachability. Filters the BFS
/// frontier to test files, and Rust source files that hold inline tests.
/// A test reachable from several changed files counts once, at its shortest depth.
fn apply_graph_strategy(
    project_root: &Path,
    graph: &ImportGraph,
    changed_files: &[String],
    hits: &mut HashMap<String, Vec<AffectedTest>>,
) {
    let mut nearest: HashMap<PathBuf, (usize, &String)> = HashMap::new();
    for source_file in changed_files {
        if is_test_file(source_file) {
            continue;
        }
        for (importer, depth) in graph.importer_depths(Path::new(source_file), usize::MAX) {
            let hit = nearest.entry(importer).or_insert((depth, source_file));
            if depth < hit.0 {
                *hit = (depth, source_file);
            }
        }
    }
    for (importer, (depth, source_file)) in nearest {
        let importer_str = importer.to_string_lossy().to_string();
        let is_test = is_test_file(&importer_str);
        let inline_tests = !is_test
            && importer_str.ends_with(".rs")
            && std::fs::read_to_string(project_root.join(&importer)).is_ok_and(|s| has_inline_rust_tests(&s));
        if !is_test && !inline_tests {
            continue;
        }
        let t = AffectedTest {
            test_file: importer_str,
            confidence: graph_confidence(depth),
            strategy: "import_graph".to_string(),
            source_file: source_file.clone(),
            signals: Vec::new(),
        };
        hits.entry(t.test_file.clone()).or_default().push(t);
    }
    let Some(source_file) = changed_files.iter().find(|f| !is_test_file(f) && is_script(f)) else { return };
    for importer in graph.reverse_reachable(Path::new(UNRESOLVED_ALIAS), usize::MAX) {
        let test_file = importer.to_string_lossy().to_string();
        if is_test_file(&test_file) && !hits.contains_key(&test_file) {
            let t = AffectedTest {
                test_file: test_file.clone(),
                confidence: GRAPH_CONFIDENCE_FLOOR,
                strategy: UNRESOLVED_ALIAS_STRATEGY.to_string(),
                source_file: source_file.clone(),
                signals: Vec::new(),
            };
            hits.insert(test_file, vec![t]);
        }
    }
}

/// Combine per-test observations via noisy-OR, sort by combined
/// confidence. Final stage shared across variants; capping is the caller's job.
fn compose_results(hits: HashMap<String, Vec<AffectedTest>>) -> Vec<AffectedTest> {
    let mut combined: Vec<AffectedTest> = hits.into_values().map(combine_noisy_or)
        .collect();
    sort_by_confidence(&mut combined);
    combined
}

/// Confidence descending, then test file path, so a hash map's order never reaches the output.
fn sort_by_confidence(tests: &mut [AffectedTest]) {
    tests.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.test_file.cmp(&b.test_file))
    });
}

/// Combine multiple independent confidence observations of the same test
/// file via noisy-OR. The returned `AffectedTest` carries the highest
/// individual strategy as the attribution, the combined confidence, and
/// the full per-signal contribution list in `signals` (deduped by strategy,
/// keeping the max confidence per strategy).
fn combine_noisy_or(mut observations: Vec<AffectedTest>) -> AffectedTest {
    debug_assert!(!observations.is_empty(), "combine_noisy_or called on empty");

    // Highest individual hit wins the strategy/source-file attribution.
    observations.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let primary = observations[0].clone();

    let mut p_not: f64 = 1.0;
    for obs in &observations {
        p_not *= 1.0 - obs.confidence.clamp(0.0, 1.0);
    }
    let combined = 1.0 - p_not;

    let signals = collect_signals(&observations);

    AffectedTest {
        test_file: primary.test_file,
        confidence: combined,
        strategy: primary.strategy,
        source_file: primary.source_file,
        signals,
    }
}

/// Collapse multiple observations into a deduped signal list, keeping the
/// max confidence per strategy. Sorted by confidence descending so the
/// strongest signal is first — agents reading the JSON can stop scanning
/// once they've seen enough.
fn collect_signals(observations: &[AffectedTest]) -> Vec<AffectedTestSignal> {
    let mut by_strategy: HashMap<&str, f64> = HashMap::new();
    for obs in observations {
        let entry = by_strategy.entry(obs.strategy.as_str()).or_insert(0.0);
        if obs.confidence > *entry {
            *entry = obs.confidence;
        }
    }
    let mut signals: Vec<AffectedTestSignal> = by_strategy
        .into_iter()
        .map(|(strategy, confidence)| AffectedTestSignal {
            strategy: strategy.to_string(),
            confidence,
        })
        .collect();
    signals.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.strategy.cmp(&b.strategy))
    });
    signals
}

/// Check if a file path looks like a test file.
pub fn is_test_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    if TEST_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
        return true;
    }
    if TEST_PREFIXES.iter().any(|p| {
        Path::new(&lower)
            .file_name()
            .and_then(|f| f.to_str())
            .is_some_and(|name| name.starts_with(p))
    }) {
        return true;
    }
    // Cargo integration tests: any .rs file inside a `tests/` directory.
    // Path-based to avoid false positives on Rust source files that happen
    // to end in `_tests.rs` (e.g. `affected_tests.rs` command file).
    if lower.ends_with(".rs") && (lower.contains("/tests/") || lower.starts_with("tests/")) {
        return true;
    }
    false
}

/// Confidence for a naming-convention hit in a mirrored test tree. Slightly
/// below a sibling hit: the match spans directories, so it is less direct.
const MIRRORED_CONFIDENCE: f64 = 0.85;

/// Strategy 1: Naming convention matching.
/// Given `src/auth.ts`, look for `src/auth.test.ts`, `src/auth.spec.ts`,
/// `src/__tests__/auth.test.ts`, and mirrored trees such as
/// `tests/src/auth.test.ts` or `tests/unit/src/auth.test.ts`.
fn find_by_naming_convention(project_root: &Path, source_file: &str, source_path: &Path) -> Vec<AffectedTest> {
    let mut results: Vec<AffectedTest> = Vec::new();

    let stem = match source_path.file_stem().and_then(|s| s.to_str()) {
        Some(s) => s.to_string(),
        None => return results,
    };

    let parent = match source_path.parent() {
        Some(p) => p,
        None => return results,
    };

    let ext = source_path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mut test_names: Vec<String> = TEST_SUFFIXES.iter().map(|suffix| format!("{}{}", stem, suffix)).collect();
    if ext == "py" {
        test_names.push(format!("test_{}.py", stem));
    }

    let mut push = |test_path: &Path, confidence: f64| {
        let Ok(rel) = test_path.strip_prefix(project_root) else { return };
        let test_file = rel.to_string_lossy().to_string();
        if results.iter().any(|r| r.test_file == test_file) {
            return;
        }
        results.push(AffectedTest {
            test_file,
            confidence,
            strategy: "naming_convention".to_string(),
            source_file: source_file.to_string(),
            signals: Vec::new(),
        });
    };

    // Siblings: auth.test.ts, and test_auth.py for auth.py
    for name in &test_names {
        let test_path = parent.join(name);
        if test_path.exists() {
            push(&test_path, 0.9);
        }
    }

    // Also check __tests__/ directory for same-named test
    for test_dir_name in TEST_DIR_NAMES {
        let test_dir = parent.join(test_dir_name);
        if test_dir.is_dir() {
            for suffix in TEST_SUFFIXES {
                let test_path = test_dir.join(format!("{}{}", stem, suffix));
                if test_path.exists() {
                    push(&test_path, 0.9);
                }
            }
        }
    }

    for dir in mirrored_test_dirs(project_root, parent) {
        for name in &test_names {
            let test_path = dir.join(name);
            if test_path.exists() {
                push(&test_path, MIRRORED_CONFIDENCE);
            }
        }
    }

    results
}

/// Directories that could hold a mirrored test for a source in `parent`:
/// at each ancestor A up to the project root, A/<test dir>/<rel>/ and
/// A/<test dir>/<subdir>/<rel>/, where <rel> is `parent` relative to A
/// (also tried without a leading `src/`). Keeping <rel> stops a bare stem
/// match in an unrelated directory.
fn mirrored_test_dirs(project_root: &Path, parent: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    // `Path::starts_with` does not resolve `..`, so refuse sources that climb out of the root.
    match parent.strip_prefix(project_root) {
        Ok(rel) if !rel.components().any(|c| c == Component::ParentDir) => {}
        _ => return dirs,
    }
    for ancestor in parent.ancestors() {
        if !ancestor.starts_with(project_root) {
            break;
        }
        let Ok(rel) = parent.strip_prefix(ancestor) else { break };
        let mut rels = vec![rel];
        if let Ok(no_src) = rel.strip_prefix("src") {
            rels.push(no_src);
        }
        for test_dir_name in TEST_DIR_NAMES {
            let test_dir = ancestor.join(test_dir_name);
            if !test_dir.is_dir() {
                continue;
            }
            let mut roots = vec![test_dir.clone()];
            if let Ok(entries) = std::fs::read_dir(&test_dir) {
                let subdirs = entries.flatten().take(DIR_ENTRY_LIMIT).map(|e| e.path());
                roots.extend(subdirs.filter(|p| p.is_dir()));
            }
            for root in &roots {
                dirs.extend(rels.iter().map(|rel| root.join(rel)));
            }
        }
        if ancestor == project_root {
            break;
        }
    }
    dirs
}

/// Strategy 4: Coverage-history reverse lookup.
///
/// For each changed source file, ask the [`HistorySignalProvider`] which
/// test files have historically been part of a test run that produced
/// coverage rows for that source file. Useful primarily for E2E specs that
/// don't `import` the code they exercise (they hit URLs), where naming,
/// proximity, and the import graph all return empty.
///
/// Returns `None` if the provider has no data on this source file. The
/// caller uses that to populate `AffectedTestsSignalCoverage::unavailable`.
fn find_by_coverage_history(
    source_file: &str,
    history: &dyn HistorySignalProvider,
) -> Option<Vec<AffectedTest>> {
    let candidates = history.coverage_history_candidates(source_file)?;
    Some(
        candidates
            .into_iter()
            .map(|c| AffectedTest {
                test_file: c.test_file,
                confidence: COVERAGE_HISTORY_CONFIDENCE,
                strategy: "coverage_history".to_string(),
                source_file: source_file.to_string(),
                signals: Vec::new(),
            })
            .collect(),
    )
}

/// Strategy 5: Failure-history correlation.
///
/// For each changed source file, ask the [`HistorySignalProvider`] which
/// test files have historically failed in commits that touched that source
/// file. Statistical signal, lower confidence than coverage history.
fn find_by_failure_history(
    source_file: &str,
    history: &dyn HistorySignalProvider,
) -> Option<Vec<AffectedTest>> {
    let candidates = history.failure_history_candidates(source_file)?;
    Some(
        candidates
            .into_iter()
            .map(|c| AffectedTest {
                test_file: c.test_file,
                confidence: FAILURE_HISTORY_CONFIDENCE,
                strategy: "failure_history".to_string(),
                source_file: source_file.to_string(),
                signals: Vec::new(),
            })
            .collect(),
    )
}

/// Strategy 2: Directory proximity matching.
/// Look for test files in sibling test directories that might test the same module.
fn find_by_directory_proximity(project_root: &Path, source_file: &str, source_path: &Path) -> Vec<AffectedTest> {
    let mut results = Vec::new();

    let parent = match source_path.parent() {
        Some(p) => p,
        None => return results,
    };

    for test_dir_name in TEST_DIR_NAMES {
        let test_dir = parent.join(test_dir_name);
        if !test_dir.is_dir() {
            continue;
        }

        let entries = match std::fs::read_dir(&test_dir) {
            Ok(e) => e,
            Err(_) => continue,
        };

        let mut count = 0;
        for entry in entries.flatten() {
            count += 1;
            if count > DIR_ENTRY_LIMIT {
                eprintln!(
                    "[gaffer] Warning: skipping rest of '{}': exceeded {} entries",
                    test_dir.display(), DIR_ENTRY_LIMIT,
                );
                break;
            }

            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            let filename = match path.file_name().and_then(|f| f.to_str()) {
                Some(f) => f.to_string(),
                None => continue,
            };

            if is_test_file(&filename) {
                if let Ok(rel) = path.strip_prefix(project_root) {
                    let rel_str = rel.to_string_lossy().to_string();
                    // Don't add if already found by naming convention
                    results.push(AffectedTest {
                        test_file: rel_str,
                        confidence: 0.3,
                        strategy: "directory_proximity".to_string(),
                        source_file: source_file.to_string(),
                        signals: Vec::new(),
                    });
                }
            }
        }
    }

    results
}

/// Detect the package manager from lock files in the project root.
pub fn detect_package_manager(project_root: &Path) -> &'static str {
    if project_root.join("pnpm-lock.yaml").exists() {
        "pnpm"
    } else if project_root.join("yarn.lock").exists() {
        "yarn"
    } else if project_root.join("bun.lockb").exists() || project_root.join("bun.lock").exists() {
        "bun"
    } else {
        "npx"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn is_test_file_detects_test_suffixes() {
        assert!(is_test_file("auth.test.ts"));
        assert!(is_test_file("auth.spec.js"));
        assert!(is_test_file("auth_test.go"));
        assert!(is_test_file("test_auth.py"));
        assert!(!is_test_file("auth.ts"));
        assert!(!is_test_file("auth.py"));
    }

    #[test]
    fn is_test_file_recognizes_cargo_integration_tests() {
        assert!(is_test_file("packages/gaffer-parsers/tests/junit_tests.rs"));
        assert!(is_test_file("tests/integration.rs"));
    }

    #[test]
    fn is_test_file_does_not_falsely_flag_underscore_tests_rs_command_files() {
        // Regression: affected_tests.rs is a CLI command file, not a test.
        // Distinguishing rule: the `/tests/` directory must be in the path.
        assert!(!is_test_file("packages/cli/src/commands/affected_tests.rs"));
        assert!(!is_test_file("src/commands/server_tests.rs"));
    }

    #[test]
    fn naming_convention_finds_test_file() {
        let dir = temp_dir();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("auth.ts"), "").unwrap();
        fs::write(src.join("auth.test.ts"), "").unwrap();

        let results = find_affected_tests(dir.path(), &["src/auth.ts".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].test_file, "src/auth.test.ts");
        assert_eq!(results[0].confidence, 0.9);
        assert_eq!(results[0].strategy, "naming_convention");
    }

    #[test]
    fn naming_convention_finds_spec_file() {
        let dir = temp_dir();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("api.ts"), "").unwrap();
        fs::write(src.join("api.spec.ts"), "").unwrap();

        let results = find_affected_tests(dir.path(), &["src/api.ts".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].test_file, "src/api.spec.ts");
    }

    #[test]
    fn naming_convention_python_prefix() {
        let dir = temp_dir();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("auth.py"), "").unwrap();
        fs::write(src.join("test_auth.py"), "").unwrap();

        let results = find_affected_tests(dir.path(), &["src/auth.py".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].test_file, "src/test_auth.py");
    }

    #[test]
    fn naming_convention_in_tests_dir() {
        let dir = temp_dir();
        let src = dir.path().join("src");
        let tests = dir.path().join("src/__tests__");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();
        fs::write(src.join("auth.ts"), "").unwrap();
        fs::write(tests.join("auth.test.ts"), "").unwrap();

        let results = find_affected_tests(dir.path(), &["src/auth.ts".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].test_file, "src/__tests__/auth.test.ts");
    }

    fn touch(root: &Path, rel: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }

    #[test]
    fn naming_convention_finds_mirrored_test_tree() {
        let dir = temp_dir();
        touch(dir.path(), "src/lib/auth.ts");
        touch(dir.path(), "tests/lib/auth.test.ts");

        let results = find_affected_tests(dir.path(), &["src/lib/auth.ts".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].test_file, "tests/lib/auth.test.ts");
        assert_eq!(results[0].confidence, 0.85);
        assert_eq!(results[0].strategy, "naming_convention");
    }

    #[test]
    fn naming_convention_finds_mirrored_test_tree_one_level_down() {
        let dir = temp_dir();
        touch(dir.path(), "app/server/utils/auth.ts");
        touch(dir.path(), "app/tests/unit/server/utils/auth.spec.ts");
        touch(dir.path(), "app/tests/integration/server/utils/auth.test.ts");

        let results = find_affected_tests(dir.path(), &["app/server/utils/auth.ts".to_string()]);
        let mut files: Vec<&str> = results.iter().map(|t| t.test_file.as_str()).collect();
        files.sort();
        assert_eq!(
            files,
            vec![
                "app/tests/integration/server/utils/auth.test.ts",
                "app/tests/unit/server/utils/auth.spec.ts",
            ]
        );
    }

    #[test]
    fn naming_convention_finds_mirrored_python_prefix() {
        let dir = temp_dir();
        touch(dir.path(), "pkg/core/auth.py");
        touch(dir.path(), "tests/pkg/core/test_auth.py");

        let results = find_affected_tests(dir.path(), &["pkg/core/auth.py".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].test_file, "tests/pkg/core/test_auth.py");
    }

    #[test]
    fn naming_convention_mirrored_tree_ignores_same_stem_elsewhere() {
        let dir = temp_dir();
        touch(dir.path(), "src/lib/auth.ts");
        // Same stem, but the relative path does not mirror src/lib/.
        touch(dir.path(), "tests/other/auth.test.ts");
        touch(dir.path(), "tests/unit/other/auth.test.ts");
        // Same stem and path in a sibling package's test tree.
        touch(dir.path(), "packages/web/tests/lib/auth.test.ts");

        let results = find_affected_tests(dir.path(), &["src/lib/auth.ts".to_string()]);
        assert!(
            results.is_empty(),
            "got {:?}",
            results.iter().map(|t| &t.test_file).collect::<Vec<_>>()
        );
    }

    #[test]
    fn mirrored_test_dirs_stay_inside_project_root() {
        let dir = temp_dir();
        let repo = dir.path().join("repo");
        touch(&repo, "tests/other/x.test.ts");
        fs::create_dir_all(repo.join("tests/fixtures")).unwrap();
        touch(dir.path(), "other/x.ts");

        let results = find_affected_tests(&repo, &["../other/x.ts".to_string()]);
        assert!(
            results.is_empty(),
            "got {:?}",
            results.iter().map(|t| &t.test_file).collect::<Vec<_>>()
        );
    }

    #[test]
    fn naming_convention_does_not_double_count_sibling_test_dir() {
        let dir = temp_dir();
        touch(dir.path(), "src/auth.ts");
        touch(dir.path(), "src/__tests__/auth.test.ts");

        let results = find_affected_tests_with_graph(dir.path(), &["src/auth.ts".to_string()]);
        let hit = results
            .iter()
            .find(|t| t.test_file == "src/__tests__/auth.test.ts")
            .unwrap();
        // Naming 0.9 noisy-OR proximity 0.3 = 0.93; a second naming hit would push it higher.
        assert!((hit.confidence - 0.93).abs() < 1e-6, "got {}", hit.confidence);
    }

    #[test]
    fn directory_proximity_finds_nearby_tests() {
        let dir = temp_dir();
        let src = dir.path().join("src");
        let tests = dir.path().join("src/__tests__");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();
        fs::write(src.join("utils.ts"), "").unwrap();
        fs::write(tests.join("api.test.ts"), "").unwrap(); // different name

        let results = find_affected_tests(dir.path(), &["src/utils.ts".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].confidence, 0.3);
        assert_eq!(results[0].strategy, "directory_proximity");
    }

    #[test]
    fn skips_input_test_files() {
        let dir = temp_dir();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("auth.test.ts"), "").unwrap();

        let results = find_affected_tests(dir.path(), &["src/auth.test.ts".to_string()]);
        assert!(results.is_empty());
    }

    #[test]
    fn deduplicates_keeping_highest_confidence() {
        let dir = temp_dir();
        let src = dir.path().join("src");
        let tests = dir.path().join("src/__tests__");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();
        fs::write(src.join("auth.ts"), "").unwrap();
        fs::write(tests.join("auth.test.ts"), "").unwrap();

        // This file should be found by both naming convention (0.9) and proximity (0.3)
        let results = find_affected_tests(dir.path(), &["src/auth.ts".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].confidence, 0.9); // highest wins
    }

    #[test]
    fn no_matches_returns_empty() {
        let dir = temp_dir();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("auth.ts"), "").unwrap();

        let results = find_affected_tests(dir.path(), &["src/auth.ts".to_string()]);
        assert!(results.is_empty());
    }

    #[test]
    fn detect_package_manager_pnpm() {
        let dir = temp_dir();
        fs::write(dir.path().join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(detect_package_manager(dir.path()), "pnpm");
    }

    #[test]
    fn detect_package_manager_yarn() {
        let dir = temp_dir();
        fs::write(dir.path().join("yarn.lock"), "").unwrap();
        assert_eq!(detect_package_manager(dir.path()), "yarn");
    }

    #[test]
    fn detect_package_manager_bun() {
        let dir = temp_dir();
        fs::write(dir.path().join("bun.lockb"), "").unwrap();
        assert_eq!(detect_package_manager(dir.path()), "bun");
    }

    #[test]
    fn detect_package_manager_fallback_npx() {
        let dir = temp_dir();
        assert_eq!(detect_package_manager(dir.path()), "npx");
    }

    #[test]
    fn equal_confidence_results_come_out_in_test_path_order_on_every_run() {
        let dir = temp_dir();
        let tests = dir.path().join("src/__tests__");
        fs::create_dir_all(&tests).unwrap();
        fs::write(dir.path().join("src/auth.ts"), "").unwrap();
        let mut expected: Vec<String> = (0..20).map(|i| format!("src/__tests__/t{i:02}.test.ts")).collect();
        for f in &expected {
            fs::write(dir.path().join(f), "").unwrap();
        }
        expected.sort();
        let changed = ["src/auth.ts".to_string()];
        for _ in 0..5 {
            let heuristic: Vec<String> =
                find_affected_tests(dir.path(), &changed).into_iter().map(|t| t.test_file).collect();
            let graph: Vec<String> = find_affected_tests_with_graph(dir.path(), &changed)
                .into_iter()
                .map(|t| t.test_file)
                .collect();
            assert_eq!(heuristic, expected);
            assert_eq!(graph, expected);
        }
    }

    #[test]
    fn equal_confidence_signals_come_out_in_strategy_order() {
        let obs = |strategy: &str| AffectedTest {
            test_file: "src/lib.rs".to_string(),
            confidence: 0.9,
            strategy: strategy.to_string(),
            source_file: "src/lib.rs".to_string(),
            signals: Vec::new(),
        };
        for _ in 0..5 {
            let signals = collect_signals(&[obs("rust_inline_tests"), obs("naming_convention"), obs("a_strategy")]);
            let names: Vec<&str> = signals.iter().map(|s| s.strategy.as_str()).collect();
            assert_eq!(names, ["a_strategy", "naming_convention", "rust_inline_tests"]);
        }
    }

    #[test]
    fn noisy_or_combines_independent_observations() {
        // 0.9 + 0.7 → 1 - (1 - 0.9)(1 - 0.7) = 1 - 0.03 = 0.97
        let observations = vec![
            AffectedTest {
                test_file: "x.test.ts".to_string(),
                confidence: 0.9,
                strategy: "naming_convention".to_string(),
                source_file: "x.ts".to_string(),
                signals: Vec::new(),
            },
            AffectedTest {
                test_file: "x.test.ts".to_string(),
                confidence: 0.7,
                strategy: "import_graph".to_string(),
                source_file: "x.ts".to_string(),
                signals: Vec::new(),
            },
        ];
        let combined = combine_noisy_or(observations);
        assert!((combined.confidence - 0.97).abs() < 1e-6, "got {}", combined.confidence);
        // Higher-confidence strategy wins attribution.
        assert_eq!(combined.strategy, "naming_convention");
        // Both signals surface in the per-test signals list, deduped by
        // strategy, sorted highest-confidence first.
        assert_eq!(combined.signals.len(), 2);
        assert_eq!(combined.signals[0].strategy, "naming_convention");
        assert!((combined.signals[0].confidence - 0.9).abs() < 1e-6);
        assert_eq!(combined.signals[1].strategy, "import_graph");
        assert!((combined.signals[1].confidence - 0.7).abs() < 1e-6);
    }

    #[test]
    fn noisy_or_single_observation_passes_through() {
        let observations = vec![AffectedTest {
            test_file: "x.test.ts".to_string(),
            confidence: 0.7,
            strategy: "import_graph".to_string(),
            source_file: "x.ts".to_string(),
            signals: Vec::new(),
        }];
        let combined = combine_noisy_or(observations);
        assert!((combined.confidence - 0.7).abs() < 1e-6);
        assert_eq!(combined.strategy, "import_graph");
        assert_eq!(combined.signals.len(), 1);
        assert_eq!(combined.signals[0].strategy, "import_graph");
    }

    /// Test stub: returns whatever was registered for a given source file.
    /// `None` for the inner Option means the provider has no data
    /// (degraded mode) for that source file specifically; `Some(vec![])`
    /// means "we looked and found nothing." This distinction is what
    /// drives the signal-coverage tracking in real callers.
    struct StubHistoryProvider {
        coverage: HashMap<String, Option<Vec<HistoryCandidate>>>,
        failure: HashMap<String, Option<Vec<HistoryCandidate>>>,
    }

    impl StubHistoryProvider {
        fn new() -> Self {
            Self { coverage: HashMap::new(), failure: HashMap::new() }
        }
        fn with_coverage(mut self, src: &str, tests: Vec<&str>) -> Self {
            self.coverage.insert(
                src.to_string(),
                Some(tests.into_iter().map(|t| HistoryCandidate { test_file: t.to_string() }).collect()),
            );
            self
        }
        // Symmetric counterpart of `with_coverage`. No test exercises the
        // failure-history path yet; kept so the stub mirrors the two-signal
        // shape of HistorySignalProvider rather than documenting only half of it.
        #[allow(dead_code)]
        fn with_failure(mut self, src: &str, tests: Vec<&str>) -> Self {
            self.failure.insert(
                src.to_string(),
                Some(tests.into_iter().map(|t| HistoryCandidate { test_file: t.to_string() }).collect()),
            );
            self
        }
    }

    impl HistorySignalProvider for StubHistoryProvider {
        fn coverage_history_candidates(&self, source_file: &str) -> Option<Vec<HistoryCandidate>> {
            self.coverage.get(source_file).cloned().unwrap_or(None)
        }
        fn failure_history_candidates(&self, source_file: &str) -> Option<Vec<HistoryCandidate>> {
            self.failure.get(source_file).cloned().unwrap_or(None)
        }
    }

    #[test]
    fn no_history_provider_is_degraded_mode() {
        let provider = NoHistoryProvider;
        assert!(provider.coverage_history_candidates("any/file.ts").is_none());
        assert!(provider.failure_history_candidates("any/file.ts").is_none());
    }

    #[test]
    fn coverage_history_signal_surfaces_e2e_specs_that_lack_static_links() {
        // The case today's affected-tests can't handle: a server route file
        // that no spec imports, but which the E2E suite hits via URL. The
        // import graph + naming + proximity all return empty; coverage
        // history is the only signal that recovers the link.
        let dir = temp_dir();
        let route = dir.path().join("server/api/v1/coverage-summary.get.ts");
        let e2e = dir.path().join("e2e/projects.spec.ts");
        fs::create_dir_all(route.parent().unwrap()).unwrap();
        fs::create_dir_all(e2e.parent().unwrap()).unwrap();
        fs::write(&route, "export default {}").unwrap();
        fs::write(&e2e, "// e2e test, no imports of route").unwrap();

        let provider = StubHistoryProvider::new().with_coverage(
            "server/api/v1/coverage-summary.get.ts",
            vec!["e2e/projects.spec.ts"],
        );

        let run = find_affected_tests_with_history(
            dir.path(),
            &["server/api/v1/coverage-summary.get.ts".to_string()],
            &provider,
            /* use_graph */ false,
        );

        assert_eq!(run.affected.len(), 1);
        assert_eq!(run.affected[0].test_file, "e2e/projects.spec.ts");
        assert_eq!(run.affected[0].strategy, "coverage_history");
        assert!((run.affected[0].confidence - COVERAGE_HISTORY_CONFIDENCE).abs() < 1e-6);
        assert!(run.signals.attempted.contains(&"coverage_history".to_string()));
        assert!(!run.signals.unavailable.contains(&"coverage_history".to_string()));
    }

    #[test]
    fn missing_history_provider_marks_signals_unavailable() {
        // Same fixture, NoHistoryProvider — coverage_history and
        // failure_history must show up in `unavailable`, not `attempted`,
        // so the caller can tell the run is in degraded mode.
        let dir = temp_dir();
        let route = dir.path().join("server/api/v1/coverage-summary.get.ts");
        fs::create_dir_all(route.parent().unwrap()).unwrap();
        fs::write(&route, "export default {}").unwrap();

        let run = find_affected_tests_with_history(
            dir.path(),
            &["server/api/v1/coverage-summary.get.ts".to_string()],
            &NoHistoryProvider,
            /* use_graph */ false,
        );

        assert!(run.signals.unavailable.contains(&"coverage_history".to_string()));
        assert!(run.signals.unavailable.contains(&"failure_history".to_string()));
        assert!(!run.signals.attempted.contains(&"coverage_history".to_string()));
    }

    #[test]
    fn coverage_history_and_naming_convention_combine_via_noisy_or() {
        // Same test selected by naming convention (0.9) AND coverage
        // history (0.5). Combined: 1 - (1 - 0.9)(1 - 0.5) = 0.95.
        // Signals list should carry both contributions.
        let dir = temp_dir();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("auth.ts"), "").unwrap();
        fs::write(src.join("auth.test.ts"), "").unwrap();

        let provider = StubHistoryProvider::new()
            .with_coverage("src/auth.ts", vec!["src/auth.test.ts"]);

        let run = find_affected_tests_with_history(
            dir.path(),
            &["src/auth.ts".to_string()],
            &provider,
            /* use_graph */ false,
        );

        assert_eq!(run.affected.len(), 1);
        let test = &run.affected[0];
        assert_eq!(test.test_file, "src/auth.test.ts");
        assert!((test.confidence - 0.95).abs() < 1e-6, "got {}", test.confidence);
        // Highest-individual-confidence wins primary attribution.
        assert_eq!(test.strategy, "naming_convention");
        // Both signals must appear in the list.
        let strategies: Vec<&str> = test.signals.iter().map(|s| s.strategy.as_str()).collect();
        assert!(strategies.contains(&"naming_convention"));
        assert!(strategies.contains(&"coverage_history"));
    }

    #[test]
    fn graph_strategy_finds_test_via_import() {
        // Build a fixture: src/util.ts is imported by tests/helpers.test.ts.
        // The stems differ, so the heuristic finds nothing.
        let dir = temp_dir();
        let src = dir.path().join("src");
        let tests = dir.path().join("tests");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();
        fs::write(src.join("util.ts"), "export const x = 1;").unwrap();
        fs::write(
            tests.join("helpers.test.ts"),
            "import { x } from '../src/util';\ntest('x', () => {});",
        )
        .unwrap();

        // Heuristic-only: empty (no same-stem test anywhere).
        let heuristic = find_affected_tests(dir.path(), &["src/util.ts".to_string()]);
        assert_eq!(heuristic.len(), 0, "heuristic should miss this layout");

        // With graph: finds the test via reverse-import.
        let with_graph = find_affected_tests_with_graph(dir.path(), &["src/util.ts".to_string()]);
        assert_eq!(with_graph.len(), 1, "graph should find the test");
        assert!(with_graph[0].test_file.ends_with("helpers.test.ts"));
        assert_eq!(with_graph[0].strategy, "import_graph");
        assert!((with_graph[0].confidence - 0.7).abs() < 1e-6);
    }

    #[test]
    fn graph_strategy_follows_imports_six_hops_away() {
        // tests/page.test.ts -> src/h1.ts -> ... -> src/h5.ts -> src/strings.ts (GAF-1070).
        let dir = temp_dir();
        let src = dir.path().join("src");
        let tests = dir.path().join("tests");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();
        fs::write(src.join("strings.ts"), "export const s = 'x';").unwrap();
        fs::write(src.join("h5.ts"), "import { s } from './strings';\nexport const h5 = s;").unwrap();
        for i in 1..5 {
            fs::write(
                src.join(format!("h{i}.ts")),
                format!("import {{ h{n} }} from './h{n}';\nexport const h{i} = h{n};", n = i + 1),
            )
            .unwrap();
        }
        fs::write(
            tests.join("page.test.ts"),
            "import { h1 } from '../src/h1';\ntest('x', () => {});",
        )
        .unwrap();

        let results = find_affected_tests_with_graph(dir.path(), &["src/strings.ts".to_string()]);
        assert_eq!(results.len(), 1, "got {results:?}");
        assert_eq!(results[0].test_file, "tests/page.test.ts");
        assert_eq!(results[0].strategy, "import_graph");
    }

    /// GAF-1055 AC1: the chain to the test passes through a Vue component.
    #[test]
    fn graph_strategy_follows_imports_through_a_vue_component() {
        let dir = temp_dir();
        let root = dir.path();
        fs::write(root.join("a.ts"), "export const a = 1").unwrap();
        fs::write(root.join("B.vue"), "<script setup lang=\"ts\">\nimport { a } from './a'\n</script>\n").unwrap();
        fs::write(root.join("b.spec.ts"), "import B from './B.vue'\n").unwrap();

        let affected = find_affected_tests_with_graph(root, &["a.ts".to_string()]);
        let tests: Vec<&str> = affected.iter().map(|t| t.test_file.as_str()).collect();
        assert_eq!(tests, ["b.spec.ts"]);
    }

    #[test]
    fn graph_confidence_falls_with_each_hop_to_a_floor() {
        assert_eq!(graph_confidence(1), 0.7);
        assert!((graph_confidence(2) - 0.595).abs() < 1e-6);
        assert!((graph_confidence(5) - 0.365404).abs() < 1e-6);
        assert_eq!(graph_confidence(usize::MAX), GRAPH_CONFIDENCE_FLOOR);
    }

    /// `src/h1.ts` imports `src/h0.ts`, `src/h2.ts` imports `src/h1.ts` and so on up to 8. The test
    /// `tests/<9 - i>.test.ts` imports `src/h<i>.ts`, so path order is the reverse of distance order.
    fn import_chain(root: &Path) {
        for dir in ["src", "tests"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("src/h0.ts"), "export const h = 0;").unwrap();
        for i in 1..=8 {
            fs::write(root.join(format!("src/h{i}.ts")), format!("export * from './h{}';", i - 1)).unwrap();
        }
        for i in 0..=8 {
            fs::write(root.join(format!("tests/{}.test.ts", 9 - i)), format!("import {{ h }} from '../src/h{i}';")).unwrap();
        }
    }

    #[test]
    fn graph_strategy_selects_every_importer_and_lists_the_closest_first() {
        let dir = temp_dir();
        import_chain(dir.path());

        let results = find_affected_tests_with_graph(dir.path(), &["src/h0.ts".to_string()]);
        let files: Vec<&str> = results.iter().map(|t| t.test_file.as_str()).collect();
        // Depths 7, 8 and 9 all sit on the floor, so those three fall back to path order.
        let expected = [9, 8, 7, 6, 5, 4, 1, 2, 3].map(|n| format!("tests/{n}.test.ts"));
        assert_eq!(files, expected);
    }

    #[test]
    fn a_test_reachable_from_two_changed_files_takes_the_shorter_depth() {
        let dir = temp_dir();
        import_chain(dir.path());

        // tests/6.test.ts imports h3 directly and h0 four hops away.
        for changed in [["src/h0.ts", "src/h3.ts"], ["src/h3.ts", "src/h0.ts"]] {
            let results = find_affected_tests_with_graph(dir.path(), &changed.map(String::from));
            let hit = results.iter().find(|t| t.test_file == "tests/6.test.ts").unwrap();
            assert!((hit.confidence - 0.7).abs() < 1e-6, "got {}", hit.confidence);
            assert_eq!(hit.source_file, "src/h3.ts");
        }
    }

    #[test]
    fn graph_strategy_ends_on_an_import_cycle() {
        // src/a.ts and src/b.ts import each other; the test imports a.ts.
        let dir = temp_dir();
        let src = dir.path().join("src");
        let tests = dir.path().join("tests");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();
        fs::write(src.join("a.ts"), "import { b } from './b';\nexport const a = 1;").unwrap();
        fs::write(src.join("b.ts"), "import { a } from './a';\nexport const b = 2;").unwrap();
        fs::write(
            tests.join("cycle.test.ts"),
            "import { a } from '../src/a';\ntest('x', () => {});",
        )
        .unwrap();

        let results = find_affected_tests_with_graph(dir.path(), &["src/b.ts".to_string()]);
        assert_eq!(results.len(), 1, "got {results:?}");
        assert_eq!(results[0].test_file, "tests/cycle.test.ts");
    }

    #[test]
    fn graph_strategy_unions_with_heuristic_via_noisy_or() {
        // src/util.ts has BOTH a sibling util.test.ts (naming-convention 0.9)
        // AND is imported by it (graph 0.7). Combined should be ~0.97.
        let dir = temp_dir();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("util.ts"), "export const x = 1;").unwrap();
        fs::write(
            src.join("util.test.ts"),
            "import { x } from './util';\ntest('x', () => {});",
        )
        .unwrap();

        let results = find_affected_tests_with_graph(dir.path(), &["src/util.ts".to_string()]);
        assert_eq!(results.len(), 1);
        assert!(results[0].confidence > 0.95, "expected ~0.97, got {}", results[0].confidence);
        // Naming-convention wins attribution (highest individual hit).
        assert_eq!(results[0].strategy, "naming_convention");
    }

    #[test]
    fn graph_strategy_returns_every_match_past_one_hundred() {
        // Capping is the caller's job: the CLI reports what it cut (GAF-965).
        let dir = temp_dir();
        let src = dir.path().join("src");
        let tests = dir.path().join("tests");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();
        fs::write(src.join("util.ts"), "export const x = 1;").unwrap();
        for i in 0..120 {
            fs::write(
                tests.join(format!("t{i}.test.ts")),
                "import { x } from '../src/util';\ntest('x', () => {});",
            )
            .unwrap();
        }

        let results = find_affected_tests_with_graph(dir.path(), &["src/util.ts".to_string()]);
        assert_eq!(results.len(), 120);
    }
}
