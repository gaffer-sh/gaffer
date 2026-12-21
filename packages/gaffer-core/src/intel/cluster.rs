//! Failure clustering — ported from the dashboard's TS implementation.
//!
//! Groups failed tests whose error, without its stack frames and variable parts, is the same,
//! to identify patterns caused by the same root issue.

use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::db::FailedTest;
use crate::types::FailureCluster;

/// Maximum error message length for comparison (performance guard).
const MAX_ERROR_LENGTH: usize = 500;

/// Cluster failed tests by error message.
///
/// Two failures share a cluster when their errors match once stack frames, line numbers, ids,
/// UUIDs and timestamps are stripped, so the same failure in two files clusters and
/// `expected 1 to be +0` and `expected 3 to be 4` do not (GAF-1096). Failures with no error of
/// their own (Go's `Failed` for a parent of a failed subtest) are grouped by file, else by suite.
/// Clusters are sorted by count descending.
pub fn cluster_failures(failures: &[FailedTest]) -> Vec<FailureCluster> {
    let mut clusters: Vec<FailureCluster> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    for f in failures {
        let text = cluster_text(&f.error, &f.error_stack);
        let (key, pattern) = if text.is_empty() {
            let place = if !f.file_path.is_empty() {
                f.file_path.as_str()
            } else {
                f.name.rsplit_once(" > ").map_or("(unknown file)", |(suite, _)| suite)
            };
            (format!("\0{place}"), format!("Failed tests in {} (no error message captured)", place))
        } else {
            let pattern = truncate_at_char_boundary(&normalize_error_message(&text), MAX_ERROR_LENGTH);
            (pattern.clone(), pattern)
        };
        let i = *index.entry(key).or_insert_with(|| {
            clusters.push(FailureCluster { pattern, count: 0, test_names: Vec::new(), file_paths: Vec::new(), similarity: 1.0 });
            clusters.len() - 1
        });
        let cluster = &mut clusters[i];
        cluster.count += 1;
        cluster.test_names.push(f.name.clone());
        if !cluster.file_paths.contains(&f.file_path) {
            cluster.file_paths.push(f.file_path.clone());
        }
    }

    for c in &mut clusters {
        c.file_paths.sort();
    }
    clusters.sort_by_key(|c| std::cmp::Reverse(c.count));
    clusters
}

/// What a failure clusters on: its error up to the first stack frame, read from the stack when
/// the error is only the stack's first line (jest-junit's `Expected: 5` / `Received: 4` sit
/// below it). Empty for no error or a bare `Failed` / `Error` placeholder.
fn cluster_text(error: &str, stack: &str) -> String {
    let error = error.trim();
    let source = if !error.is_empty() && stack.trim_start().starts_with(error) { stack.trim_start() } else { error };
    let mut lines = source.lines();
    let head = lines.next().unwrap_or("");
    let text = std::iter::once(head)
        .chain(lines.take_while(|l| !l.trim_start().starts_with("at ")))
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    if text.eq_ignore_ascii_case("failed") || text.eq_ignore_ascii_case("error") {
        return String::new();
    }
    text.to_string()
}

// Compiled regexes for error normalization
static RE_UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}")
        .expect("RE_UUID: invalid regex literal")
});
static RE_TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(\.\d+)?Z?")
        .expect("RE_TIMESTAMP: invalid regex literal")
});
static RE_FILE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"/.+/([^/]+\.[jt]sx?):\d+(:\d+)?")
        .expect("RE_FILE_LINE: invalid regex literal")
});
static RE_ID_EQUALS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bid[=:]\s*\d+").expect("RE_ID_EQUALS: invalid regex literal"));
static RE_LARGE_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{4,}\b").expect("RE_LARGE_NUMBER: invalid regex literal"));
static RE_HEX_ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)0x[a-f0-9]+").expect("RE_HEX_ADDRESS: invalid regex literal"));
static RE_WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("RE_WHITESPACE: invalid regex literal"));

/// Truncate a string at a safe UTF-8 char boundary, never exceeding `max_bytes`.
fn truncate_at_char_boundary(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Normalize an error message for clustering by stripping variable parts.
///
/// Also used by `intel::flaky` to fingerprint failure-pattern variance — when the same test fails
/// repeatedly with different normalized messages, that's a flakiness signal that pure pass/fail
/// flip rate doesn't capture.
pub(crate) fn normalize_error_message(message: &str) -> String {
    if message.is_empty() {
        return String::new();
    }

    let s = RE_WHITESPACE.replace_all(message, " ");
    let s = RE_UUID.replace_all(&s, "<uuid>");
    let s = RE_TIMESTAMP.replace_all(&s, "<timestamp>");
    let s = RE_FILE_LINE.replace_all(&s, "$1:<line>");
    let s = RE_ID_EQUALS.replace_all(&s, "id=<id>");
    let s = RE_LARGE_NUMBER.replace_all(&s, "<id>");
    let s = RE_HEX_ADDRESS.replace_all(&s, "<address>");
    let s = RE_WHITESPACE.replace_all(&s, " ");
    s.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_failure(name: &str, error: &str) -> FailedTest {
        FailedTest {
            name: name.to_string(),
            file_path: "src/test.ts".to_string(),
            error: error.to_string(),
            error_stack: String::new(),
        }
    }

    // ---- Normalization ----

    #[test]
    fn normalizes_uuids() {
        let msg = "Failed for user 123e4567-e89b-12d3-a456-426614174000";
        let result = normalize_error_message(msg);
        assert!(result.contains("<uuid>"));
        assert!(!result.contains("123e4567"));
    }

    #[test]
    fn normalizes_timestamps() {
        let msg = "Error at 2026-01-15T10:30:00Z";
        let result = normalize_error_message(msg);
        assert!(result.contains("<timestamp>"));
    }

    #[test]
    fn normalizes_hex_addresses() {
        let msg = "Segfault at 0xDEADBEEF";
        let result = normalize_error_message(msg);
        assert!(result.contains("<address>"));
    }

    #[test]
    fn normalizes_large_numbers() {
        let msg = "User 12345 not found";
        let result = normalize_error_message(msg);
        assert!(result.contains("<id>"));
    }

    #[test]
    fn normalizes_id_equals() {
        let msg = "Failed for id=42";
        // 42 is not 4+ digits, but id= pattern matches
        let result = normalize_error_message(msg);
        assert!(result.contains("id=<id>"));
    }

    // ---- Clustering ----

    #[test]
    fn empty_input_returns_empty() {
        assert!(cluster_failures(&[]).is_empty());
    }

    #[test]
    fn single_failure_creates_single_cluster() {
        let failures = vec![make_failure("test_a", "Expected 200, got 500")];
        let clusters = cluster_failures(&failures);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].count, 1);
        assert_eq!(clusters[0].test_names, vec!["test_a"]);
    }

    #[test]
    fn the_same_error_clusters_and_a_different_value_does_not() {
        let failures = vec![
            make_failure("test_a", "Expected status 200, got 500"),
            make_failure("test_b", "Expected status 200, got 500"),
            make_failure("test_c", "Expected status 200, got 502"),
        ];
        let clusters = cluster_failures(&failures);
        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0].count, 2);
    }

    #[test]
    fn different_errors_create_separate_clusters() {
        let failures = vec![
            make_failure("test_a", "Connection timeout after 30s"),
            make_failure("test_b", "Cannot read property 'foo' of undefined"),
        ];
        let clusters = cluster_failures(&failures);
        assert_eq!(clusters.len(), 2);
    }

    #[test]
    fn tests_without_errors_grouped_by_file() {
        let failures = vec![
            FailedTest {
                name: "test_a".to_string(),
                file_path: "src/auth.test.ts".to_string(),
                error: String::new(),
                error_stack: String::new(),
            },
            FailedTest {
                name: "test_b".to_string(),
                file_path: "src/auth.test.ts".to_string(),
                error: String::new(),
                error_stack: String::new(),
            },
        ];
        let clusters = cluster_failures(&failures);
        assert_eq!(clusters.len(), 1);
        assert!(clusters[0].pattern.contains("auth.test.ts"));
        assert_eq!(clusters[0].count, 2);
    }

    #[test]
    fn sorted_by_count_descending() {
        let failures = vec![
            make_failure("test_a", "Error A specific message here"),
            make_failure("test_b", "Error B something completely different and unrelated to A"),
            make_failure("test_c", "Error B something completely different and unrelated to A too"),
            make_failure("test_d", "Error B something completely different and unrelated to A also"),
        ];
        let clusters = cluster_failures(&failures);
        assert!(clusters.len() >= 2);
        assert!(clusters[0].count >= clusters[1].count);
    }
}
