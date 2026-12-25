//! Type definitions shared between the core library and consumers (CLI, NAPI, etc.).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GafferConfig {
    /// Authentication token for cloud sync
    pub token: Option<String>,
    /// API URL for cloud sync (defaults to https://app.gaffer.sh)
    pub api_url: Option<String>,
    /// Project root directory — the DB is created at `{project_root}/.gaffer/data.db`
    pub project_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMetadata {
    /// Git branch name. None when not in a git repo or branch can't be detected.
    pub branch: Option<String>,
    /// Git commit SHA. None when not in a git repo.
    pub commit: Option<String>,
    /// CI provider name (e.g. "github-actions", "gitlab-ci"). None for local runs.
    pub ci_provider: Option<String>,
    /// Test framework identifier (e.g. "vitest", "playwright", "jest")
    pub framework: String,
    /// Whether tracked files had uncommitted changes when the run started. None when unknown.
    #[serde(default)]
    pub dirty: Option<bool>,
}

/// The pull request, CI run, attempt, job and shard an upload came from. The ingest API
/// rejects `null` and out-of-range values, so an unknown or invalid field stays `None`
/// and is left out of the payload.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CiContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_run_attempt: Option<i32>,
    /// The CI job's key, `GAFFER_CI_JOB_KEY`, which the log action exports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_job_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard: Option<String>,
}

/// String constants for test execution status values.
pub mod status {
    pub const PASSED: &str = "passed";
    pub const FAILED: &str = "failed";
    pub const SKIPPED: &str = "skipped";
    pub const TODO: &str = "todo";
}

/// Lifecycle of a local `test_runs` row: `Running` until it ends in one of the others.
/// Stored as `as_str()`; migration 004 CHECK-constrains the column to these values.
/// Local analytics read `Finished` runs only, so `Failed` and `Interrupted` runs
/// (no results) never feed flaky detection, health or comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Finished,
    /// The test command never ran (spawn failure) or the run could not be finalized.
    Failed,
    /// Ctrl-C or SIGTERM stopped the test command, or the `gaffer` process died mid-run
    /// (kill) and a later `start_run` found it.
    Interrupted,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestEvent {
    /// Fully qualified test name including describe blocks
    pub name: String,
    /// One of: "passed", "failed", "skipped", "todo" — see `status` module constants
    pub status: String,
    /// Duration in milliseconds
    pub duration: f64,
    /// File path relative to project root
    pub file_path: Option<String>,
    /// The group the format files the test under (JUnit `classname`, module path)
    pub suite: Option<String>,
    /// Line number in the source file
    pub line: Option<u64>,
    /// Error message (if failed); clustering and the summary line use it
    pub error: Option<String>,
    /// The error's stack or details under the message, printed by `--show-errors`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_stack: Option<String>,
    /// Number of retries attempted by the framework's retry mechanism
    pub retry_count: Option<i32>,
    /// Whether the framework detected this as flaky (passed after retry)
    pub flaky: Option<bool>,
    /// The Playwright project; uploaded as `variant` so the server keys the test as a file upload would
    pub variant: Option<String>,
    /// The monorepo package folder `gaffer test` put in front of `file_path` and the name; sync strips it again (GAF-1079)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub total: i32,
    pub passed: i32,
    pub failed: i32,
    pub skipped: i32,
    /// Total wall-clock duration of the test run in milliseconds
    pub duration: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub run_id: String,
    pub summary: RunSummary,
    /// ISO 8601 timestamp when the run started
    pub started_at: String,
    /// ISO 8601 timestamp when the run finished
    pub finished_at: String,
    /// Test intelligence results. None if computation fails or no data available.
    pub intelligence: Option<TestIntelligence>,
    /// Health score for this run. None if computation fails.
    pub health: Option<HealthScore>,
}

// =============================================================================
// Intelligence types
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestIntelligence {
    pub flaky_tests: Vec<FlakyTestResult>,
    pub failure_clusters: Vec<FailureCluster>,
    pub duration_analysis: DurationAnalysis,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlakyTestResult {
    pub test_name: String,
    pub file_path: String,
    pub flip_rate: f64,
    pub flip_count: u32,
    pub total_runs: u32,
    pub composite_score: f64,
    pub last_flipped_at: Option<String>,
    /// Whether the run this was computed for passed or failed the test; None outside a run (`gaffer query flaky`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_run: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureCluster {
    pub pattern: String,
    pub count: u32,
    pub test_names: Vec<String>,
    pub file_paths: Vec<String>,
    pub similarity: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DurationAnalysis {
    pub p50: f64,
    pub p75: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
    pub mean: f64,
    pub slowest_tests: Vec<SlowestTest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlowestTest {
    pub test_name: String,
    pub file_path: String,
    pub duration_ms: f64,
    pub percentile: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthScore {
    /// `None` (label `"no-data"`) when the run carried no tests: health is undefined, not zero.
    pub score: Option<f64>,
    pub label: String,
    pub trend: String,
    pub previous_score: Option<f64>,
    /// Finished runs in the last 7 days that delivered no test data. A delivery outcome,
    /// kept out of the score so a misconfigured job cannot zero it.
    #[serde(default)]
    pub zero_test_runs_7d: u32,
}

// =============================================================================
// Query types — returned by `gaffer query` subcommands
// =============================================================================

/// A recent test run summary, returned by `gaffer query runs`: finished and interrupted runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentRun {
    pub id: String,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub framework: String,
    pub started_at: String,
    pub finished_at: String,
    pub total: i32,
    pub passed: i32,
    pub failed: i32,
    pub skipped: i32,
    pub duration_ms: f64,
    /// `finished` or `interrupted` (Ctrl-C stopped it; it is never a baseline).
    pub status: String,
}

/// A single test execution in historical context, returned by `gaffer query history`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestHistoryEntry {
    pub name: String,
    /// One of: "passed", "failed", "skipped", "todo" — see `status` module constants
    pub status: String,
    pub duration_ms: f64,
    pub error_message: Option<String>,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub started_at: String,
    /// Tells apart two same-named tests in different files or packages.
    pub file_path: Option<String>,
}

/// A failure search result across runs, returned by `gaffer query failures`.
/// Status is implicitly always "failed" (the query filters by `te.status = 'failed'`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureSearchResult {
    pub name: String,
    pub file_path: Option<String>,
    pub error_message: Option<String>,
    pub duration_ms: f64,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub started_at: String,
    /// The label `gaffer test` showed for this failure. Absent on runs from older CLIs.
    #[serde(flatten, default)]
    pub verdict: Option<Verdict>,
}

// =============================================================================
// Comparison types
// =============================================================================

/// Result of comparing current run against a baseline branch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComparisonResult {
    pub baseline_branch: String,
    pub baseline_run_id: String,
    /// Failed now, passed (or absent) on baseline
    pub new_failures: Vec<String>,
    /// Passed now, failed on baseline, and not flaky on the baseline branch
    pub fixed: Vec<String>,
    /// Failed in both current and baseline
    pub pre_existing_failures: Vec<String>,
    /// Change in pass rate (percentage points, current - baseline)
    pub pass_rate_delta: f64,
    /// Change in total duration in ms (current - baseline)
    pub duration_delta: f64,
    /// Change in total test count (current - baseline)
    pub total_delta: i32,
    /// Coverage delta (if both runs have coverage data)
    pub coverage_delta: Option<CoverageDelta>,
    /// `(file, name)` of each new failure, for the human output.
    #[serde(skip)]
    pub new_tests: Vec<(String, String)>,
    /// `(file, name)` of each fixed test, for the human output.
    #[serde(skip)]
    pub fixed_tests: Vec<(String, String)>,
}

// =============================================================================
// Classification types
// =============================================================================

/// Classification of a test failure relative to a baseline branch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum FailureClassification {
    /// Failed now, passed or absent on baseline branch
    New,
    /// Failed on both current and baseline branch
    PreExisting,
    /// Known flaky from historical flip-rate analysis
    Flaky,
    /// No baseline data available
    Unknown,
}

impl std::fmt::Display for FailureClassification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FailureClassification::New => write!(f, "new"),
            FailureClassification::PreExisting => write!(f, "pre_existing"),
            FailureClassification::Flaky => write!(f, "flaky"),
            FailureClassification::Unknown => write!(f, "unknown"),
        }
    }
}

/// A test failure with its classification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassifiedFailure {
    pub name: String,
    pub file_path: Option<String>,
    pub error: Option<String>,
    pub duration_ms: f64,
    pub classification: FailureClassification,
    /// Flip rate if classified as flaky (0.0-1.0)
    pub flip_rate: Option<f64>,
    /// The server's label for this failure; when set, `classification` follows it.
    #[serde(default)]
    pub server_verdict: Option<Verdict>,
}

impl ClassifiedFailure {
    /// The label shown for this failure: the server's when it has one, else the local one.
    pub fn verdict(&self) -> Verdict {
        self.server_verdict.clone().unwrap_or_else(|| Verdict {
            label: self.classification.to_string(),
            source: "local".to_string(),
            failing_since: None,
            computed_at: None,
        })
    }
}

/// A failure's label and where it came from. `source` is `server` (label is
/// `new`, `failing_on_main` or `flaky`) or `local` (a `FailureClassification`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Verdict {
    pub label: String,
    pub source: String,
    /// The default-branch run where a `failing_on_main` test started failing.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub failing_since: Option<FailingSince>,
    /// When the CLI read the server's label (RFC 3339). None for local labels.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub computed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FailingSince {
    pub commit_sha: String,
    pub report_id: String,
}

/// Result of classifying all failures in a test run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassificationResult {
    pub baseline_branch: Option<String>,
    pub classified_failures: Vec<ClassifiedFailure>,
}

// =============================================================================
// Coverage delta types
// =============================================================================

/// Change in coverage metrics between current run and baseline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoverageDelta {
    /// Line coverage change in percentage points (current - baseline)
    pub lines_delta: f64,
    /// Branch coverage change in percentage points
    pub branches_delta: f64,
    /// Function coverage change in percentage points
    pub functions_delta: f64,
}

// =============================================================================
// Affected tests types
// =============================================================================

/// A single signal that selected a test as affected. One test can be selected
/// by multiple signals; downstream callers use `signals` (plural) on
/// `AffectedTest` to reason about confidence intelligently — e.g., "naming
/// convention + import graph" is much stronger than "directory proximity
/// alone." Kept distinct from `AffectedTest` itself so the per-test combined
/// confidence (via noisy-OR) and the per-signal contributions don't get
/// conflated.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AffectedTestSignal {
    /// Signal name. Stable strings: `naming_convention`, `directory_proximity`,
    /// `import_graph`, `rust_inline_tests`, `coverage_history`, `failure_history`.
    /// History-derived signals are only present when an
    /// [`crate::affected::HistorySignalProvider`] returns data.
    pub strategy: String,
    /// Per-signal confidence (0.0-1.0). Independent of other signals'
    /// confidences; combined via noisy-OR into the parent `AffectedTest.confidence`.
    pub confidence: f64,
}

/// A test file that may be affected by a source file change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AffectedTest {
    /// Path to the test file (relative to project root)
    pub test_file: String,
    /// Combined confidence across all contributing signals (noisy-OR of `signals`).
    pub confidence: f64,
    /// Strategy name of the highest-individual-confidence signal. Kept as a
    /// flat string for backwards compatibility with existing JSON consumers;
    /// new code should prefer `signals` which carries the full list.
    pub strategy: String,
    /// Source file that triggered this match
    pub source_file: String,
    /// All signals that selected this test, with their per-signal confidence.
    /// Empty in legacy payloads; populated by current `affected::find_*` calls.
    /// Serialized as a JSON array, omitted entirely when empty so legacy
    /// consumers see the same shape they always have.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<AffectedTestSignal>,
}

/// Which signal sources were attempted on this run. Lets callers (humans
/// and coding agents) tell at a glance whether a `coverage_history` /
/// `failure_history` signal *was unavailable* vs *was available and found
/// no match*. Without this, an empty `affected` list is indistinguishable
/// from a degraded-mode run with no history connection.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AffectedTestsSignalCoverage {
    /// Signal names that ran on this query.
    pub attempted: Vec<String>,
    /// Signal names that were skipped because their data source was
    /// unavailable (e.g. no Gaffer connection, no local graph cache).
    /// Populated alongside `attempted` so the caller knows what would
    /// have been included given the right configuration.
    pub unavailable: Vec<String>,
}

/// Result of affected-tests analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AffectedTestsResult {
    pub affected: Vec<AffectedTest>,
    /// Suggested command to run the affected tests
    pub run_command: Option<String>,
    /// Detected framework name
    pub framework: Option<String>,
    /// Which signal sources were attempted / unavailable on this run.
    /// Defaults to empty for legacy callers / call sites that haven't yet
    /// been updated to thread signal-coverage through.
    #[serde(default)]
    pub signals: AffectedTestsSignalCoverage,
    /// True when `affected` lists only the top matches; `run_command` then
    /// runs the whole suite instead of naming files.
    #[serde(default)]
    pub truncated: bool,
    /// Every match found, including any left out of `affected`.
    #[serde(default)]
    pub total_matches: usize,
    /// One command per package directory and runner, ordered by `cwd`.
    #[serde(default)]
    pub commands: Vec<AffectedCommand>,
    /// Which tests `commands` runs, and why.
    #[serde(default)]
    pub selection: AffectedSelection,
}

/// How affected-tests chose what to run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AffectedSelection {
    pub mode: SelectionMode,
    /// Test files in `affected`.
    pub selected: usize,
    /// Equals `total_matches`.
    pub total: usize,
    /// True when `signals.unavailable` is not empty.
    pub degraded: bool,
    /// Set when `mode` is `all`.
    pub fallback_reason: Option<FallbackReason>,
    /// The file behind `run_all_file` or `deleted_file`.
    pub fallback_file: Option<String>,
    /// The ref the changed files were diffed against; `None` when `--files` was given.
    pub base: Option<String>,
    /// Changed files after dropping ignored ones.
    pub changed_files: usize,
    /// In mode `all`, the affected test files no generated command runs: no runner was found for them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_runner: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionMode {
    /// A run-everything trigger applied.
    All,
    /// The affected test files run.
    Selected,
    /// Nothing to run.
    #[default]
    None,
}

/// Why `mode` is `all`, in the order the triggers are checked.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    /// The base could not be diffed against: no git checkout, an unknown ref, or no merge-base.
    BaseUnavailable,
    RunAllFile,
    DeletedFile,
    Truncated,
    EmptyDegraded,
    /// A selected test file has no runner, so selecting would drop it.
    NoRunner,
}

/// A command that runs the affected tests of one package.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AffectedCommand {
    /// Directory to run in, relative to the git toplevel (else the project root), `/`-separated; `"."` for the root.
    pub cwd: String,
    pub framework: String,
    /// Program and arguments; test file paths are relative to `cwd`.
    pub argv: Vec<String>,
    /// `argv` as one shell line, after `mkdir -p .gaffer/reports && ` when `argv` writes a report there.
    pub run_command: String,
}

/// What `--affected` would have selected for a full run, against the tests that failed in it (GAF-1057).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelectionAudit {
    /// Every file changed against the merge-base with the default branch, uncommitted ones included.
    pub changed_files: Vec<String>,
    /// Test files selected; `None` when `--affected` would have run everything, so nothing could be missed.
    pub selected: Option<usize>,
    pub failed: usize,
    /// Length of `missed_tests`.
    pub missed: usize,
    /// Failures outside `missed` because no file, crate or package could be found for them.
    pub unplaced: usize,
    /// Failed tests the selection leaves out, minus those labelled flaky or already failing.
    pub missed_tests: Vec<MissedTest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissedTest {
    pub name: String,
    pub file: Option<String>,
    /// `New`, or `Unknown` when no default-branch run says whether it failed before.
    pub classification: FailureClassification,
}

/// Every stored audit in numbers, returned by `gaffer query selection`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionReport {
    pub runs_audited: usize,
    /// Runs where a test failed and the selection left tests out: no other run can show a miss.
    pub runs_that_could_miss: usize,
    pub runs_with_miss: usize,
    /// Sum of `SelectionAudit::unplaced`.
    pub unplaced_tests: usize,
    /// The runs with a miss, newest first.
    pub misses: Vec<AuditedRun>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditedRun {
    pub run_id: String,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub started_at: String,
    #[serde(flatten)]
    pub audit: SelectionAudit,
}

// =============================================================================
// Cloud sync types
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResult {
    pub synced: u32,
    pub failed: u32,
    /// One per synced run whose response named its project.
    #[serde(default)]
    pub dashboard_urls: Vec<String>,
    /// Of `synced`: runs the server accepted whose local row could not be
    /// marked synced, so a later sync may send them again.
    #[serde(default)]
    pub unmarked: u32,
    /// Runs left queued, neither synced nor failed, because the server answered 429.
    #[serde(default)]
    pub rate_limited: u32,
    /// Runs the server accepted and named a report for, so their labels can be fetched.
    #[serde(skip)]
    pub reports: Vec<SyncedReport>,
    /// The run is in no store, so an upload that failed is never sent again.
    #[serde(skip)]
    pub unsaved: bool,
}

/// A synced local run and the server report it creates.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncedReport {
    pub run_id: String,
    pub project_id: String,
    /// Absent from servers older than GAF-1088.
    pub project_name: Option<String>,
    pub report_id: String,
}

/// A pending upload row from SQLite (internal).
#[derive(Debug, Clone)]
pub struct PendingUpload {
    pub id: i64,
    pub run_id: String,
    pub payload: String,
    pub attempts: i32,
}

/// A pending upload that used up its retries; sync no longer sends it.
#[derive(Debug, Clone)]
pub struct ExhaustedUpload {
    pub run_id: String,
    pub attempts: i32,
    pub last_error: Option<String>,
}

// =============================================================================
// Coverage types
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoverageMetrics {
    pub covered: i32,
    pub total: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoverageSummary {
    pub lines: CoverageMetrics,
    pub branches: CoverageMetrics,
    pub functions: CoverageMetrics,
    pub format: String,
}

/// Per-file coverage entry for cloud sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileCoverageEntry {
    pub path: String,
    pub lines: CoverageMetrics,
    pub branches: CoverageMetrics,
    pub functions: CoverageMetrics,
}
