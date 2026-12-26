//! `gaffer test -- <cmd>` — spawn child process, parse artifacts, store, analyze, sync.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use gaffer_core::parsers;
use gaffer_core::error::GafferError;
use gaffer_core::types::{AffectedCommand, CiContext, CoverageSummary, GafferConfig, RunMetadata, RunReport, RunSummary, SyncResult, TestEvent, status};
use gaffer_core::GafferCore;

use crate::commands::{affected_tests, selection_audit};
use crate::config::{Config, ConfigSource, NOT_LINKED};
use crate::discovery;
use crate::framework;
use crate::git;
use crate::output::{json, summary};
use crate::{FailOn, OutputFormat};

/// Returns true if GAFFER_DEBUG=1 (or any truthy value) is set.
fn is_debug() -> bool {
    std::env::var("GAFFER_DEBUG").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Print a debug timing message (only when GAFFER_DEBUG is set).
macro_rules! debug_timing {
    ($($arg:tt)*) => {
        if is_debug() {
            eprintln!($($arg)*);
        }
    };
}

/// End the run as failed on an early-return path, so it never stays `running`.
/// Best-effort: the caller is already returning the error that matters.
fn fail_run(core: &GafferCore, run_id: &str) {
    if let Err(e) = core.fail_run(run_id) {
        eprintln!("[gaffer] Warning: could not mark run as failed: {}", e);
    }
}

fn interrupt_run(core: &GafferCore, run_id: &str) {
    match core.interrupt_run(run_id) {
        Ok(()) => eprintln!("[gaffer] Interrupted: run recorded as interrupted"),
        Err(e) => eprintln!("[gaffer] Warning: could not mark run as interrupted: {}", e),
    }
}

/// Start the run in `core`. Returns the run id.
fn start_run(core: &GafferCore, metadata: &RunMetadata, affected: bool) -> Result<String, GafferError> {
    let run_id = core.start_run(metadata.clone())?;
    if affected {
        core.mark_affected(&run_id)?;
    }
    Ok(run_id)
}

/// Start the run in memory after the store failed with `error`, so the tests still run, count and
/// upload (GAF-1131).
fn start_unsaved_run(config: GafferConfig, metadata: &RunMetadata, affected: bool, error: &GafferError) -> Result<(Arc<GafferCore>, String)> {
    eprintln!("[gaffer] Warning: the results of this run are not saved to the local history: {error}");
    let core = GafferCore::in_memory(config)?;
    let run_id = start_run(&core, metadata, affected)?;
    Ok((Arc::new(core), run_id))
}

/// What a finished run writes to the store.
struct Results<'a> {
    framework: &'a str,
    tests: &'a [TestEvent],
    /// Content and file name.
    coverage: Option<&'a (String, String)>,
    summary: RunSummary,
    ci: CiContext,
}

/// Write `results` and end the run. Stops at the first store error: each one can wait
/// seconds for a lock. A test or coverage value SQLite rejects costs only itself. The other calls
/// write no value from a report, and there is no summary without `end_run_with_ci`, so any error
/// of theirs is returned.
fn record_run(core: &GafferCore, run_id: &str, results: &Results) -> Result<(RunReport, Option<CoverageSummary>), GafferError> {
    if results.framework != "unknown" {
        core.update_framework(run_id, results.framework)?;
    }

    let record_start = std::time::Instant::now();
    for test in results.tests {
        match core.record_test(run_id, test) {
            Err(e) if e.is_store_failure() => return Err(e),
            Err(e) => eprintln!("[gaffer] Warning: failed to record test: {}", e),
            Ok(()) => {}
        }
    }
    debug_timing!("[gaffer] Record tests: {} inserts in {:.1}ms", results.tests.len(), record_start.elapsed().as_secs_f64() * 1000.0);

    let mut coverage = None;
    if let Some((content, filename)) = results.coverage {
        let cov_start = std::time::Instant::now();
        match core.record_coverage(run_id, content, filename) {
            Ok(cov) => coverage = Some(cov),
            Err(e) if e.is_store_failure() => return Err(e),
            Err(e) => eprintln!("[gaffer] Warning: failed to parse coverage: {}", e),
        }
        debug_timing!("[gaffer] Coverage: {:.1}ms", cov_start.elapsed().as_secs_f64() * 1000.0);
    }

    let end_run_start = std::time::Instant::now();
    let report = core.end_run_with_ci(run_id, &results.summary, results.ci.clone())?;
    debug_timing!("[gaffer] End run (finalize + intelligence + payload): {:.1}ms", end_run_start.elapsed().as_secs_f64() * 1000.0);
    Ok((report, coverage))
}

/// `child_code` while a child runs; the Ctrl-C handler exits gaffer only outside that window.
const CHILD_RUNNING: i32 = i32::MIN;

/// Run the test commands as one run: spawn each child in turn, parse reports, store, analyze,
/// print, sync. With `affected_root` (`--affected`), each command runs in `<affected_root>/<cwd>`
/// after a stderr line naming it, and the run's framework is the first command's; otherwise
/// only `argv` is used and the child runs in gaffer's own working directory. `picked` names the
/// files `--affected` changed and the test files it selected; `None` when that list is not whole.
#[allow(clippy::too_many_arguments)]
pub fn run(config: &Config, commands: &[AffectedCommand], affected_root: Option<&Path>, picked: Option<&[String]>, explicit_reports: &[String], format: &OutputFormat, show_errors: bool, compare: Option<&str>, fail_on: Option<&FailOn>, shard: Option<String>) -> Result<i32> {
    let Some(first) = commands.first() else {
        anyhow::bail!("No command provided. Usage: gaffer test -- <command>");
    };
    // Reports are looked for where each command ran, then up to `top` (see `written_reports`).
    let top = canonical(&git::repo_root(&config.project_root));
    let here = reports_dir(&first.argv, canonical(&std::env::current_dir().unwrap_or_else(|_| config.project_root.clone())));
    let run_dir = |c: &AffectedCommand| affected_root.map_or_else(|| here.clone(), |root| reports_dir(&c.argv, canonical(&root.join(&c.cwd))));
    let since = std::time::SystemTime::now();
    // Taken before the run starts, so a run waiting here is not left `running` by a Ctrl-C.
    let lock = config.db_path.parent().and_then(|store| discovery::RunLock::acquire(store, affected_root.unwrap_or(&here), if affected_root.is_some() { &[] } else { &first.argv }));
    // Runs already going are listed now: one can end before this run reads its reports.
    let mut others: Vec<discovery::OtherRun> = lock.as_ref().map(|l| l.others(since)).unwrap_or_default();
    // 1. Detect git metadata
    let branch = git::detect_branch();
    let commit = git::detect_commit();
    let ci_provider = git::detect_ci_provider();
    let mut ci = git::detect_ci_context(ci_provider.as_deref(), shard);
    let dirty = git::detect_dirty();
    // Not known clean, so flaky detection leaves it out (db::get_historical_test_results).
    let tree_unknown = commit.is_some() && dirty.is_none();

    // 2. Initialize gaffer-core
    let core_config = || GafferConfig {
        token: config.token.clone(),
        api_url: config.api_url.clone(),
        project_root: config.project_root.to_string_lossy().to_string(),
    };

    // 3. Create test run
    let metadata = RunMetadata {
        branch,
        commit,
        ci_provider,
        framework: "cli".to_string(),
        dirty,
    };
    let affected = affected_root.is_some();
    let opened = GafferCore::open(core_config(), &config.db_path)
        .and_then(|core| start_run(&core, &metadata, affected).map(|run_id| (Arc::new(core), run_id)));
    let saved = opened.is_ok();
    let (core, run_id) = opened.or_else(|e| start_unsaved_run(core_config(), &metadata, affected, &e))?;

    // 4. Spawn child process
    // In JSON mode, redirect child stdout to stderr so only gaffer's JSON goes to stdout.
    let json_mode = matches!(format, OutputFormat::Json);
    let globs: Vec<String> = if explicit_reports.is_empty() { config.report_patterns.clone() } else { explicit_reports.iter().filter(|r| is_glob(r)).cloned().collect() };
    // The window alone can't tell a report written just before the run from one the run wrote, so compare with what was there.
    let snapshot_start = std::time::Instant::now();
    // `written_reports` searches no higher than `here` when `here` is outside `top`.
    let snap_root = if here.starts_with(&top) { top.clone() } else { here.clone() };
    let mut seen = discovery::snapshot_reports(&snap_root, &globs);
    debug_timing!("[gaffer] Snapshot: {} report files in {:.1}ms", seen.len(), snapshot_start.elapsed().as_secs_f64() * 1000.0);
    // Linux stamps mtimes from a coarse clock up to one tick behind now(), so a report written at once can predate it.
    let run_start = std::time::SystemTime::now() - std::time::Duration::from_millis(100);
    // A first signal only waits for the child, so the runner can shut down cleanly; a second
    // one, or any after the child ended, exits gaffer, recording the run as interrupted unless a
    // sync holds the database (then the stale-run sweep ends it).
    // The handler runs on its own thread, so the child can die of the same Ctrl-C before it.
    let interrupted = Arc::new(AtomicBool::new(false));
    let child_code = Arc::new(AtomicI32::new(CHILD_RUNNING));
    let (flag, code, handler_core, handler_run_id) = (Arc::clone(&interrupted), Arc::clone(&child_code), Arc::clone(&core), run_id.clone());
    if let Err(e) = ctrlc::set_handler(move || {
        let code = code.load(Ordering::SeqCst);
        if flag.swap(true, Ordering::SeqCst) || code != CHILD_RUNNING {
            if saved && handler_core.try_interrupt_run(&handler_run_id) {
                eprintln!("[gaffer] Interrupted: run recorded as interrupted");
            }
            selection_audit::stop();
            // Pass on 128 + signal when the child died of this signal, as the main path does.
            std::process::exit(if code > 128 { code } else { 130 });
        }
    }) {
        eprintln!("[gaffer] Warning: could not install the Ctrl-C handler: {}", e);
    }
    let audit = affected_root.is_none().then(|| selection_audit::start(&top));
    let start = std::time::Instant::now();
    // Read each command's reports before the next one runs: commands can share a report path,
    // such as nextest's `target/nextest/<profile>/junit.xml` in a Cargo workspace (GAF-1077).
    let mut reports: Vec<(PathBuf, String)> = Vec::new();
    // Commands gaffer built that ran and wrote no test report: their results are missing.
    let mut missing: Vec<String> = Vec::new();
    // The folder of another run that held a report this run read more closely than this run's own folder.
    let mut mixed: Option<PathBuf> = None;
    // Reports found by the fallback search from `top`, with the folder their command ran in (GAF-1103).
    let mut command_dirs: std::collections::HashMap<PathBuf, PathBuf> = std::collections::HashMap::new();
    let mut collect = |command: &AffectedCommand| {
        if globs.is_empty() {
            return;
        }
        let dir = run_dir(command);
        let (searched, mut written) = written_reports(&dir, &top, &globs, run_start, &seen);
        others.extend(lock.iter().flat_map(|l| l.others(since)));
        let mut unsure = false;
        if searched != dir {
            // Read from above this run's folder, where any other run may have written too (GAF-1105).
            if let Some(lock) = lock.as_ref().filter(|_| !others.is_empty()) {
                (written, unsure) = own_reports(written, &dir, &top, &command.argv, &others, lock);
            }
            written = command_reports(written);
        }
        if mixed.is_none() {
            mixed = written.iter().find_map(|(report, _)| other_run_holding(report, &dir, &others));
        }
        if searched != dir {
            mixed = mixed.take().or_else(|| others.first().filter(|_| unsure).map(|o| o.dir.clone()));
            command_dirs.extend(written.iter().map(|(report, _)| (report.clone(), dir.clone())));
        }
        if affected_root.is_some() && !command.framework.is_empty() && !written.iter().any(|(p, c)| is_test_report(p, c)) {
            eprintln!("[gaffer] Warning: {} in {} ran but wrote no report gaffer reads, so its results are missing.", command.framework, command.cwd);
            missing.push(format!("{} in {}", command.framework, command.cwd));
        }
        reports.extend(written);
        seen = discovery::snapshot_reports(&snap_root, &globs);
    };
    let (exit_code, was_interrupted) = spawn_all(commands, affected_root, json_mode, &interrupted, &child_code, &mut collect)
        .inspect_err(|_| fail_run(&core, &run_id))?;
    let duration_ms = start.elapsed().as_millis() as f64;

    if was_interrupted {
        if saved {
            interrupt_run(&core, &run_id);
        }
        return Ok(exit_code);
    }

    // 5. Discover report files (only files written during this run)
    // When --report is passed with literal file paths (not globs), resolve them directly.
    // Otherwise, use glob-based discovery with freshness filtering.
    let post_test_start = std::time::Instant::now();
    reports.extend(resolve_literal_reports(explicit_reports, &config.project_root).into_iter().filter_map(read_report));
    let report_files: Vec<PathBuf> = reports.iter().map(|(path, _)| path.clone()).collect();
    debug_timing!("[gaffer] Discovery: {} files in {:.1}ms", report_files.len(), post_test_start.elapsed().as_secs_f64() * 1000.0);
    let short = commands.iter().find_map(|c| {
        projects_without_report(&c.argv, &run_dir(c), &seen, &report_files).map(|(build, projects)| (c, build, projects))
    });
    let partial = short.filter(|_| !report_files.is_empty());
    if report_files.is_empty() && matches!(format, OutputFormat::Human) {
        if let Some((gradle, Build::Gradle, _)) = short {
            eprintln!(
                "\n[gaffer] Gradle skipped the tests: they were UP-TO-DATE, so no report is new and gaffer read no results. \
                 Rerun them with --rerun-tasks: gaffer test -- {} --rerun-tasks",
                gradle.argv.join(" ")
            );
            // Recorded like a run whose tests never ran, so it is not a run that delivered no test data.
            fail_run(&core, &run_id);
            return Ok(exit_code);
        }
    }

    // 6. Parse reports: separate test reports from coverage files
    let parse_start = std::time::Instant::now();
    let mut all_tests: Vec<TestEvent> = Vec::new();
    // A trailing command run as the `--affected` fallback names no framework; take the report's.
    let mut framework = if affected_root.is_some() && !first.framework.is_empty() { first.framework.clone() } else { "unknown".to_string() };
    let mut coverage_file: Option<(String, String)> = None; // (content, filename)
    let mut recognized_files = 0;
    let mut parse_failures: Vec<String> = Vec::new();
    let repo_root = git::repo_root(&config.project_root);
    let mut test_reports: Vec<(PathBuf, Option<String>, parsers::ParsedReport)> = Vec::new();
    // Reports Jest or Vitest wrote: a run at the root collects the tests of the example projects below it too.
    let mut jest_reports: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for (path, content) in reports {
        let path = &path;
        let result_type = parsers::detect_result_type(path, &content);

        match result_type {
            Some(parsers::ResultType::Coverage) => {
                let filename = path.file_name().and_then(|f| f.to_str()).unwrap_or("coverage").to_string();
                if coverage_file.is_some() {
                    eprintln!(
                        "[gaffer] Warning: multiple coverage files found. Using '{}', ignoring previous. \
                         To use a specific file, pass --report <path>.",
                        path.display()
                    );
                }
                coverage_file = Some((content, filename));
                recognized_files += 1;
            }
            Some(parsers::ResultType::TestReport) => {
                match parsers::parse_report(path, &content) {
                    Ok(report) => {
                        if ci.shard.is_none() && report.framework == "playwright" {
                            ci.shard = playwright_shard(&content);
                        }
                        if matches!(report.framework.as_str(), "jest" | "vitest") || [r#"name="jest tests""#, r#"name="vitest tests""#].iter().any(|n| content.contains(n)) {
                            jest_reports.insert(path.clone());
                        }
                        let package = test_package(path, &content, command_dirs.get(path).map(PathBuf::as_path), &top, &repo_root);
                        test_reports.push((path.clone(), package, report));
                        recognized_files += 1;
                    }
                    Err(e) => parse_failures.push(format!("{}: {}", path.display(), e)),
                }
            }
            Some(parsers::ResultType::Mutation) => {
                recognized_files += 1;
                // Mutation reports are not recorded locally; `gaffer upload` sends the
                // file unchanged and the dashboard parses it.
                eprintln!(
                    "[gaffer] {} is a mutation report. It is not processed by `gaffer test`; \
                     upload it with `gaffer upload` and the dashboard parses it.",
                    path.display()
                );
            }
            Some(parsers::ResultType::Findings) => {
                recognized_files += 1;
                // SARIF findings are handled like mutation reports: uploaded unchanged.
                eprintln!(
                    "[gaffer] {} is a SARIF findings report. It is not processed by `gaffer test`; \
                     upload it with `gaffer upload` and the dashboard parses it.",
                    path.display()
                );
            }
            None => {
                debug_timing!("[gaffer] Skipping unrecognized file: {}", path.display());
            }
        }
    }
    let read_test_report = !test_reports.is_empty();
    let submodules = affected_tests::submodule_paths(&top);
    let mut skipped_projects: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    // Left out of the counts, but still listed as failures: they can be why the runner exited non-zero.
    let mut left_out_failures: Vec<TestEvent> = Vec::new();
    for (path, package, report) in without_junit_copies(test_reports) {
        if framework == "unknown" {
            framework = report.framework.clone();
        }
        let mut tests: Vec<TestEvent> = report.tests.into_iter().map(|t| root_relative(with_python_file(t, package.as_deref(), &repo_root), package.as_deref(), &repo_root)).collect();
        if jest_reports.contains(&path) {
            let dir = command_dirs.get(&path).map_or(affected_root.unwrap_or(&here), PathBuf::as_path);
            let asked_for = |project: &str| {
                let at = top.join(project);
                path.starts_with(&at) || dir.starts_with(&at) || picked.is_none_or(|files| files.iter().any(|f| Path::new(f).starts_with(project)))
                    || commands.iter().any(|c| names_project(&c.argv, project, &top, dir, &submodules))
            };
            tests.retain(|t| match t.file_path.as_deref().and_then(|f| skipped_project(f, &top, &submodules)).filter(|p| !asked_for(p)) {
                Some(project) => {
                    *skipped_projects.entry(project).or_default() += 1;
                    if t.status == status::FAILED {
                        left_out_failures.push(t.clone());
                    }
                    false
                }
                None => true,
            });
        }
        all_tests.extend(tests);
    }
    debug_timing!("[gaffer] Parse: {} tests from {} files in {:.1}ms", all_tests.len(), report_files.len(), parse_start.elapsed().as_secs_f64() * 1000.0);

    // 10. Collect failures (always needed for JSON; used by --show-errors for human output)
    let mut failures: Vec<&TestEvent> = all_tests.iter().filter(|t| t.status == status::FAILED).collect();
    let failed = failures.len() as i32;
    failures.extend(&left_out_failures);

    let context_files: Vec<PathBuf> = if show_errors && !failures.is_empty() {
        discovery::discover_context_files(&config.project_root, run_start, &report_files)
    } else {
        Vec::new()
    };

    // 11. Build summary, record the run and finalize
    let passed = all_tests.iter().filter(|t| t.status == status::PASSED).count() as i32;
    let skipped = all_tests.len() as i32 - passed - failed;
    let run_summary = RunSummary {
        total: all_tests.len() as i32,
        passed,
        failed,
        skipped,
        duration: duration_ms,
    };

    let results = Results { framework: &framework, tests: &all_tests, coverage: coverage_file.as_ref(), summary: run_summary, ci };
    // The saved half of a run that fails here stays `running` until the stale-run sweep.
    let (core, run_id, saved, (report, coverage_summary)) = match record_run(&core, &run_id, &results) {
        Ok(recorded) => (core, run_id, saved, recorded),
        Err(e) => {
            let (core, run_id) = start_unsaved_run(core_config(), &metadata, affected, &e)?;
            let recorded = record_run(&core, &run_id, &results)?;
            (core, run_id, false, recorded)
        }
    };

    let sync_result = match core.sync() {
        Ok(result) => Some(SyncResult { unsaved: !saved, ..result }),
        Err(e) => {
            eprintln!("[gaffer] Warning: sync failed: {}", e);
            None
        }
    };

    // 13. Classify failures against baseline branch
    let classify_start = std::time::Instant::now();
    let baseline_branch = compare
        .map(|s| s.to_string())
        .or_else(git::detect_default_branch);
    let classified = if left_out_failures.is_empty() {
        std::borrow::Cow::Borrowed(&all_tests[..])
    } else {
        std::borrow::Cow::Owned(all_tests.iter().chain(&left_out_failures).cloned().collect())
    };
    let mut classification = core.classify_failures(
        &run_id,
        baseline_branch.as_deref(),
        &classified,
    );
    debug_timing!("[gaffer] Classification: {:.1}ms", classify_start.elapsed().as_secs_f64() * 1000.0);
    if tree_unknown && failed > 0 {
        eprintln!("[gaffer] Warning: flaky detection skips this run: git could not tell whether the working tree had uncommitted changes.");
    }
    // Timed apart: this waits on the server for up to 20 s.
    let label_start = std::time::Instant::now();
    core.label_failures(&run_id, sync_result.as_ref(), &mut classification);
    debug_timing!("[gaffer] Server labels: {:.1}ms", label_start.elapsed().as_secs_f64() * 1000.0);

    let audit_start = std::time::Instant::now();
    let selection_audit = audit
        .filter(|_| !classified.is_empty())
        .and_then(|a| a.record(&core, &run_id, &classified, &classification, report.intelligence.as_ref()));
    debug_timing!("[gaffer] Selection audit: {:.1}ms", audit_start.elapsed().as_secs_f64() * 1000.0);

    // 14. Compare against baseline branch if --compare is set, reading the failure labels.
    // Comparison is non-critical — the user's test results, sync, and exit code are all
    // independent. All error paths degrade to a warning + skip so the run completes normally.
    let comparison = if let Some(baseline_branch) = compare {
        match core.compare_run(&run_id, &results.summary, baseline_branch, &classification) {
            Ok(Some(result)) => Some(result),
            Ok(None) => {
                eprintln!(
                    "[gaffer] Warning: no runs found on '{}'. Run tests on that branch first.",
                    baseline_branch
                );
                None
            }
            Err(e) => {
                eprintln!("[gaffer] Warning: comparison failed: {}", e);
                None
            }
        }
    } else {
        None
    };

    debug_timing!("[gaffer] Total post-test: {:.1}ms", post_test_start.elapsed().as_secs_f64() * 1000.0);

    let affected_no_results = matches!(format, OutputFormat::Human) && report.summary.total == 0 && left_out_failures.is_empty() && affected_root.is_some();
    let cargo_test_no_results = matches!(format, OutputFormat::Human) && report.summary.total == 0 && framework::is_cargo_test(&first.argv);
    let go_test_no_results = matches!(format, OutputFormat::Human) && report.summary.total == 0 && framework::is_go_test(&first.argv);
    let runner = commands.iter().find_map(|c| framework::runner_without_report(&c.argv)).filter(|_| report_files.is_empty());
    let runner_no_results = matches!(format, OutputFormat::Human) && runner.is_some() && affected_root.is_none();
    // Cargo exits 101 with "no such command: `nextest`"; the spawn itself succeeds, so the not-on-PATH hint never shows.
    let nextest_missing = matches!(format, OutputFormat::Human)
        && report.summary.total == 0
        && exit_code == 101
        && framework::cargo_subcommand(&first.argv) == Some("nextest")
        && !affected_tests::succeeds(&[first.argv[0].as_str(), "nextest", "--version"]);
    match format {
        OutputFormat::Human if affected_no_results => {
            let frameworks: Vec<&str> = commands.iter().map(|c| c.framework.as_str()).collect();
            let root = affected_root.unwrap_or(&config.project_root);
            let nextest_profile = commands
                .iter()
                .filter(|c| c.framework == "cargo")
                .find_map(|c| framework::nextest_junit_profile(&root.join(&c.cwd)));
            let shown: Vec<String> = commands.iter().map(|c| format!("in {}: {}", c.cwd, c.run_command)).collect();
            summary::print_affected_no_results(exit_code, &shown, &frameworks, nextest_profile.as_deref(), runner, sync_result.as_ref());
        }
        OutputFormat::Human if cargo_test_no_results => {
            let nextest_profile = framework::nextest_junit_profile(&config.project_root)
                .or_else(|| framework::nextest_junit_profile(&git::repo_root(&config.project_root)));
            summary::print_cargo_test_no_results(exit_code, nextest_profile.as_deref(), sync_result.as_ref());
        }
        OutputFormat::Human if go_test_no_results => {
            summary::print_go_test_no_results(exit_code, sync_result.as_ref());
        }
        OutputFormat::Human if runner_no_results => {
            summary::print_runner_no_results(runner.unwrap_or_default(), exit_code, sync_result.as_ref());
        }
        OutputFormat::Human if exit_code != 0 && report.summary.total == 0 && left_out_failures.is_empty() => {
            summary::print_no_results(exit_code, sync_result.as_ref());
            if nextest_missing {
                eprintln!("        cargo-nextest is not installed. Install it: cargo install cargo-nextest --locked");
            }
        }
        OutputFormat::Human => {
            let error_failures = if show_errors { &failures[..] } else { &[] };
            summary::print_report(&report, exit_code, error_failures, &context_files, coverage_summary.as_ref(), sync_result.as_ref(), comparison.as_ref(), &classification);
        }
        OutputFormat::Json => {
            if let Err(e) = json::print_json(&report, &failures, &context_files, coverage_summary.as_ref(), sync_result.as_ref(), comparison.as_ref(), &classification, selection_audit.as_ref()) {
                eprintln!("[gaffer] Error: failed to serialize JSON output: {}", e);
            }
        }
    }

    if !skipped_projects.is_empty() {
        let tests: usize = skipped_projects.values().sum();
        let projects: Vec<&str> = skipped_projects.keys().map(String::as_str).collect();
        let failed_note = if left_out_failures.is_empty() { String::new() } else { format!(" ({} failed, listed as failures above)", left_out_failures.len()) };
        eprintln!("\n[gaffer] Left out {tests} test(s){failed_note} of fixture, example or submodule projects: {}. To count them, run them from their own folder.", projects.join(", "));
    }
    if !missing.is_empty() && !affected_no_results {
        eprintln!("\n[gaffer] These counts are missing the results of {}: it wrote no report.", missing.join(", "));
    }
    if let Some((gradle, Build::Gradle, projects)) = partial {
        let flags = ["--continue", "--rerun-tasks"].into_iter().filter(|f| !gradle.argv.iter().any(|a| a == f));
        eprintln!(
            "\n[gaffer] Gradle wrote no new test report in {projects} project(s) that have one from an earlier run: their test tasks were skipped as UP-TO-DATE or not reached after a failure, so these counts are short. \
             Run them all with --continue --rerun-tasks: gaffer test -- {}",
            gradle.argv.iter().map(String::as_str).chain(flags).collect::<Vec<_>>().join(" ")
        );
    }
    if let Some((maven, Build::Maven, modules)) = partial {
        eprintln!(
            "\n[gaffer] Maven wrote no new test report in {modules} module(s) that have one from an earlier run: the build stopped at a failing module before it reached them, so these counts are short. \
             Run them all with --fail-at-end: gaffer test -- {} --fail-at-end",
            maven.argv.join(" ")
        );
    }
    if let Some(dir) = &mixed {
        eprintln!(
            "\n[gaffer] Warning: another gaffer test was running in {} while this run read reports, so these counts may include its tests.",
            dir.display()
        );
    }

    // The wrapped command's exit code stands either way: a missing upload never fails the run.
    if let Some(reason) = &config.oidc_error {
        eprintln!("\n[gaffer] Error: results were not uploaded. {reason}");
    } else if config.token.is_none() {
        eprintln!(
            "\n[gaffer] Results were not uploaded: {NOT_LINKED} \
             In CI, set GAFFER_PROJECT_TOKEN or pass --token <gfr_…>."
        );
    }

    // Printed after the summary so a "0 passed" is never read without its cause (GAF-536).
    for failure in &parse_failures {
        eprintln!("\n[gaffer] A report could not be parsed, so its tests are not included in this run: {}", failure);
    }

    if read_test_report && classified.is_empty() && skipped_projects.is_empty() && !affected_no_results {
        eprintln!("\n[gaffer] The test report was read and lists no tests. If the command filters tests, the filter matched none.");
    }

    // Those notes already say why no report was read and how to get one; a missing --report file still gets its note.
    let runner_note = (cargo_test_no_results || go_test_no_results || runner_no_results || nextest_missing) && explicit_reports.is_empty();
    if report_files.is_empty() && !affected_no_results && !runner_note {
        if !explicit_reports.is_empty() {
            eprintln!(
                "\n[gaffer] No report files found at the specified --report path(s). \
                 Check that the path is correct and the file exists after your test command runs."
            );
        } else {
            eprintln!(
                "\n[gaffer] No report files found. Looked for files written during this run matching:\n  {}\n\
                 \n\
                 Set your test runner to write a report to one of those paths (`gaffer init` shows how for the runners it detects),\n\
                 add its path to report_patterns under [test] in {},\n\
                 or use: gaffer test --report path/to/junit.xml -- <command>",
                shown_patterns(&config.report_patterns).join("\n  "),
                match &config.sources.report_patterns {
                    ConfigSource::LocalConfig(path) => path.display().to_string(),
                    _ => "gaffer.toml".to_string(),
                }
            );
        }
    } else if !explicit_reports.is_empty() && recognized_files == 0 {
        eprintln!(
            "\n[gaffer] None of the --report files could be parsed. gaffer test reads JUnit XML, TRX, \
             Jest/Vitest JSON, Playwright JSON and CTRF JSON test reports, and LCOV, Cobertura, \
             JaCoCo and Clover coverage. To send a file in another format as is, use: gaffer upload <path>"
        );
    }

    // 15. Determine exit code — --fail-on overrides child exit code
    let final_exit_code = if let Some(FailOn::New) = fail_on {
        use gaffer_core::types::FailureClassification;
        let has_new = classification.classified_failures.iter().any(|f| {
            matches!(f.classification, FailureClassification::New | FailureClassification::Unknown)
        });
        if has_new {
            exit_code.max(1) // ensure non-zero
        } else {
            0 // all failures are pre_existing or flaky — not the developer's fault
        }
    } else {
        exit_code
    };

    Ok(final_exit_code)
}

/// The patterns to name to a reader: one that a `**/<tail>` pattern already covers
/// (`**/coverage/lcov.info` beside `**/lcov.info`) stays in discovery but is not repeated.
fn shown_patterns(patterns: &[String]) -> Vec<&str> {
    let covered = |p: &str| patterns.iter().any(|q| q != p && q.strip_prefix("**/").is_some_and(|tail| p.ends_with(&format!("/{tail}"))));
    patterns.iter().map(String::as_str).filter(|p| !covered(p)).collect()
}

/// `config.shard` of a Playwright JSON report as `current/total`; None when the run
/// was not sharded.
fn playwright_shard(content: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Report {
        config: ReportConfig,
    }
    #[derive(serde::Deserialize)]
    struct ReportConfig {
        shard: Option<Shard>,
    }
    #[derive(serde::Deserialize)]
    struct Shard {
        current: u32,
        total: u32,
    }
    let shard = serde_json::from_str::<Report>(content).ok()?.config.shard?;
    git::bounded(format!("{}/{}", shard.current, shard.total), 32)
}

/// Spawn `commands` one after another; a failing one does not stop the rest. With `cwd_root`,
/// each runs in `<cwd_root>/<cwd>` after a `[gaffer] --affected (n/total)` line. Returns the
/// first non-zero exit code (else 0) and whether a signal stopped the run, skipping the rest.
/// `after_each` runs after each command that was not interrupted.
fn spawn_all(commands: &[AffectedCommand], cwd_root: Option<&Path>, json_mode: bool, interrupted: &AtomicBool, child_code: &AtomicI32, after_each: &mut dyn FnMut(&AffectedCommand)) -> Result<(i32, bool)> {
    let mut exit_code = 0;
    for (i, command) in commands.iter().enumerate() {
        if cwd_root.is_some() {
            eprintln!("[gaffer] --affected ({}/{}) in {}: {}", i + 1, commands.len(), command.cwd, command.run_command);
        }
        let cwd = cwd_root.map(|root| root.join(&command.cwd));
        // Jest does not create the folder of its --outputFile. A missing cwd stays missing, for spawn_child's error.
        let dir = cwd.as_deref().unwrap_or(Path::new("."));
        if dir.is_dir() && command.argv.iter().any(|a| a.contains(".gaffer/reports/")) {
            if let Err(e) = std::fs::create_dir_all(dir.join(".gaffer/reports")) {
                eprintln!("[gaffer] Warning: could not create {}: {}", dir.join(".gaffer/reports").display(), e);
            }
        }
        child_code.store(CHILD_RUNNING, Ordering::SeqCst);
        let result = spawn_child(&command.argv, cwd.as_deref(), json_mode);
        child_code.store(*result.as_ref().unwrap_or(&1), Ordering::SeqCst);
        let code = result?;
        // 130 and 143 (128 + SIGINT/SIGTERM): the child can die of a group Ctrl-C before the handler sets the flag.
        if (interrupted.load(Ordering::SeqCst) && code != 0) || matches!(code, 130 | 143) {
            return Ok((code, true));
        }
        if exit_code == 0 {
            exit_code = code;
        }
        after_each(command);
        // A signal the child survived with exit 0 still skips the rest: that is an interrupted run, not a pass.
        if interrupted.load(Ordering::SeqCst) && i + 1 < commands.len() {
            return Ok((if exit_code == 0 { 130 } else { exit_code }, true));
        }
    }
    Ok((exit_code, false))
}

/// Spawn a child process, in `cwd` when given. When `redirect_stdout` is true, the child's
/// stdout is sent to stderr so that only gaffer's JSON output occupies stdout.
fn spawn_child(command: &[String], cwd: Option<&Path>, redirect_stdout: bool) -> Result<i32> {
    if command.is_empty() {
        anyhow::bail!("No command provided. Usage: gaffer test -- <command>");
    }

    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]);
    if let Some(cwd) = cwd {
        // A missing folder also fails the spawn with NotFound; say so, and keep exit 127 for a missing command.
        if !cwd.is_dir() {
            anyhow::bail!("Cannot run '{}': the folder {} does not exist", command[0], cwd.display());
        }
        cmd.current_dir(cwd);
    }

    if redirect_stdout {
        cmd.stdout(std::process::Stdio::from(std::io::stderr()));
        debug_timing!("[gaffer] JSON mode: child stdout redirected to stderr");
    }

    let status = cmd.status().with_context(|| format!("Failed to spawn '{}'{}", command[0], install_hint(&command[0])))?;

    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            eprintln!("[gaffer] Warning: test process killed by signal {}", signal);
            return Ok(128 + signal);
        }
    }

    Ok(status.code().unwrap_or(1))
}

/// How to install a runner gaffer's own advice names, for when it is not on PATH.
fn install_hint(program: &str) -> &'static str {
    match Path::new(program).file_stem().and_then(|s| s.to_str()) {
        Some("gotestsum") => " (install it: go install gotest.tools/gotestsum@latest)",
        Some("cargo-nextest") => " (install it: cargo install cargo-nextest --locked)",
        _ => "",
    }
}

/// True when `err` is a command that could not be spawned because it is not on PATH.
pub fn is_command_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound))
}

#[cfg(test)]
mod spawn_tests {
    use super::*;

    #[test]
    fn a_missing_folder_is_not_a_missing_command() {
        let err = spawn_child(&["true".to_string()], Some(Path::new("/no/such/folder")), false).unwrap_err();
        assert!(!is_command_not_found(&err), "{err:#}");
        let err = spawn_child(&["gaffer-no-such-command".to_string()], None, false).unwrap_err();
        assert!(is_command_not_found(&err), "{err:#}");
    }
}

/// A --report value containing * or ? goes through glob-based discovery.
fn is_glob(report: &str) -> bool {
    report.contains('*') || report.contains('?')
}

/// Resolve the literal file paths among explicit --report values (absolute or relative to
/// project root), with no freshness check: the user named them. Globs are skipped.
/// The report at `path` with its content, or `None` after a warning when it cannot be read.
fn read_report(path: PathBuf) -> Option<(PathBuf, String)> {
    match std::fs::read_to_string(&path) {
        Ok(content) => Some((path, content)),
        Err(e) => {
            eprintln!("[gaffer] Warning: could not read {}: {}", path.display(), e);
            None
        }
    }
}

fn resolve_literal_reports(reports: &[String], project_root: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();

    for report in reports {
        if !is_glob(report) {
            // Treat as literal file path
            let path = std::path::Path::new(report);
            let resolved = if path.is_absolute() {
                path.to_path_buf()
            } else {
                project_root.join(path)
            };
            if resolved.is_file() {
                files.push(resolved);
            } else {
                eprintln!(
                    "[gaffer] Warning: report file not found: {}",
                    resolved.display()
                );
            }
        }
    }

    files
}

/// `path` with symlinks resolved, so it compares with git's paths; as given when that fails.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The folder Gradle's `-p <dir>` names, from `dir`. `None` for any other command.
fn gradle_project_dir(argv: &[String], dir: &Path) -> Option<PathBuf> {
    argv.first().and_then(|a| Path::new(a).file_stem()).filter(|p| *p == "gradle" || *p == "gradlew")?;
    let named = argv.iter().enumerate().skip(1).find_map(|(i, a)| match a.as_str() {
        "-p" | "--project-dir" => argv.get(i + 1).map(String::as_str),
        a => a.strip_prefix("--project-dir=").or_else(|| a.strip_prefix("-p").map(|d| d.trim_start_matches('='))),
    });
    named.map(|p| canonical(&dir.join(p))).filter(|p| p.is_dir())
}

/// The folder `argv`, run in `dir`, writes its reports below: `dir`, or the folder outside it that
/// Gradle's `-p <dir>` names (`./gradlew -p .. test` in a subproject runs the whole build, GAF-1114).
fn reports_dir(argv: &[String], dir: PathBuf) -> PathBuf {
    gradle_project_dir(argv, &dir).filter(|p| !p.starts_with(&dir)).unwrap_or(dir)
}

/// The folder searched and the reports a command run in `dir` wrote: those below `dir`, else,
/// when it wrote no test report there, all those below `top` (nextest writes at the workspace root),
/// before [`command_reports`].
fn written_reports(dir: &Path, top: &Path, globs: &[String], since: std::time::SystemTime, seen: &discovery::Snapshot) -> (PathBuf, Vec<(PathBuf, String)>) {
    let find = |root: &Path| discovery::changed_since(discovery::discover_reports(root, globs, since), seen).into_iter().filter_map(read_report).collect();
    let here = command_reports(find(dir));
    if dir == top || !dir.starts_with(top) || here.iter().any(|(p, c)| is_test_report(p, c)) {
        return (dir.to_path_buf(), here);
    }
    (top.to_path_buf(), find(top))
}

/// True when `argv`, run in `dir`, names `report` as an output (`--junitxml=../out/a.xml`).
fn names_report(dir: &Path, argv: &[String], report: &Path) -> bool {
    argv.iter().any(|a| canonical(&dir.join(a.split_once('=').map_or(a.as_str(), |(_, value)| value))) == report)
}

/// `written`, reports found above `dir`, less those another run wrote, and whether one of the rest
/// may still be another run's (GAF-1112). A report is the run's whose command names it, else the
/// run's whose folder holds its test files; else one that a run which ended earlier claimed is that run's.
fn own_reports(written: Vec<(PathBuf, String)>, dir: &Path, top: &Path, argv: &[String], others: &[discovery::OtherRun], lock: &discovery::RunLock) -> (Vec<(PathBuf, String)>, bool) {
    let left_out = |report: &Path, other: &str| eprintln!("[gaffer] Left out {}: another gaffer test{other} wrote it.", report.display());
    let (mut mine, mut unknown) = (Vec::new(), Vec::new());
    for (path, content) in written {
        let files: Vec<String> = parsers::parse_report(&path, &content).map(|r| r.tests.into_iter().filter_map(|t| t.file_path).collect()).unwrap_or_default();
        // A runner writes a test's path from its own folder or from the repository root, or whole.
        let holds_tests = |d: &Path| files.iter().any(|f| [d.join(f), top.join(f)].iter().any(|p| p.starts_with(d) && p.is_file()));
        let named = (names_report(dir, argv, &path), others.iter().find(|o| names_report(&o.dir, &o.argv, &path)));
        let held = || (holds_tests(dir), others.iter().find(|o| holds_tests(&o.dir)));
        // A sign that points at both runs, or at neither, says nothing.
        match if named.0 == named.1.is_some() { held() } else { named } {
            (true, None) => mine.push((path, content)),
            (false, Some(other)) => left_out(&path, &format!(" in {}", other.dir.display())),
            _ => unknown.push((path, content)),
        }
    }
    let paths = |reports: &[(PathBuf, String)]| -> Vec<PathBuf> { reports.iter().filter(|(p, c)| is_test_report(p, c)).map(|(p, _)| p.clone()).collect() };
    let claimed = lock.claimed_by_others(&paths(&unknown));
    // With every report claimed, one of them was claimed wrongly: this run's own is among them.
    if !mine.is_empty() || paths(&unknown).len() > claimed.len() {
        claimed.iter().for_each(|p| left_out(p, ""));
        unknown.retain(|(p, _)| !claimed.contains(p));
    }
    // Several unknown reports can be two runs': claiming them could take the other run's from it.
    let mut own = paths(&mine);
    if own.is_empty() && paths(&unknown).len() == 1 {
        own = paths(&unknown);
    }
    lock.claim(&own);
    let unsure = !unknown.is_empty();
    mine.extend(unknown);
    (mine, unsure)
}

/// The build whose test counts [`projects_without_report`] can find short.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Build {
    Gradle,
    Maven,
}

/// Maven flags that run every module it can, or only some on purpose: a module without a new report is then no sign of a stop.
const MAVEN_SOME_MODULES: &[&str] = &["--fail-at-end", "-fae", "--fail-never", "-fn", "-pl", "--projects", "-N", "--non-recursive", "-rf", "--resume-from"];

/// When `argv` runs Gradle or Maven, that build and the number of its projects below `dir`, where it
/// ran, that the command runs and that hold a test report (`seen`) but wrote none of `read`: Gradle's
/// test task was UP-TO-DATE, or the build stopped before them. None for any other command, or none short.
fn projects_without_report(argv: &[String], dir: &Path, seen: &discovery::Snapshot, read: &[PathBuf]) -> Option<(Build, usize)> {
    let program = argv.first().and_then(|a| Path::new(a).file_stem())?.to_string_lossy();
    let (build, reports) = match program.as_ref() {
        "gradle" | "gradlew" => (Build::Gradle, "/build/test-results/"),
        "mvn" | "mvnw" if !argv.iter().any(|a| MAVEN_SOME_MODULES.contains(&a.as_str()) || ["-Dtest=", "-DskipTests", "-Dmaven.test.skip"].iter().any(|d| a.starts_with(d))) => (Build::Maven, "/target/surefire-reports/"),
        _ => return None,
    };
    let project = |p: &Path| {
        let p = p.to_string_lossy().replace('\\', "/");
        p.find(reports).map(|i| PathBuf::from(&p[..i]))
    };
    let wrote: std::collections::HashSet<PathBuf> = read.iter().filter_map(|p| project(p)).collect();
    let had: std::collections::HashSet<PathBuf> = seen
        .keys()
        .filter_map(|p| project(p))
        .filter(|p| p.strip_prefix(dir).is_ok_and(|rel| runs_project(build, argv, dir, rel)))
        .collect();
    let short = had.difference(&wrote).count();
    (short > 0).then_some((build, short))
}

/// True when `argv`, run in `dir`, runs the tests of the project in `rel`: one of the build in `dir`
/// (a Maven module its pom lists, a Gradle project of no other settings file's build), and for Gradle
/// one whose task the command names when it names a project's task (`:alpha:test`), else one in the
/// folder below `dir` that `-p` names (GAF-1133).
fn runs_project(build: Build, argv: &[String], dir: &Path, rel: &Path) -> bool {
    if build == Build::Maven {
        return rel.as_os_str().is_empty() || affected_tests::in_maven_module(dir, rel);
    }
    let has_settings = |f: &Path| ["settings.gradle", "settings.gradle.kts"].iter().any(|s| dir.join(f).join(s).is_file());
    let in_build = rel
        .ancestors()
        .take_while(|f| !f.as_os_str().is_empty())
        .find(|f| has_settings(f))
        .is_none_or(|f| affected_tests::in_gradle_build(dir, f));
    let path = rel.to_string_lossy().replace(['/', '\\'], ":");
    let mut named = argv[1..].iter().filter(|a| !a.starts_with('-') && a.contains(':')).peekable();
    let named_project = |task: &String| task.trim_start_matches(':').rsplit_once(':').map_or("", |(p, _)| p) == path;
    if named.peek().is_some() {
        return in_build && named.any(named_project);
    }
    in_build && gradle_project_dir(argv, dir).is_none_or(|p| !p.starts_with(dir) || dir.join(rel).starts_with(p))
}

/// The folder of another run that holds `report` more closely than `dir`, the folder this run's
/// command ran in: that run may have written it. A report in `dir` below another run's folder is ours.
fn other_run_holding(report: &Path, dir: &Path, others: &[discovery::OtherRun]) -> Option<PathBuf> {
    let mine = if report.starts_with(dir) { dir.components().count() } else { 0 };
    others.iter().map(|o| &o.dir).filter(|o| report.starts_with(o) && o.components().count() > mine).max_by_key(|o| o.components().count()).cloned()
}

/// The fixture, example or submodule project that holds `file` (relative to `top`): the nearest folder
/// above it that running everything skips and that holds a `package.json` or a test runner's config.
fn skipped_project(file: &str, top: &Path, submodules: &[String]) -> Option<String> {
    let file = Path::new(file);
    // Outside the repository.
    if file.is_absolute() {
        return None;
    }
    let is_project = |d: &Path| d.join("package.json").is_file() || !framework::detect_frameworks(d).is_empty();
    file.ancestors()
        .skip(1)
        .find(|d| affected_tests::skipped_in_fallback(&d.to_string_lossy(), submodules) && is_project(&top.join(d)))
        .map(|d| d.to_string_lossy().replace('\\', "/"))
}

/// True when `argv`, run in `dir`, names `project` or a skipped folder above it (`npx jest examples`),
/// or when `dir` is such a folder.
fn names_project(argv: &[String], project: &str, top: &Path, dir: &Path, submodules: &[String]) -> bool {
    // Anywhere in an argument (`--rootDir=examples/app`, `cd examples && npx jest`), but not inside a longer name (`jest.examples.js`).
    let outside_name = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '.'));
    let names = |arg: &str, folder: &str| arg.match_indices(folder).any(|(i, _)| outside_name(arg[..i].chars().next_back()) && outside_name(arg[i + folder.len()..].chars().next()));
    Path::new(project)
        .ancestors()
        .filter(|d| affected_tests::skipped_in_fallback(&d.to_string_lossy(), submodules))
        .filter_map(|d| top.join(d).strip_prefix(dir).ok().map(|d| d.to_string_lossy().into_owned()))
        .any(|d| d.is_empty() || argv.iter().any(|a| names(a, &d)))
}

/// A test name without its `suite > ` prefix: JUnit files tests under their suite, Jest JSON does not.
fn title(name: &str) -> &str {
    name.rsplit(" > ").next().unwrap_or(name)
}

/// `reports` minus each JUnit report that repeats tests of a runner-format report from its package:
/// that is jest-junit or a similar reporter writing the same tests again. A JUnit report of other
/// tests stays, whatever else its package wrote.
fn without_junit_copies(reports: Vec<(PathBuf, Option<String>, parsers::ParsedReport)>) -> Vec<(PathBuf, Option<String>, parsers::ParsedReport)> {
    let native: Vec<(Option<String>, std::collections::HashSet<String>)> = reports
        .iter()
        .filter(|(_, _, r)| r.framework != "junit")
        .map(|(_, p, r)| (p.clone(), r.tests.iter().map(|t| title(&t.name).to_string()).collect()))
        .collect();
    reports
        .into_iter()
        .filter(|(path, package, report)| {
            let copy = report.framework == "junit"
                && native.iter().any(|(p, names)| p == package && report.tests.iter().any(|t| names.contains(title(&t.name))));
            if copy {
                eprintln!("[gaffer] Left out {}: the same package also wrote a runner report with these tests, so they would count twice.", path.display());
            }
            !copy
        })
        .collect()
}

fn is_test_report(path: &Path, content: &str) -> bool {
    parsers::detect_result_type(path, content) == Some(parsers::ResultType::TestReport)
}

/// The reports one command wrote. When it wrote a report gaffer asked for
/// ([`affected_tests::COMMAND_REPORTS`]), any other test report it wrote is left out, so a
/// reporter the runner config also sets does not count its tests twice. Coverage stays.
fn command_reports(written: Vec<(PathBuf, String)>) -> Vec<(PathBuf, String)> {
    let ours = |p: &Path| affected_tests::COMMAND_REPORTS.iter().any(|r| p.ends_with(r));
    if !written.iter().any(|(p, _)| ours(p)) {
        return written;
    }
    written.into_iter().filter(|(p, c)| ours(p) || !is_test_report(p, c)).collect()
}

/// Files that mark a package folder in a monorepo. A folder holding a `*.csproj` is one too.
const MANIFESTS: [&str; 7] =
    ["package.json", "Cargo.toml", "pyproject.toml", "go.mod", "pom.xml", "build.gradle", "build.gradle.kts"];

/// The package folder (relative to `repo_root`) that wrote `report`: the nearest ancestor
/// of the report holding a manifest. `None` for the root's own package or a report outside it.
fn report_package(repo_root: &Path, report: &Path) -> Option<String> {
    let dir = report.strip_prefix(repo_root).ok()?.parent()?;
    let is_package = |d: &Path| {
        let d = repo_root.join(d);
        MANIFESTS.iter().any(|m| d.join(m).is_file())
            || std::fs::read_dir(&d).is_ok_and(|mut es| es.any(|e| e.is_ok_and(|e| e.path().extension().is_some_and(|x| x == "csproj"))))
    };
    let package = dir.ancestors().find(|d| is_package(d))?;
    let package = package.to_string_lossy().replace('\\', "/");
    (!package.is_empty()).then_some(package)
}

/// The package folder a test of `report` is stored under (GAF-1104). A report that names each
/// test's package itself (nextest: the crate; gotestsum: the Go import path) gets none, so a
/// name never carries the folder on top of the crate. Otherwise it is the package of the folder
/// the command ran in (`command_dir`) when the report was found outside it, else of the report's folder.
fn test_package(report: &Path, content: &str, command_dir: Option<&Path>, top: &Path, repo_root: &Path) -> Option<String> {
    if content.contains(r#"<testsuites name="nextest-run""#) || content.contains(r#"<property name="go.version""#) {
        return None;
    }
    // A Gradle project needs no build file of its own (a root `subprojects {}` configures it), so its report's folder names it (GAF-1106).
    let relative = report.strip_prefix(repo_root).ok().map(|r| r.to_string_lossy().replace('\\', "/"));
    if let Some(project) = relative.as_deref().and_then(|r| r.split_once("/build/test-results/")).map(|(p, _)| p) {
        return Some(project.to_string());
    }
    if let Some(project) = trx_project(content, top) {
        return Some(project);
    }
    match command_dir {
        Some(dir) => report_package(top, &dir.join(report.file_name().unwrap_or_default())),
        None => report_package(repo_root, report),
    }
}

/// The .NET project folder a TRX's tests were built in, from the assembly path each names: with
/// `--results-directory` the report's own folder is no project's (GAF-1113). `None` for any other
/// report, an assembly outside a project folder, or a report of several projects' tests.
fn trx_project(content: &str, top: &Path) -> Option<String> {
    let assemblies: std::collections::HashSet<&str> =
        content.split(r#"<TestMethod codeBase=""#).skip(1).filter_map(|rest| rest.split('"').next()).collect();
    let projects: std::collections::HashSet<Option<String>> = assemblies.into_iter().map(|a| report_package(top, Path::new(&a.replace("&amp;", "&")))).collect();
    let mut projects = projects.into_iter();
    projects.next().flatten().filter(|_| projects.next().is_none())
}

/// `test` with the file its dotted Python classname names on disk, below `package` or the repository
/// root. The parser guesses from the classname alone, where the dot of a folder `v1.2` looks like
/// a folder break, and guesses nothing for a space or a hyphenated module (GAF-1134).
fn with_python_file(mut test: TestEvent, package: Option<&str>, repo_root: &Path) -> TestEvent {
    let dirs = [repo_root.join(package.unwrap_or_default()), repo_root.to_path_buf()];
    if test.file_path.as_deref().is_some_and(|f| !f.ends_with(".py") || dirs.iter().any(|d| d.join(f).is_file())) {
        return test;
    }
    let classname: Vec<&str> = test.suite.iter().flat_map(|s| s.split('.')).collect();
    // An empty part is the `..` of a file outside the folder pytest started in.
    if classname.iter().any(|part| part.is_empty()) {
        return test;
    }
    let found = dirs.iter().find_map(|d| python_file(d, &classname)?.strip_prefix(d).ok().map(|f| f.to_string_lossy().replace('\\', "/")));
    test.file_path = found.or(test.file_path);
    test
}

/// The test module below `dir` that the leading parts of `classname` name; the parts after it are classes.
fn python_file(dir: &Path, classname: &[&str]) -> Option<PathBuf> {
    (1..=classname.len()).find_map(|n| {
        let (name, rest) = (classname[..n].join("."), &classname[n..]);
        let file = dir.join(format!("{name}.py"));
        if (name.starts_with("test_") || name.ends_with("_test")) && file.is_file() {
            return Some(file);
        }
        Some(dir.join(name)).filter(|d| d.is_dir()).and_then(|d| python_file(&d, rest))
    })
}

/// Key `test` on its path from the repository root, so two packages' same-named tests stay two
/// tests (GAF-1079, GAF-1096). `package` is the package that wrote the report.
fn root_relative(mut test: TestEvent, package: Option<&str>, repo_root: &Path) -> TestEvent {
    if test.package.is_some() {
        return unshortened_relative(test, repo_root);
    }
    let Some(package) = package else { return test };
    let Some(file) = test.file_path.clone() else {
        test.name = format!("{package} > {}", test.name);
        test.package = Some(package.to_string());
        return test;
    };
    let normalized = file.replace('\\', "/");
    let normalized = normalized.trim_start_matches("./");
    if normalized.starts_with('/') || Path::new(&file).is_absolute() || normalized.starts_with(&format!("{package}/")) {
        return test;
    }
    let rooted = format!("{package}/{normalized}");
    if let Some(rest) = test.name.strip_prefix(file.as_str()).filter(|r| r.is_empty() || r.starts_with(" > ")) {
        test.name = format!("{rooted}{rest}");
    }
    // pytest names a test by its module from the folder it started in: name it from the repository root (GAF-1106).
    if let Some(module) = normalized.strip_suffix(".py").map(|m| m.replace('/', ".")) {
        if test.name.strip_prefix(&module).is_some_and(|r| r.starts_with('.') || r.starts_with(" > ")) {
            test.name = format!("{}.{}", package.replace('/', "."), test.name);
        }
    }
    test.file_path = Some(rooted);
    test.package = Some(package.to_string());
    test
}

/// A test whose absolute path the parser shortened arrives whole, with the cut-off folder as its
/// package: make both relative to the repository root. A path outside the repository goes back
/// to the parser's short form.
fn unshortened_relative(mut test: TestEvent, repo_root: &Path) -> TestEvent {
    let (Some(package), Some(file)) = (test.package.clone(), test.file_path.clone()) else { return test };
    if !Path::new(&package).is_absolute() {
        return test;
    }
    let relative = |p: &str| Path::new(p).strip_prefix(repo_root).ok().map(|r| r.to_string_lossy().replace('\\', "/"));
    let (Some(package), Some(relative_file)) = (relative(&package), relative(&file)) else {
        let (short, name) = gaffer_core::sync::cloud_identity(&test);
        (test.file_path, test.name, test.package) = (short, name, None);
        return test;
    };
    if let Some(rest) = test.name.strip_prefix(file.as_str()) {
        test.name = format!("{relative_file}{rest}");
    }
    test.file_path = Some(relative_file);
    test.package = (!package.is_empty()).then_some(package);
    test
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GAF-1109: only a command that names the example's folder, or starts in it, asks for its tests.
    #[test]
    fn a_command_names_a_project_by_its_whole_folder_name() {
        let named = |dir: &str, arg: &str| names_project(&["jest".to_string(), arg.to_string()], "examples/app", Path::new("/r"), &Path::new("/r").join(dir), &[]);
        for arg in ["examples", "./examples/", "examples/app/b.test.js", "--rootDir=examples/app", "cd examples/app && npx jest"] {
            assert!(named("", arg), "{arg}");
        }
        for arg in ["src", "--config=jest.examples.js", "examples-site", "my_examples"] {
            assert!(!named("", arg), "{arg}");
        }
        assert!(named("examples", "src"), "started in the examples folder");
        assert!(!named("packages/a", "src"));
    }

    #[test]
    fn a_nested_report_roots_its_test_paths_at_the_project() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for dir in ["", "packages/a"] {
            std::fs::create_dir_all(root.join(dir).join("test-results")).unwrap();
            std::fs::write(root.join(dir).join("package.json"), "{}").unwrap();
        }
        assert_eq!(report_package(root, &root.join("test-results/junit.xml")), None);
        assert_eq!(report_package(root, &root.join("packages/a/test-results/junit.xml")).as_deref(), Some("packages/a"));
        assert_eq!(report_package(root, &root.join("packages/a/.gaffer/reports/junit.xml")).as_deref(), Some("packages/a"));
        assert_eq!(report_package(root, Path::new("/elsewhere/junit.xml")), None);

        let test = |file: &str, name: &str| TestEvent {
            name: name.to_string(),
            status: status::PASSED.to_string(),
            duration: 1.0,
            file_path: Some(file.to_string()),
            suite: None,
            line: None,
            error: None,
            error_stack: None,
            retry_count: None,
            flaky: None,
            variant: None,
            package: None,
        };
        let rooted = |file: &str, name: &str| {
            let t = root_relative(test(file, name), Some("packages/a"), root);
            (t.file_path.unwrap(), t.name)
        };
        assert_eq!(rooted("src/m.test.ts", "src/m.test.ts > math > adds"), ("packages/a/src/m.test.ts".into(), "packages/a/src/m.test.ts > math > adds".into()));
        assert_eq!(rooted("src\\m.test.ts", "adds"), ("packages/a/src/m.test.ts".into(), "adds".into()));
        assert_eq!(rooted("packages/a/src/m.test.ts", "adds"), ("packages/a/src/m.test.ts".into(), "adds".into()));
        assert_eq!(rooted("/work/packages/a/src/m.test.ts", "adds"), ("/work/packages/a/src/m.test.ts".into(), "adds".into()));
        assert_eq!(rooted("src/m.test.ts", "src/m.test.tsx > adds"), ("packages/a/src/m.test.ts".into(), "src/m.test.tsx > adds".into()));
        assert_eq!(root_relative(test("src/m.test.ts", "adds"), None, root).file_path.as_deref(), Some("src/m.test.ts"));
    }

    fn fixture_tests(name: &str) -> Vec<TestEvent> {
        let path = format!("{}/../gaffer-parsers/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        parsers::parse_report(Path::new(&path), &std::fs::read_to_string(&path).unwrap()).unwrap().tests
    }

    /// GAF-1096: Vitest run from the monorepo root writes absolute paths. Each test is stored under
    /// its path from the repository root, whichever folder the report was written in, and the
    /// cloud still gets the parser's short path and name.
    #[test]
    fn an_absolute_report_path_is_stored_from_the_repository_root() {
        let repo = Path::new("/work/p2");
        let math = |package: Option<&str>| -> Vec<(String, String)> {
            let mut found: Vec<_> = fixture_tests("vitest-monorepo-root.json")
                .into_iter()
                .map(|t| root_relative(t, package, repo))
                .filter(|t| t.name == "math adds")
                .map(|t| (t.file_path.unwrap(), t.package.unwrap()))
                .collect();
            found.sort();
            found
        };
        let expected = [
            ("apps/web/src/math.test.ts".to_string(), "apps/web".to_string()),
            ("packages/shared/src/math.test.ts".to_string(), "packages/shared".to_string()),
        ];
        assert_eq!(math(None), expected);
        assert_eq!(math(Some("apps/web")), expected, "a report written in a subfolder keys the same");

        for t in fixture_tests("vitest-monorepo-root.json") {
            let parsed = gaffer_core::sync::cloud_identity(&t);
            assert!(!parsed.0.as_deref().unwrap().starts_with('/'), "the parser's short path: {parsed:?}");
            assert_eq!(gaffer_core::sync::cloud_identity(&root_relative(t, None, repo)), parsed);
        }

        let elsewhere = fixture_tests("vitest-monorepo-root.json").into_iter().map(|t| root_relative(t, None, Path::new("/other"))).find(|t| t.name == "math adds").unwrap();
        assert_eq!((elsewhere.file_path.as_deref(), elsewhere.package), (Some("src/math.test.ts"), None));
    }

    /// GAF-1096: a test with no file path takes the package from where its report was written:
    /// Maven modules and .NET test projects. The cloud key stays the report's own name.
    #[test]
    fn a_report_without_paths_takes_its_package_from_the_report_location() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for (dir, manifest) in [("core", "pom.xml"), ("app", "pom.xml"), ("tests/Shop.Core.Tests", "Shop.Core.Tests.csproj")] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join(manifest), "").unwrap();
        }
        let named = |module: &str| -> Vec<String> {
            let package = report_package(root, &root.join(module).join("target/surefire-reports/TEST-com.example.MathTest$Division.xml"));
            fixture_tests("surefire-nested-division.xml").into_iter().map(|t| root_relative(t, package.as_deref(), root).name).collect()
        };
        assert!(named("core").contains(&"core > com.example.MathTest > adds".to_string()));
        assert!(named("app").contains(&"app > com.example.MathTest > adds".to_string()));
        assert_eq!(report_package(root, &root.join("tests/Shop.Core.Tests/TestResults/a.trx")).as_deref(), Some("tests/Shop.Core.Tests"));

        let package = report_package(root, &root.join("core/target/surefire-reports/x.xml"));
        for (stored, sent) in fixture_tests("surefire-nested-division.xml").into_iter().map(|t| {
            let sent = gaffer_core::sync::cloud_identity(&t);
            (gaffer_core::sync::cloud_identity(&root_relative(t, package.as_deref(), root)), sent)
        }) {
            assert_eq!(stored, sent);
        }
    }

    /// GAF-1104: each runner's test keeps one stored name whether its command ran from the
    /// repository root, from a package folder, or through `--affected` (`cd <package> && …`).
    /// A scenario is (where the report was written, the folder the command ran in when the
    /// report was found outside it, the folder pytest started in when it is above the package).
    /// The nextest crate `core-lib` sits in folder `crates/core`; Gradle project `lib` has no build file (GAF-1106).
    #[test]
    fn every_runner_stores_one_name_from_any_folder() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let manifests = [
            "Cargo.toml", "crates/core/Cargo.toml", "crates/mid/Cargo.toml", "svc/go.mod", "tests/Shop.Store.Tests/Shop.Store.Tests.csproj",
            "pom.xml", "core/pom.xml", "build.gradle", "app/build.gradle", "pkgs/alpha/pyproject.toml", "pkgs/my-pkg/pyproject.toml",
            "package.json", "apps/web/package.json", "packages/shared/package.json",
        ];
        for m in manifests {
            std::fs::create_dir_all(root.join(m).parent().unwrap()).unwrap();
            std::fs::write(root.join(m), "").unwrap();
        }
        let nextest = "target/nextest/ci/junit.xml";
        let trx = "tests/Shop.Store.Tests/TestResults/a.trx";
        let alpha = "pkgs/alpha/.gaffer/reports/junit.xml";
        let hyphen = "pkgs/my-pkg/.gaffer/reports/junit.xml";
        type Scenario<'a> = (&'a str, Option<&'a str>, &'a str);
        let runners: [(&str, &str, &str, &[Scenario]); 12] = [
            ("cargo nextest", "junit-nextest-panics.xml", "core-lib > text::tests::shout_trims",
                &[(nextest, None, ""), (nextest, Some("crates/core"), ""), (nextest, Some("crates/mid"), "")]),
            ("gotestsum", "junit-gotestsum-subtests.xml", "example.com/shop/internal/cart > TestTotal/empty",
                &[("junit.xml", None, ""), ("svc/junit.xml", None, "")]),
            ("dotnet test", "trx/xunit-stacktrace.trx", "tests/Shop.Store.Tests > Shop.Shared.SharedTests > Same_name",
                &[(trx, None, ""), ("TestResults/a.trx", Some("tests/Shop.Store.Tests"), ""), ("TestResults/a.trx", None, "")]),
            ("mvn test", "surefire-nested-division.xml", "core > com.example.MathTest > adds",
                &[("core/target/surefire-reports/TEST-a.xml", None, "")]),
            ("gradle test", "surefire-nested-division.xml", "app > com.example.MathTest > adds",
                &[("app/build/test-results/test/TEST-a.xml", None, "")]),
            ("gradle subproject without a build file", "surefire-nested-division.xml", "lib > com.example.MathTest > adds",
                &[("lib/build/test-results/test/TEST-a.xml", None, ""), ("lib/build/test-results/test/TEST-a.xml", Some("lib"), "")]),
            ("gradle single project", "surefire-nested-division.xml", "com.example.MathTest > adds",
                &[("build/test-results/test/TEST-a.xml", None, "")]),
            ("pytest", "pytest-junit-xunit1.xml", "pkgs/alpha/tests/test_checkout.py > pkgs.alpha.tests.test_checkout > test_free_shipping",
                &[(alpha, None, ""), (".gaffer/reports/junit.xml", Some("pkgs/alpha"), ""), (".gaffer/reports/junit.xml", None, "pkgs/alpha/")]),
            ("pytest xunit2", "pytest-junit-xunit2.xml", "pkgs/alpha/tests/test_checkout.py > pkgs.alpha.tests.test_checkout.TestCheckout > test_total",
                &[(alpha, None, ""), (".gaffer/reports/junit.xml", Some("pkgs/alpha"), ""), (".gaffer/reports/junit.xml", None, "pkgs/alpha/")]),
            ("pytest in a hyphenated folder", "pytest-junit-xunit2.xml", "pkgs/my-pkg/tests/test_checkout.py > pkgs.my-pkg.tests.test_checkout.TestCheckout > test_total",
                &[(hyphen, None, ""), (".gaffer/reports/junit.xml", Some("pkgs/my-pkg"), ""), (".gaffer/reports/junit.xml", None, "pkgs/my-pkg/")]),
            ("jest", "jest-report.json", "tests/calculator.test.ts > Calculator add should add two positive numbers",
                &[(".gaffer/reports/jest.json", None, ""), ("apps/web/.gaffer/reports/jest.json", None, "")]),
            ("vitest", "vitest-monorepo-root.json", "math adds",
                &[(".gaffer/reports/v.json", None, ""), ("apps/web/.gaffer/reports/v.json", None, ""), ("packages/shared/.gaffer/reports/v.json", None, "")]),
        ];
        let fixtures = format!("{}/../gaffer-parsers/tests/fixtures", env!("CARGO_MANIFEST_DIR"));
        let absolute_root = format!("{}/", root.display());
        for (runner, fixture, expected, scenarios) in runners {
            let content = std::fs::read_to_string(format!("{fixtures}/{fixture}"))
                .unwrap()
                .replace("/home/runner/work/project/", &absolute_root)
                .replace("/work/p2/", &absolute_root)
                .replace("/work/proj/", &absolute_root);
            let names: Vec<Vec<(Option<String>, String)>> = scenarios
                .iter()
                .map(|(report, command_dir, started_in)| {
                    let content = content.replace(r#"file=""#, &format!(r#"file="{started_in}"#)).replace(r#"classname=""#, &format!(r#"classname="{}"#, started_in.replace('/', ".")));
                    let report = root.join(report);
                    let package = test_package(&report, &content, command_dir.map(|d| root.join(d)).as_deref(), root, root);
                    let mut names: Vec<_> = parsers::parse_report(&report, &content)
                        .unwrap()
                        .tests
                        .into_iter()
                        .map(|t| root_relative(t, package.as_deref(), root))
                        .map(|t| (t.file_path, t.name))
                        .collect();
                    names.sort();
                    names
                })
                .collect();
            assert!(names[0].iter().any(|(f, n)| n == expected || f.as_ref().is_some_and(|f| format!("{f} > {n}") == expected)),"{runner}: no {expected:?} in {:?}", names[0]);
            for (scenario, other) in scenarios.iter().zip(&names) {
                assert_eq!(other, &names[0], "{runner} from {scenario:?} stores other names than from {:?}", scenarios[0]);
            }
        }
    }

    /// GAF-1106: a pytest test run inside its package is stored under its module from the
    /// repository root, and the cloud still gets the name pytest wrote.
    #[test]
    fn a_pytest_module_named_from_the_root_is_sent_as_pytest_wrote_it() {
        for t in fixture_tests("pytest-junit-xunit2.xml") {
            let sent = gaffer_core::sync::cloud_identity(&t);
            let stored = root_relative(t, Some("pkgs/alpha"), Path::new("/repo"));
            assert!(stored.name.starts_with("pkgs.alpha.tests.test_checkout"), "{}", stored.name);
            assert_eq!(gaffer_core::sync::cloud_identity(&stored), sent);
        }
    }

    #[test]
    fn looked_for_names_lcov_once() {
        let patterns: Vec<String> = crate::config::DEFAULT_REPORT_PATTERNS.iter().map(|s| s.to_string()).collect();
        let shown = shown_patterns(&patterns);
        assert_eq!(shown.iter().filter(|p| p.ends_with("lcov.info")).collect::<Vec<_>>(), vec![&"**/lcov.info"]);
        assert_eq!(shown.len(), patterns.len() - 1);
    }

    #[test]
    fn playwright_shard_reads_config_shard() {
        let sharded = r#"{"config":{"shard":{"current":2,"total":4},"projects":[]},"suites":[]}"#;
        assert_eq!(playwright_shard(sharded).as_deref(), Some("2/4"));
        assert_eq!(playwright_shard(r#"{"config":{"shard":null},"suites":[]}"#), None);
        assert_eq!(playwright_shard(r#"{"config":{},"suites":[]}"#), None);
        assert_eq!(playwright_shard("not json"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_the_child_survived_skips_the_rest_and_counts_as_interrupted() {
        let marker = tempfile::tempdir().unwrap().keep().join("second-ran");
        let command = |argv: &[&str]| AffectedCommand {
            cwd: ".".to_string(),
            framework: String::new(),
            argv: argv.iter().map(|a| a.to_string()).collect(),
            run_command: argv.join(" "),
        };
        let commands = [command(&["true"]), command(&["touch", marker.to_str().unwrap()])];
        let interrupted = AtomicBool::new(true);
        let result = spawn_all(&commands, None, false, &interrupted, &AtomicI32::new(0), &mut |_| {}).unwrap();
        assert_eq!(result, (130, true));
        assert!(!marker.exists(), "the second command must not run");
    }

    /// GAF-1095: the report folder is made inside an existing cwd only, so a missing one keeps its error.
    #[test]
    fn a_missing_cwd_is_not_created_for_the_report_folder() {
        let root = tempfile::tempdir().unwrap();
        let command = AffectedCommand {
            cwd: "gone".to_string(),
            framework: "jest".to_string(),
            argv: vec!["true".to_string(), "--outputFile=.gaffer/reports/gaffer-jest.json".to_string()],
            run_command: String::new(),
        };
        let err = spawn_all(&[command], Some(root.path()), false, &AtomicBool::new(false), &AtomicI32::new(0), &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(!root.path().join("gone").exists());
    }
}
