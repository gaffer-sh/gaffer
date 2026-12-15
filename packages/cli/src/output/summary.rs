//! Enriched terminal output — ANSI-colored summary of test results.

use std::path::PathBuf;

use colored::Colorize;
use gaffer_core::types::{
    ClassificationResult, ClassifiedFailure, ComparisonResult, CoverageDelta, CoverageSummary,
    DurationAnalysis, FailureClassification, FailureSearchResult, FlakyTestResult,
    HealthScore, RecentRun, RunReport, SyncResult, TestEvent, TestHistoryEntry, TestIntelligence,
    status,
};

fn trend_arrow(trend: &str) -> &'static str {
    match trend {
        "improving" => "^",
        "declining" => "v",
        "stable" => "~",
        _ => "",
    }
}

fn plural(count: usize, word: &str) -> String {
    format!("{} {}{}", count, word, if count == 1 { "" } else { "s" })
}

/// Truncate a string at a safe UTF-8 char boundary, appending "..." if truncated.
fn truncate_ellipsis(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        return s.to_string();
    }
    let target = max_len.saturating_sub(3);
    let mut end = target;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// The test name to print after `<file> > `: a vitest JUnit name already starts
/// with its file (GAF-928), so that prefix is dropped. Stored names keep it.
fn name_after_file<'a>(file: &str, name: &'a str) -> &'a str {
    match name.strip_prefix(file).and_then(|rest| rest.strip_prefix(" > ")) {
        Some(rest) if !rest.is_empty() => rest,
        _ => name,
    }
}

/// Print the main summary line.
pub fn print_summary(passed: i32, failed: i32, skipped: i32, duration_secs: f64) {
    let mut parts = vec![
        "gaffer".bold().to_string(),
        format!("{} passed", passed).green().to_string(),
    ];
    if failed > 0 {
        parts.push(format!("{} failed", failed).red().to_string());
    }
    if skipped > 0 {
        parts.push(format!("{} skipped", skipped).yellow().to_string());
    }
    parts.push(format!("{:.1}s", duration_secs).dimmed().to_string());

    eprintln!("\n{}", parts.join("  "));
}

/// Print health score and duration analysis.
pub fn print_health(health: &HealthScore, intelligence: Option<&TestIntelligence>) {
    let label_colored = match health.label.as_str() {
        "excellent" | "good" => health.label.to_string().green(),
        "fair" => health.label.to_string().yellow(),
        _ => health.label.to_string().red(),
    };

    let mut line = match health.score {
        Some(score) => format!(
            "Health: {} ({}) {}",
            score,
            label_colored,
            trend_arrow(&health.trend),
        ),
        None => format!("Health: {}", "no data (run had no tests)".yellow()),
    };

    if let Some(intel) = intelligence {
        line.push_str(&format!(
            "  Slow: p95 {:.1}ms",
            intel.duration_analysis.p95,
        ));
    }

    eprintln!("{}", line);

    if health.zero_test_runs_7d > 0 {
        let runs = if health.zero_test_runs_7d == 1 { "run" } else { "runs" };
        eprintln!(
            "{}",
            format!(
                "Delivery: {} {} in the last 7 days delivered no test data",
                health.zero_test_runs_7d, runs
            )
            .yellow()
        );
    }
}

/// Why a test that never switched between pass and fail is still flaky (`intel::flaky`).
const DIFFERENT_ERRORS: &str = "failed with different errors on the same commit";

/// `   <file> > <name>: switched between pass and fail <flips> times in <runs> runs`.
/// A switch is counted only between back-to-back runs of the same clean commit.
fn flaky_line(t: &FlakyTestResult) -> String {
    let reason = if t.flip_count == 0 {
        DIFFERENT_ERRORS.to_string()
    } else {
        format!(
            "switched between pass and fail {} in {}",
            plural(t.flip_count as usize, "time"),
            plural(t.total_runs as usize, "run")
        )
    };
    format!("   {} > {}: {}", t.file_path, name_after_file(&t.file_path, &t.test_name), reason)
}

/// `flip_rate` in words: switches over reruns of a commit that had an earlier run.
fn flip_rate_words(rate: f64) -> String {
    if rate <= 0.0 {
        return DIFFERENT_ERRORS.to_string();
    }
    format!("switched between pass and fail in {}% of reruns on the same commit", (rate * 100.0).round() as u32)
}

/// The one Flaky section of `gaffer test` (GAF-316): this run's failures labeled
/// flaky first, then the other flaky tests from history, up to 5. Each test once.
fn flaky_lines(history: &[FlakyTestResult], failing: &[&ClassifiedFailure]) -> Vec<String> {
    let same = |f: &ClassifiedFailure, t: &FlakyTestResult| {
        f.name == t.test_name && f.file_path.as_deref().unwrap_or_default() == t.file_path
    };
    let others: Vec<_> = history.iter().filter(|t| !failing.iter().any(|f| same(f, t))).collect();
    if failing.is_empty() && others.is_empty() {
        return Vec::new();
    }

    let mut lines = vec![format!("Flaky: {}", plural(failing.len() + others.len(), "test")).yellow().to_string()];
    for f in failing {
        let line = history.iter().find(|t| same(f, t)).map(flaky_line).unwrap_or_else(|| {
            let rate = f.flip_rate.map(|r| format!(": {}", flip_rate_words(r))).unwrap_or_default();
            let file = f.file_path.as_deref().unwrap_or("-");
            format!("   {} > {}{}", file, name_after_file(file, &f.name), rate)
        });
        lines.push(format!("{}  {}", line, format!("(failed, source: {})", f.verdict().source).dimmed()));
    }
    lines.extend(others.iter().take(5).map(|t| flaky_line(t)));
    if others.len() > 5 {
        lines.push(format!("   ... and {} more", others.len() - 5));
    }
    lines
}

/// Print the Flaky section (used by `gaffer test` output).
pub fn print_flaky(history: &[FlakyTestResult], failing: &[&ClassifiedFailure]) {
    for line in flaky_lines(history, failing) {
        eprintln!("{}", line);
    }
}

/// Print failure cluster information.
pub fn print_clusters(intelligence: &TestIntelligence) {
    let clusters = &intelligence.failure_clusters;
    if clusters.is_empty() {
        return;
    }

    let total_tests: u32 = clusters.iter().map(|c| c.count).sum();
    eprintln!(
        "Clusters: {} ({}) ",
        plural(clusters.len(), "pattern"),
        plural(total_tests as usize, "test"),
    );

    for c in clusters.iter().take(3) {
        let pattern = truncate_ellipsis(&c.pattern, 60);
        eprintln!("   \"{}\" — {}", pattern, plural(c.count as usize, "test"));
    }

    if clusters.len() > 3 {
        eprintln!("   ... and {} more", clusters.len() - 3);
    }
}

/// Print coverage summary.
pub fn print_coverage(coverage: &CoverageSummary) {
    let pct = if coverage.lines.total > 0 {
        (coverage.lines.covered as f64 / coverage.lines.total as f64) * 100.0
    } else {
        0.0
    };

    let pct_colored = if pct >= 80.0 {
        format!("{:.1}%", pct).green()
    } else if pct >= 50.0 {
        format!("{:.1}%", pct).yellow()
    } else {
        format!("{:.1}%", pct).red()
    };

    eprintln!(
        "Coverage: {} lines ({}/{})",
        pct_colored, coverage.lines.covered, coverage.lines.total,
    );
}

/// Print sync result.
pub fn print_sync(result: &SyncResult) {
    if result.synced > 0 {
        eprintln!(
            "{}",
            format!("Synced: {} uploaded", plural(result.synced as usize, "run")).green()
        );
        for url in &result.dashboard_urls {
            eprintln!("   {url}");
        }
    }
    if result.unmarked > 0 {
        eprintln!(
            "{}",
            format!(
                "Sync: {} uploaded but not marked synced locally (may upload again)",
                plural(result.unmarked as usize, "run")
            )
            .yellow()
        );
    }
    if result.failed > 0 {
        eprintln!(
            "{}",
            format!("Sync: {} failed (will retry)", result.failed).yellow()
        );
    }
    if result.rate_limited > 0 {
        eprintln!(
            "{}",
            format!(
                "Sync: {} still queued, the server asked gaffer to slow down (next sync retries)",
                plural(result.rate_limited as usize, "run")
            )
            .yellow()
        );
    }
}

// =============================================================================
// Query subcommand pretty-print functions
// =============================================================================

/// Print flaky tests list (standalone, for `gaffer query flaky`).
pub fn print_flaky_list(flaky: &[FlakyTestResult]) {
    if flaky.is_empty() {
        eprintln!("No flaky tests detected.");
        return;
    }

    eprintln!("{}", format!("Flaky: {}", plural(flaky.len(), "test")).yellow());
    for t in flaky {
        eprintln!("{}, score: {:.2}", flaky_line(t), t.composite_score);
    }
}

/// Print duration analysis (for `gaffer query slowest`).
pub fn print_slowest(analysis: &DurationAnalysis) {
    if analysis.slowest_tests.is_empty() {
        eprintln!("No test data available.");
        return;
    }

    eprintln!(
        "Duration: p50 {:.1}ms  p95 {:.1}ms  p99 {:.1}ms  mean {:.1}ms",
        analysis.p50, analysis.p95, analysis.p99, analysis.mean
    );
    eprintln!();

    for (i, t) in analysis.slowest_tests.iter().enumerate() {
        eprintln!(
            "  {:>2}. {:>8.1}ms  {} > {}",
            i + 1,
            t.duration_ms,
            t.file_path,
            name_after_file(&t.file_path, &t.test_name)
        );
    }
}

/// Print recent runs table (for `gaffer query runs`).
pub fn print_runs(runs: &[RecentRun]) {
    if runs.is_empty() {
        eprintln!("No test runs found.");
        return;
    }

    eprintln!("{}", format!("Recent runs: {}", runs.len()).bold());
    eprintln!();

    for run in runs {
        let branch = run.branch.as_deref().unwrap_or("-");
        let commit = run.commit_sha.as_deref().map(|c| &c[..7.min(c.len())]).unwrap_or("-");
        let duration_secs = run.duration_ms / 1000.0;

        let status_str = if run.failed > 0 {
            format!("{} passed {} failed", run.passed, run.failed).red().to_string()
        } else {
            format!("{} passed", run.passed).green().to_string()
        };

        eprintln!(
            "  {} {} {} ({}) {:.1}s  {}",
            &run.id[..8.min(run.id.len())],
            branch.dimmed(),
            commit.dimmed(),
            status_str,
            duration_secs,
            run.framework.dimmed(),
        );
    }
}

/// Print test history timeline (for `gaffer query history`).
pub fn print_history(history: &[TestHistoryEntry]) {
    if history.is_empty() {
        eprintln!("No history found for this test.");
        return;
    }

    eprintln!(
        "{}",
        format!("History: {} entries", history.len()).bold()
    );
    eprintln!();

    for entry in history {
        let status_colored = match entry.status.as_str() {
            status::PASSED => "PASS".green().to_string(),
            status::FAILED => "FAIL".red().to_string(),
            status::SKIPPED => "SKIP".yellow().to_string(),
            other => other.dimmed().to_string(),
        };

        let branch = entry.branch.as_deref().unwrap_or("-");
        let commit = entry.commit_sha.as_deref().map(|c| &c[..7.min(c.len())]).unwrap_or("-");

        eprint!(
            "  {} {:>8.1}ms  {} {}",
            status_colored,
            entry.duration_ms,
            branch.dimmed(),
            commit.dimmed(),
        );

        if let Some(err) = &entry.error_message {
            eprint!("  {}", truncate_ellipsis(err, 80).red());
        }

        eprintln!();
    }
}

/// Print failure search results (for `gaffer query failures`).
pub fn print_failures_search(failures: &[FailureSearchResult]) {
    if failures.is_empty() {
        eprintln!("No matching failures found.");
        return;
    }

    eprintln!(
        "{}",
        format!("Failures: {} matches", failures.len()).bold()
    );
    eprintln!();

    for f in failures {
        let file = f.file_path.as_deref().unwrap_or("-");
        let branch = f.branch.as_deref().unwrap_or("-");

        eprintln!("  {} > {}", file, name_after_file(file, &f.name).red());
        if let Some(err) = &f.error_message {
            eprintln!("    {}", truncate_ellipsis(err, 100).dimmed());
        }
        let label = f.verdict.as_ref()
            .map(|v| format!("  {} (source: {})", v.label, v.source))
            .unwrap_or_default();
        eprintln!(
            "    {} {:.1}ms{}",
            branch.dimmed(),
            f.duration_ms,
            label,
        );
        eprintln!();
    }
}

/// Print comparison against a baseline branch.
pub fn print_comparison(comparison: &ComparisonResult) {
    let new_count = comparison.new_failures.len();
    let fixed_count = comparison.fixed.len();
    let pre_existing_count = comparison.pre_existing_failures.len();

    // Summary line
    let mut parts = vec![format!("vs {}: ", comparison.baseline_branch)];

    let mut stats = Vec::new();
    if new_count > 0 {
        stats.push(plural(new_count, "new failure").to_string().red().to_string());
    }
    if fixed_count > 0 {
        stats.push(format!("{} fixed", fixed_count).green().to_string());
    }
    if pre_existing_count > 0 {
        stats.push(format!("{} pre-existing", pre_existing_count).dimmed().to_string());
    }
    if stats.is_empty() {
        stats.push("no changes".dimmed().to_string());
    }
    parts.push(stats.join(", "));

    // Append deltas if significant
    if comparison.pass_rate_delta.abs() >= 0.05 {
        let sign = if comparison.pass_rate_delta > 0.0 { "+" } else { "" };
        let delta_str = format!("  pass rate {}{:.1}%", sign, comparison.pass_rate_delta);
        if comparison.pass_rate_delta > 0.0 {
            parts.push(delta_str.green().to_string());
        } else {
            parts.push(delta_str.red().to_string());
        }
    }
    if comparison.duration_delta.abs() >= 50.0 {
        let sign = if comparison.duration_delta > 0.0 { "+" } else { "" };
        let secs = comparison.duration_delta / 1000.0;
        parts.push(format!("  duration {}{:.1}s", sign, secs).dimmed().to_string());
    }

    eprintln!("{}", parts.concat());

    // Coverage delta
    if let Some(cov) = &comparison.coverage_delta {
        print_coverage_delta(cov);
    }

    // Detail lines
    for name in &comparison.new_failures {
        eprintln!("   {}  {}", "NEW".red().bold(), name);
    }
    for name in &comparison.fixed {
        eprintln!("   {}  {}", "FIX".green().bold(), name);
    }
}

/// Print coverage delta from comparison.
pub fn print_coverage_delta(delta: &CoverageDelta) {
    let format_delta = |val: f64, label: &str| -> String {
        if val.abs() < 0.05 {
            return String::new();
        }
        let sign = if val > 0.0 { "+" } else { "" };
        format!("{}{:.1}% {}", sign, val, label)
    };

    let parts: Vec<String> = [
        format_delta(delta.lines_delta, "lines"),
        format_delta(delta.branches_delta, "branches"),
        format_delta(delta.functions_delta, "functions"),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect();

    if !parts.is_empty() {
        let detail = parts.join(", ");
        let colored = if delta.lines_delta >= 0.0 {
            format!("  coverage: {}", detail).green().to_string()
        } else {
            format!("  coverage: {}", detail).red().to_string()
        };
        eprintln!("{}", colored);
    }
}

/// Print classified failures grouped by classification type. Flaky failures
/// print in the Flaky section (`print_flaky`) instead.
pub fn print_classification(classification: &ClassificationResult) {
    if classification.classified_failures.is_empty() {
        return;
    }

    let new: Vec<_> = classification.classified_failures.iter()
        .filter(|f| f.classification == FailureClassification::New)
        .collect();
    let pre_existing: Vec<_> = classification.classified_failures.iter()
        .filter(|f| f.classification == FailureClassification::PreExisting)
        .collect();
    let unknown: Vec<_> = classification.classified_failures.iter()
        .filter(|f| f.classification == FailureClassification::Unknown)
        .collect();

    if !new.is_empty() {
        eprintln!("{}", format!("New failures: {}", new.len()).red().bold());
        for f in &new {
            eprintln!("{}", classified_line(f));
        }
    }

    if !pre_existing.is_empty() {
        eprintln!("{}", format!("Pre-existing: {}", pre_existing.len()).dimmed());
        for f in &pre_existing {
            eprintln!("{}", classified_line(f));
        }
    }

    if !unknown.is_empty() {
        eprintln!("{}", format!("Unclassified: {}", unknown.len()).dimmed());
        for f in &unknown {
            eprintln!("{}", classified_line(f));
        }
    }

    if let Some(at) = classification.classified_failures.iter().find_map(|f| f.server_verdict.as_ref()?.computed_at.as_deref()) {
        eprintln!("{}", format!("Server labels read at {}", at).dimmed());
    }
}

/// `   <file> > <name>  (<detail>, source: <server|local>)`.
fn classified_line(f: &ClassifiedFailure) -> String {
    let verdict = f.verdict();
    let mut details = Vec::new();
    if let Some(rate) = f.flip_rate {
        details.push(flip_rate_words(rate));
    }
    if let Some(since) = &verdict.failing_since {
        details.push(format!("failing on main since {}", since.commit_sha.chars().take(7).collect::<String>()));
    }
    details.push(format!("source: {}", verdict.source));
    let file = f.file_path.as_deref().unwrap_or("-");
    format!("   {} > {}  {}", file, name_after_file(file, &f.name), format!("({})", details.join(", ")).dimmed())
}

/// Print per-failure error messages and stack traces. Unlike cluster/history
/// output, errors are not truncated — `--show-errors` gives full diagnostic output.
pub fn print_errors(failures: &[&TestEvent]) {
    if failures.is_empty() {
        return;
    }

    eprintln!(
        "\n{}",
        format!("Errors: {}", plural(failures.len(), "failed test")).red()
    );

    for t in failures {
        let file = t.file_path.as_deref().unwrap_or("unknown");
        eprintln!(
            "\n  {}  {} > {}",
            "FAIL".red().bold(),
            file,
            name_after_file(file, &t.name),
        );

        if let Some(error) = &t.error {
            for line in error.lines() {
                eprintln!("       {}", line);
            }
        }
    }
}

/// Print context files modified during the test run. Paths are expected to be
/// relative to the project root (as produced by `discover_context_files`).
pub fn print_context(context_files: &[PathBuf]) {
    if context_files.is_empty() {
        return;
    }

    eprintln!(
        "\n{}",
        format!(
            "Context: {} modified during run",
            plural(context_files.len(), "file")
        )
        .dimmed()
    );

    for path in context_files {
        eprintln!("  {}", path.display());
    }
}

/// In place of the report when the wrapped command failed and gaffer read no tests (GAF-793).
/// Some runners (plain `cargo test`) write no report even when tests ran, so this
/// does not claim that no test ran.
pub fn print_no_results(exit_code: i32, sync_result: Option<&SyncResult>) {
    eprintln!(
        "\n{}",
        format!(
            "gaffer  the command exited with code {exit_code} and gaffer read no test results \
             (it likely failed before any test ran; check the output above)"
        )
        .red()
    );
    if let Some(sync) = sync_result {
        print_sync(sync);
    }
}

/// In place of the report when plain `cargo test` ran and gaffer read no tests: libtest writes
/// no report file, so this names the runner that does (GAF-929).
pub fn print_cargo_test_no_results(exit_code: i32, nextest_profile: bool, sync_result: Option<&SyncResult>) {
    let [first, second] = cargo_test_no_results_lines(exit_code, nextest_profile);
    let first = if exit_code == 0 { first.yellow() } else { first.red() };
    eprintln!("\n{first}\n{second}");
    if let Some(sync) = sync_result {
        print_sync(sync);
    }
}

fn cargo_test_no_results_lines(exit_code: i32, nextest_profile: bool) -> [String; 2] {
    let how = if nextest_profile {
        "Run your tests with cargo-nextest to get results: cargo nextest run --profile ci"
    } else {
        "Run your tests with cargo-nextest and a JUnit profile to get results: \
         cargo nextest run --profile ci (`gaffer init` shows the setup)"
    };
    [
        format!("gaffer  cargo test writes no report file, so gaffer read no test results (the command exited with code {exit_code})."),
        format!("        {how}"),
    ]
}

/// Print the full enriched report.
#[allow(clippy::too_many_arguments)]
pub fn print_report(report: &RunReport, exit_code: i32, failures: &[&TestEvent], context_files: &[PathBuf], coverage: Option<&CoverageSummary>, sync_result: Option<&SyncResult>, comparison: Option<&ComparisonResult>, classification: &ClassificationResult) {
    let duration_secs = report.summary.duration / 1000.0;
    print_summary(
        report.summary.passed,
        report.summary.failed,
        report.summary.skipped,
        duration_secs,
    );

    // A crashed setup, a coverage threshold or a chained command can each exit non-zero on an all-pass report (GAF-727).
    if exit_code != 0 && report.summary.failed == 0 && report.summary.total > 0 {
        eprintln!(
            "{}",
            format!(
                "Runner exited {exit_code} with no failed tests in the report: the run may be incomplete. \
                 Check its output for setup or collection errors, a coverage threshold, or a later command."
            )
            .red()
        );
        eprintln!("Health: {}", format!("not shown (runner exited {exit_code})").yellow());
    } else if let Some(health) = &report.health {
        print_health(health, report.intelligence.as_ref());
    }

    let flaky_failures: Vec<_> = classification.classified_failures.iter()
        .filter(|f| f.classification == FailureClassification::Flaky)
        .collect();
    print_flaky(report.intelligence.as_ref().map_or(&[], |i| &i.flaky_tests[..]), &flaky_failures);

    if let Some(intel) = &report.intelligence {
        print_clusters(intel);
    }

    if let Some(cmp) = comparison {
        print_comparison(cmp);
    }

    if !classification.classified_failures.is_empty() {
        print_classification(classification);
    }

    print_errors(failures);
    print_context(context_files);

    if let Some(cov) = coverage {
        print_coverage(cov);
    }

    if let Some(sync) = sync_result {
        print_sync(sync);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(file: &str, name: &str, flips: u32) -> FlakyTestResult {
        FlakyTestResult {
            test_name: name.into(),
            file_path: file.into(),
            flip_rate: f64::from(flips) / 10.0,
            flip_count: flips,
            total_runs: 10,
            composite_score: 0.0,
            last_flipped_at: None,
        }
    }

    fn flaky_failure(file: &str, name: &str, flip_rate: Option<f64>, server: bool) -> ClassifiedFailure {
        ClassifiedFailure {
            name: name.into(),
            file_path: Some(file.into()),
            error: None,
            duration_ms: 1.0,
            classification: FailureClassification::Flaky,
            flip_rate,
            server_verdict: server.then(|| gaffer_core::types::Verdict {
                label: "flaky".into(),
                source: "server".into(),
                failing_since: None,
                computed_at: None,
            }),
        }
    }

    #[test]
    fn flaky_lines_list_a_failing_flaky_test_once() {
        colored::control::set_override(false);
        let history = [history("a.ts", "login", 4), history("b.ts", "timeout", 2)];
        let failing = flaky_failure("a.ts", "login", Some(0.4), false);
        let server_only = flaky_failure("c.ts", "retry", None, true);

        let lines = flaky_lines(&history, &[&failing, &server_only]);

        assert_eq!(
            lines,
            [
                "Flaky: 3 tests",
                "   a.ts > login: switched between pass and fail 4 times in 10 runs  (failed, source: local)",
                "   c.ts > retry  (failed, source: server)",
                "   b.ts > timeout: switched between pass and fail 2 times in 10 runs",
            ]
        );
    }

    #[test]
    fn cargo_test_lines_name_the_exit_code_and_nextest() {
        for code in [0, 101] {
            let lines = cargo_test_no_results_lines(code, false);
            assert_eq!(
                lines[0],
                format!("gaffer  cargo test writes no report file, so gaffer read no test results (the command exited with code {code}).")
            );
            assert_eq!(
                lines[1],
                "        Run your tests with cargo-nextest and a JUnit profile to get results: cargo nextest run --profile ci (`gaffer init` shows the setup)"
            );
            assert!(lines.iter().all(|l| !l.contains("0 passed") && !l.contains("no data (run had no tests)")));
        }
    }

    #[test]
    fn cargo_test_lines_drop_the_profile_hint_when_nextest_has_one() {
        let lines = cargo_test_no_results_lines(101, true);
        assert_eq!(lines[1], "        Run your tests with cargo-nextest to get results: cargo nextest run --profile ci");
    }

    #[test]
    fn flaky_lines_cap_history_only_tests_at_five() {
        colored::control::set_override(false);
        let history: Vec<_> = (0..7).map(|i| history("a.ts", &format!("t{i}"), 1)).collect();

        let lines = flaky_lines(&history, &[]);

        assert_eq!(lines.len(), 7);
        assert_eq!(lines[0], "Flaky: 7 tests");
        assert_eq!(lines[6], "   ... and 2 more");
    }

    #[test]
    fn flaky_lines_word_a_rate_without_history() {
        colored::control::set_override(false);
        let failing = flaky_failure("a.ts", "login", Some(0.4), false);

        let lines = flaky_lines(&[], &[&failing]);

        assert_eq!(
            lines[1],
            "   a.ts > login: switched between pass and fail in 40% of reruns on the same commit  (failed, source: local)"
        );
    }

    #[test]
    fn flaky_lines_name_different_errors_when_a_test_never_flipped() {
        colored::control::set_override(false);
        let history = [history("a.ts", "login", 0)];

        let lines = flaky_lines(&history, &[]);

        assert_eq!(lines[1], "   a.ts > login: failed with different errors on the same commit");
    }

    #[test]
    fn flaky_lines_name_different_errors_for_a_zero_rate_without_history() {
        colored::control::set_override(false);
        let failing = flaky_failure("a.ts", "login", Some(0.0), false);

        let lines = flaky_lines(&[], &[&failing]);

        assert_eq!(
            lines[1],
            "   a.ts > login: failed with different errors on the same commit  (failed, source: local)"
        );
    }

    #[test]
    fn name_after_file_drops_only_a_leading_file_prefix() {
        let file = "tests/f.spec.ts";
        assert_eq!(name_after_file(file, "tests/f.spec.ts > auth > login"), "auth > login");
        assert_eq!(name_after_file(file, "auth > login"), "auth > login");
        assert_eq!(name_after_file(file, "auth > tests/f.spec.ts > login"), "auth > tests/f.spec.ts > login");
        assert_eq!(name_after_file(file, "tests/g.spec.ts > login"), "tests/g.spec.ts > login");
        assert_eq!(name_after_file(file, "tests/f.spec.ts"), "tests/f.spec.ts");
        assert_eq!(name_after_file(file, "tests/f.spec.ts > "), "tests/f.spec.ts > ");
    }

    #[test]
    fn flaky_lines_print_a_vitest_file_once() {
        colored::control::set_override(false);
        let failing = flaky_failure("tests/f.spec.ts", "tests/f.spec.ts > auth > login", None, false);

        let lines = flaky_lines(&[], &[&failing]);

        assert_eq!(lines[1], "   tests/f.spec.ts > auth > login  (failed, source: local)");
    }

    #[test]
    fn classified_line_prints_a_vitest_file_once() {
        colored::control::set_override(false);
        let mut failure = flaky_failure("tests/f.spec.ts", "tests/f.spec.ts > auth > login", None, false);
        failure.classification = FailureClassification::New;

        assert_eq!(classified_line(&failure), "   tests/f.spec.ts > auth > login  (source: local)");
    }
}
