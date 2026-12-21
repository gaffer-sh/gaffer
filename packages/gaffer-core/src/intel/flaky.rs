//! Flaky test detection over local run history.
//!
//! A test is flaky when the same code gave different results: a pass and a fail, or
//! failures with different error patterns, on one commit with a clean working tree.
//! Runs with uncommitted changes, an unknown tree state (`dirty` NULL) or no commit never
//! count, because the code may have differed between them: an agent breaking, fixing and re-breaking a test is not flakiness.

use std::collections::{HashMap, HashSet};

use crate::db::HistoricalTest;
use crate::intel::cluster::normalize_error_message;
use crate::types::FlakyTestResult;

/// Minimum runs on one commit before differing error messages count as variance-flaky.
const MIN_SAMPLE_SIZE: usize = 5;

/// Minimum distinct failure-message fingerprints to count as variance-flaky.
/// A test that fails with 2+ different normalized errors is flagged even when flip_rate = 0.
const MIN_DISTINCT_FAILURE_PATTERNS: usize = 2;

/// Caps the pattern_variance contribution to the composite score.
/// 5+ distinct error patterns saturates the variance component at 1.0.
const PATTERN_VARIANCE_CAP: f64 = 5.0;

/// Detect flaky tests from historical test results (ordered by started_at ASC).
///
/// Algorithm:
/// 1. Keep pass/fail executions from clean runs that have a commit
/// 2. Group by (file_path, name), then by commit
/// 3. A "flip" is a status change between consecutive runs of the same commit;
///    flip_rate = flips / same-commit comparisons
/// 4. distinct_failure_patterns = the most unique normalized errors seen on one commit
///    with at least MIN_SAMPLE_SIZE runs
/// 5. Flag the test when it flipped at least once (a pass and a fail on the same code is
///    proof) OR distinct_failure_patterns >= MIN_DISTINCT_FAILURE_PATTERNS
/// 6. Composite score = flip_rate * 0.4 + failure_rate * 0.4 + pattern_variance * 0.2
///    where pattern_variance is 0 when distinct_patterns <= 1, otherwise
///    `((distinct_patterns - 1) / (PATTERN_VARIANCE_CAP - 1)).min(1.0)`.
pub fn detect_flaky_tests(history: &[HistoricalTest]) -> Vec<FlakyTestResult> {
    let mut test_history: HashMap<(&str, &str), Vec<Execution>> = HashMap::new();

    for test in history {
        if !matches!(test.status.as_str(), "passed" | "failed") {
            continue;
        }
        let Some(commit) = test.clean_commit.as_deref() else {
            continue;
        };
        test_history
            .entry((test.file_path.as_str(), test.name.as_str()))
            .or_default()
            .push(Execution {
                commit,
                status: &test.status,
                started_at: &test.started_at,
                error: test.error_message.as_deref(),
            });
    }

    let mut flaky_tests = Vec::new();

    for ((file_path, name), runs) in &test_history {
        // Flips only between consecutive runs of the same commit.
        let mut last_status: HashMap<&str, &str> = HashMap::new();
        let mut comparisons: u32 = 0;
        let mut flips: u32 = 0;
        let mut last_flip_timestamp: Option<&str> = None;
        let mut runs_per_commit: HashMap<&str, u32> = HashMap::new();
        for run in runs {
            *runs_per_commit.entry(run.commit).or_default() += 1;
            if let Some(prev) = last_status.insert(run.commit, run.status) {
                comparisons += 1;
                if prev != run.status {
                    flips += 1;
                    last_flip_timestamp = Some(run.started_at);
                }
            }
        }
        let flip_rate = if comparisons > 0 { flips as f64 / comparisons as f64 } else { 0.0 };

        let distinct_patterns = max_distinct_failure_patterns(runs, file_path);

        if flips == 0 && distinct_patterns < MIN_DISTINCT_FAILURE_PATTERNS {
            continue;
        }

        // The runs the flips were compared across: those on a commit that ran more than once.
        let total_runs = runs_per_commit.values().filter(|&&n| n > 1).sum();
        let failed_count = runs.iter().filter(|r| r.status == "failed").count();
        let failure_rate = failed_count as f64 / runs.len() as f64;

        let pattern_variance = if distinct_patterns <= 1 {
            0.0
        } else {
            ((distinct_patterns - 1) as f64 / (PATTERN_VARIANCE_CAP - 1.0)).min(1.0)
        };

        let composite_score =
            (flip_rate * 0.4 + failure_rate * 0.4 + pattern_variance * 0.2).clamp(0.0, 1.0);
        let composite_score = (composite_score * 100.0).round() / 100.0;

        flaky_tests.push(FlakyTestResult {
            test_name: name.to_string(),
            file_path: file_path.to_string(),
            flip_rate,
            flip_count: flips,
            total_runs,
            composite_score,
            last_flipped_at: last_flip_timestamp.map(|s| s.to_string()),
            in_run: None,
        });
    }

    // Sort by composite score descending (most flaky first)
    flaky_tests.sort_by(|a, b| b.composite_score.total_cmp(&a.composite_score));

    flaky_tests
}

/// The most distinct normalized failure messages seen on any one commit that has at
/// least MIN_SAMPLE_SIZE runs. Empty/missing errors don't count, so a test failing with
/// no error data isn't flagged on bad data alone.
fn max_distinct_failure_patterns(runs: &[Execution], file_path: &str) -> usize {
    let mut by_commit: HashMap<&str, (usize, HashSet<String>)> = HashMap::new();
    for run in runs {
        let (count, patterns) = by_commit.entry(run.commit).or_default();
        *count += 1;
        if run.status != "failed" {
            continue;
        }
        if let Some(msg) = run.error {
            let normalized = normalize_error_message(&comparable_error(msg, file_path));
            if !normalized.is_empty() {
                patterns.insert(normalized);
            }
        }
    }
    by_commit
        .values()
        .filter(|(count, _)| *count >= MIN_SAMPLE_SIZE)
        .map(|(_, patterns)| patterns.len())
        .max()
        .unwrap_or(0)
}

/// The part of an error that says what went wrong: the checkout root removed and stack
/// frame lines (`at ...`) dropped. Which frames the runner adds varies between runs of the
/// same code (Jest in-band vs a worker), so it is no sign of flakiness (GAF-1094).
fn comparable_error(message: &str, file_path: &str) -> String {
    without_checkout_root(message, file_path)
        .lines()
        .filter(|line| !line.trim_start().starts_with("at "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `message` with the checkout's root removed, so the same failure in two worktrees of one
/// repository compares equal. The root is the absolute path before `/<file_path>`.
fn without_checkout_root(message: &str, file_path: &str) -> String {
    let message = message.replace('\\', "/");
    let file = file_path.replace('\\', "/");
    if file.is_empty() || file.starts_with('/') {
        return message;
    }
    let Some(at) = message.find(&format!("/{file}")) else {
        return message;
    };
    let start = message[..at]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace() || matches!(c, '(' | '\'' | '"' | '`'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let root = &message[start..=at];
    if root.len() < 2 {
        return message;
    }
    message.replace(root, "")
}

struct Execution<'a> {
    commit: &'a str,
    status: &'a str,
    started_at: &'a str,
    error: Option<&'a str>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test(name: &str, status: &str, run_id: &str, started_at: &str) -> HistoricalTest {
        HistoricalTest {
            name: name.to_string(),
            status: status.to_string(),
            duration_ms: 100.0,
            file_path: "src/test.ts".to_string(),
            run_id: run_id.to_string(),
            started_at: started_at.to_string(),
            error_message: None,
            clean_commit: Some("c1".to_string()),
            branch: "main".to_string(),
        }
    }

    /// An execution on `commit`, or on a dirty tree when `commit` is None.
    fn on_commit(mut t: HistoricalTest, commit: Option<&str>) -> HistoricalTest {
        t.clean_commit = commit.map(str::to_string);
        t
    }

    fn make_failed_test(name: &str, run_id: &str, started_at: &str, error: &str) -> HistoricalTest {
        HistoricalTest {
            name: name.to_string(),
            status: "failed".to_string(),
            duration_ms: 100.0,
            file_path: "src/test.ts".to_string(),
            run_id: run_id.to_string(),
            started_at: started_at.to_string(),
            error_message: Some(error.to_string()),
            clean_commit: Some("c1".to_string()),
            branch: "main".to_string(),
        }
    }

    #[test]
    fn detects_flaky_test_with_alternating_results() {
        // A test that alternates pass/fail across 6 runs = 5 flips / 5 transitions = 100% flip rate
        let history: Vec<HistoricalTest> = (0..6)
            .map(|i| {
                let status = if i % 2 == 0 { "passed" } else { "failed" };
                make_test("flaky_test", status, &format!("run-{}", i), &format!("2026-01-{:02}T00:00:00Z", i + 1))
            })
            .collect();

        let result = detect_flaky_tests(&history);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].test_name, "flaky_test");
        assert!((result[0].flip_rate - 1.0).abs() < f64::EPSILON);
        assert_eq!(result[0].flip_count, 5);
        assert_eq!(result[0].total_runs, 6);
    }

    #[test]
    fn ignores_stable_passing_test() {
        let history: Vec<HistoricalTest> = (0..10)
            .map(|i| make_test("stable_test", "passed", &format!("run-{}", i), &format!("2026-01-{:02}T00:00:00Z", i + 1)))
            .collect();

        let result = detect_flaky_tests(&history);
        assert!(result.is_empty());
    }

    #[test]
    fn ignores_stable_failing_test() {
        let history: Vec<HistoricalTest> = (0..10)
            .map(|i| make_test("broken_test", "failed", &format!("run-{}", i), &format!("2026-01-{:02}T00:00:00Z", i + 1)))
            .collect();

        let result = detect_flaky_tests(&history);
        assert!(result.is_empty());
    }

    #[test]
    fn one_pass_and_one_fail_on_the_same_clean_commit_is_flaky() {
        let history = vec![
            make_test("test", "passed", "run-1", "2026-01-01T00:00:00Z"),
            make_test("test", "failed", "run-2", "2026-01-02T00:00:00Z"),
        ];

        let result = detect_flaky_tests(&history);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].flip_count, 1);
    }

    /// GAF-1089: "N times in M runs" counts only the runs the flips were compared across.
    #[test]
    fn total_runs_counts_only_runs_on_a_commit_that_ran_more_than_once() {
        let mut history = vec![
            make_test("test", "passed", "run-1", "2026-01-01T00:00:00Z"),
            make_test("test", "failed", "run-2", "2026-01-02T00:00:00Z"),
        ];
        for i in 3..8 {
            let t = make_test("test", "passed", &format!("run-{i}"), &format!("2026-01-{i:02}T00:00:00Z"));
            history.push(on_commit(t, Some(&format!("other-{i}"))));
        }

        let result = detect_flaky_tests(&history);
        assert_eq!((result[0].flip_count, result[0].total_runs), (1, 2));
    }

    #[test]
    fn flips_across_commits_are_not_flaky() {
        // An agent breaks a test, fixes it, breaks it again: each run is different code.
        let history: Vec<HistoricalTest> = (0..6)
            .map(|i| {
                let status = if i % 2 == 0 { "failed" } else { "passed" };
                let t = make_test("test", status, &format!("run-{}", i), &format!("2026-01-{:02}T00:00:00Z", i + 1));
                on_commit(t, Some(&format!("c{}", i)))
            })
            .collect();

        assert!(detect_flaky_tests(&history).is_empty());
    }

    #[test]
    fn dirty_runs_never_count() {
        let history: Vec<HistoricalTest> = (0..6)
            .map(|i| {
                let status = if i % 2 == 0 { "failed" } else { "passed" };
                on_commit(make_test("test", status, &format!("run-{}", i), &format!("2026-01-{:02}T00:00:00Z", i + 1)), None)
            })
            .collect();

        assert!(detect_flaky_tests(&history).is_empty());
    }

    #[test]
    fn same_name_in_different_files_is_tracked_separately() {
        let mut history = Vec::new();
        for (i, status) in ["passed", "failed"].iter().enumerate() {
            let at = format!("2026-01-{:02}T00:00:00Z", i + 1);
            history.push(make_test("renders", status, &format!("run-{}", i), &at));
            let mut stable = make_test("renders", "failed", &format!("run-{}", i), &at);
            stable.file_path = "src/other.ts".to_string();
            history.push(stable);
        }

        let result = detect_flaky_tests(&history);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].file_path, "src/test.ts");
    }

    #[test]
    fn returns_empty_for_no_history() {
        let result = detect_flaky_tests(&[]);
        assert!(result.is_empty());
    }

    #[test]
    fn skips_non_pass_fail_statuses() {
        let mut history: Vec<HistoricalTest> = (0..6)
            .map(|i| {
                let status = if i % 2 == 0 { "passed" } else { "failed" };
                make_test("test", status, &format!("run-{}", i), &format!("2026-01-{:02}T00:00:00Z", i + 1))
            })
            .collect();

        // Add skipped entries — should be ignored
        for i in 0..5 {
            history.push(make_test("test", "skipped", &format!("run-skip-{}", i), &format!("2026-02-{:02}T00:00:00Z", i + 1)));
        }

        let result = detect_flaky_tests(&history);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].total_runs, 6); // Only counted pass/fail
    }

    #[test]
    fn composite_score_is_bounded() {
        let history: Vec<HistoricalTest> = (0..10)
            .map(|i| {
                let status = if i % 2 == 0 { "passed" } else { "failed" };
                make_test("test", status, &format!("run-{}", i), &format!("2026-01-{:02}T00:00:00Z", i + 1))
            })
            .collect();

        let result = detect_flaky_tests(&history);
        assert_eq!(result.len(), 1);
        assert!(result[0].composite_score >= 0.0);
        assert!(result[0].composite_score <= 1.0);
    }

    #[test]
    fn detects_always_failing_with_variant_errors() {
        // A test that fails 6/6 times but with two different errors:
        // flip_rate = 0 (no transitions), distinct patterns = 2 should flag it as flaky
        // even though pure pass/fail flip analysis would treat it as a stable failure.
        let history: Vec<HistoricalTest> = (0..6)
            .map(|i| {
                let error = if i % 2 == 0 {
                    "Target page, context or browser has been closed"
                } else {
                    "expect(getByText('3/6 complete')).toBeVisible() failed"
                };
                make_failed_test(
                    "Progress Updates > shows progress as steps are completed",
                    &format!("run-{}", i),
                    &format!("2026-01-{:02}T00:00:00Z", i + 1),
                    error,
                )
            })
            .collect();

        let result = detect_flaky_tests(&history);
        assert_eq!(result.len(), 1, "variant-error test should be flagged flaky despite zero flips");
        assert_eq!(result[0].flip_rate, 0.0);
        // Expected: 0 * 0.4 + 1.0 * 0.4 + (1 / 4) * 0.2 = 0.45
        // (zero flips, 100% failure rate, 2 distinct patterns contributing 0.25 variance)
        assert!(
            (result[0].composite_score - 0.45).abs() < 0.01,
            "expected composite ~0.45 for 2 distinct error patterns + full failure, got {}",
            result[0].composite_score
        );
    }

    #[test]
    fn ignores_always_failing_with_same_error() {
        // Stable failure: 6 failures all with the same error message. Distinct patterns = 1,
        // below MIN_DISTINCT_FAILURE_PATTERNS. flip_rate = 0. Should NOT be flagged.
        let history: Vec<HistoricalTest> = (0..6)
            .map(|i| {
                make_failed_test(
                    "broken_test",
                    &format!("run-{}", i),
                    &format!("2026-01-{:02}T00:00:00Z", i + 1),
                    "AssertionError: expected 200 got 500",
                )
            })
            .collect();

        let result = detect_flaky_tests(&history);
        assert!(result.is_empty(), "a deterministically-failing test with one error pattern is not flaky");
    }

    #[test]
    fn requires_minimum_sample_size_for_variance() {
        // 4 failures (one below MIN_SAMPLE_SIZE=5) with 4 distinct errors — variance condition
        // met on distinct patterns but blocked by the sample-size gate. Verifies the off-by-one
        // boundary, since 5 patterns at 5 runs would saturate variance.
        let history: Vec<HistoricalTest> = vec![
            make_failed_test("test", "run-1", "2026-01-01T00:00:00Z", "Connection refused"),
            make_failed_test("test", "run-2", "2026-01-02T00:00:00Z", "Timeout exceeded"),
            make_failed_test("test", "run-3", "2026-01-03T00:00:00Z", "404 Not Found"),
            make_failed_test("test", "run-4", "2026-01-04T00:00:00Z", "Permission denied"),
        ];

        let result = detect_flaky_tests(&history);
        assert!(
            result.is_empty(),
            "variance below MIN_SAMPLE_SIZE total runs should not flag"
        );
    }

    #[test]
    fn ignores_empty_string_error_messages() {
        // 6 failures with `Some("")` error messages: an instrumentation gap (test runner stripped
        // stderr) should not be confused with multiple failure patterns. Empty messages skip the
        // fingerprint set, so distinct_patterns = 0 and the test stays unflagged.
        let history: Vec<HistoricalTest> = (0..6)
            .map(|i| {
                make_failed_test(
                    "instrumentation_gap_test",
                    &format!("run-{}", i),
                    &format!("2026-01-{:02}T00:00:00Z", i + 1),
                    "",
                )
            })
            .collect();

        let result = detect_flaky_tests(&history);
        assert!(
            result.is_empty(),
            "empty error_message strings must not contribute distinct patterns; got {:?}",
            result
        );
    }

    #[test]
    fn flip_and_variance_signals_compose_in_composite() {
        // 5 fails + 1 pass with 3 distinct error patterns across the failures.
        // Sequence: pass, fail(A), fail(B), fail(A), fail(C), fail(A) → 1 flip transition.
        //   flip_rate = 1 / 5 = 0.2
        //   failure_rate = 5 / 6 ≈ 0.833
        //   distinct_patterns = 3, pattern_variance = (3-1)/(5-1) = 0.5
        //   composite ≈ 0.2*0.4 + 0.833*0.4 + 0.5*0.2 = 0.08 + 0.333 + 0.1 ≈ 0.513
        let history: Vec<HistoricalTest> = vec![
            make_test("mixed_signals_test", "passed", "run-1", "2026-01-01T00:00:00Z"),
            make_failed_test("mixed_signals_test", "run-2", "2026-01-02T00:00:00Z", "Error A"),
            make_failed_test("mixed_signals_test", "run-3", "2026-01-03T00:00:00Z", "Error B"),
            make_failed_test("mixed_signals_test", "run-4", "2026-01-04T00:00:00Z", "Error A"),
            make_failed_test("mixed_signals_test", "run-5", "2026-01-05T00:00:00Z", "Error C"),
            make_failed_test("mixed_signals_test", "run-6", "2026-01-06T00:00:00Z", "Error A"),
        ];

        let result = detect_flaky_tests(&history);
        assert_eq!(result.len(), 1);
        // 0.2 * 0.4 + (5/6) * 0.4 + 0.5 * 0.2 ≈ 0.08 + 0.333 + 0.10 = 0.513
        // The implementation rounds to two decimals before returning, so the asserted value
        // is what the caller will read.
        assert!(
            (result[0].composite_score - 0.51).abs() < 0.01,
            "expected composite ~0.51 for combined flip + variance, got {}",
            result[0].composite_score
        );
    }

    #[test]
    fn normalize_collapses_timestamp_variance_in_error_messages() {
        // Reuses the existing failure-clustering normalizer. Six failures whose error messages
        // differ only in their ISO timestamp should collapse to one fingerprint (the
        // timestamp regex rewrites them to `<timestamp>`), so the test must NOT be flagged
        // variance-flaky. Confirms agents don't get a flood of false positives on tests that
        // fail with a timestamp in the message but the same underlying error.
        let history: Vec<HistoricalTest> = (0..6)
            .map(|i| {
                make_failed_test(
                    "timestamped_failure_test",
                    &format!("run-{}", i),
                    &format!("2026-01-{:02}T00:00:00Z", i + 1),
                    &format!("Request failed at 2026-01-15T10:30:{:02}Z", 40 + i),
                )
            })
            .collect();

        let result = detect_flaky_tests(&history);
        assert!(
            result.is_empty(),
            "timestamp-variant errors should normalize to one fingerprint; got {:?}",
            result
        );
    }

    #[test]
    fn variance_score_in_linear_region() {
        // 5 failures with 4 distinct patterns hits the linear region before saturation:
        //   pattern_variance = (4-1)/(5-1) = 0.75
        //   composite = 0*0.4 + 1.0*0.4 + 0.75*0.2 = 0.55
        // Locks in the slope so an off-by-one in PATTERN_VARIANCE_CAP doesn't slip through
        // (the saturation test alone wouldn't catch a regression in the linear part).
        let errors = ["Error A", "Error B", "Error C", "Error D", "Error A"];
        let history: Vec<HistoricalTest> = errors
            .iter()
            .enumerate()
            .map(|(i, err)| {
                make_failed_test(
                    "linear_variance_test",
                    &format!("run-{}", i),
                    &format!("2026-01-{:02}T00:00:00Z", i + 1),
                    err,
                )
            })
            .collect();

        let result = detect_flaky_tests(&history);
        assert_eq!(result.len(), 1);
        assert!(
            (result[0].composite_score - 0.55).abs() < 0.01,
            "expected composite ~0.55 for 4 distinct patterns + full failure, got {}",
            result[0].composite_score
        );
    }

    #[test]
    fn variance_score_scales_with_distinct_patterns() {
        // 5 failures with 5 distinct patterns should saturate the variance term (contributes full 0.2 weight).
        let errors = [
            "Connection refused",
            "Timeout exceeded",
            "404 Not Found",
            "Permission denied",
            "Out of memory",
        ];
        let history: Vec<HistoricalTest> = errors
            .iter()
            .enumerate()
            .map(|(i, err)| {
                make_failed_test(
                    "saturated_variance_test",
                    &format!("run-{}", i),
                    &format!("2026-01-{:02}T00:00:00Z", i + 1),
                    err,
                )
            })
            .collect();

        let result = detect_flaky_tests(&history);
        assert_eq!(result.len(), 1);
        // 5 distinct patterns saturates variance; failure_rate=1.0; flip_rate=0
        // Expected composite: 0 * 0.4 + 1.0 * 0.4 + 1.0 * 0.2 = 0.6
        assert!(
            (result[0].composite_score - 0.6).abs() < 0.01,
            "expected composite ~0.6 for max variance + full failure, got {}",
            result[0].composite_score
        );
    }

    #[test]
    fn sorts_by_composite_score_descending() {
        let mut history = Vec::new();

        // Very flaky test: alternates every run
        for i in 0..10 {
            let status = if i % 2 == 0 { "passed" } else { "failed" };
            history.push(make_test("very_flaky", status, &format!("run-{}", i), &format!("2026-01-{:02}T00:00:00Z", i + 1)));
        }

        // Somewhat flaky test: flips occasionally
        for i in 0..10 {
            let status = if i < 7 { "passed" } else { "failed" };
            history.push(make_test("somewhat_flaky", status, &format!("run-{}", i), &format!("2026-01-{:02}T00:00:00Z", i + 1)));
        }

        let result = detect_flaky_tests(&history);
        assert!(!result.is_empty());
        if result.len() >= 2 {
            assert!(result[0].composite_score >= result[1].composite_score);
        }
    }

    /// GAF-1094: one failure in two worktrees of the repository is one error, not flakiness.
    #[test]
    fn same_error_in_two_checkouts_is_not_flaky() {
        let history: Vec<HistoricalTest> = (0..5)
            .map(|i| {
                let root = if i % 2 == 0 { "/work/proj" } else { "/work/wt" };
                let mut t = make_failed_test(
                    "adds",
                    &format!("run-{i}"),
                    &format!("2026-01-0{}T00:00:00Z", i + 1),
                    &format!("{root}/tests/test_cart.py:3: in test_total\n    assert total == 5\nE   assert 4 == 5"),
                );
                t.file_path = "tests/test_cart.py".to_string();
                t
            })
            .collect();

        assert!(detect_flaky_tests(&history).is_empty());
    }

    /// GAF-1094: Jest ends the stack in its worker in one run and in-band in the next.
    #[test]
    fn same_error_with_different_runner_frames_is_not_flaky() {
        let history: Vec<HistoricalTest> = (0..5)
            .map(|i| {
                let (root, last) = if i % 2 == 0 { ("/work/proj", "jest-runner/build/index.js:315:7") } else { ("/work/wt", "jest-runner/build/testWorker.js:106:12") };
                let mut t = make_failed_test(
                    "add is broken on purpose",
                    &format!("run-{i}"),
                    &format!("2026-01-0{}T00:00:00Z", i + 1),
                    &format!("Error: expect(received).toBe(expected) // Object.is equality\n\nExpected: 5\nReceived: 4\n    at Object.<anonymous> ({root}/__tests__/broken.test.js:3:21)\n    at runTest (/work/proj/node_modules/{last})"),
                );
                t.file_path = "__tests__/broken.test.js".to_string();
                t
            })
            .collect();

        assert!(detect_flaky_tests(&history).is_empty());
    }

    #[test]
    fn without_checkout_root_strips_the_root_before_the_test_file() {
        let strip = |m: &str| without_checkout_root(m, "__tests__/a.test.js");
        assert_eq!(strip("at x (/work/wt/__tests__/a.test.js:3:21) and /work/wt/src/m.js:1"), "at x (__tests__/a.test.js:3:21) and src/m.js:1");
        assert_eq!(strip(r"at C:\repo\__tests__\a.test.js:3"), "at __tests__/a.test.js:3");
        assert_eq!(strip("no path here"), "no path here");
        assert_eq!(without_checkout_root("/a.test.js failed", "a.test.js"), "/a.test.js failed");
    }
}
