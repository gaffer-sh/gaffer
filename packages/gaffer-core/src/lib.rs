//! Gaffer Core — pure Rust library for test result storage and intelligence.
//!
//! This crate provides the core logic shared by the CLI (`gaffer` binary) and
//! potentially the NAPI module. It has zero Node.js / NAPI dependencies.

pub mod affected;
pub mod db;
pub mod error;
pub mod graph;
pub mod intel;
pub mod parsers;
pub mod sync;
pub mod types;
pub mod upload;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use db::Database;
use error::GafferError;
use types::*;

pub struct GafferCore {
    db: Mutex<Database>,
    config: GafferConfig,
}

impl GafferCore {
    /// Create a new GafferCore instance. Opens (or creates) the SQLite database at
    /// `{config.project_root}/.gaffer/data.db`.
    pub fn new(config: GafferConfig) -> Result<Self, GafferError> {
        let db_path = legacy_db_path(&config);
        Self::open(config, &db_path)
    }

    /// Open (or create) the store at `db_path`. When this creates it and
    /// `{config.project_root}/.gaffer/data.db` exists, that store's runs are copied in once.
    pub fn open(config: GafferConfig, db_path: &Path) -> Result<Self, GafferError> {
        let created = !db_path.exists();
        let db = Database::open(db_path)?;

        let legacy = legacy_db_path(&config);
        if created && legacy != db_path && legacy.exists() {
            match db.import_runs_from(&legacy) {
                Ok(0) => {}
                Ok(n) => eprintln!("[gaffer] Imported {} run(s) from {} into {}", n, legacy.display(), db_path.display()),
                Err(e) => eprintln!("[gaffer] Warning: could not import runs from {}: {}", legacy.display(), e),
            }
        }

        Ok(GafferCore {
            db: Mutex::new(db),
            config,
        })
    }

    /// A store in memory, gone when the process ends, for a run whose own store cannot be used.
    pub fn in_memory(config: GafferConfig) -> Result<Self, GafferError> {
        Ok(GafferCore { db: Mutex::new(Database::open(Path::new(":memory:"))?), config })
    }

    pub fn config(&self) -> &GafferConfig {
        &self.config
    }

    /// Returns true if a cloud sync token is configured.
    pub fn has_token(&self) -> bool {
        self.config.token.is_some()
    }

    fn lock_db(&self) -> Result<std::sync::MutexGuard<'_, Database>, GafferError> {
        self.db.lock().map_err(|_| {
            GafferError::Database(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_LOCKED),
                Some("Database lock was poisoned by a previous failure".to_string()),
            ))
        })
    }

    /// Start a new test run. Returns the generated UUID run_id.
    /// First ends, as `Interrupted`, runs a killed `gaffer` process left `Running`.
    pub fn start_run(&self, metadata: RunMetadata) -> Result<String, GafferError> {
        let run_id = uuid::Uuid::new_v4().to_string();
        let started_at = chrono::Utc::now().to_rfc3339();

        let db = self.lock_db()?;
        db.interrupt_stale_runs(&stale_run_cutoff())?;
        db.insert_run(&run_id, &metadata, &started_at)?;

        Ok(run_id)
    }

    /// End a run that cannot finish (the test command failed to spawn) as `Failed`.
    /// A no-op on a run that already ended.
    pub fn fail_run(&self, run_id: &str) -> Result<(), GafferError> {
        let db = self.lock_db()?;
        db.fail_run(run_id, &chrono::Utc::now().to_rfc3339())?;
        Ok(())
    }

    /// End a run whose test command was stopped by Ctrl-C or SIGTERM as `Interrupted`.
    /// A no-op on a run that already ended.
    pub fn interrupt_run(&self, run_id: &str) -> Result<(), GafferError> {
        let db = self.lock_db()?;
        db.interrupt_run(run_id, &chrono::Utc::now().to_rfc3339())?;
        Ok(())
    }

    /// `interrupt_run` for a signal handler: gives up after about 100 ms while the database is
    /// busy (`sync` holds it across uploads), so Ctrl-C never waits on the network.
    /// Returns whether the run was marked.
    pub fn try_interrupt_run(&self, run_id: &str) -> bool {
        for _ in 0..10 {
            if let Ok(db) = self.db.try_lock() {
                return db.interrupt_run(run_id, &chrono::Utc::now().to_rfc3339()).is_ok();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    /// Update the framework for a run (detected from parsed report files).
    pub fn update_framework(&self, run_id: &str, framework: &str) -> Result<(), GafferError> {
        let db = self.lock_db()?;
        db.update_run_framework(run_id, framework)?;
        Ok(())
    }

    /// Mark a run as made with `--affected`: a subset of the suite, left out of the health trend.
    pub fn mark_affected(&self, run_id: &str) -> Result<(), GafferError> {
        let db = self.lock_db()?;
        db.mark_run_affected(run_id)?;
        Ok(())
    }

    pub fn record_selection_audit(&self, run_id: &str, audit: &SelectionAudit) -> Result<(), GafferError> {
        let db = self.lock_db()?;
        db.set_selection_audit(run_id, audit)?;
        Ok(())
    }

    /// Record a single test result.
    pub fn record_test(&self, run_id: &str, test: &TestEvent) -> Result<(), GafferError> {
        let valid = [status::PASSED, status::FAILED, status::SKIPPED, status::TODO];
        if !valid.contains(&test.status.as_str()) {
            return Err(GafferError::Parse(format!(
                "Invalid test status '{}'. Must be one of: passed, failed, skipped, todo",
                test.status
            )));
        }

        let db = self.lock_db()?;
        db.insert_test(run_id, test)?;

        Ok(())
    }

    /// Finalize a test run. Persists the summary, computes intelligence analytics,
    /// runs cleanup on old data, and queues a cloud sync upload if a token is configured
    /// and the run read any tests or coverage.
    pub fn end_run(&self, run_id: &str, summary: &RunSummary) -> Result<RunReport, GafferError> {
        self.end_run_with_ci(run_id, summary, CiContext::default())
    }

    /// `end_run`, with the CI context the queued upload carries.
    pub fn end_run_with_ci(&self, run_id: &str, summary: &RunSummary, ci: CiContext) -> Result<RunReport, GafferError> {
        let finished_at = chrono::Utc::now().to_rfc3339();

        let db = self.lock_db()?;
        db.finish_run(run_id, summary, &finished_at)?;

        let started_at = db.get_run_started_at(run_id)?;

        // Compute intelligence — graceful degradation if any step fails
        let (intelligence, health) = self.compute_intelligence(&db, run_id, summary);

        // Queue cloud sync if token is configured
        if self.config.token.is_some() {
            match sync::build_ingest_payload(&db, run_id, summary, ci) {
                // A run with no tests and no coverage stays local (GAF-1088).
                Ok(payload) if summary.total == 0 && payload.coverage.is_none() => {}
                Ok(payload) => {
                    match serde_json::to_string(&payload) {
                        Ok(payload_json) => {
                            if let Err(e) = db.insert_pending_upload(run_id, &payload_json) {
                                eprintln!("[gaffer] Warning: failed to queue sync: {}", e);
                            }
                        }
                        Err(e) => {
                            eprintln!("[gaffer] Warning: failed to serialize sync payload: {}", e);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[gaffer] Warning: failed to build sync payload: {}", e);
                }
            }
        }

        // Cleanup old runs (retain last 100 or 90 days)
        if let Err(e) = db.cleanup_old_runs(100, 90) {
            eprintln!("[gaffer] Warning: cleanup failed: {}", e);
        }

        Ok(RunReport {
            run_id: run_id.to_string(),
            summary: summary.clone(),
            started_at,
            finished_at,
            intelligence,
            health,
        })
    }

    /// Sync pending uploads to the Gaffer dashboard. No-op if no token is configured.
    pub fn sync(&self) -> Result<SyncResult, GafferError> {
        let token = match &self.config.token {
            Some(t) => t.clone(),
            None => {
                return Ok(SyncResult {
                    synced: 0,
                    failed: 0,
                    dashboard_urls: Vec::new(),
                    unmarked: 0,
                    rate_limited: 0,
                    unsaved: false,
                    reports: Vec::new(),
                });
            }
        };

        let db = self.lock_db()?;
        Ok(sync::try_sync(
            &db,
            &token,
            self.config.api_url.as_deref(),
        ))
    }

    /// Uploads that failed `sync::MAX_ATTEMPTS` times and are no longer sent.
    pub fn exhausted_uploads(&self) -> Result<Vec<ExhaustedUpload>, GafferError> {
        Ok(self.lock_db()?.get_exhausted_uploads(sync::MAX_ATTEMPTS)?)
    }

    /// Give exhausted uploads a fresh set of attempts. Returns how many.
    pub fn retry_exhausted_uploads(&self) -> Result<usize, GafferError> {
        Ok(self.lock_db()?.reset_exhausted_uploads(sync::MAX_ATTEMPTS)?)
    }

    /// Drop exhausted uploads without sending them. Returns how many.
    pub fn purge_exhausted_uploads(&self) -> Result<usize, GafferError> {
        Ok(self.lock_db()?.purge_exhausted_uploads(sync::MAX_ATTEMPTS)?)
    }

    /// Record coverage data for a run. Auto-detects coverage format and stores summary.
    pub fn record_coverage(
        &self,
        run_id: &str,
        content: &str,
        filename: &str,
    ) -> Result<CoverageSummary, GafferError> {
        use gaffer_parsers::{ParserRegistry, ParseResult};

        let registry = ParserRegistry::with_defaults();
        let result = registry.parse(content, filename)
            .ok_or_else(|| GafferError::Parse(format!("No coverage parser matched: {}", filename)))?
            .map_err(|e| GafferError::Parse(format!("Failed to parse coverage: {}", e)))?;

        let coverage_report = match result {
            ParseResult::Coverage(report) => report,
            ParseResult::TestReport(report) => {
                return Err(GafferError::Parse(format!(
                    "File '{}' is a test report ({}), not a coverage format. \
                     Check your report_patterns configuration.",
                    filename, report.framework
                )));
            }
            ParseResult::Mutation(_) => {
                return Err(GafferError::Parse(format!(
                    "File '{}' is a mutation report, not a coverage format. \
                     Check your report_patterns configuration.",
                    filename
                )));
            }
            ParseResult::Findings(_) => {
                return Err(GafferError::Parse(format!(
                    "File '{}' is a SARIF findings report, not a coverage format. \
                     Check your report_patterns configuration.",
                    filename
                )));
            }
        };

        let summary = convert_coverage_summary(&coverage_report);
        let file_entries = convert_coverage_files(&coverage_report);

        let db = self.lock_db()?;
        db.record_coverage(run_id, &summary)?;

        match serde_json::to_string(&file_entries) {
            Ok(files_json) => {
                if let Err(e) = db.store_coverage_files(run_id, &files_json) {
                    eprintln!("[gaffer] Warning: failed to store per-file coverage data: {}", e);
                }
            }
            Err(e) => {
                eprintln!("[gaffer] Warning: failed to serialize coverage files: {}", e);
            }
        }

        Ok(summary)
    }

    // -----------------------------------------------------------------------
    // Query subcommands — on-demand queries for `gaffer query`
    // -----------------------------------------------------------------------

    /// Compute health score from the latest finished run that carried tests.
    ///
    /// Zero-test runs never feed the score; they are counted in `zero_test_runs_7d`.
    /// When every finished run is empty the result is the explicit `"no-data"` state.
    pub fn query_health(&self) -> Result<HealthScore, GafferError> {
        let db = self.lock_db()?;
        let zero_test_runs_7d = db.count_zero_test_runs_since(&zero_test_window_start())?;

        let Some((run_id, executed, passed)) = db.get_latest_run_summary()? else {
            if db.get_latest_finished_run_id()?.is_none() {
                return Err(GafferError::NotFound(
                    "No finished runs found. Run `gaffer test` first.".to_string(),
                ));
            }
            let mut health = intel::health::calculate_health_score(0, 0, 0, None);
            health.zero_test_runs_7d = zero_test_runs_7d;
            return Ok(health);
        };

        let history = db.get_historical_test_results(20)?;
        let mut flaky = intel::flaky::detect_flaky_tests(&history);
        mark_in_run(&db, &run_id, &mut flaky);
        let flaky_count = flaky_in_run(&flaky);

        let previous_score = db.get_previous_health_score(&run_id)?;

        let mut health =
            intel::health::calculate_health_score(executed, passed, flaky_count, previous_score);
        health.zero_test_runs_7d = zero_test_runs_7d;
        Ok(health)
    }

    /// Detect flaky tests from historical runs.
    pub fn query_flaky(&self) -> Result<Vec<FlakyTestResult>, GafferError> {
        let db = self.lock_db()?;
        let history = db.get_historical_test_results(20)?;
        Ok(intel::flaky::detect_flaky_tests(&history))
    }

    /// Analyze test durations from the latest finished run.
    pub fn query_slowest(&self, limit: u32) -> Result<DurationAnalysis, GafferError> {
        let db = self.lock_db()?;

        let history = db.get_historical_test_results(1)?;
        if history.is_empty() {
            return Err(GafferError::NotFound(
                "No finished runs found. Run `gaffer test` first.".to_string(),
            ));
        }

        let current_tests: Vec<(String, String, f64)> = history
            .iter()
            .map(|t| (t.name.clone(), t.file_path.clone(), t.duration_ms))
            .collect();

        let mut analysis = intel::duration::analyze_duration(&current_tests);
        analysis.slowest_tests.truncate(limit as usize);
        Ok(analysis)
    }

    /// List recent finished test runs.
    pub fn query_runs(&self, limit: u32) -> Result<Vec<RecentRun>, GafferError> {
        let db = self.lock_db()?;
        Ok(db.get_recent_runs(limit)?)
    }

    /// Get pass/fail history for a specific test.
    pub fn query_history(
        &self,
        test_pattern: &str,
        limit: u32,
    ) -> Result<Vec<TestHistoryEntry>, GafferError> {
        let db = self.lock_db()?;
        Ok(db.get_test_history(test_pattern, limit)?)
    }

    /// Search failures across runs by name or error pattern.
    pub fn query_failures(
        &self,
        pattern: &str,
        limit: u32,
    ) -> Result<Vec<FailureSearchResult>, GafferError> {
        let db = self.lock_db()?;
        Ok(db.search_failures(pattern, limit)?)
    }

    /// How often `--affected` would have skipped a test that failed, over every audited run.
    pub fn query_selection(&self) -> Result<SelectionReport, GafferError> {
        let runs = self.lock_db()?.get_selection_audits()?;
        Ok(SelectionReport {
            runs_audited: runs.len(),
            runs_that_could_miss: runs.iter().filter(|r| r.audit.selected.is_some() && r.audit.failed > 0).count(),
            runs_with_miss: runs.iter().filter(|r| r.audit.missed > 0).count(),
            unplaced_tests: runs.iter().map(|r| r.audit.unplaced).sum(),
            misses: runs.into_iter().filter(|r| r.audit.missed > 0).collect(),
        })
    }

    // -----------------------------------------------------------------------
    // Comparison — `--compare=<branch>` baseline diffing
    // -----------------------------------------------------------------------

    /// Compare the current run against the latest finished run on a baseline branch.
    /// New and pre-existing failures are the ones `classification` labels so, the labels
    /// the rest of the summary shows (GAF-1094). Returns None if no runs exist on the baseline branch.
    pub fn compare_run(
        &self,
        current_run_id: &str,
        current_summary: &RunSummary,
        baseline_branch: &str,
        classification: &ClassificationResult,
    ) -> Result<Option<ComparisonResult>, GafferError> {
        let db = self.lock_db()?;

        let (baseline_run_id, baseline_summary) = match db
            .get_latest_run_for_branch(baseline_branch, current_run_id)?
        {
            Some(pair) => pair,
            None => return Ok(None),
        };

        let statuses = |run_id: &str| -> Result<std::collections::HashMap<TestKey, String>, GafferError> {
            // Last insert wins (handles retries with duplicate names).
            Ok(db.get_test_statuses_for_run(run_id)?.into_iter().map(|(file, name, s)| ((file, name), s)).collect())
        };
        let current_map = statuses(current_run_id)?;
        let baseline_map = statuses(&baseline_run_id)?;
        let baseline_flaky = branch_flaky(&db, baseline_branch);

        // Tests in the baseline but not in the current run are not "fixed": only current tests count.
        // A pass of a test flaky on the baseline branch is not a fix either (GAF-1100).
        let mut fixed_tests: Vec<TestKey> = current_map
            .iter()
            .filter(|(key, s)| *s != status::FAILED && baseline_map.get(*key).is_some_and(|b| b == status::FAILED))
            .filter(|(key, _)| !baseline_flaky.contains_key(*key))
            .map(|(key, _)| key.clone())
            .collect();
        fixed_tests.sort();
        let labelled = |label: FailureClassification| -> Vec<TestKey> {
            let mut tests: Vec<TestKey> = classification
                .classified_failures
                .iter()
                .filter(|f| f.classification == label)
                .map(|f| (f.file_path.clone().unwrap_or_default(), f.name.clone()))
                .collect();
            tests.sort();
            tests.dedup();
            tests
        };
        let names = |tests: &[TestKey]| {
            let mut names: Vec<String> = tests.iter().map(|(_, name)| name.clone()).collect();
            names.sort();
            names.dedup();
            names
        };
        let new_tests = labelled(FailureClassification::New);
        let new_failures = names(&new_tests);
        let pre_existing_failures = names(&labelled(FailureClassification::PreExisting));
        let fixed = names(&fixed_tests);

        // Compute deltas
        let pass_rate = |s: &RunSummary| {
            if s.total > 0 { (s.passed as f64 / s.total as f64) * 100.0 } else { 0.0 }
        };
        let current_pass_rate = pass_rate(current_summary);
        let baseline_pass_rate = pass_rate(&baseline_summary);

        // Compute coverage delta if both runs have coverage
        let coverage_delta = self.compute_coverage_delta(&db, current_run_id, &baseline_run_id);

        Ok(Some(ComparisonResult {
            baseline_branch: baseline_branch.to_string(),
            baseline_run_id,
            new_failures,
            fixed,
            pre_existing_failures,
            pass_rate_delta: current_pass_rate - baseline_pass_rate,
            duration_delta: current_summary.duration - baseline_summary.duration,
            total_delta: current_summary.total - baseline_summary.total,
            coverage_delta,
            new_tests,
            fixed_tests,
        }))
    }

    /// Query intelligence for a past run (or the latest run if run_id is None).
    pub fn get_test_intelligence(
        &self,
        run_id: Option<&str>,
    ) -> Result<TestIntelligence, GafferError> {
        let db = self.lock_db()?;

        let target_run_id = match run_id {
            Some(id) => id.to_string(),
            None => {
                db.get_latest_finished_run_id()?
                    .ok_or_else(|| GafferError::NotFound("No finished runs found".to_string()))?
            }
        };

        self.try_compute_intelligence(&db, &target_run_id)
            .ok_or_else(|| GafferError::NotFound("Failed to compute intelligence".to_string()))
    }

    // -----------------------------------------------------------------------
    // Classification — classify failures as new/pre_existing/flaky/unknown
    // -----------------------------------------------------------------------

    /// Classify all failures in the current run against a baseline branch.
    /// Returns classified failures with their type (new, pre_existing, flaky, unknown).
    pub fn classify_failures(
        &self,
        run_id: &str,
        baseline_branch: Option<&str>,
        failures: &[TestEvent],
    ) -> ClassificationResult {
        if failures.is_empty() {
            return ClassificationResult {
                baseline_branch: baseline_branch.map(|s| s.to_string()),
                classified_failures: Vec::new(),
            };
        }

        let db = match self.lock_db() {
            Ok(db) => db,
            Err(e) => {
                eprintln!("[gaffer] Warning: classification failed (DB error): {}", e);
                return self.all_unknown(baseline_branch, failures);
            }
        };

        let history = db.get_historical_test_results(20).unwrap_or_default();
        let flaky_set = flaky_map(&history);
        // Flaky on the baseline branch's own clean history: switching on the agent's branch is not enough.
        let baseline_flaky = baseline_branch.map_or_else(Default::default, |branch| branch_flaky(&db, branch));

        // A test retried in this run counts by its last attempt, as `--compare` always did.
        let last_status: std::collections::HashMap<TestKey, &str> = failures
            .iter()
            .map(|t| ((t.file_path.clone().unwrap_or_default(), t.name.clone()), t.status.as_str()))
            .collect();
        let failing: Vec<&TestEvent> = failures
            .iter()
            .filter(|t| t.status == status::FAILED)
            .filter(|t| last_status.get(&(t.file_path.clone().unwrap_or_default(), t.name.clone())) == Some(&status::FAILED))
            .collect();
        let failed_on_baseline = baseline_branch.map_or_else(Default::default, |branch| {
            let keys = failing.iter().map(|t| (t.file_path.clone().unwrap_or_default(), t.name.clone())).collect();
            failed_on_baseline(&db, branch, run_id, keys)
        });
        let classified = failing
            .into_iter()
            .map(|t| {
                let key = (t.file_path.clone().unwrap_or_default(), t.name.clone());
                // Flaky on the baseline branch itself wins over the baseline's status (GAF-1094);
                // otherwise a test that passed on the baseline, or that a whole-suite baseline run lacks, is this change's to explain (GAF-782).
                let flip_rate = baseline_flaky.get(&key).or_else(|| flaky_set.get(&key)).copied();
                let classification = match (failed_on_baseline.get(&key), flip_rate) {
                    _ if baseline_flaky.contains_key(&key) => FailureClassification::Flaky,
                    (Some(true), _) => FailureClassification::PreExisting,
                    (Some(false), _) => FailureClassification::New,
                    (None, Some(_)) => FailureClassification::Flaky,
                    (None, None) => FailureClassification::Unknown,
                };
                let is_flaky = classification == FailureClassification::Flaky;

                ClassifiedFailure {
                    name: t.name.clone(),
                    file_path: t.file_path.clone(),
                    error: t.error.clone(),
                    duration_ms: t.duration,
                    classification,
                    flip_rate: flip_rate.filter(|_| is_flaky),
                    server_verdict: None,
                }
            })
            .collect();

        ClassificationResult {
            baseline_branch: baseline_branch.map(|s| s.to_string()),
            classified_failures: classified,
        }
    }

    fn all_unknown(&self, baseline_branch: Option<&str>, failures: &[TestEvent]) -> ClassificationResult {
        ClassificationResult {
            baseline_branch: baseline_branch.map(|s| s.to_string()),
            classified_failures: failures
                .iter()
                .filter(|t| t.status == status::FAILED)
                .map(|t| ClassifiedFailure {
                    name: t.name.clone(),
                    file_path: t.file_path.clone(),
                    error: t.error.clone(),
                    duration_ms: t.duration,
                    classification: FailureClassification::Unknown,
                    flip_rate: None,
                    server_verdict: None,
                })
                .collect(),
        }
    }
}

impl GafferCore {
    /// Swap in the server's labels for this run's failures, then store the label
    /// each failure shows so `gaffer query failures` can return it. Waits on the
    /// server only for a run that has failures and was synced with a report id;
    /// on a timeout, an error or an older server, the local labels stand.
    pub fn label_failures(&self, run_id: &str, sync_result: Option<&SyncResult>, classification: &mut ClassificationResult) {
        if classification.classified_failures.is_empty() {
            return;
        }
        let report = sync_result.and_then(|s| s.reports.iter().find(|r| r.run_id == run_id));
        if let (Some(report), Some(token)) = (report, self.config.token.as_deref()) {
            let verdicts = sync::fetch_server_verdicts(token, self.config.api_url.as_deref(), report, &sync::verdict_poll_delays());
            let tests = match self.lock_db().and_then(|db| Ok(db.get_test_executions_for_run(run_id)?)) {
                Ok(tests) => tests,
                Err(e) => {
                    eprintln!("[gaffer] Warning: could not read this run's tests, so server labels may not match: {}", e);
                    Vec::new()
                }
            };
            apply_server_verdicts(classification, &sync::local_verdicts(verdicts, &tests));
        }
        let Ok(db) = self.lock_db() else { return };
        for f in &classification.classified_failures {
            if let Err(e) = db.set_failure_verdict(run_id, &f.name, f.file_path.as_deref(), &f.verdict()) {
                eprintln!("[gaffer] Warning: failed to store failure label: {}", e);
                return;
            }
        }
    }
}

/// The server label replaces the local one (GAF-783). `classification` keeps its
/// local value set, so `--fail-on new` and existing JSON readers work unchanged.
fn apply_server_verdicts(classification: &mut ClassificationResult, verdicts: &sync::ServerVerdicts) {
    for f in &mut classification.classified_failures {
        let key = (f.file_path.clone().unwrap_or_default(), f.name.clone());
        let Some(verdict) = verdicts.get(&key) else { continue };
        let mapped = match verdict.label.as_str() {
            "new" => FailureClassification::New,
            "failing_on_main" => FailureClassification::PreExisting,
            "flaky" => FailureClassification::Flaky,
            _ => continue, // a label this CLI does not know: keep the local one
        };
        if mapped != FailureClassification::Flaky {
            f.flip_rate = None;
        }
        f.classification = mapped;
        f.server_verdict = Some(verdict.clone());
    }
}

impl GafferCore {
    fn compute_intelligence(
        &self,
        db: &db::Database,
        run_id: &str,
        summary: &RunSummary,
    ) -> (Option<TestIntelligence>, Option<HealthScore>) {
        let intelligence = self.try_compute_intelligence(db, run_id);
        let health = self.try_compute_health(db, run_id, summary, &intelligence);
        (intelligence, health)
    }

    fn try_compute_intelligence(
        &self,
        db: &db::Database,
        run_id: &str,
    ) -> Option<TestIntelligence> {
        let history = match db.get_historical_test_results(20) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[gaffer] Warning: failed to query history: {}", e);
                return None;
            }
        };

        let mut flaky_tests = intel::flaky::detect_flaky_tests(&history);
        mark_in_run(db, run_id, &mut flaky_tests);

        let failures = match db.get_failed_tests_for_run(run_id) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("[gaffer] Warning: failed to query failures: {}", e);
                Vec::new()
            }
        };

        let failure_clusters = intel::cluster::cluster_failures(&failures);

        let current_tests: Vec<(String, String, f64)> = history
            .iter()
            .filter(|t| t.run_id == run_id)
            .map(|t| (t.name.clone(), t.file_path.clone(), t.duration_ms))
            .collect();

        let duration_analysis = intel::duration::analyze_duration(&current_tests);

        Some(TestIntelligence {
            flaky_tests,
            failure_clusters,
            duration_analysis,
        })
    }

    fn try_compute_health(
        &self,
        db: &db::Database,
        run_id: &str,
        summary: &RunSummary,
        intelligence: &Option<TestIntelligence>,
    ) -> Option<HealthScore> {
        let flaky_count = intelligence.as_ref().map_or(0, |i| flaky_in_run(&i.flaky_tests));

        // A partial run (`--affected`, or far fewer tests than the runs before) has no trend against whole runs.
        let previous_score = match db.is_run_whole(run_id).and_then(|whole| {
            if whole { db.get_previous_health_score(run_id) } else { Ok(None) }
        }) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[gaffer] Warning: failed to query previous health: {}", e);
                None
            }
        };

        let zero_test_runs_7d = db
            .count_zero_test_runs_since(&zero_test_window_start())
            .unwrap_or_else(|e| {
                eprintln!("[gaffer] Warning: failed to count zero-test runs: {}", e);
                0
            });

        let mut health = intel::health::calculate_health_score(
            summary.passed + summary.failed,
            summary.passed,
            flaky_count,
            previous_score,
        );
        health.zero_test_runs_7d = zero_test_runs_7d;
        Some(health)
    }

    /// Compute coverage delta between two runs. Returns None if either run lacks coverage.
    fn compute_coverage_delta(
        &self,
        db: &db::Database,
        current_run_id: &str,
        baseline_run_id: &str,
    ) -> Option<CoverageDelta> {
        let current_cov = db.get_coverage_for_run(current_run_id).ok()??;
        let baseline_cov = db.get_coverage_for_run(baseline_run_id).ok()??;

        let pct = |covered: i32, total: i32| -> f64 {
            if total > 0 { (covered as f64 / total as f64) * 100.0 } else { 0.0 }
        };

        Some(CoverageDelta {
            lines_delta: pct(current_cov.lines.covered, current_cov.lines.total)
                - pct(baseline_cov.lines.covered, baseline_cov.lines.total),
            branches_delta: pct(current_cov.branches.covered, current_cov.branches.total)
                - pct(baseline_cov.branches.covered, baseline_cov.branches.total),
            functions_delta: pct(current_cov.functions.covered, current_cov.functions.total)
                - pct(baseline_cov.functions.covered, baseline_cov.functions.total),
        })
    }
}

/// Tests are keyed by (file_path, name): the same name in two files is two tests.
type TestKey = (String, String);

fn flaky_map(history: &[db::HistoricalTest]) -> std::collections::HashMap<TestKey, f64> {
    intel::flaky::detect_flaky_tests(history)
        .into_iter()
        .map(|f| ((f.file_path, f.test_name), f.flip_rate))
        .collect()
}

/// Tests flaky in `branch`'s own last 20 runs, so runs on other branches cannot push them out (GAF-1100).
fn branch_flaky(db: &db::Database, branch: &str) -> std::collections::HashMap<TestKey, f64> {
    flaky_map(&db.get_branch_test_results(branch, 20).unwrap_or_default())
}

/// For each of `keys`, whether it failed on `branch`: walking back from the newest baseline run,
/// the first run that passed or failed it decides, and a whole-suite run that lacks it means it
/// did not fail there (GAF-1100). A partial run that lacks it says nothing, so the walk goes on.
/// Keys no run decides are left out.
fn failed_on_baseline(db: &db::Database, branch: &str, run_id: &str, mut keys: std::collections::HashSet<TestKey>) -> std::collections::HashMap<TestKey, bool> {
    let mut decided = std::collections::HashMap::new();
    for (baseline, whole) in db.get_baseline_runs(branch, run_id, 20).unwrap_or_default() {
        if keys.is_empty() {
            break;
        }
        let Ok(statuses) = db.get_test_statuses_for_run(&baseline) else { break };
        let ran: std::collections::HashMap<TestKey, String> = statuses.into_iter().map(|(file, name, s)| ((file, name), s)).collect();
        keys.retain(|key| {
            let failed = match ran.get(key).or_else(|| under_old_name(&ran, key)).map(String::as_str) {
                Some(s @ (status::PASSED | status::FAILED)) => s == status::FAILED,
                None if whole => false,
                _ => return true,
            };
            decided.insert(key.clone(), failed);
            false
        });
    }
    decided
}

/// The status of `key` stored under an older name, so an old failure is not New on the first run
/// after an upgrade: with an extra `<folder> > ` in front, as CLIs between GAF-1103 and GAF-1104
/// stored a nextest test run from a crate's folder (`core > core > tests::adds`), or without the
/// `<folder> > ` or `<package>.` gaffer now puts in front of a Gradle project's test or a pytest
/// module run inside its package (GAF-1106).
fn under_old_name<'a>(ran: &'a std::collections::HashMap<TestKey, String>, (file, name): &TestKey) -> Option<&'a String> {
    let prefixed = |long: &str, short: &str| {
        long.strip_suffix(short).is_some_and(|p| {
            p.strip_suffix(" > ").is_some_and(|folder| !folder.is_empty() && !folder.contains(" > ")) || (p.len() > 1 && p.ends_with('.') && !p.contains(" > "))
        })
    };
    ran.iter().find(|((f, n), _)| f == file && (prefixed(n, name) || prefixed(name, n))).map(|(_, s)| s)
}

/// Set `in_run` on each flaky test: whether this run passed or failed it (GAF-1100).
fn mark_in_run(db: &db::Database, run_id: &str, flaky: &mut [FlakyTestResult]) {
    let ran: std::collections::HashSet<TestKey> = match db.get_test_statuses_for_run(run_id) {
        Ok(statuses) => statuses
            .into_iter()
            .filter(|(_, _, s)| s == status::PASSED || s == status::FAILED)
            .map(|(file, name, _)| (file, name))
            .collect(),
        Err(e) => {
            eprintln!("[gaffer] Warning: failed to read this run's tests for flaky detection: {}", e);
            return;
        }
    };
    for f in flaky {
        f.in_run = Some(ran.contains(&(f.file_path.clone(), f.test_name.clone())));
    }
}

/// How many of `flaky` this run passed or failed: the health score's flaky share is of this
/// run's tests, so a run of one package is not charged for another's flaky tests (GAF-1094).
fn flaky_in_run(flaky: &[FlakyTestResult]) -> u32 {
    flaky.iter().filter(|f| f.in_run == Some(true)).count() as u32
}

fn legacy_db_path(config: &GafferConfig) -> PathBuf {
    PathBuf::from(&config.project_root).join(".gaffer").join("data.db")
}

/// A `Running` run older than this was left by a killed process: no signal crate is
/// in the tree to end it on Ctrl-C. shortcut: an age cutoff, not a liveness check;
/// a real SIGINT/SIGTERM handler needs `signal-hook` or tokio's `signal` feature.
fn stale_run_cutoff() -> String {
    (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339()
}

/// Start of the window `zero_test_runs_7d` counts over, in the RFC 3339 form `started_at` uses.
fn zero_test_window_start() -> String {
    (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339()
}

/// Convert gaffer-parsers CoverageReport → gaffer-core CoverageSummary.
/// Drops the `percentage` field (gaffer-core computes it on read).
fn convert_coverage_summary(report: &gaffer_parsers::CoverageReport) -> CoverageSummary {
    CoverageSummary {
        lines: CoverageMetrics {
            covered: report.summary.lines.covered,
            total: report.summary.lines.total,
        },
        branches: CoverageMetrics {
            covered: report.summary.branches.covered,
            total: report.summary.branches.total,
        },
        functions: CoverageMetrics {
            covered: report.summary.functions.covered,
            total: report.summary.functions.total,
        },
        format: report.format.clone(),
    }
}

/// Convert gaffer-parsers FileCoverage → gaffer-core FileCoverageEntry.
fn convert_coverage_files(report: &gaffer_parsers::CoverageReport) -> Vec<FileCoverageEntry> {
    report
        .files
        .iter()
        .map(|f| FileCoverageEntry {
            path: f.path.clone(),
            lines: CoverageMetrics {
                covered: f.lines.covered,
                total: f.lines.total,
            },
            branches: CoverageMetrics {
                covered: f.branches.covered,
                total: f.branches.total,
            },
            functions: CoverageMetrics {
                covered: f.functions.covered,
                total: f.functions.total,
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::status;
    use tempfile::TempDir;

    fn test_core() -> (GafferCore, TempDir) {
        let dir = TempDir::new().unwrap();
        let config = GafferConfig {
            token: None,
            api_url: None,
            project_root: dir.path().to_string_lossy().to_string(),
        };
        let core = GafferCore::new(config).unwrap();
        (core, dir)
    }

    #[test]
    fn ci_context_is_queued_with_the_run_for_a_later_sync() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path().to_string_lossy().to_string();
        let core = GafferCore::new(GafferConfig { token: Some("gfr_test".to_string()), api_url: None, project_root }).unwrap();
        let run_id = core.start_run(default_metadata()).unwrap();
        let summary = RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 0.0 };
        let ci = CiContext { pr_number: Some(7), ci_run_id: Some("123".to_string()), ci_run_attempt: None, ci_job_key: None, shard: Some("1/2".to_string()) };
        core.end_run_with_ci(&run_id, &summary, ci).unwrap();
        drop(core);

        // A `gaffer sync` in another process opens the database afresh; the environment is gone.
        let db = Database::open(&dir.path().join(".gaffer/data.db")).unwrap();
        let pending = db.get_pending_uploads(sync::MAX_ATTEMPTS).unwrap();
        let payload: serde_json::Value = serde_json::from_str(&pending[0].payload).unwrap();
        assert_eq!(payload["prNumber"], 7);
        assert_eq!(payload["ciRunId"], "123");
        assert_eq!(payload["shard"], "1/2");
        assert!(payload.get("ciRunAttempt").is_none());
    }

    /// GAF-1088: a run where gaffer read no tests stays local; one with tests is queued.
    #[test]
    fn a_run_with_no_tests_is_not_queued_for_upload() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path().to_string_lossy().to_string();
        let core = GafferCore::new(GafferConfig { token: Some("gfr_test".to_string()), api_url: None, project_root }).unwrap();
        let empty = core.start_run(default_metadata()).unwrap();
        core.end_run(&empty, &RunSummary { total: 0, passed: 0, failed: 0, skipped: 0, duration: 0.0 }).unwrap();
        let pending = core.lock_db().unwrap().get_pending_uploads(sync::MAX_ATTEMPTS).unwrap();
        assert!(pending.is_empty());
        assert_eq!(core.query_runs(10).unwrap()[0].id, empty);

        let (with_tests, _) = classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        let pending = core.lock_db().unwrap().get_pending_uploads(sync::MAX_ATTEMPTS).unwrap();
        assert_eq!(pending.iter().map(|p| p.run_id.as_str()).collect::<Vec<_>>(), [with_tests.as_str()]);

        let coverage_only = core.start_run(default_metadata()).unwrap();
        core.record_coverage(&coverage_only, "SF:src/a.ts\nDA:1,1\nend_of_record\n", "lcov.info").unwrap();
        core.end_run(&coverage_only, &RunSummary { total: 0, passed: 0, failed: 0, skipped: 0, duration: 0.0 }).unwrap();
        assert_eq!(core.lock_db().unwrap().get_pending_uploads(sync::MAX_ATTEMPTS).unwrap().len(), 2);
    }

    #[test]
    fn full_lifecycle_start_record_end() {
        let (core, _dir) = test_core();

        let run_id = core
            .start_run(RunMetadata {
                branch: Some("main".to_string()),
                commit: Some("abc123".to_string()),
                ci_provider: None,
                framework: "vitest".to_string(),
                dirty: None,
            })
            .unwrap();

        assert_eq!(run_id.len(), 36);

        core.record_test(
            &run_id,
            &TestEvent {
                name: "test_a".to_string(),
                status: status::PASSED.to_string(),
                duration: 100.0,
                file_path: Some("src/a.test.ts".to_string()),
                error: None,
                retry_count: None,
                flaky: None,
                suite: None,
                line: None,
                variant: None,
                package: None,
                error_stack: None,
            },
        )
        .unwrap();

        core.record_test(
            &run_id,
            &TestEvent {
                name: "test_b".to_string(),
                status: status::FAILED.to_string(),
                duration: 250.0,
                file_path: Some("src/b.test.ts".to_string()),
                error: Some("assertion failed".to_string()),
                retry_count: Some(1),
                flaky: Some(false),
                suite: None,
                line: None,
                variant: None,
                package: None,
                error_stack: None,
            },
        )
        .unwrap();

        let summary = RunSummary {
            total: 2,
            passed: 1,
            failed: 1,
            skipped: 0,
            duration: 350.0,
        };
        let report = core.end_run(&run_id, &summary).unwrap();

        assert_eq!(report.run_id, run_id);
        assert_eq!(report.summary.total, 2);
        assert!(!report.started_at.is_empty());
        assert!(!report.finished_at.is_empty());
    }

    #[test]
    fn creates_gaffer_directory_and_db() {
        let dir = TempDir::new().unwrap();
        let gaffer_dir = dir.path().join(".gaffer");
        let db_path = gaffer_dir.join("data.db");

        assert!(!gaffer_dir.exists());

        let _core = GafferCore::new(GafferConfig {
            token: None,
            api_url: None,
            project_root: dir.path().to_string_lossy().to_string(),
        })
        .unwrap();

        assert!(gaffer_dir.exists());
        assert!(db_path.exists());
    }

    #[test]
    fn a_new_store_imports_the_project_store_once() {
        let project = TempDir::new().unwrap();
        let shared = TempDir::new().unwrap();
        let shared_db = shared.path().join("gaffer").join("data.db");
        let config = || GafferConfig {
            token: Some("gfr_test".to_string()),
            api_url: None,
            project_root: project.path().to_string_lossy().to_string(),
        };

        let legacy = GafferCore::new(config()).unwrap();
        let (run_id, _) = classify_run(&legacy, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);
        drop(legacy);

        let core = GafferCore::open(config(), &shared_db).unwrap();
        assert_eq!(core.query_runs(10).unwrap()[0].id, run_id);
        assert_eq!(core.query_failures("t", 10).unwrap().len(), 1);
        assert_eq!(core.lock_db().unwrap().get_pending_uploads(sync::MAX_ATTEMPTS).unwrap()[0].run_id, run_id);
        drop(core);

        // A run added to the old store later is not imported: the shared store already exists.
        classify_run(&GafferCore::new(config()).unwrap(), "main", "c2", false, &[("a.ts", "t", status::PASSED)]);
        let core = GafferCore::open(config(), &shared_db).unwrap();
        assert_eq!(core.query_runs(10).unwrap().len(), 1);
        assert_eq!(core.lock_db().unwrap().get_pending_uploads(sync::MAX_ATTEMPTS).unwrap().len(), 1);
        assert!(project.path().join(".gaffer/data.db").exists());
    }

    #[test]
    fn import_copies_nothing_the_second_time() {
        let project = TempDir::new().unwrap();
        let config = GafferConfig { token: None, api_url: None, project_root: project.path().to_string_lossy().to_string() };
        let legacy = GafferCore::new(config).unwrap();
        classify_run(&legacy, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        drop(legacy);

        let shared = Database::open(&project.path().join("shared.db")).unwrap();
        let legacy_path = project.path().join(".gaffer/data.db");
        assert_eq!(shared.import_runs_from(&legacy_path).unwrap(), 1);
        assert_eq!(shared.import_runs_from(&legacy_path).unwrap(), 0);
        assert_eq!(shared.get_recent_runs(10).unwrap().len(), 1);
    }

    /// GAF-1058: one store holds every branch's runs. Flaky detection keys on the clean
    /// commit, `--compare` and `--fail-on new` on the baseline branch, so branches do not mix.
    #[test]
    fn runs_from_two_branches_in_one_store_do_not_mix() {
        let (core, _dir) = test_core();
        // Interleaved: main passes on its commit, the branch fails on its own.
        for _ in 0..3 {
            classify_run(&core, "main", "m1", false, &[("a.ts", "t", status::PASSED)]);
            classify_run(&core, "feat", "f1", false, &[("a.ts", "t", status::FAILED)]);
        }
        assert!(core.query_flaky().unwrap().is_empty());

        let (run_id, events) = classify_run(&core, "feat", "f1", false, &[("a.ts", "t", status::FAILED)]);
        let summary = RunSummary { total: 1, passed: 0, failed: 1, skipped: 0, duration: 10.0 };
        let comparison = compare(&core, &run_id, &summary, "main").unwrap();
        assert_eq!(comparison.new_failures, vec!["t"]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::New)]);
    }

    #[test]
    fn try_interrupt_run_gives_up_while_the_database_is_busy() {
        let (core, _dir) = test_core();
        let run_id = core.start_run(default_metadata()).unwrap();

        let busy = core.db.lock().unwrap();
        assert!(!core.try_interrupt_run(&run_id));
        drop(busy);

        assert!(core.try_interrupt_run(&run_id));
        let db = core.db.lock().unwrap();
        assert_eq!(db.get_run_count_by_status(RunStatus::Interrupted).unwrap(), 1);
    }

    fn default_metadata() -> RunMetadata {
        RunMetadata {
            branch: None,
            commit: None,
            ci_provider: None,
            framework: "vitest".to_string(),
            dirty: None,
        }
    }

    #[test]
    fn end_run_returns_intelligence_and_health() {
        let (core, _dir) = test_core();

        let run_id = core.start_run(default_metadata()).unwrap();
        core.record_test(
            &run_id,
            &TestEvent {
                name: "test_a".to_string(),
                status: status::PASSED.to_string(),
                duration: 100.0,
                file_path: Some("src/a.test.ts".to_string()),
                error: None,
                retry_count: None,
                flaky: None,
                suite: None,
                line: None,
                variant: None,
                package: None,
                error_stack: None,
            },
        )
        .unwrap();

        let summary = RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 100.0 };
        let report = core.end_run(&run_id, &summary).unwrap();

        assert!(report.intelligence.is_some());
        let intel = report.intelligence.unwrap();
        assert!(intel.flaky_tests.is_empty());
        assert!(intel.failure_clusters.is_empty());
        assert_eq!(intel.duration_analysis.slowest_tests.len(), 1);

        assert!(report.health.is_some());
        let health = report.health.unwrap();
        assert!(health.score.is_some_and(|s| s > 0.0));
        assert_eq!(health.trend, "stable");
    }

    #[test]
    fn query_health_ignores_zero_test_runs_and_counts_them() {
        let (core, _dir) = test_core();

        let full = core.start_run(default_metadata()).unwrap();
        let summary = RunSummary { total: 10, passed: 10, failed: 0, skipped: 0, duration: 100.0 };
        core.end_run(&full, &summary).unwrap();

        let empty = core.start_run(default_metadata()).unwrap();
        let empty_summary = RunSummary { total: 0, passed: 0, failed: 0, skipped: 0, duration: 10.0 };
        let report = core.end_run(&empty, &empty_summary).unwrap();
        assert_eq!(report.health.as_ref().and_then(|h| h.score), None);

        let health = core.query_health().unwrap();
        assert_eq!(health.score, Some(95.0));
        assert_eq!(health.zero_test_runs_7d, 1);
    }

    #[test]
    fn query_health_returns_no_data_when_every_run_is_empty() {
        let (core, _dir) = test_core();

        let empty = core.start_run(default_metadata()).unwrap();
        let empty_summary = RunSummary { total: 0, passed: 0, failed: 0, skipped: 0, duration: 10.0 };
        core.end_run(&empty, &empty_summary).unwrap();

        let health = core.query_health().unwrap();
        assert_eq!(health.score, None);
        assert_eq!(health.label, "no-data");
        assert_eq!(health.zero_test_runs_7d, 1);
    }

    #[test]
    fn skipped_tests_do_not_lower_health() {
        let (core, _dir) = test_core();
        let run = core.start_run(default_metadata()).unwrap();
        let summary = RunSummary { total: 2, passed: 1, failed: 0, skipped: 1, duration: 10.0 };
        assert_eq!(core.end_run(&run, &summary).unwrap().health.unwrap().score, Some(95.0));

        let next = core.start_run(default_metadata()).unwrap();
        let all_passed = RunSummary { total: 2, passed: 2, failed: 0, skipped: 0, duration: 10.0 };
        assert_eq!(core.end_run(&next, &all_passed).unwrap().health.unwrap().trend, "stable");
    }

    #[test]
    fn affected_runs_do_not_move_the_health_trend() {
        let (core, _dir) = test_core();
        let full = RunSummary { total: 10, passed: 10, failed: 0, skipped: 0, duration: 10.0 };
        let first = core.start_run(default_metadata()).unwrap();
        core.end_run(&first, &full).unwrap();

        let partial = core.start_run(default_metadata()).unwrap();
        core.mark_affected(&partial).unwrap();
        let partial_summary = RunSummary { total: 4, passed: 1, failed: 3, skipped: 0, duration: 10.0 };
        let partial_health = core.end_run(&partial, &partial_summary).unwrap().health.unwrap();
        // GAF-1094: a subset of the suite has no trend against full runs.
        assert_eq!((partial_health.trend.as_str(), partial_health.previous_score), ("stable", None));

        let queried = core.query_health().unwrap();
        assert_eq!((queried.score, queried.trend.as_str()), (Some(95.0), "stable"));

        let last = core.start_run(default_metadata()).unwrap();
        let health = core.end_run(&last, &full).unwrap().health.unwrap();
        assert_eq!(health.trend, "stable");
        assert_eq!(health.score, Some(95.0));
    }

    #[test]
    fn end_run_detects_flaky_tests_across_runs() {
        let (core, _dir) = test_core();

        for i in 0..6 {
            let clean = RunMetadata { commit: Some("abc123".to_string()), dirty: Some(false), ..default_metadata() };
            let run_id = core.start_run(clean).unwrap();
            let flaky_status = if i % 2 == 0 { status::PASSED } else { status::FAILED };
            let error = if flaky_status == status::FAILED {
                Some("assertion failed".to_string())
            } else {
                None
            };

            core.record_test(
                &run_id,
                &TestEvent {
                    name: "test_flaky".to_string(),
                    status: flaky_status.to_string(),
                    duration: 100.0,
                    file_path: Some("src/flaky.test.ts".to_string()),
                    error,
                    retry_count: None,
                    flaky: None,
                    suite: None,
                    line: None,
                    variant: None,
                    package: None,
                    error_stack: None,
                },
            )
            .unwrap();

            core.record_test(
                &run_id,
                &TestEvent {
                    name: "test_stable".to_string(),
                    status: status::PASSED.to_string(),
                    duration: 50.0,
                    file_path: Some("src/stable.test.ts".to_string()),
                    error: None,
                    retry_count: None,
                    flaky: None,
                    suite: None,
                    line: None,
                    variant: None,
                    package: None,
                    error_stack: None,
                },
            )
            .unwrap();

            let total = 2;
            let passed = if flaky_status == status::PASSED { 2 } else { 1 };
            let failed = if flaky_status == status::FAILED { 1 } else { 0 };

            let summary = RunSummary { total, passed, failed, skipped: 0, duration: 150.0 };
            core.end_run(&run_id, &summary).unwrap();
        }

        let intel = core.get_test_intelligence(None).unwrap();
        assert_eq!(intel.flaky_tests.len(), 1);
        assert_eq!(intel.flaky_tests[0].test_name, "test_flaky");
        assert!(intel.flaky_tests[0].flip_rate > 0.5);
    }

    #[test]
    fn flaky_detection_skips_runs_whose_tree_state_is_unknown() {
        // dirty None (git could not read the tree) is not known clean, so it is no flaky evidence.
        for (dirty, expected) in [(None, 0), (Some(false), 1)] {
            let (core, _dir) = test_core();
            for s in [status::PASSED, status::FAILED] {
                let run_id = core
                    .start_run(RunMetadata { commit: Some("c1".to_string()), dirty, ..default_metadata() })
                    .unwrap();
                let failed = (s == status::FAILED) as i32;
                core.record_test(
                    &run_id,
                    &TestEvent {
                        name: "t".to_string(),
                        status: s.to_string(),
                        duration: 1.0,
                        file_path: Some("a.ts".to_string()),
                        error: None,
                        retry_count: None,
                        flaky: None,
                        suite: None,
                        line: None,
                        variant: None,
                        package: None,
                        error_stack: None,
                    },
                )
                .unwrap();
                core.end_run(&run_id, &RunSummary { total: 1, passed: 1 - failed, failed, skipped: 0, duration: 1.0 })
                    .unwrap();
            }
            let intel = core.get_test_intelligence(None).unwrap();
            assert_eq!(intel.flaky_tests.len(), expected, "dirty = {dirty:?}");
        }
    }

    // -----------------------------------------------------------------------
    // Query subcommand tests
    // -----------------------------------------------------------------------

    /// Helper to create a finished run with one passing test.
    fn create_finished_run(core: &GafferCore, test_name: &str, test_status: &str, duration: f64) {
        let run_id = core.start_run(default_metadata()).unwrap();
        let error = if test_status == status::FAILED {
            Some("assertion failed".to_string())
        } else {
            None
        };
        core.record_test(
            &run_id,
            &TestEvent {
                name: test_name.to_string(),
                status: test_status.to_string(),
                duration,
                file_path: Some("src/test.ts".to_string()),
                error,
                retry_count: None,
                flaky: None,
                suite: None,
                line: None,
                variant: None,
                package: None,
                error_stack: None,
            },
        )
        .unwrap();
        let passed = if test_status == status::PASSED { 1 } else { 0 };
        let failed = if test_status == status::FAILED { 1 } else { 0 };
        let summary = RunSummary {
            total: 1,
            passed,
            failed,
            skipped: 0,
            duration,
        };
        core.end_run(&run_id, &summary).unwrap();
    }

    #[test]
    fn query_health_returns_score() {
        let (core, _dir) = test_core();
        create_finished_run(&core, "test_a", status::PASSED, 100.0);

        let health = core.query_health().unwrap();
        // 1 passed, 0 failed, 0 flaky → near-perfect score
        assert!(health.score.is_some_and(|s| s >= 80.0), "Expected score >= 80 for all-passing run, got {:?}", health.score);
        assert!(!health.label.is_empty());
    }

    #[test]
    fn query_health_no_data_returns_error() {
        let (core, _dir) = test_core();
        assert!(core.query_health().is_err());
    }

    #[test]
    fn query_flaky_returns_empty_for_stable() {
        let (core, _dir) = test_core();
        create_finished_run(&core, "test_a", status::PASSED, 100.0);

        let flaky = core.query_flaky().unwrap();
        assert!(flaky.is_empty());
    }

    #[test]
    fn query_flaky_returns_the_stored_file_path() {
        let (core, _dir) = test_core();
        for s in [status::PASSED, status::FAILED] {
            classify_run(&core, "main", "abc123", false, &[("src/login.test.ts", "login", s)]);
        }

        let flaky = core.query_flaky().unwrap();
        assert_eq!(flaky.len(), 1);
        assert_eq!(flaky[0].file_path, "src/login.test.ts");
    }

    #[test]
    fn query_slowest_returns_analysis() {
        let (core, _dir) = test_core();

        let run_id = core.start_run(default_metadata()).unwrap();
        for i in 1..=5 {
            core.record_test(
                &run_id,
                &TestEvent {
                    name: format!("test_{}", i),
                    status: status::PASSED.to_string(),
                    duration: i as f64 * 100.0,
                    file_path: Some("src/test.ts".to_string()),
                    error: None,
                    retry_count: None,
                    flaky: None,
                    suite: None,
                    line: None,
                    variant: None,
                    package: None,
                    error_stack: None,
                },
            )
            .unwrap();
        }
        let summary = RunSummary {
            total: 5,
            passed: 5,
            failed: 0,
            skipped: 0,
            duration: 1500.0,
        };
        core.end_run(&run_id, &summary).unwrap();

        let analysis = core.query_slowest(3).unwrap();
        assert_eq!(analysis.slowest_tests.len(), 3);
        assert_eq!(analysis.slowest_tests[0].duration_ms, 500.0);
    }

    #[test]
    fn query_slowest_no_data_returns_error() {
        let (core, _dir) = test_core();
        let err = core.query_slowest(10).unwrap_err();
        assert!(err.to_string().contains("No finished runs found"));
    }

    #[test]
    fn query_runs_lists_recent() {
        let (core, _dir) = test_core();
        create_finished_run(&core, "test_a", status::PASSED, 100.0);
        create_finished_run(&core, "test_b", status::PASSED, 200.0);

        let runs = core.query_runs(10).unwrap();
        assert_eq!(runs.len(), 2);
    }

    #[test]
    fn query_runs_empty_db() {
        let (core, _dir) = test_core();
        let runs = core.query_runs(10).unwrap();
        assert!(runs.is_empty());
    }

    #[test]
    fn query_history_finds_test() {
        let (core, _dir) = test_core();
        create_finished_run(&core, "auth > login", status::PASSED, 100.0);
        create_finished_run(&core, "auth > login", status::FAILED, 200.0);
        create_finished_run(&core, "auth > logout", status::PASSED, 50.0);

        let history = core.query_history("login", 50).unwrap();
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn query_history_no_match() {
        let (core, _dir) = test_core();
        create_finished_run(&core, "test_a", status::PASSED, 100.0);

        let history = core.query_history("nonexistent", 50).unwrap();
        assert!(history.is_empty());
    }

    #[test]
    fn query_failures_finds_by_name() {
        let (core, _dir) = test_core();
        create_finished_run(&core, "auth > login", status::FAILED, 100.0);
        create_finished_run(&core, "auth > logout", status::PASSED, 50.0);

        let failures = core.query_failures("login", 50).unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].name, "auth > login");
    }

    #[test]
    fn query_failures_no_match() {
        let (core, _dir) = test_core();
        create_finished_run(&core, "test_a", status::PASSED, 100.0);

        let failures = core.query_failures("anything", 50).unwrap();
        assert!(failures.is_empty());
    }

    // -----------------------------------------------------------------------
    // Comparison tests
    // -----------------------------------------------------------------------

    /// Helper to create a finished run on a specific branch with multiple tests.
    /// `compare_run` as `gaffer test` calls it: with the run's failures labelled first.
    fn compare(core: &GafferCore, run_id: &str, summary: &RunSummary, branch: &str) -> Option<ComparisonResult> {
        let events: Vec<TestEvent> = core.lock_db().unwrap().get_test_statuses_for_run(run_id).unwrap().into_iter()
            .map(|(file, name, status)| TestEvent {
                name, status, duration: 0.0, file_path: Some(file), error: None, retry_count: None,
                flaky: None, suite: None, line: None, variant: None, package: None, error_stack: None,
            })
            .collect();
        let classification = core.classify_failures(run_id, Some(branch), &events);
        core.compare_run(run_id, summary, branch, &classification).unwrap()
    }

    fn create_run_on_branch(
        core: &GafferCore,
        branch: &str,
        tests: &[(&str, &str, f64)],
    ) -> String {
        let run_id = core
            .start_run(RunMetadata {
                branch: Some(branch.to_string()),
                commit: Some("abc123".to_string()),
                ci_provider: None,
                framework: "vitest".to_string(),
                dirty: None,
            })
            .unwrap();

        let mut passed = 0i32;
        let mut failed = 0i32;
        for (name, test_status, duration) in tests {
            let error = if *test_status == status::FAILED {
                Some("assertion failed".to_string())
            } else {
                None
            };
            core.record_test(
                &run_id,
                &TestEvent {
                    name: name.to_string(),
                    status: test_status.to_string(),
                    duration: *duration,
                    file_path: Some("src/test.ts".to_string()),
                    error,
                    retry_count: None,
                    flaky: None,
                    suite: None,
                    line: None,
                    variant: None,
                    package: None,
                    error_stack: None,
                },
            )
            .unwrap();
            if *test_status == status::PASSED {
                passed += 1;
            } else if *test_status == status::FAILED {
                failed += 1;
            }
        }
        let total = tests.len() as i32;
        let duration: f64 = tests.iter().map(|(_, _, d)| d).sum();
        let summary = RunSummary {
            total,
            passed,
            failed,
            skipped: total - passed - failed,
            duration,
        };
        core.end_run(&run_id, &summary).unwrap();
        run_id
    }

    #[test]
    fn compare_run_returns_none_when_no_baseline() {
        let (core, _dir) = test_core();
        let run_id = create_run_on_branch(
            &core,
            "feat",
            &[("test_a", status::PASSED, 100.0)],
        );

        let summary = RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 100.0 };
        let result = compare(&core, &run_id, &summary, "main");
        assert!(result.is_none());
    }

    #[test]
    fn compare_run_detects_new_failures() {
        let (core, _dir) = test_core();
        // Baseline on main: test_a passes, test_b passes
        create_run_on_branch(
            &core,
            "main",
            &[
                ("test_a", status::PASSED, 100.0),
                ("test_b", status::PASSED, 100.0),
            ],
        );

        // Current run on feat: test_a fails, test_b passes
        let run_id = create_run_on_branch(
            &core,
            "feat",
            &[
                ("test_a", status::FAILED, 100.0),
                ("test_b", status::PASSED, 100.0),
            ],
        );

        let summary = RunSummary { total: 2, passed: 1, failed: 1, skipped: 0, duration: 200.0 };
        let result = compare(&core, &run_id, &summary, "main").unwrap();

        assert_eq!(result.new_failures, vec!["test_a"]);
        assert!(result.fixed.is_empty());
        assert!(result.pre_existing_failures.is_empty());
    }

    #[test]
    fn compare_run_detects_fixed_tests() {
        let (core, _dir) = test_core();
        // Baseline on main: test_a fails
        create_run_on_branch(
            &core,
            "main",
            &[("test_a", status::FAILED, 100.0)],
        );

        // Current: test_a passes
        let run_id = create_run_on_branch(
            &core,
            "feat",
            &[("test_a", status::PASSED, 100.0)],
        );

        let summary = RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 100.0 };
        let result = compare(&core, &run_id, &summary, "main").unwrap();

        assert!(result.new_failures.is_empty());
        assert_eq!(result.fixed, vec!["test_a"]);
        assert!(result.pre_existing_failures.is_empty());
    }

    #[test]
    fn compare_run_detects_pre_existing_failures() {
        let (core, _dir) = test_core();
        // Baseline: test_a fails
        create_run_on_branch(
            &core,
            "main",
            &[("test_a", status::FAILED, 100.0)],
        );

        // Current: test_a still fails
        let run_id = create_run_on_branch(
            &core,
            "feat",
            &[("test_a", status::FAILED, 100.0)],
        );

        let summary = RunSummary { total: 1, passed: 0, failed: 1, skipped: 0, duration: 100.0 };
        let result = compare(&core, &run_id, &summary, "main").unwrap();

        assert!(result.new_failures.is_empty());
        assert!(result.fixed.is_empty());
        assert_eq!(result.pre_existing_failures, vec!["test_a"]);
    }

    #[test]
    fn compare_run_computes_deltas() {
        let (core, _dir) = test_core();
        // Baseline: 10 tests, 8 passed, 2 failed, 1000ms
        create_run_on_branch(
            &core,
            "main",
            &[
                ("t1", status::PASSED, 100.0),
                ("t2", status::PASSED, 100.0),
                ("t3", status::PASSED, 100.0),
                ("t4", status::PASSED, 100.0),
                ("t5", status::PASSED, 100.0),
                ("t6", status::PASSED, 100.0),
                ("t7", status::PASSED, 100.0),
                ("t8", status::PASSED, 100.0),
                ("t9", status::FAILED, 100.0),
                ("t10", status::FAILED, 100.0),
            ],
        );

        // Current: 12 tests, 11 passed, 1 failed, 1500ms
        let run_id = create_run_on_branch(
            &core,
            "feat",
            &[
                ("t1", status::PASSED, 125.0),
                ("t2", status::PASSED, 125.0),
                ("t3", status::PASSED, 125.0),
                ("t4", status::PASSED, 125.0),
                ("t5", status::PASSED, 125.0),
                ("t6", status::PASSED, 125.0),
                ("t7", status::PASSED, 125.0),
                ("t8", status::PASSED, 125.0),
                ("t9", status::PASSED, 125.0),
                ("t10", status::FAILED, 125.0),
                ("t11", status::PASSED, 125.0),
                ("t12", status::PASSED, 125.0),
            ],
        );

        let summary = RunSummary { total: 12, passed: 11, failed: 1, skipped: 0, duration: 1500.0 };
        let result = compare(&core, &run_id, &summary, "main").unwrap();

        // Pass rate: current 11/12 = 91.67%, baseline 8/10 = 80% → delta = +11.67
        assert!((result.pass_rate_delta - 11.67).abs() < 0.1);
        // Duration: 1500 - 1000 = 500
        assert!((result.duration_delta - 500.0).abs() < 0.01);
        // Total: 12 - 10 = 2
        assert_eq!(result.total_delta, 2);
    }

    #[test]
    fn compare_run_same_branch_excludes_current() {
        let (core, _dir) = test_core();
        // First run on main
        create_run_on_branch(
            &core,
            "main",
            &[("test_a", status::PASSED, 100.0)],
        );

        // Second run also on main — should compare against first, not itself
        let run_id = create_run_on_branch(
            &core,
            "main",
            &[("test_a", status::FAILED, 100.0)],
        );

        let summary = RunSummary { total: 1, passed: 0, failed: 1, skipped: 0, duration: 100.0 };
        let result = compare(&core, &run_id, &summary, "main").unwrap();

        assert_eq!(result.new_failures, vec!["test_a"]);
    }

    #[test]
    fn compare_run_new_test_absent_from_baseline_is_new_failure() {
        let (core, _dir) = test_core();
        // Baseline: only test_a
        create_run_on_branch(&core, "main", &[("test_a", status::PASSED, 100.0)]);

        // Current: test_a passes, test_b (brand new) fails
        let run_id = create_run_on_branch(
            &core,
            "feat",
            &[
                ("test_a", status::PASSED, 100.0),
                ("test_b", status::FAILED, 100.0),
            ],
        );

        let summary = RunSummary { total: 2, passed: 1, failed: 1, skipped: 0, duration: 200.0 };
        let result = compare(&core, &run_id, &summary, "main").unwrap();

        assert_eq!(result.new_failures, vec!["test_b"]);
        assert!(result.fixed.is_empty());
        assert!(result.pre_existing_failures.is_empty());
    }

    #[test]
    fn compare_run_removed_test_not_in_fixed() {
        let (core, _dir) = test_core();
        // Baseline: test_a fails, test_b passes
        create_run_on_branch(
            &core,
            "main",
            &[
                ("test_a", status::FAILED, 100.0),
                ("test_b", status::PASSED, 100.0),
            ],
        );

        // Current: only test_b (test_a removed entirely)
        let run_id = create_run_on_branch(
            &core,
            "feat",
            &[("test_b", status::PASSED, 100.0)],
        );

        let summary = RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 100.0 };
        let result = compare(&core, &run_id, &summary, "main").unwrap();

        // test_a was failing on baseline but removed — should NOT appear in fixed
        assert!(result.new_failures.is_empty());
        assert!(result.fixed.is_empty());
        assert!(result.pre_existing_failures.is_empty());
    }

    #[test]
    fn compare_run_populates_baseline_fields() {
        let (core, _dir) = test_core();
        let baseline_run_id = create_run_on_branch(
            &core,
            "main",
            &[("test_a", status::PASSED, 100.0)],
        );

        let run_id = create_run_on_branch(
            &core,
            "feat",
            &[("test_a", status::PASSED, 100.0)],
        );

        let summary = RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 100.0 };
        let result = compare(&core, &run_id, &summary, "main").unwrap();

        assert_eq!(result.baseline_branch, "main");
        assert_eq!(result.baseline_run_id, baseline_run_id);
    }

    #[test]
    fn compare_run_skipped_test_not_classified_as_failure() {
        let (core, _dir) = test_core();
        // Baseline: test_a passes
        create_run_on_branch(&core, "main", &[("test_a", status::PASSED, 100.0)]);

        // Current: test_a is skipped
        let run_id = create_run_on_branch(
            &core,
            "feat",
            &[("test_a", status::SKIPPED, 0.0)],
        );

        let summary = RunSummary { total: 1, passed: 0, failed: 0, skipped: 1, duration: 0.0 };
        let result = compare(&core, &run_id, &summary, "main").unwrap();

        // Skipped is not failed — should not appear in any failure bucket
        assert!(result.new_failures.is_empty());
        assert!(result.fixed.is_empty());
        assert!(result.pre_existing_failures.is_empty());
    }

    #[test]
    fn compare_run_retry_uses_last_status() {
        let (core, _dir) = test_core();
        create_run_on_branch(&core, "main", &[("test_a", status::PASSED, 100.0)]);

        // Current: test_a fails first, then passes on retry (two records, same name)
        let meta = RunMetadata {
            branch: Some("feat".to_string()),
            commit: None,
            ci_provider: None,
            framework: "test".to_string(),
            dirty: None,
        };
        let run_id = core.start_run(meta).unwrap();
        // First attempt: failed
        core.record_test(&run_id, &TestEvent {
            name: "test_a".to_string(),
            status: status::FAILED.to_string(),
            duration: 100.0,
            file_path: Some("test.rs".to_string()),
            error: Some("timeout".to_string()),
            retry_count: Some(0),
            flaky: Some(false),
            suite: None,
            line: None,
            variant: None,
            package: None,
            error_stack: None,
        }).unwrap();
        // Retry: passed
        core.record_test(&run_id, &TestEvent {
            name: "test_a".to_string(),
            status: status::PASSED.to_string(),
            duration: 50.0,
            file_path: Some("test.rs".to_string()),
            error: None,
            retry_count: Some(1),
            flaky: Some(true),
            suite: None,
            line: None,
            variant: None,
            package: None,
            error_stack: None,
        }).unwrap();
        let run_summary = RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 150.0 };
        core.end_run(&run_id, &run_summary).unwrap();

        let result = compare(&core, &run_id, &run_summary, "main").unwrap();

        // Last status is PASSED — should not be a new failure
        assert!(result.new_failures.is_empty());
        assert!(result.fixed.is_empty());
    }

    // -----------------------------------------------------------------------
    // Classification tests
    // -----------------------------------------------------------------------

    /// Record one finished run of `(file, name, status)` tests; returns its id and events.
    fn classify_run(
        core: &GafferCore,
        branch: &str,
        commit: &str,
        dirty: bool,
        tests: &[(&str, &str, &str)],
    ) -> (String, Vec<TestEvent>) {
        let run_id = core
            .start_run(RunMetadata {
                branch: Some(branch.to_string()),
                commit: Some(commit.to_string()),
                dirty: Some(dirty),
                ..default_metadata()
            })
            .unwrap();
        let events: Vec<TestEvent> = tests
            .iter()
            .map(|(file, name, s)| TestEvent {
                name: name.to_string(),
                status: s.to_string(),
                duration: 10.0,
                file_path: Some(file.to_string()),
                error: (*s == status::FAILED).then(|| "boom".to_string()),
                retry_count: None,
                flaky: None,
                suite: None,
                line: None,
                variant: None,
                package: None,
                error_stack: None,
            })
            .collect();
        for e in &events {
            core.record_test(&run_id, e).unwrap();
        }
        let failed = events.iter().filter(|e| e.status == status::FAILED).count() as i32;
        let total = events.len() as i32;
        let summary = RunSummary { total, passed: total - failed, failed, skipped: 0, duration: 10.0 };
        core.end_run(&run_id, &summary).unwrap();
        (run_id, events)
    }

    fn labels(result: &ClassificationResult) -> Vec<(Option<String>, FailureClassification)> {
        result
            .classified_failures
            .iter()
            .map(|f| (f.file_path.clone(), f.classification.clone()))
            .collect()
    }

    fn core_with_server(api_url: &str) -> (GafferCore, TempDir) {
        let dir = TempDir::new().unwrap();
        let core = GafferCore::new(GafferConfig {
            token: Some("gfr_test".to_string()),
            api_url: Some(api_url.to_string()),
            project_root: dir.path().to_string_lossy().to_string(),
        })
        .unwrap();
        (core, dir)
    }

    fn synced(run_id: &str) -> SyncResult {
        SyncResult {
            synced: 1,
            failed: 0,
            dashboard_urls: Vec::new(),
            unmarked: 0,
            rate_limited: 0,
            unsaved: false,
            reports: vec![SyncedReport { run_id: run_id.into(), project_id: "prj_1".into(), project_name: None, report_id: "rpt_1".into() }],
        }
    }

    const RUN_TESTS: &[(&str, &str, &str)] = &[
        ("src/math.test.ts", "adds", status::FAILED),
        ("e2e/login.spec.ts", "logs in [chromium]", status::FAILED),
    ];

    #[test]
    fn label_failures_replaces_local_labels_with_the_servers_and_stores_them() {
        let base = sync::mock_server(vec![
            ("HTTP/1.1 404 Not Found", "{}".to_string()),
            ("HTTP/1.1 200 OK", sync::details_body(true)),
        ]);
        let (core, _dir) = core_with_server(&base);
        let (run_id, events) = classify_run(&core, "feat", "c1", false, RUN_TESTS);
        let mut result = core.classify_failures(&run_id, Some("main"), &events);

        core.label_failures(&run_id, Some(&synced(&run_id)), &mut result);

        assert_eq!(labels(&result), vec![
            (Some("src/math.test.ts".to_string()), FailureClassification::New),
            (Some("e2e/login.spec.ts".to_string()), FailureClassification::PreExisting),
        ]);
        let main = result.classified_failures[1].verdict();
        assert_eq!((main.label.as_str(), main.source.as_str()), ("failing_on_main", "server"));
        assert_eq!(main.failing_since.unwrap().commit_sha, "def4567890");

        let stored = core.query_failures("logs in", 10).unwrap();
        let verdict = stored[0].verdict.as_ref().unwrap();
        assert_eq!((verdict.label.as_str(), verdict.source.as_str()), ("failing_on_main", "server"));
        let json = serde_json::to_value(&stored[0]).unwrap();
        assert_eq!(json["label"], "failing_on_main");
        assert_eq!(json["failing_since"]["report_id"], "rpt_0");
    }

    #[test]
    fn label_failures_keeps_local_labels_without_a_server_report() {
        // An older server names no report, so nothing is fetched.
        let (core, _dir) = test_core();
        let (run_id, events) = classify_run(&core, "feat", "c1", false, RUN_TESTS);
        let mut result = core.classify_failures(&run_id, Some("main"), &events);
        let old_server = SyncResult { reports: Vec::new(), ..synced(&run_id) };

        core.label_failures(&run_id, Some(&old_server), &mut result);

        let verdict = result.classified_failures[0].verdict();
        assert_eq!((verdict.label.as_str(), verdict.source.as_str()), ("unknown", "local"));
        assert!(result.classified_failures.iter().all(|f| f.server_verdict.is_none()));
        let stored = core.query_failures("adds", 10).unwrap();
        assert_eq!(stored[0].verdict.as_ref().unwrap().source, "local");
    }

    #[test]
    fn label_failures_keeps_local_labels_when_the_server_label_is_null_or_missing() {
        // GAF-803: with no default-branch run the server labels nothing, yet the run is ready.
        let body = sync::details_body(false)
            .replacen(r#","failureLabel":null"#, "", 1)
            .replace(r#""verdictsReady":false"#, r#""verdictsReady":true"#);
        let base = sync::mock_server(vec![("HTTP/1.1 200 OK", body)]);
        let (core, _dir) = core_with_server(&base);
        let (run_id, events) = classify_run(&core, "feat", "c1", false, RUN_TESTS);
        let mut result = core.classify_failures(&run_id, Some("main"), &events);
        let local = labels(&result);

        core.label_failures(&run_id, Some(&synced(&run_id)), &mut result);

        assert_eq!(labels(&result), local);
        assert!(result.classified_failures.iter().all(|f| f.verdict().source == "local"));
    }

    #[test]
    fn apply_server_verdicts_keeps_the_local_label_for_an_unknown_server_label() {
        let (core, _dir) = test_core();
        let (run_id, events) = classify_run(&core, "feat", "c1", false, RUN_TESTS);
        let mut result = core.classify_failures(&run_id, Some("main"), &events);
        let mut verdicts = sync::ServerVerdicts::new();
        verdicts.insert(
            ("src/math.test.ts".to_string(), "adds".to_string()),
            Verdict { label: "quarantined".into(), source: "server".into(), failing_since: None, computed_at: None },
        );

        apply_server_verdicts(&mut result, &verdicts);

        assert_eq!(result.classified_failures[0].verdict().source, "local");
    }

    #[test]
    fn classify_fail_pass_fail_across_edits_is_new_not_flaky() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "base", false, &[("a.ts", "t", status::PASSED)]);
        // Edits between runs: each is a dirty tree on the same commit.
        classify_run(&core, "feat", "c1", true, &[("a.ts", "t", status::FAILED)]);
        classify_run(&core, "feat", "c1", true, &[("a.ts", "t", status::PASSED)]);
        let (run_id, events) = classify_run(&core, "feat", "c1", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::New)]);
    }

    #[test]
    fn classify_baseline_failure_beats_flaky_history() {
        let (core, _dir) = test_core();
        classify_run(&core, "feat", "c1", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "feat", "c1", false, &[("a.ts", "t", status::FAILED)]);
        classify_run(&core, "main", "base", false, &[("a.ts", "t", status::FAILED)]);
        let (run_id, events) = classify_run(&core, "feat", "c2", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::PreExisting)]);
    }

    #[test]
    fn classify_pass_and_fail_on_same_clean_commit_is_flaky() {
        let (core, _dir) = test_core();
        classify_run(&core, "feat", "c1", false, &[("a.ts", "t", status::PASSED)]);
        let (run_id, events) = classify_run(&core, "feat", "c1", false, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, None, &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::Flaky)]);
        assert!(result.classified_failures[0].flip_rate.is_some());
    }

    #[test]
    fn classify_flaky_on_the_default_branch_itself() {
        // CI on main: the previous run on main is the same clean code, so it is no baseline.
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        let (run_id, events) = classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::Flaky)]);
    }

    #[test]
    fn classify_dirty_failure_after_clean_pass_on_main_is_new() {
        // Local edits on main: the clean run of the same commit is a valid baseline.
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        let (run_id, events) = classify_run(&core, "main", "c1", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::New)]);
    }

    #[test]
    fn classify_rerun_of_a_dirty_failure_stays_new() {
        // GAF-1078: the first dirty run is not the baseline of the second.
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "main", "c1", true, &[("a.ts", "t", status::FAILED)]);
        let (run_id, events) = classify_run(&core, "main", "c1", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::New)]);
    }

    #[test]
    fn classify_failure_recorded_on_main_at_the_same_commit_is_pre_existing() {
        // GAF-1078: a branch whose HEAD is still main's commit.
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c0", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);
        let (run_id, events) = classify_run(&core, "feat", "c1", false, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::PreExisting)]);
    }

    #[test]
    fn classify_test_flaky_on_main_is_flaky_even_when_the_baseline_passed() {
        // GAF-1078: flaky on main's clean history, so not this change's to explain.
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);
        classify_run(&core, "main", "c2", false, &[("a.ts", "t", status::PASSED)]);
        let (run_id, events) = classify_run(&core, "feat", "c3", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::Flaky)]);
    }

    #[test]
    fn classify_test_flaky_only_on_a_branch_is_new_when_the_baseline_passed() {
        // GAF-782: switching on the agent's own branch does not excuse a regression.
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c0", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "feat", "c1", false, &[("a.ts", "t", status::PASSED)]);
        let (run_id, events) = classify_run(&core, "feat", "c1", false, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::New)]);
    }

    /// GAF-1104: main's last run stored the test under a doubled folder prefix; its failure is still old.
    #[test]
    fn classify_failure_stored_on_main_with_a_folder_prefix_is_pre_existing() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "core > core > tests::adds", status::FAILED)]);
        let (run_id, events) = classify_run(&core, "feat", "c2", true, &[("a.ts", "core > tests::adds", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::PreExisting)]);
    }

    /// GAF-1106: main stored a Gradle test without its project and a pytest module from inside its
    /// package; both failures are still old under the new names, and a test only named alike is not.
    #[test]
    fn classify_failure_stored_on_main_without_the_new_prefix_is_pre_existing() {
        let (core, _dir) = test_core();
        let old = [("Calc.java", "p.CalcTest > adds()", status::FAILED), ("alpha/tests/test_x.py", "tests.test_x > test_a", status::FAILED), ("b.py", "adds", status::FAILED)];
        classify_run(&core, "main", "c1", false, &old);
        let new = [("Calc.java", "alpha > p.CalcTest > adds()", status::FAILED), ("alpha/tests/test_x.py", "alpha.tests.test_x > test_a", status::FAILED), ("b.py", "x > y > adds", status::FAILED)];
        let (run_id, events) = classify_run(&core, "feat", "c2", true, &new);

        let mut result = labels(&core.classify_failures(&run_id, Some("main"), &events));
        result.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(result, vec![
            (Some("Calc.java".to_string()), FailureClassification::PreExisting),
            (Some("alpha/tests/test_x.py".to_string()), FailureClassification::PreExisting),
            (Some("b.py".to_string()), FailureClassification::New),
        ]);
    }

    /// GAF-1094: a test added on the branch that fails is the branch's to explain.
    #[test]
    fn classify_test_missing_from_a_full_baseline_is_new() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "base", false, &[("a.ts", "other", status::PASSED)]);
        let (run_id, events) = classify_run(&core, "feat", "c1", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::New)]);
    }

    /// An `--affected` baseline ran part of the suite: a test missing from it says nothing.
    #[test]
    fn classify_test_missing_from_an_affected_baseline_is_unknown() {
        let (core, _dir) = test_core();
        let (base, _) = classify_run(&core, "main", "base", false, &[("a.ts", "other", status::PASSED)]);
        core.mark_affected(&base).unwrap();
        let (run_id, events) = classify_run(&core, "feat", "c1", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::Unknown)]);
    }

    /// GAF-736: a vitest JUnit name reaches the Unclassified list decoded, with its file.
    #[test]
    fn unclassified_failure_from_vitest_junit_has_decoded_name_and_file() {
        let (core, _dir) = test_core();
        let xml = r#"<testsuites><testsuite name="tests/sec.spec.ts">
            <testcase classname="tests/sec.spec.ts" name="toAbsoluteCallbackURL &gt; makes a path absolute"><failure message="x"/></testcase>
        </testsuite></testsuites>"#;
        let events = parsers::parse_report(std::path::Path::new("junit.xml"), xml).unwrap().tests;

        let result = core.classify_failures("run", None, &events);

        let f = &result.classified_failures[0];
        assert_eq!(f.classification, FailureClassification::Unknown);
        assert_eq!(f.name, "tests/sec.spec.ts > toAbsoluteCallbackURL > makes a path absolute");
        assert_eq!(f.file_path.as_deref(), Some("tests/sec.spec.ts"));
    }

    #[test]
    fn classify_same_name_in_different_files_separately() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "base", false, &[("a.ts", "t", status::PASSED), ("b.ts", "t", status::FAILED)]);
        let (run_id, events) = classify_run(
            &core, "feat", "c1", true,
            &[("a.ts", "t", status::FAILED), ("b.ts", "t", status::FAILED)],
        );

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(
            labels(&result),
            vec![
                (Some("a.ts".to_string()), FailureClassification::New),
                (Some("b.ts".to_string()), FailureClassification::PreExisting),
            ]
        );
    }

    /// GAF-1094 AC1: on the default branch, runs of the current commit are the same code.
    #[test]
    fn classify_committed_failure_on_main_stays_new_on_rerun() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c0", false, &[("a.ts", "t", status::PASSED)]);
        let (first, events) = classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);
        assert_eq!(labels(&core.classify_failures(&first, Some("main"), &events))[0].1, FailureClassification::New);

        let (rerun, events) = classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);
        assert_eq!(labels(&core.classify_failures(&rerun, Some("main"), &events))[0].1, FailureClassification::New);
    }

    /// GAF-1094 AC2: `gaffer test -- true` between runs reads no tests and is no baseline.
    #[test]
    fn classify_skips_a_run_that_read_no_tests_as_baseline() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "main", "c1", false, &[]);
        let (run_id, events) = classify_run(&core, "main", "c1", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::New)]);
    }

    /// GAF-1094 AC3: flaky on main wins over a failed baseline.
    #[test]
    fn classify_test_flaky_on_main_is_flaky_when_the_baseline_failed() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);
        classify_run(&core, "main", "c2", false, &[("a.ts", "t", status::FAILED)]);
        let (run_id, events) = classify_run(&core, "feat", "c3", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result), vec![(Some("a.ts".to_string()), FailureClassification::Flaky)]);
    }

    /// GAF-1094 AC3: `--compare` lists as NEW only what the failure labels call New.
    #[test]
    fn compare_does_not_list_a_test_flaky_on_main_as_new() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);
        classify_run(&core, "main", "c2", false, &[("a.ts", "t", status::PASSED)]);
        let (run_id, events) = classify_run(&core, "feat", "c3", true, &[("a.ts", "t", status::FAILED)]);
        let classification = core.classify_failures(&run_id, Some("main"), &events);
        let summary = RunSummary { total: 1, passed: 0, failed: 1, skipped: 0, duration: 10.0 };

        let comparison = core.compare_run(&run_id, &summary, "main", &classification).unwrap().unwrap();
        assert_eq!(labels(&classification)[0].1, FailureClassification::Flaky);
        assert!(comparison.new_failures.is_empty());
    }

    fn run_one_passing_test(core: &GafferCore, file: &str, name: &str, affected: bool) -> HealthScore {
        let run_id = core.start_run(RunMetadata { branch: Some("main".into()), commit: Some("c1".into()), dirty: Some(false), ..default_metadata() }).unwrap();
        let event = TestEvent { name: name.into(), status: status::PASSED.into(), duration: 1.0, file_path: Some(file.into()), error: None, retry_count: None, flaky: None, suite: None, line: None, variant: None, package: None, error_stack: None };
        core.record_test(&run_id, &event).unwrap();
        if affected {
            core.mark_affected(&run_id).unwrap();
        }
        core.end_run(&run_id, &RunSummary { total: 1, passed: 1, failed: 0, skipped: 0, duration: 1.0 }).unwrap().health.unwrap()
    }

    /// GAF-1094 AC5: a run of one package is not charged for another package's flaky test,
    /// and an `--affected` run shows no trend.
    #[test]
    fn health_counts_only_flaky_tests_in_this_run() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a/x.ts", "t", status::PASSED), ("b/y.ts", "u", status::PASSED)]);
        classify_run(&core, "main", "c1", false, &[("a/x.ts", "t", status::FAILED), ("b/y.ts", "u", status::PASSED)]);
        let before = core.query_health().unwrap().score;

        let affected = run_one_passing_test(&core, "b/y.ts", "u", true);
        assert_eq!((affected.score, affected.previous_score), (Some(95.0), None));
        assert_eq!(core.query_health().unwrap().score, before);

        // GAF-1100 AC3: one test of a two-test suite is a partial run, so it shows no trend
        // and does not replace the project's score.
        let plain = run_one_passing_test(&core, "b/y.ts", "u", false);
        assert_eq!((plain.score, plain.previous_score), (affected.score, None));
        assert_eq!(core.query_health().unwrap().score, before);
    }

    const TINY2: &[(&str, &str, &str)] = &[("tests/test_lib.py", "test_add", status::PASSED), ("tests/test_lib.py", "test_add_bad", status::FAILED)];

    /// GAF-1100 AC1: a single-test run on main is no baseline for the tests it left out.
    #[test]
    fn classify_test_missing_from_a_partial_baseline_uses_an_earlier_run() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, TINY2);
        classify_run(&core, "main", "c2", false, TINY2);
        classify_run(&core, "main", "c2", false, &TINY2[..1]);
        let (run_id, events) = classify_run(&core, "h", "c3", false, TINY2);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result)[0].1, FailureClassification::PreExisting);
    }

    /// GAF-1100 AC1: a whole-suite run on main that lacks the test still makes it New.
    #[test]
    fn classify_test_missing_from_every_baseline_run_is_new_once_a_whole_run_lacks_it() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &TINY2[..1]);
        classify_run(&core, "main", "c2", false, &TINY2[..1]);
        let (run_id, events) = classify_run(&core, "h", "c3", false, TINY2);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result)[0].1, FailureClassification::New);
    }

    /// GAF-1100 AC2: twenty branch runs since main's flaky runs do not hide them.
    #[test]
    fn classify_test_flaky_on_main_stays_flaky_after_many_branch_runs() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);
        classify_run(&core, "main", "c2", false, &[("a.ts", "t", status::PASSED)]);
        for _ in 0..20 {
            classify_run(&core, "feat", "c3", true, &[("a.ts", "t", status::PASSED)]);
        }
        let (run_id, events) = classify_run(&core, "feat", "c3", true, &[("a.ts", "t", status::FAILED)]);

        let result = core.classify_failures(&run_id, Some("main"), &events);
        assert_eq!(labels(&result)[0].1, FailureClassification::Flaky);
    }

    /// GAF-1100 AC5: a pass of a test flaky on main is not a fix, and FIX lines carry the file.
    #[test]
    fn compare_does_not_list_a_test_flaky_on_main_as_fixed() {
        let (core, _dir) = test_core();
        let tests = |flaky: &'static str| [("a.ts", "t", flaky), ("b.ts", "u", status::FAILED)];
        classify_run(&core, "main", "c1", false, &tests(status::PASSED));
        classify_run(&core, "main", "c1", false, &tests(status::FAILED));
        let (run_id, _) = classify_run(&core, "feat", "c2", false, &[("a.ts", "t", status::PASSED), ("b.ts", "u", status::PASSED)]);
        let summary = RunSummary { total: 2, passed: 2, failed: 0, skipped: 0, duration: 10.0 };

        let comparison = compare(&core, &run_id, &summary, "main").unwrap();
        assert_eq!(comparison.fixed, vec!["u".to_string()]);
        assert_eq!(comparison.fixed_tests, vec![("b.ts".to_string(), "u".to_string())]);
    }

    /// GAF-1100 AC4: the run's intelligence says which flaky tests it ran.
    #[test]
    fn intelligence_marks_flaky_tests_this_run_did_not_run() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::FAILED)]);
        let (run_id, _) = classify_run(&core, "main", "c1", false, &[("b.ts", "u", status::PASSED)]);

        let flaky = core.get_test_intelligence(Some(&run_id)).unwrap().flaky_tests;
        assert_eq!(flaky.iter().map(|f| f.in_run).collect::<Vec<_>>(), vec![Some(false)]);
        assert_eq!(serde_json::to_value(&flaky[0]).unwrap()["in_run"], false);
    }

    /// GAF-1100 AC6: an interrupted run is listed, marked, and never a baseline.
    #[test]
    fn interrupted_run_is_listed_and_is_no_baseline() {
        let (core, _dir) = test_core();
        classify_run(&core, "main", "c1", false, &[("a.ts", "t", status::PASSED)]);
        let stopped = core.start_run(RunMetadata { branch: Some("main".into()), commit: Some("c2".into()), dirty: Some(false), ..default_metadata() }).unwrap();
        core.record_test(&stopped, &TestEvent { name: "t".into(), status: status::FAILED.into(), duration: 1.0, file_path: Some("a.ts".into()), error: None, retry_count: None, flaky: None, suite: None, line: None, variant: None, package: None, error_stack: None }).unwrap();
        core.interrupt_run(&stopped).unwrap();

        let runs = core.query_runs(10).unwrap();
        assert_eq!((runs[0].id.as_str(), runs[0].status.as_str()), (stopped.as_str(), "interrupted"));
        let (run_id, events) = classify_run(&core, "feat", "c3", false, &[("a.ts", "t", status::FAILED)]);
        assert_eq!(labels(&core.classify_failures(&run_id, Some("main"), &events))[0].1, FailureClassification::New);
    }
}
