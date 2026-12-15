//! `gaffer test -- <cmd>` — spawn child process, parse artifacts, store, analyze, sync.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use gaffer_core::parsers;
use gaffer_core::types::{CoverageSummary, GafferConfig, RunMetadata, RunSummary, TestEvent, status};
use gaffer_core::GafferCore;

use crate::config::Config;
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

/// Run the test command: spawn child, parse reports, store, analyze, print, sync.
#[allow(clippy::too_many_arguments)]
pub fn run(config: &Config, command: &[String], explicit_reports: &[String], format: &OutputFormat, show_errors: bool, compare: Option<&str>, fail_on: Option<&FailOn>, shard: Option<String>) -> Result<i32> {
    // 1. Detect git metadata
    let branch = git::detect_branch();
    let commit = git::detect_commit();
    let ci_provider = git::detect_ci_provider();
    let mut ci = git::detect_ci_context(ci_provider.as_deref(), shard);
    let dirty = git::detect_dirty();
    // Not known clean, so flaky detection leaves it out (db::get_historical_test_results).
    let tree_unknown = commit.is_some() && dirty.is_none();

    // 2. Initialize gaffer-core
    let core = Arc::new(GafferCore::new(GafferConfig {
        token: config.token.clone(),
        api_url: config.api_url.clone(),
        project_root: config.project_root.to_string_lossy().to_string(),
    })
    .context("Failed to initialize gaffer")?);

    // 3. Create test run
    let run_id = core
        .start_run(RunMetadata {
            branch,
            commit,
            ci_provider,
            framework: "cli".to_string(),
            dirty,
        })
        .context("Failed to start run")?;

    // 4. Spawn child process
    // In JSON mode, redirect child stdout to stderr so only gaffer's JSON goes to stdout.
    let json_mode = matches!(format, OutputFormat::Json);
    // Linux stamps mtimes from a coarse clock up to one tick behind now(), so a report written at once can predate it.
    let run_start = std::time::SystemTime::now() - std::time::Duration::from_millis(100);
    // A first signal only waits for the child, so the runner can shut down cleanly; a second
    // one, or any after the child ended, exits gaffer, recording the run as interrupted unless a
    // sync holds the database (then the stale-run sweep ends it).
    // The handler runs on its own thread, so the child can die of the same Ctrl-C before it.
    const CHILD_RUNNING: i32 = i32::MIN;
    let interrupted = Arc::new(AtomicBool::new(false));
    let child_code = Arc::new(AtomicI32::new(CHILD_RUNNING));
    let (flag, code, handler_core, handler_run_id) = (Arc::clone(&interrupted), Arc::clone(&child_code), Arc::clone(&core), run_id.clone());
    if let Err(e) = ctrlc::set_handler(move || {
        let code = code.load(Ordering::SeqCst);
        if flag.swap(true, Ordering::SeqCst) || code != CHILD_RUNNING {
            if handler_core.try_interrupt_run(&handler_run_id) {
                eprintln!("[gaffer] Interrupted: run recorded as interrupted");
            }
            // Pass on 128 + signal when the child died of this signal, as the main path does.
            std::process::exit(if code > 128 { code } else { 130 });
        }
    }) {
        eprintln!("[gaffer] Warning: could not install the Ctrl-C handler: {}", e);
    }
    let start = std::time::Instant::now();
    let child_result = spawn_child(command, json_mode);
    child_code.store(*child_result.as_ref().unwrap_or(&1), Ordering::SeqCst);
    let exit_code = child_result.inspect_err(|_| fail_run(&core, &run_id))?;
    let duration_ms = start.elapsed().as_millis() as f64;

    // 130 and 143 (128 + SIGINT/SIGTERM): the child can die of a group Ctrl-C before the handler sets the flag.
    if (interrupted.load(Ordering::SeqCst) && exit_code != 0) || matches!(exit_code, 130 | 143) {
        interrupt_run(&core, &run_id);
        return Ok(exit_code);
    }

    // 5. Discover report files (only files written during this run)
    // When --report is passed with literal file paths (not globs), resolve them directly.
    // Otherwise, use glob-based discovery with freshness filtering.
    let post_test_start = std::time::Instant::now();
    let report_files = if !explicit_reports.is_empty() {
        resolve_explicit_reports(explicit_reports, &config.project_root, run_start)
    } else {
        discovery::discover_reports(&config.project_root, &config.report_patterns, run_start)
    };
    debug_timing!("[gaffer] Discovery: {} files in {:.1}ms", report_files.len(), post_test_start.elapsed().as_secs_f64() * 1000.0);

    // 6. Parse reports: separate test reports from coverage files
    let parse_start = std::time::Instant::now();
    let mut all_tests: Vec<TestEvent> = Vec::new();
    let mut framework = "unknown".to_string();
    let mut coverage_file: Option<(String, String)> = None; // (content, filename)
    let mut coverage_summary: Option<CoverageSummary> = None;
    let mut recognized_files = 0;
    let mut parse_failures: Vec<String> = Vec::new();

    for path in &report_files {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[gaffer] Warning: could not read {}: {}", path.display(), e);
                continue;
            }
        };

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
                        if framework == "unknown" {
                            framework = report.framework.clone();
                        }
                        if ci.shard.is_none() && report.framework == "playwright" {
                            ci.shard = playwright_shard(&content);
                        }
                        all_tests.extend(report.tests);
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
    debug_timing!("[gaffer] Parse: {} tests from {} files in {:.1}ms", all_tests.len(), report_files.len(), parse_start.elapsed().as_secs_f64() * 1000.0);

    // 7. Update framework if detected from reports
    if framework != "unknown" {
        if let Err(e) = core.update_framework(&run_id, &framework) {
            eprintln!("[gaffer] Warning: failed to update framework: {}", e);
        }
    }

    // 8. Record tests
    let record_start = std::time::Instant::now();
    for test in &all_tests {
        if let Err(e) = core.record_test(&run_id, test) {
            eprintln!("[gaffer] Warning: failed to record test: {}", e);
        }
    }
    debug_timing!("[gaffer] Record tests: {} inserts in {:.1}ms", all_tests.len(), record_start.elapsed().as_secs_f64() * 1000.0);

    // 9. Record coverage if present
    let cov_start = std::time::Instant::now();
    if let Some((content, filename)) = &coverage_file {
        match core.record_coverage(&run_id, content, filename) {
            Ok(cov) => coverage_summary = Some(cov),
            Err(e) => eprintln!("[gaffer] Warning: failed to parse coverage: {}", e),
        }
    }
    if coverage_file.is_some() {
        debug_timing!("[gaffer] Coverage: {:.1}ms", cov_start.elapsed().as_secs_f64() * 1000.0);
    }

    // 10. Collect failures (always needed for JSON; used by --show-errors for human output)
    let failures: Vec<&TestEvent> = all_tests.iter().filter(|t| t.status == status::FAILED).collect();

    let context_files: Vec<PathBuf> = if show_errors && !failures.is_empty() {
        discovery::discover_context_files(&config.project_root, run_start, &report_files)
    } else {
        Vec::new()
    };

    // 11. Build summary and finalize
    let passed = all_tests.iter().filter(|t| t.status == status::PASSED).count() as i32;
    let failed = failures.len() as i32;
    let skipped = all_tests.len() as i32 - passed - failed;
    let run_summary = RunSummary {
        total: all_tests.len() as i32,
        passed,
        failed,
        skipped,
        duration: duration_ms,
    };

    let end_run_start = std::time::Instant::now();
    let report = core
        .end_run_with_ci(&run_id, &run_summary, ci)
        .inspect_err(|_| fail_run(&core, &run_id))
        .context("Failed to end run")?;
    debug_timing!("[gaffer] End run (finalize + intelligence + payload): {:.1}ms", end_run_start.elapsed().as_secs_f64() * 1000.0);

    let sync_result = match core.sync() {
        Ok(result) => Some(result),
        Err(e) => {
            eprintln!("[gaffer] Warning: sync failed: {}", e);
            None
        }
    };

    // 13. Compare against baseline branch if --compare is set.
    // Comparison is non-critical — the user's test results, sync, and exit code are all
    // independent. All error paths degrade to a warning + skip so the run completes normally.
    let comparison = if let Some(baseline_branch) = compare {
        match core.compare_run(&run_id, &run_summary, baseline_branch) {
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

    // 14. Classify failures against baseline branch
    let classify_start = std::time::Instant::now();
    let baseline_branch = compare
        .map(|s| s.to_string())
        .or_else(git::detect_default_branch);
    let mut classification = core.classify_failures(
        &run_id,
        baseline_branch.as_deref(),
        &all_tests,
    );
    debug_timing!("[gaffer] Classification: {:.1}ms", classify_start.elapsed().as_secs_f64() * 1000.0);
    if tree_unknown && failed > 0 {
        eprintln!("[gaffer] Warning: flaky detection skips this run: git could not tell whether the working tree had uncommitted changes.");
    }
    // Timed apart: this waits on the server for up to 20 s.
    let label_start = std::time::Instant::now();
    core.label_failures(&run_id, sync_result.as_ref(), &mut classification);
    debug_timing!("[gaffer] Server labels: {:.1}ms", label_start.elapsed().as_secs_f64() * 1000.0);

    debug_timing!("[gaffer] Total post-test: {:.1}ms", post_test_start.elapsed().as_secs_f64() * 1000.0);

    match format {
        OutputFormat::Human if report.summary.total == 0 && framework::is_cargo_test(command) => {
            let nextest_profile = framework::CiContext::detect(&config.project_root, &git::repo_root(&config.project_root)).nextest_junit;
            summary::print_cargo_test_no_results(exit_code, nextest_profile, sync_result.as_ref());
        }
        OutputFormat::Human if exit_code != 0 && report.summary.total == 0 => {
            summary::print_no_results(exit_code, sync_result.as_ref());
        }
        OutputFormat::Human => {
            let error_failures = if show_errors { &failures[..] } else { &[] };
            summary::print_report(&report, exit_code, error_failures, &context_files, coverage_summary.as_ref(), sync_result.as_ref(), comparison.as_ref(), &classification);
        }
        OutputFormat::Json => {
            if let Err(e) = json::print_json(&report, &failures, &context_files, coverage_summary.as_ref(), sync_result.as_ref(), comparison.as_ref(), &classification) {
                eprintln!("[gaffer] Error: failed to serialize JSON output: {}", e);
            }
        }
    }

    // The wrapped command's exit code stands either way: a missing upload never fails the run.
    if let Some(reason) = &config.oidc_error {
        eprintln!("\n[gaffer] Error: results were not uploaded. {reason}");
    } else if config.token.is_none() {
        eprintln!(
            "\n[gaffer] Results were not uploaded: no project token. \
             Run `gaffer login`. In CI, set GAFFER_PROJECT_TOKEN or pass --token <gfr_…>."
        );
    }

    // Printed after the summary so a "0 passed" is never read without its cause (GAF-536).
    for failure in &parse_failures {
        eprintln!("\n[gaffer] A report could not be parsed, so its tests are not included in this run: {}", failure);
    }

    if report_files.is_empty() {
        if !explicit_reports.is_empty() {
            eprintln!(
                "\n[gaffer] No report files found at the specified --report path(s). \
                 Check that the path is correct and the file exists after your test command runs."
            );
        } else {
            eprintln!(
                "\n[gaffer] No report files found. Looked for files written during this run matching:\n  {}\n\
                 \n\
                 Configure patterns in gaffer.toml:\n\
                 \n\
                 [test]\n\
                 report_patterns = [\"**/test-reports/**/*.xml\", \"**/coverage/lcov.info\"]\n\
                 \n\
                 Or use: gaffer test --report path/to/junit.xml -- <command>",
                config.report_patterns.join("\n  ")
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

/// Spawn a child process. When `redirect_stdout` is true, the child's stdout
/// is sent to stderr so that only gaffer's JSON output occupies stdout.
fn spawn_child(command: &[String], redirect_stdout: bool) -> Result<i32> {
    if command.is_empty() {
        anyhow::bail!("No command provided. Usage: gaffer test -- <command>");
    }

    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]);

    if redirect_stdout {
        cmd.stdout(std::process::Stdio::from(std::io::stderr()));
        debug_timing!("[gaffer] JSON mode: child stdout redirected to stderr");
    }

    let status = cmd
        .status()
        .context(format!("Failed to spawn '{}'", command[0]))?;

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

/// Resolve explicit --report paths. Handles both literal file paths and glob patterns.
/// Literal paths are resolved directly (absolute or relative to project root).
/// Glob patterns (containing * or ?) are passed through glob-based discovery.
fn resolve_explicit_reports(
    reports: &[String],
    project_root: &std::path::Path,
    not_before: std::time::SystemTime,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut glob_patterns = Vec::new();

    for report in reports {
        let is_glob = report.contains('*') || report.contains('?');
        if is_glob {
            glob_patterns.push(report.clone());
        } else {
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

    // Any glob patterns go through the standard discovery path
    if !glob_patterns.is_empty() {
        files.extend(discovery::discover_reports(project_root, &glob_patterns, not_before));
    }

    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playwright_shard_reads_config_shard() {
        let sharded = r#"{"config":{"shard":{"current":2,"total":4},"projects":[]},"suites":[]}"#;
        assert_eq!(playwright_shard(sharded).as_deref(), Some("2/4"));
        assert_eq!(playwright_shard(r#"{"config":{"shard":null},"suites":[]}"#), None);
        assert_eq!(playwright_shard(r#"{"config":{},"suites":[]}"#), None);
        assert_eq!(playwright_shard("not json"), None);
    }
}
