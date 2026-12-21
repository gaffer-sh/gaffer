use serde::Deserialize;

use crate::registry::Parser;
use crate::types::{Attachment, ParseError, ParseResult, ParsedReport, ResultType, Summary, TestCase, TestStatus};

pub struct PlaywrightJsonParser;

impl Parser for PlaywrightJsonParser {
    fn id(&self) -> &str {
        "playwright-json"
    }

    fn name(&self) -> &str {
        "Playwright JSON Report"
    }

    fn priority(&self) -> u8 {
        86
    }

    fn result_type(&self) -> ResultType {
        ResultType::TestReport
    }

    fn detect(&self, content: &str, filename: &str) -> u8 {
        if !filename.ends_with(".json") {
            return 0;
        }

        let keys = crate::detect::extract_json_top_level_keys(content);
        let has_config = keys.iter().any(|k| k == "config");
        let has_suites = keys.iter().any(|k| k == "suites");
        let has_stats = keys.iter().any(|k| k == "stats");

        if has_config && has_suites && has_stats { 90 } else { 0 }
    }

    fn parse(&self, content: &str, _filename: &str) -> Result<ParseResult, ParseError> {
        let report: PlaywrightJsonReport = serde_json::from_str(content)
            .map_err(|e| ParseError::from(format!("Invalid Playwright JSON: {}", e)))?;

        let multi_project = report.config.projects.len() > 1;

        let mut test_cases: Vec<TestCase> = Vec::new();

        for suite in &report.suites {
            collect_test_cases(suite, &[], multi_project, &mut test_cases);
        }

        // A global setup, file load or worker teardown error fails the run outside any test, and
        // Playwright puts it only in errors[], so record each as a failed case (GAF-740). The
        // maxFailures stop notice shares that array but is not a failure (GAF-952). "No tests found"
        // is only a failure when no other error explains it (GAF-996).
        let mut global_errors: Vec<&PlaywrightErrorMessage> = report.errors.iter()
            .filter(|e| !is_max_failures_notice(&strip_ansi(&e.message)))
            .collect();
        if global_errors.iter().any(|e| !is_no_tests_found(&e.message)) {
            global_errors.retain(|e| !is_no_tests_found(&e.message));
        }
        let global_failures = global_errors.len();
        test_cases.extend(global_errors.iter().copied().enumerate().map(|(i, error)| {
            global_error_case(i, error, &report.config.root_dir)
        }));

        let project_names: Vec<String> = report.config.projects
            .iter()
            .filter(|p| !p.name.is_empty())
            .map(|p| p.name.clone())
            .collect();

        let summary = Summary {
            passed: report.stats.expected,
            failed: report.stats.unexpected + global_failures,
            skipped: report.stats.skipped,
            flaky: report.stats.flaky,
            total: report.stats.expected + report.stats.unexpected + report.stats.flaky + report.stats.skipped + global_failures,
            duration_ms: Some(report.stats.duration.max(0.0).round() as u64),
        };

        let mut metadata = serde_json::json!({
            "ok": summary.failed == 0,
            "startTime": report.stats.start_time,
        });

        if !global_errors.is_empty() {
            let error_messages: Vec<&str> = global_errors.iter()
                .map(|e| e.message.as_str())
                .collect();
            metadata["globalErrors"] = serde_json::json!({
                "count": global_errors.len(),
                "messages": error_messages,
            });
        }

        if !project_names.is_empty() {
            metadata["projects"] = serde_json::json!(project_names);
        }

        if let Some(git_commit) = report.config.metadata.as_ref().and_then(pick_git_commit) {
            metadata["gitCommit"] = git_commit;
        }

        Ok(ParseResult::TestReport(ParsedReport {
            framework: "playwright".to_string(),
            summary,
            test_cases,
            metadata,
        }))
    }
}

/// The commit fields of Playwright's `gitCommit` metadata plugin. Read from
/// loose JSON because the plugin's shape is not ours: a surprise here must not
/// fail an otherwise good report. `None` when no field is present.
fn pick_git_commit(metadata: &serde_json::Value) -> Option<serde_json::Value> {
    let commit = metadata.get("gitCommit")?;
    let picked: serde_json::Map<String, serde_json::Value> = ["hash", "branch", "author", "subject"]
        .iter()
        .filter_map(|key| commit.get(*key).map(|v| (key.to_string(), v.clone())))
        .collect();
    (!picked.is_empty()).then_some(serde_json::Value::Object(picked))
}

/// One failed case for a top-level error, named after the file it points at (relative to the
/// report's rootDir, as Playwright writes spec files), or "Global error" when it names no file.
fn global_error_case(index: usize, error: &PlaywrightErrorMessage, root_dir: &str) -> TestCase {
    let location = error.location.as_ref().filter(|l| !l.file.is_empty());
    let file = location.map(|l| l.file.clone())
        .or_else(|| esm_importer(&strip_ansi(&error.message)))
        .map(|f| relative_path(root_dir, &f));
    let name = file.clone().unwrap_or_else(|| "Global error".to_string());
    TestCase {
        id: format!("global-error-{}", index + 1),
        name: name.clone(),
        full_name: name,
        suite: None,
        status: TestStatus::Failed,
        duration_ms: None,
        error_message: Some(strip_ansi(&error.message)),
        error_stack: error.stack.as_deref().map(strip_ansi),
        file_path: file,
        source_path: None,
        line: location.and_then(|l| l.line),
        retry_attempt: None,
        started_at: None,
        worker_index: None,
        variant: None,
        attachments: Vec::new(),
        tags: Vec::new(),
    }
}

/// Playwright's dispatcher writes `Testing stopped early after ${maxFailures} maximum allowed
/// failures.` to errors[] when a run hits its failure limit.
fn is_max_failures_notice(message: &str) -> bool {
    message
        .strip_prefix("Testing stopped early after ")
        .and_then(|rest| rest.strip_suffix(" maximum allowed failures."))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Playwright writes `Error: No tests found` when no spec loaded or none matched.
fn is_no_tests_found(message: &str) -> bool {
    strip_ansi(message).trim() == "Error: No tests found"
}

/// The file in Node's ESM load error, which Playwright writes with no location:
/// `Error: Cannot find module|package '<x>' imported from <file>`.
fn esm_importer(message: &str) -> Option<String> {
    let line = message.lines().next()?;
    let rest = line.strip_prefix("Error: Cannot find module ")
        .or_else(|| line.strip_prefix("Error: Cannot find package "))?;
    rest.rsplit_once(" imported from ")
        .map(|(_, file)| file.trim().to_string())
        .filter(|file| !file.is_empty())
}

/// `s` without ANSI CSI sequences (`ESC [ params final`), the colour codes Playwright puts in
/// top-level error messages.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `file` relative to `root`, with `..` segments as Node's `path.relative` gives. A file that
/// shares no leading segment with `root` (another drive, or no rootDir) is returned as is.
fn relative_path(root: &str, file: &str) -> String {
    let file = file.replace('\\', "/");
    let root = root.replace('\\', "/");
    let root_parts: Vec<&str> = root.split('/').filter(|s| !s.is_empty()).collect();
    let file_parts: Vec<&str> = file.split('/').filter(|s| !s.is_empty()).collect();
    // A Windows drive letter (`C:` vs `c:`) matches in either case.
    let same = |a: &&str, b: &&str| a == b || (a.ends_with(':') && a.eq_ignore_ascii_case(b));
    let common = root_parts.iter().zip(&file_parts).take_while(|(a, b)| same(a, b)).count();
    if common == 0 {
        return file;
    }
    let mut parts = vec![".."; root_parts.len() - common];
    parts.extend(&file_parts[common..]);
    parts.join("/")
}

fn collect_test_cases(
    suite: &PlaywrightSuite,
    ancestors: &[&str],
    multi_project: bool,
    test_cases: &mut Vec<TestCase>,
) {
    // Build path: skip empty titles (root file-level suites have the filename as title,
    // but specs already carry their own file path)
    let mut path: Vec<&str> = ancestors.to_vec();
    if !suite.title.is_empty() && !suite.title.contains('/') && !suite.title.contains('\\') {
        path.push(&suite.title);
    }

    for spec in &suite.specs {
        for test in &spec.tests {
            let id = if multi_project && !test.project_id.is_empty() {
                format!("{}-{}", spec.id, test.project_id)
            } else {
                spec.id.clone()
            };

            let mut full_name_parts: Vec<&str> = path.iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect();
            full_name_parts.push(&spec.title);

            let full_name = full_name_parts.join(" > ");
            let variant = (!test.project_name.is_empty()).then(|| test.project_name.clone());

            let last_result = test.results.last();

            let status = map_status(&test.status, last_result);

            let duration_ms = last_result.map(|r| r.duration.max(0.0).round() as u64);

            let error_message = last_result.and_then(extract_error);

            let error_stack = last_result.and_then(extract_error_stack);

            let retry_attempt = last_result.map(|r| r.retry);

            let started_at = last_result.and_then(|r| r.start_time.clone());

            // Playwright writes -1 for a result that never reached a worker (test.skip).
            let worker_index = last_result
                .and_then(|r| r.worker_index)
                .and_then(|i| u32::try_from(i).ok());

            test_cases.push(TestCase {
                id,
                name: spec.title.clone(),
                full_name,
                suite: None,
                status,
                duration_ms,
                error_message,
                error_stack,
                file_path: Some(spec.file.clone()),
                source_path: None,
                line: Some(spec.line),
                retry_attempt,
                started_at,
                worker_index,
                variant,
                attachments: last_result.map(extract_attachments).unwrap_or_default(),
                tags: Vec::new(),
            });
        }
    }

    if let Some(ref nested) = suite.suites {
        for child in nested {
            collect_test_cases(child, &path, multi_project, test_cases);
        }
    }
}

fn map_status(status: &str, last_result: Option<&PlaywrightTestResult>) -> TestStatus {
    match status {
        "expected" => TestStatus::Passed,
        "unexpected" => {
            if let Some(result) = last_result {
                if result.status.as_deref() == Some("timedOut") {
                    return TestStatus::TimedOut;
                }
            }
            TestStatus::Failed
        }
        "skipped" => TestStatus::Skipped,
        "flaky" => TestStatus::Flaky,
        // Unknown statuses default to Skipped for forward-compatibility.
        // Known Playwright statuses: expected, unexpected, skipped, flaky.
        _ => TestStatus::Skipped,
    }
}

fn extract_error(result: &PlaywrightTestResult) -> Option<String> {
    // Prefer errors[] array (may have multiple)
    if !result.errors.is_empty() {
        let messages: Vec<&str> = result.errors.iter()
            .map(|e| e.message.as_str())
            .collect();
        let joined = messages.join("\n");
        if !joined.is_empty() {
            return Some(joined);
        }
    }

    // Fallback to single error field
    result.error.as_ref().map(|e| e.message.clone())
}

fn extract_error_stack(result: &PlaywrightTestResult) -> Option<String> {
    result
        .error
        .as_ref()
        .and_then(|e| e.stack.clone())
        .or_else(|| result.errors.iter().find_map(|e| e.stack.clone()))
}

/// File attachments only: an inline `body` attachment has no path and is dropped.
fn extract_attachments(result: &PlaywrightTestResult) -> Vec<Attachment> {
    result
        .attachments
        .iter()
        .filter_map(|a| {
            Some(Attachment {
                name: a.name.clone(),
                content_type: a.content_type.clone(),
                path: a.path.clone()?,
            })
        })
        .collect()
}

// ============================================================================
// Input deserialization structs
// ============================================================================

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightJsonReport {
    config: PlaywrightConfig,
    suites: Vec<PlaywrightSuite>,
    #[serde(default)]
    errors: Vec<PlaywrightErrorMessage>,
    stats: PlaywrightStats,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightConfig {
    projects: Vec<ProjectConfig>,
    #[serde(default)]
    root_dir: String,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectConfig {
    #[allow(dead_code)]
    id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightSuite {
    title: String,
    #[allow(dead_code)]
    file: String,
    #[allow(dead_code)]
    line: u64,
    #[allow(dead_code)]
    column: u64,
    #[serde(default)]
    specs: Vec<PlaywrightSpec>,
    suites: Option<Vec<PlaywrightSuite>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightSpec {
    title: String,
    #[allow(dead_code)]
    ok: bool,
    id: String,
    file: String,
    line: u64,
    #[allow(dead_code)]
    column: u64,
    #[serde(default)]
    #[allow(dead_code)]
    tags: Vec<String>,
    tests: Vec<PlaywrightTest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightTest {
    project_name: String,
    project_id: String,
    #[serde(default)]
    results: Vec<PlaywrightTestResult>,
    status: String,
    #[serde(default)]
    #[allow(dead_code)]
    annotations: Vec<PlaywrightAnnotation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightTestResult {
    status: Option<String>,
    duration: f64,
    error: Option<PlaywrightErrorMessage>,
    #[serde(default)]
    errors: Vec<PlaywrightErrorMessage>,
    retry: u32,
    #[serde(default)]
    attachments: Vec<PlaywrightAttachment>,
    #[serde(default)]
    start_time: Option<String>,
    #[serde(default)]
    worker_index: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightAttachment {
    name: String,
    content_type: String,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightErrorMessage {
    message: String,
    #[serde(default)]
    stack: Option<String>,
    #[serde(default)]
    location: Option<PlaywrightLocation>,
}

/// Lenient: this also sits on every per-test error, which must never fail a parse.
#[derive(Deserialize)]
struct PlaywrightLocation {
    #[serde(default)]
    file: String,
    #[serde(default)]
    line: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightAnnotation {
    #[serde(rename = "type")]
    #[allow(dead_code)]
    type_: String,
    #[allow(dead_code)]
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightStats {
    start_time: String,
    duration: f64,
    expected: usize,
    unexpected: usize,
    flaky: usize,
    skipped: usize,
}
