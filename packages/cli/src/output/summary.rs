//! Enriched terminal output — ANSI-colored summary of test results.

use std::path::PathBuf;

use colored::Colorize;
use gaffer_core::types::{
    ClassificationResult, ClassifiedFailure, ComparisonResult, CoverageDelta, CoverageSummary,
    DurationAnalysis, FailureClassification, FailureSearchResult, FlakyTestResult,
    HealthScore, RecentRun, RunReport, SelectionReport, SyncResult, TestEvent, TestHistoryEntry, TestIntelligence,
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

/// An error on one row: its lines joined with single spaces, then cut to `max_len`.
fn error_line(err: &str, max_len: usize) -> String {
    truncate_ellipsis(&err.split_whitespace().collect::<Vec<_>>().join(" "), max_len)
}

/// The test name to print after `<file> > `: a vitest JUnit name already starts
/// with its file (GAF-928), so that prefix is dropped. Stored names keep it.
fn name_after_file<'a>(file: &str, name: &'a str) -> &'a str {
    match name.strip_prefix(file).and_then(|rest| rest.strip_prefix(" > ")) {
        Some(rest) if !rest.is_empty() => rest,
        _ => name,
    }
}

/// `<file> > <name>`, or the name alone for a test with no file (GAF-1089).
fn test_label(file: Option<&str>, name: &str) -> String {
    match file.filter(|f| !f.is_empty()) {
        Some(file) => format!("{} > {}", file, name_after_file(file, name)),
        None => name.to_string(),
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

    // No earlier score (a first run, or an `--affected` subset): no trend to show (GAF-1094).
    let mut line = match (health.score, health.previous_score) {
        (Some(score), Some(_)) => format!("Health: {} ({}) {}", score, label_colored, trend_arrow(&health.trend)),
        (Some(score), None) => format!("Health: {} ({})", score, label_colored),
        (None, _) => format!("Health: {}", "no data (run had no tests)".yellow()),
    };

    if let Some(intel) = intelligence {
        line.push_str(&format!(
            "  Slow: p95 {:.1}ms",
            intel.duration_analysis.p95,
        ));
    }

    eprintln!("{}", line);

    // A run of `gaffer test` that delivered tests is not told about earlier runs that did not.
    let delivered = intelligence.is_some() && health.score.is_some();
    if health.zero_test_runs_7d > 0 && !delivered {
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
    format!("   {}: {}", test_label(Some(&t.file_path), &t.test_name), reason)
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
    let mut others: Vec<_> = history.iter().filter(|t| !failing.iter().any(|f| same(f, t))).collect();
    // Flaky tests this run did not run go last, marked so (GAF-1100).
    others.sort_by_key(|t| t.in_run == Some(false));
    if failing.is_empty() && others.is_empty() {
        return Vec::new();
    }

    let mut lines = vec![format!("Flaky: {}", plural(failing.len() + others.len(), "test")).yellow().to_string()];
    for f in failing {
        let line = history.iter().find(|t| same(f, t)).map(flaky_line).unwrap_or_else(|| {
            let rate = f.flip_rate.map(|r| format!(": {}", flip_rate_words(r))).unwrap_or_default();
            format!("   {}{}", test_label(f.file_path.as_deref(), &f.name), rate)
        });
        lines.push(format!("{}  {}", line, format!("(failed, source: {})", f.verdict().source).dimmed()));
    }
    lines.extend(others.iter().take(5).map(|t| match t.in_run {
        Some(false) => format!("{}  {}", flaky_line(t), "(not in this run)".dimmed()),
        _ => flaky_line(t),
    }));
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

    let patterns: Vec<&str> = clusters.iter().map(|c| c.pattern.as_str()).collect();
    for c in clusters.iter().take(3) {
        eprintln!("   \"{}\" — {}", cluster_label(&c.pattern, &patterns, 60), plural(c.count as usize, "test"));
    }

    if clusters.len() > 3 {
        eprintln!("   ... and {} more", clusters.len() - 3);
    }
}

/// A cluster's pattern cut to `max_len`. When another pattern shares more than the part that
/// would show (Jest's `expect(received).toBe(expected)` header), it starts at the word where
/// they part (`…Expected: 16 Received: 15`), so different errors never print the same label.
fn cluster_label(pattern: &str, all: &[&str], max_len: usize) -> String {
    let shared = all
        .iter()
        .filter(|other| **other != pattern)
        .map(|other| pattern.bytes().zip(other.bytes()).take_while(|(a, b)| a == b).count())
        .max()
        .unwrap_or(0);
    if shared + 3 < max_len || shared >= pattern.len() {
        return truncate_ellipsis(pattern, max_len);
    }
    let cut = (0..=shared).rev().find(|&i| pattern.is_char_boundary(i)).unwrap_or(0);
    let word_start = |end: usize| pattern[..end].rfind(' ').map_or(0, |i| i + 1);
    let mut start = word_start(cut);
    // Keep the key of a `Key: value` pair whose value differs.
    if start > 1 && pattern[..start - 1].ends_with(':') {
        start = word_start(start - 1);
    }
    format!("…{}", truncate_ellipsis(&pattern[start..], max_len - 1))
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

/// One line per project the runs went to, named by the server or, from an
/// older server, by id. Runs whose response named no project share a plain line.
fn synced_lines(result: &SyncResult) -> Vec<String> {
    // Keyed on the id: two projects may share a name.
    let mut projects: Vec<(&str, &str, usize)> = Vec::new();
    for report in &result.reports {
        match projects.iter_mut().find(|(id, _, _)| *id == report.project_id) {
            Some((_, _, count)) => *count += 1,
            None => projects.push((&report.project_id, report.project_name.as_deref().unwrap_or(&report.project_id), 1)),
        }
    }
    let mut lines: Vec<String> = projects
        .iter()
        .map(|(id, label, count)| {
            let shared = projects.iter().filter(|(_, l, _)| l == label).count() > 1;
            let label = if shared { format!("{label} ({id})") } else { (*label).to_string() };
            format!("Synced to {label}: {} uploaded", plural(*count, "run"))
        })
        .collect();
    let unnamed = (result.synced as usize).saturating_sub(result.reports.len());
    if unnamed > 0 {
        lines.push(format!("Synced: {} uploaded", plural(unnamed, "run")));
    }
    lines
}

/// Print sync result.
pub fn print_sync(result: &SyncResult) {
    if result.synced > 0 {
        for line in synced_lines(result) {
            eprintln!("{}", line.green());
        }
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
    if result.unsaved && result.failed + result.rate_limited > 0 {
        eprintln!("{}", "Sync: the upload failed, and this run cannot be sent again because it was not saved".yellow());
        return;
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
            "  {:>2}. {:>8.1}ms  {}",
            i + 1,
            t.duration_ms,
            test_label(Some(&t.file_path), &t.test_name)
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

        let skipped = if run.skipped > 0 { format!(" {} skipped", run.skipped) } else { String::new() };
        // Gaffer reads the reports after the command ends, so an interrupted run has no counts and no framework.
        if run.status == "interrupted" {
            eprintln!("  {} {} {} ({})", &run.id[..8.min(run.id.len())], branch.dimmed(), commit.dimmed(), "interrupted, no results read".yellow());
            continue;
        }

        let status_str = if run.failed > 0 {
            format!("{} passed {} failed{}", run.passed, run.failed, skipped).red().to_string()
        } else {
            format!("{} passed{}", run.passed, skipped).green().to_string()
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
            "  {} {:>8.1}ms  {} {}  {}",
            status_colored,
            entry.duration_ms,
            branch.dimmed(),
            commit.dimmed(),
            test_label(entry.file_path.as_deref(), &entry.name),
        );

        if let Some(err) = &entry.error_message {
            eprint!("  {}", error_line(err, 80).red());
        }

        eprintln!();
    }
}

/// Print how often `--affected` would have skipped a failed test (for `gaffer query selection`).
pub fn print_selection(report: &SelectionReport) {
    if report.runs_audited == 0 {
        eprintln!("No audited runs yet. A full `gaffer test` run is audited when files changed against the default branch.");
        return;
    }

    eprintln!("{}", format!("{} audited, {} with a failed test that --affected would have skipped", plural(report.runs_audited, "run"), report.runs_with_miss).bold());
    eprintln!("Only {} could show one: a test failed, and --affected would not have run everything.", report.runs_that_could_miss);
    if report.unplaced_tests > 0 {
        eprintln!("Not counted: {} that could not be matched to a file.", plural(report.unplaced_tests, "failed test"));
    }

    for run in &report.misses {
        let commit = run.commit_sha.as_deref().map(|c| &c[..7.min(c.len())]).unwrap_or("-");
        eprintln!();
        eprintln!("  {} {} {}", &run.run_id[..8.min(run.run_id.len())], run.branch.as_deref().unwrap_or("-").dimmed(), commit.dimmed());
        for t in &run.audit.missed_tests {
            let unsure = if t.classification == FailureClassification::Unknown { "  (no default-branch run to compare with: it may have failed before)" } else { "" };
            eprintln!("    {}{}", test_label(t.file.as_deref(), &t.name).red(), unsure);
        }
        eprintln!("    changed: {}", run.audit.changed_files.join(", ").dimmed());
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
        let branch = f.branch.as_deref().unwrap_or("-");

        eprintln!("  {}", test_label(f.file_path.as_deref(), &f.name).red());
        if let Some(err) = &f.error_message {
            eprintln!("    {}", error_line(err, 100).dimmed());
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
    let new_count = comparison.new_tests.len();
    let fixed_count = comparison.fixed_tests.len();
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
        stats.push("no new or fixed failures".dimmed().to_string());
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
    for line in comparison_lines(comparison) {
        eprintln!("{}", line);
    }
}

/// `   NEW  <file> > <name>` and `   FIX  <file> > <name>`, labelled like the New failures section.
fn comparison_lines(comparison: &ComparisonResult) -> Vec<String> {
    let line = |tag: String, (file, name): &(String, String)| {
        format!("   {}  {}", tag, test_label(Some(file.as_str()).filter(|f| !f.is_empty()), name))
    };
    let new = comparison.new_tests.iter().map(|t| line("NEW".red().bold().to_string(), t));
    let fixed = comparison.fixed_tests.iter().map(|t| line("FIX".green().bold().to_string(), t));
    new.chain(fixed).collect()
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
    format!("   {}  {}", test_label(f.file_path.as_deref(), &f.name), format!("({})", details.join(", ")).dimmed())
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
        eprintln!("\n  {}  {}", "FAIL".red().bold(), test_label(t.file_path.as_deref(), &t.name));

        // Gradle repeats the message as the first lines of the stack.
        let error = t.error.as_ref().filter(|e| !t.error_stack.as_ref().is_some_and(|s| s.trim_start().starts_with(e.trim())));
        for text in [error, t.error_stack.as_ref()].into_iter().flatten() {
            for line in text.lines() {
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
/// Many runners write no report unless told to, so this does not guess whether any test ran.
pub fn print_no_results(exit_code: i32, sync_result: Option<&SyncResult>) {
    eprintln!(
        "\n{}",
        format!(
            "gaffer  the command exited with code {exit_code} and gaffer read no test results (check the output above)"
        )
        .red()
    );
    if let Some(sync) = sync_result {
        print_sync(sync);
    }
}

/// In place of the report when `runner` (see [`crate::framework::runner_without_report`]) ran
/// without the flag that makes it write a report and gaffer read no tests.
pub fn print_runner_no_results(runner: &str, exit_code: i32, sync_result: Option<&SyncResult>) {
    let [first, second] = runner_no_results_lines(runner, exit_code);
    let first = if exit_code == 0 { first.yellow() } else { first.red() };
    eprintln!("\n{first}\n{second}");
    if let Some(sync) = sync_result {
        print_sync(sync);
    }
}

fn runner_no_results_lines(runner: &str, exit_code: i32) -> [String; 2] {
    let (command, flag) = if runner == "dotnet" { ("dotnet test", "--logger trx") } else { ("pytest", "--junitxml") };
    [
        format!("gaffer  {command} writes no report file without {flag}, so gaffer read no test results (the command exited with code {exit_code})."),
        runner_fix_line(runner, false),
    ]
}

/// The line naming the flag `runner` needs to write a report, as `gaffer test [--affected] --` takes it.
pub fn runner_fix_line(runner: &str, affected: bool) -> String {
    let gaffer = if affected { "gaffer test --affected --" } else { "gaffer test --" };
    let fix = if runner == "dotnet" { "Add a TRX logger to get results: {gaffer} dotnet test --logger trx" } else { "Add the flag to get results: {gaffer} pytest --junitxml=.gaffer/reports/junit.xml" };
    format!("        {} (`gaffer init` shows how to set it once)", fix.replace("{gaffer}", gaffer))
}

/// In place of the report when plain `cargo test` ran and gaffer read no tests: libtest writes
/// no report file, so this names the runner that does (GAF-929).
pub fn print_cargo_test_no_results(exit_code: i32, nextest_profile: Option<&str>, sync_result: Option<&SyncResult>) {
    let [first, second] = cargo_test_no_results_lines(exit_code, nextest_profile);
    let first = if exit_code == 0 { first.yellow() } else { first.red() };
    eprintln!("\n{first}\n{second}");
    if let Some(sync) = sync_result {
        print_sync(sync);
    }
}

fn cargo_test_no_results_lines(exit_code: i32, nextest_profile: Option<&str>) -> [String; 2] {
    let how = match nextest_profile {
        Some(profile) => format!("Run your tests with cargo-nextest to get results: cargo nextest run --profile {profile}"),
        None => "Run your tests with cargo-nextest and a JUnit profile to get results: \
                 cargo nextest run --profile ci (`gaffer init` shows the setup)"
            .to_string(),
    };
    [
        format!("gaffer  cargo test writes no report file, so gaffer read no test results (the command exited with code {exit_code})."),
        format!("        {how}"),
    ]
}

/// In place of the report when plain `go test` ran and gaffer read no tests: it writes no report
/// file, so this names gotestsum, which does.
pub fn print_go_test_no_results(exit_code: i32, sync_result: Option<&SyncResult>) {
    let [first, second] = go_test_no_results_lines(exit_code);
    let first = if exit_code == 0 { first.yellow() } else { first.red() };
    eprintln!("\n{first}\n{second}");
    if let Some(sync) = sync_result {
        print_sync(sync);
    }
}

fn go_test_no_results_lines(exit_code: i32) -> [String; 2] {
    [
        format!("gaffer  go test writes no report file, so gaffer read no test results (the command exited with code {exit_code})."),
        "        Run your tests with gotestsum to get results: gotestsum --junitfile .gaffer/reports/junit.xml -- ./... (`gaffer init` shows the setup)".to_string(),
    ]
}

/// In place of the report when `--affected` ran its commands and gaffer read no tests. With exit
/// code 0 they ran but wrote no report; otherwise a command failed and `commands` (each as
/// `in <cwd>: <command>`) are shown. `frameworks` are the commands' runners; each Go or Rust one
/// names its setup. `nextest_profile` is the nextest JUnit profile already set up, if any.
pub fn print_affected_no_results(exit_code: i32, commands: &[String], frameworks: &[&str], nextest_profile: Option<&str>, runner: Option<&str>, sync_result: Option<&SyncResult>) {
    let [first, rest @ ..] = &affected_no_results_lines(exit_code, commands, frameworks, nextest_profile, runner)[..] else { return };
    eprintln!("\n{}", if exit_code == 0 { first.yellow() } else { first.red() });
    for line in rest {
        eprintln!("{line}");
    }
    if let Some(sync) = sync_result {
        print_sync(sync);
    }
}

fn affected_no_results_lines(exit_code: i32, commands: &[String], frameworks: &[&str], nextest_profile: Option<&str>, runner: Option<&str>) -> Vec<String> {
    let mut lines = match commands {
        _ if exit_code == 0 => vec![format!(
            "gaffer  the tests ran (exit code {exit_code}), but they wrote no report, so gaffer could read no results."
        )],
        [one] => vec![
            format!("gaffer  the command failed (exit code {exit_code}) and wrote no report gaffer could find."),
            format!("        Command: {one}"),
        ],
        _ => std::iter::once(format!(
            "gaffer  a command failed (exit code {exit_code}) and none wrote a report gaffer could find."
        ))
        .chain(commands.iter().map(|c| format!("        Command: {c}")))
        .collect(),
    };
    let header = lines.len();
    match (frameworks.contains(&"cargo"), nextest_profile) {
        (true, Some(profile)) => lines.push(format!(
            "        Rust: install cargo-nextest; --affected then runs cargo nextest run --profile {profile}."
        )),
        (true, None) => lines.push(
            "        Rust: install cargo-nextest and give it a JUnit profile (`gaffer init` shows the setup); \
             --affected then runs cargo nextest run --profile <it>."
                .to_string(),
        ),
        _ => {}
    }
    if frameworks.contains(&"go") {
        lines.push(
            "        Go: put gotestsum on PATH (go install gotest.tools/gotestsum@latest); \
             --affected then runs the tests with it."
                .to_string(),
        );
    }
    if let Some(runner) = runner {
        lines.push(runner_fix_line(runner, true));
    }
    if lines.len() == header {
        lines.push("        Set the test runner to write a report gaffer reads: `gaffer init` shows how.".to_string());
    }
    lines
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
    // A failure outside the counts (an example project's, GAF-1109) is named below and explains the exit code.
    let explained = !classification.classified_failures.is_empty();
    if exit_code != 0 && report.summary.failed == 0 && (report.summary.total > 0 || explained) {
        if !explained {
            eprintln!(
                "{}",
                format!(
                    "Runner exited {exit_code} with no failed tests in the report: the run may be incomplete. \
                     Check its output for setup or collection errors, a coverage threshold, or a later command."
                )
                .red()
            );
        }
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

    #[test]
    fn jest_tobe_clusters_print_different_labels() {
        let head = "Error: expect(received).toBe(expected) // Object.is equality";
        let patterns = [format!("{head} Expected: 16 Received: 15"), format!("{head} Expected: true Received: false"), "Connection refused".to_string()];
        let all: Vec<&str> = patterns.iter().map(String::as_str).collect();
        let labels: Vec<String> = all.iter().map(|p| cluster_label(p, &all, 60)).collect();
        assert_eq!(labels, ["…Expected: 16 Received: 15", "…Expected: true Received: false", "Connection refused"]);
    }

    #[test]
    fn a_multi_line_error_stays_on_its_row() {
        assert_eq!(error_line("expect(x).toBe(y)\n\nExpected: 1\nReceived: 2", 80), "expect(x).toBe(y) Expected: 1 Received: 2");
    }
    use gaffer_core::types::SyncedReport;

    fn history(file: &str, name: &str, flips: u32) -> FlakyTestResult {
        FlakyTestResult {
            test_name: name.into(),
            file_path: file.into(),
            flip_rate: f64::from(flips) / 10.0,
            flip_count: flips,
            total_runs: 10,
            composite_score: 0.0,
            last_flipped_at: None,
            in_run: None,
        }
    }

    /// GAF-1100 AC4: a flaky test this run did not run is marked and listed last.
    #[test]
    fn flaky_lines_mark_tests_not_in_this_run() {
        colored::control::set_override(false);
        let elsewhere = FlakyTestResult { in_run: Some(false), ..history("a.ts", "login", 4) };
        let here = FlakyTestResult { in_run: Some(true), ..history("b.ts", "timeout", 2) };

        assert_eq!(
            flaky_lines(&[elsewhere, here], &[]),
            [
                "Flaky: 2 tests",
                "   b.ts > timeout: switched between pass and fail 2 times in 10 runs",
                "   a.ts > login: switched between pass and fail 4 times in 10 runs  (not in this run)",
            ]
        );
    }

    /// GAF-1100 AC5: NEW and FIX lines name the file like the New failures section.
    #[test]
    fn comparison_lines_carry_the_file() {
        colored::control::set_override(false);
        let comparison = ComparisonResult {
            baseline_branch: "main".into(),
            baseline_run_id: "r".into(),
            new_failures: vec!["feature failure".into()],
            fixed: vec!["TestPay".into()],
            pre_existing_failures: Vec::new(),
            pass_rate_delta: 0.0,
            duration_delta: 0.0,
            total_delta: 0,
            coverage_delta: None,
            new_tests: vec![("src/feature.test.js".into(), "feature failure".into())],
            fixed_tests: vec![("example.com/proj/internal/pay".into(), "TestPay".into())],
        };

        assert_eq!(
            comparison_lines(&comparison),
            ["   NEW  src/feature.test.js > feature failure", "   FIX  example.com/proj/internal/pay > TestPay"]
        );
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

    fn synced(reports: &[(&str, Option<&str>)]) -> SyncResult {
        SyncResult {
            synced: reports.len() as u32,
            failed: 0,
            dashboard_urls: Vec::new(),
            unmarked: 0,
            rate_limited: 0,
            unsaved: false,
            reports: reports
                .iter()
                .enumerate()
                .map(|(i, (id, name))| SyncedReport {
                    run_id: format!("run-{i}"),
                    project_id: (*id).into(),
                    project_name: name.map(Into::into),
                    report_id: format!("rpt_{i}"),
                })
                .collect(),
        }
    }

    #[test]
    fn synced_lines_name_the_project() {
        assert_eq!(synced_lines(&synced(&[("prj_1", Some("web-app"))])), vec!["Synced to web-app: 1 run uploaded"]);
    }

    #[test]
    fn synced_lines_fall_back_to_the_project_id_without_a_name() {
        assert_eq!(synced_lines(&synced(&[("prj_1", None), ("prj_1", None)])), vec!["Synced to prj_1: 2 runs uploaded"]);
    }

    #[test]
    fn synced_lines_give_each_project_its_own_line() {
        let result = synced(&[("prj_1", Some("web-app")), ("prj_2", Some("api")), ("prj_1", Some("web-app"))]);
        assert_eq!(synced_lines(&result), vec!["Synced to web-app: 2 runs uploaded", "Synced to api: 1 run uploaded"]);
    }

    #[test]
    fn synced_lines_keep_two_projects_with_one_name_apart() {
        let result = synced(&[("prj_1", Some("web")), ("prj_2", Some("web"))]);
        assert_eq!(synced_lines(&result), vec!["Synced to web (prj_1): 1 run uploaded", "Synced to web (prj_2): 1 run uploaded"]);
    }

    #[test]
    fn synced_lines_keep_the_plain_line_for_runs_no_response_named() {
        let result = SyncResult { synced: 2, ..synced(&[]) };
        assert_eq!(synced_lines(&result), vec!["Synced: 2 runs uploaded"]);
    }

    #[test]
    fn cargo_test_lines_name_the_exit_code_and_nextest() {
        for code in [0, 101] {
            let lines = cargo_test_no_results_lines(code, None);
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
    fn go_test_lines_name_the_exit_code_and_gotestsum() {
        let lines = go_test_no_results_lines(1);
        assert_eq!(lines[0], "gaffer  go test writes no report file, so gaffer read no test results (the command exited with code 1).");
        assert!(lines[1].contains("gotestsum --junitfile .gaffer/reports/junit.xml -- ./..."), "{lines:?}");
    }

    #[test]
    fn pytest_lines_name_the_exit_code_and_the_flag() {
        let lines = runner_no_results_lines("pytest", 1);
        assert!(lines[0].contains("without --junitxml") && lines[0].contains("exited with code 1"), "{lines:?}");
        assert!(lines[1].contains("gaffer test -- pytest --junitxml=.gaffer/reports/junit.xml"), "{lines:?}");
        let lines = runner_no_results_lines("dotnet", 0);
        assert!(lines[0].contains("dotnet test writes no report file without --logger trx"), "{lines:?}");
        assert!(lines[1].contains("gaffer test -- dotnet test --logger trx"), "{lines:?}");
    }

    #[test]
    fn cargo_test_lines_drop_the_profile_hint_when_nextest_has_one() {
        let lines = cargo_test_no_results_lines(101, Some("ci"));
        assert_eq!(lines[1], "        Run your tests with cargo-nextest to get results: cargo nextest run --profile ci");
        let lines = cargo_test_no_results_lines(101, Some("junit"));
        assert_eq!(lines[1], "        Run your tests with cargo-nextest to get results: cargo nextest run --profile junit");
    }

    #[test]
    fn affected_lines_say_the_tests_ran_and_name_each_ecosystems_setup() {
        let commands = ["in a: cargo test".to_string()];
        let lines = affected_no_results_lines(0, &commands, &["cargo", "go", "cargo"], None, None);
        assert_eq!(lines[0], "gaffer  the tests ran (exit code 0), but they wrote no report, so gaffer could read no results.");
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains("cargo-nextest") && lines[2].contains("gotestsum"), "{lines:?}");
        assert!(lines.iter().all(|l| !l.contains("before any test ran")));
        assert_eq!(affected_no_results_lines(0, &commands, &["pytest"], None, None).len(), 2);
        let pytest = affected_no_results_lines(0, &["in .: pytest".to_string()], &[""], None, Some("pytest"));
        assert_eq!(pytest.len(), 2);
        assert!(pytest[1].contains("gaffer test --affected -- pytest --junitxml="), "{pytest:?}");
        let with_profile = affected_no_results_lines(0, &commands, &["cargo"], Some("ci"), None);
        assert_eq!(with_profile[1], "        Rust: install cargo-nextest; --affected then runs cargo nextest run --profile ci.");
    }

    #[test]
    fn affected_lines_say_a_failed_command_may_not_have_run_any_test_and_show_it() {
        let one = ["in core: cargo test --test odd".to_string()];
        let lines = affected_no_results_lines(101, &one, &["cargo"], None, None);
        assert_eq!(lines[0], "gaffer  the command failed (exit code 101) and wrote no report gaffer could find.");
        assert_eq!(lines[1], "        Command: in core: cargo test --test odd");
        assert!(lines.iter().all(|l| !l.contains("the tests ran")), "{lines:?}");
        assert!(lines[2].contains("cargo-nextest"), "{lines:?}");
        let two = ["in a: go test ./...".to_string(), "in b: pytest".to_string()];
        let lines = affected_no_results_lines(1, &two, &["go", "pytest"], None, None);
        assert!(lines[0].starts_with("gaffer  a command failed (exit code 1)"), "{lines:?}");
        assert_eq!(&lines[1..3], ["        Command: in a: go test ./...", "        Command: in b: pytest"]);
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

    #[test]
    fn a_test_with_no_file_prints_its_name_alone() {
        colored::control::set_override(false);
        let mut failure = flaky_failure("", "suite > login", Some(0.4), false);
        failure.file_path = None;
        let lines = flaky_lines(&[history("", "suite > retry", 2)], &[&failure]);
        assert_eq!(lines[1], "   suite > login: switched between pass and fail in 40% of reruns on the same commit  (failed, source: local)");
        assert_eq!(lines[2], "   suite > retry: switched between pass and fail 2 times in 10 runs");
        failure.classification = FailureClassification::New;
        failure.flip_rate = None;
        assert_eq!(classified_line(&failure), "   suite > login  (source: local)");
    }
}
