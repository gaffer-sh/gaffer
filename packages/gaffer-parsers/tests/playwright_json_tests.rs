use gaffer_parsers::registry::ParserRegistry;

fn load_fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/{}",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("Failed to read fixture: {}", path))
}

fn parse_via_registry(content: &str, filename: &str) -> serde_json::Value {
    let registry = ParserRegistry::with_defaults();
    let result = registry.parse(content, filename)
        .expect("Expected a parser to match")
        .expect("Expected parse to succeed");
    let json_str = serde_json::to_string(&result).expect("Failed to serialize");
    serde_json::from_str(&json_str).expect("Failed to parse JSON output")
}

// ============================================================================
// Multi-project report tests
// ============================================================================

#[test]
fn test_playwright_framework_detection() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    assert_eq!(report["data"]["framework"], "playwright");
}

#[test]
fn test_playwright_summary() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let summary = &report["data"]["summary"];
    assert_eq!(summary["passed"], 5);
    assert_eq!(summary["failed"], 4);
    assert_eq!(summary["skipped"], 2);
    assert_eq!(summary["flaky"], 1);
    assert_eq!(summary["total"], 12);
    assert_eq!(summary["durationMs"], 42000);
}

#[test]
fn test_playwright_multi_project_test_cases() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    // 6 specs × 2 projects = 12 test cases
    assert_eq!(test_cases.len(), 12);
}

#[test]
fn test_playwright_multi_project_ids() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    // First spec runs on chromium and firefox
    assert_eq!(test_cases[0]["id"], "spec-1-chromium");
    assert_eq!(test_cases[1]["id"], "spec-1-firefox");
}

#[test]
fn test_playwright_multi_project_full_name() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    // Top-level spec (no describe block) — file suite title is a path, gets skipped.
    // The project goes in variant, never in fullName (GAF-794).
    assert_eq!(test_cases[0]["fullName"], "should display login form");
    assert_eq!(test_cases[0]["variant"], "chromium");
    assert_eq!(test_cases[1]["fullName"], "should display login form");
    assert_eq!(test_cases[1]["variant"], "firefox");

    // Nested in "Login Suite" describe block
    assert_eq!(test_cases[2]["fullName"], "Login Suite > should login successfully");
    assert_eq!(test_cases[3]["fullName"], "Login Suite > should login successfully");
}

/// (fullName, variant) pairs, sorted, from a real Playwright 1.57 JSON report.
fn names_and_variants(fixture: &str) -> Vec<(String, String)> {
    let report = parse_via_registry(&load_fixture(fixture), "results.json");
    let mut pairs: Vec<(String, String)> = report["data"]["testCases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tc| (tc["fullName"].as_str().unwrap().to_string(), tc["variant"].as_str().unwrap().to_string()))
        .collect();
    pairs.sort();
    pairs
}

#[test]
fn test_adding_a_project_keeps_full_name_and_sets_variant() {
    // Same spec run with one project, then with two (real Playwright output).
    // The spec file sits at the test root, so its title has no `/` and stays in the path.
    assert_eq!(names_and_variants("playwright-json-variant-one-project.json"), vec![
        ("variant.spec.ts > Math > adds numbers".to_string(), "chromium".to_string()),
        ("variant.spec.ts > top level check".to_string(), "chromium".to_string()),
    ]);
    assert_eq!(names_and_variants("playwright-json-variant-two-project.json"), vec![
        ("variant.spec.ts > Math > adds numbers".to_string(), "chromium".to_string()),
        ("variant.spec.ts > Math > adds numbers".to_string(), "webkit".to_string()),
        ("variant.spec.ts > top level check".to_string(), "chromium".to_string()),
        ("variant.spec.ts > top level check".to_string(), "webkit".to_string()),
    ]);
}

#[test]
fn test_playwright_status_mapping_passed() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    // spec-1 chromium: status "expected" → passed
    assert_eq!(test_cases[0]["status"], "passed");
}

#[test]
fn test_playwright_status_mapping_failed() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    // spec-3 chromium: status "unexpected" → failed
    let failed = test_cases.iter().find(|tc| tc["id"] == "spec-3-chromium").unwrap();
    assert_eq!(failed["status"], "failed");
}

#[test]
fn test_playwright_status_mapping_skipped() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let skipped = test_cases.iter().find(|tc| tc["id"] == "spec-4-chromium").unwrap();
    assert_eq!(skipped["status"], "skipped");
}

#[test]
fn test_playwright_status_mapping_flaky() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let flaky = test_cases.iter().find(|tc| tc["id"] == "spec-5-chromium").unwrap();
    assert_eq!(flaky["status"], "flaky");
}

#[test]
fn test_playwright_status_mapping_timed_out() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let timed_out = test_cases.iter().find(|tc| tc["id"] == "spec-6-chromium").unwrap();
    assert_eq!(timed_out["status"], "timedOut");
}

#[test]
fn test_playwright_error_extraction() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let failed = test_cases.iter().find(|tc| tc["id"] == "spec-3-chromium").unwrap();
    let error = failed["errorMessage"].as_str().unwrap();
    assert!(error.contains("expect(received).toBeVisible()"));
}

#[test]
fn test_playwright_timed_out_error_message() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let timed_out = test_cases.iter().find(|tc| tc["id"] == "spec-6-chromium").unwrap();
    let error = timed_out["errorMessage"].as_str().unwrap();
    assert!(error.contains("Test timeout of 5000ms exceeded"));
}

#[test]
fn test_playwright_retry_attempt() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    // Passed test: retry 0
    assert_eq!(test_cases[0]["retryAttempt"], 0);
    // Failed test with retries: last result retry = 2
    let failed = test_cases.iter().find(|tc| tc["id"] == "spec-3-chromium").unwrap();
    assert_eq!(failed["retryAttempt"], 2);
    // Flaky test: passed on retry 1
    let flaky = test_cases.iter().find(|tc| tc["id"] == "spec-5-chromium").unwrap();
    assert_eq!(flaky["retryAttempt"], 1);
}

#[test]
fn test_playwright_file_path_and_line() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    assert_eq!(test_cases[0]["filePath"], "tests/login.spec.ts");
    assert_eq!(test_cases[0]["line"], 3);
}

#[test]
fn test_playwright_duration_from_last_result() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    // First test: single result with duration 1250
    assert_eq!(test_cases[0]["durationMs"], 1250);
}

#[test]
fn test_playwright_skipped_no_results_duration_null() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let skipped = test_cases.iter().find(|tc| tc["id"] == "spec-4-chromium").unwrap();
    assert!(skipped["durationMs"].is_null());
    assert!(skipped["retryAttempt"].is_null());
}

/// The single-project fixture with `config.metadata` swapped for the given JSON.
fn report_with_config_metadata(metadata: &str) -> serde_json::Value {
    let json = load_fixture("playwright-json-single-project.json")
        .replacen(r#""metadata": {}"#, &format!(r#""metadata": {metadata}"#), 1);
    parse_via_registry(&json, "playwright-results.json")
}

#[test]
fn test_playwright_keeps_git_commit_metadata() {
    let report = report_with_config_metadata(r#"{
        "gitCommit": {
            "hash": "abc123",
            "shortHash": "abc",
            "branch": "main",
            "subject": "fix: a thing",
            "body": "fix: a thing\n\nlong body",
            "author": { "name": "A Dev", "email": "dev@example.com", "time": 1 }
        }
    }"#);

    assert_eq!(report["data"]["metadata"]["gitCommit"], serde_json::json!({
        "hash": "abc123",
        "branch": "main",
        "subject": "fix: a thing",
        "author": { "name": "A Dev", "email": "dev@example.com", "time": 1 }
    }));
}

#[test]
fn test_playwright_without_git_commit_omits_it_and_still_parses() {
    for metadata in ["{}", r#"{ "gitCommit": {} }"#, r#"{ "gitCommit": "not-an-object" }"#] {
        let report = report_with_config_metadata(metadata);
        assert_eq!(report["type"], "testReport", "metadata {metadata}");
        assert!(report["data"]["metadata"].get("gitCommit").is_none(), "metadata {metadata}");
    }
}

#[test]
fn test_playwright_metadata() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let metadata = &report["data"]["metadata"];
    assert_eq!(metadata["ok"], false);
    assert_eq!(metadata["startTime"], "2026-02-25T10:00:00.000Z");
    assert!(metadata.get("globalErrors").is_none() || metadata["globalErrors"].is_null(),
        "No globalErrors when errors array is empty");
    let projects = metadata["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[0], "chromium");
    assert_eq!(projects[1], "firefox");
}

// ============================================================================
// Single-project report tests
// ============================================================================

#[test]
fn test_single_project_framework() {
    let json = load_fixture("playwright-json-single-project.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    assert_eq!(report["data"]["framework"], "playwright");
}

#[test]
fn test_single_project_summary() {
    let json = load_fixture("playwright-json-single-project.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let summary = &report["data"]["summary"];
    assert_eq!(summary["passed"], 2);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["skipped"], 0);
    assert_eq!(summary["flaky"], 0);
    assert_eq!(summary["total"], 3);
    assert_eq!(summary["durationMs"], 5000);
}

#[test]
fn test_single_project_no_project_suffix() {
    let json = load_fixture("playwright-json-single-project.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    assert_eq!(test_cases.len(), 3);
    // No [projectName] suffix for single project
    assert_eq!(test_cases[0]["fullName"], "should render homepage");
    assert_eq!(test_cases[1]["fullName"], "should navigate to about");
}

#[test]
fn test_single_project_ids_no_project_suffix() {
    let json = load_fixture("playwright-json-single-project.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    // Single project with empty ID → just spec id
    assert_eq!(test_cases[0]["id"], "spec-1");
    assert_eq!(test_cases[1]["id"], "spec-2");
}

#[test]
fn test_single_project_nested_suite_full_name() {
    let json = load_fixture("playwright-json-single-project.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    // Nested in "Footer" describe block
    assert_eq!(test_cases[2]["fullName"], "Footer > should show copyright");
}

#[test]
fn test_single_project_failed_with_error() {
    let json = load_fixture("playwright-json-single-project.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let failed = test_cases.iter().find(|tc| tc["status"] == "failed").unwrap();
    assert_eq!(failed["name"], "should show copyright");
    let error = failed["errorMessage"].as_str().unwrap();
    assert!(error.contains("Expected: \"2026\""));
    assert!(error.contains("Received: \"2025\""));
}

#[test]
fn test_error_stack_kept_from_report() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let with_stack = test_cases
        .iter()
        .find(|tc| tc["errorStack"].is_string())
        .expect("a failed test should carry its stack");
    assert_eq!(with_stack["status"], "failed");
    assert!(with_stack["errorStack"].as_str().unwrap().contains("at tests/login.spec.ts:25:30"));
    assert!(test_cases.iter().filter(|tc| tc["status"] == "passed").all(|tc| tc.get("errorStack").is_none()));
}

#[test]
fn test_single_project_retry_on_failure() {
    let json = load_fixture("playwright-json-single-project.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let failed = test_cases.iter().find(|tc| tc["status"] == "failed").unwrap();
    assert_eq!(failed["retryAttempt"], 1);
}

// ============================================================================
// Detection tests
// ============================================================================

#[test]
fn test_detection_non_json_returns_zero() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let parser = PlaywrightJsonParser;
    assert_eq!(parser.detect("{}", "report.xml"), 0);
    assert_eq!(parser.detect("{}", "report.html"), 0);
}

#[test]
fn test_detection_jest_json_returns_zero() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let parser = PlaywrightJsonParser;
    let jest_sample = r#"{"numTotalTests": 5, "numPassedTests": 5, "testResults": [], "success": true}"#;
    assert_eq!(parser.detect(jest_sample, "results.json"), 0);
}

#[test]
fn test_detection_ctrf_json_returns_zero() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let parser = PlaywrightJsonParser;
    let ctrf_sample = r#"{"results": {"tool": {"name": "ctrf"}}, "tests": []}"#;
    assert_eq!(parser.detect(ctrf_sample, "ctrf-report.json"), 0);
}

#[test]
fn test_detection_valid_playwright_json() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let parser = PlaywrightJsonParser;
    let json = load_fixture("playwright-json-report.json");
    assert_eq!(parser.detect(&json, "results.json"), 90);
}

// ============================================================================
// Empty suites
// ============================================================================

#[test]
fn test_empty_suites() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let json = r#"{
        "config": { "projects": [{ "id": "", "name": "" }] },
        "suites": [],
        "errors": [],
        "stats": { "startTime": "2026-01-01T00:00:00Z", "duration": 0, "expected": 0, "unexpected": 0, "flaky": 0, "skipped": 0 }
    }"#;

    let parser = PlaywrightJsonParser;
    let result = parser.parse(json, "results.json").unwrap();
    let json_str = serde_json::to_string(&result).unwrap();
    let report: serde_json::Value = serde_json::from_str(&json_str).unwrap();

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    assert_eq!(test_cases.len(), 0);
    assert_eq!(report["data"]["summary"]["total"], 0);
}

// ============================================================================
// parse_report WASM export
// ============================================================================

#[test]
fn test_parse_report_wasm_export_playwright() {
    let json = load_fixture("playwright-json-report.json");
    let result = gaffer_parsers::parse_report(&json, "playwright-results.json")
        .expect("parse_report should succeed");
    let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(parsed["data"]["framework"], "playwright");
}

// ============================================================================
// Invalid input
// ============================================================================

#[test]
fn test_parse_invalid_json() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let parser = PlaywrightJsonParser;
    let result = parser.parse("{ not valid json }", "results.json");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.message.contains("Invalid Playwright JSON"));
}

#[test]
fn test_parse_valid_json_wrong_shape() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let parser = PlaywrightJsonParser;
    let result = parser.parse(r#"{"results": [], "tool": "ctrf"}"#, "results.json");
    assert!(result.is_err());
}

// ============================================================================
// Error extraction edge cases
// ============================================================================

#[test]
fn test_extract_error_fallback_to_singular_error_field() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let json = r#"{
        "config": { "projects": [{ "id": "default", "name": "default" }] },
        "suites": [{
            "title": "tests/example.spec.ts",
            "file": "tests/example.spec.ts",
            "line": 0,
            "column": 0,
            "specs": [{
                "title": "should work",
                "ok": false,
                "id": "spec-fallback",
                "file": "tests/example.spec.ts",
                "line": 5,
                "column": 1,
                "tags": [],
                "tests": [{
                    "projectName": "",
                    "projectId": "",
                    "status": "unexpected",
                    "results": [{
                        "status": "failed",
                        "duration": 100,
                        "error": { "message": "Fallback error message" },
                        "errors": [],
                        "retry": 0,
                        "attachments": []
                    }],
                    "annotations": []
                }]
            }],
            "suites": []
        }],
        "errors": [],
        "stats": { "startTime": "2026-01-01T00:00:00Z", "duration": 100, "expected": 0, "unexpected": 1, "flaky": 0, "skipped": 0 }
    }"#;

    let parser = PlaywrightJsonParser;
    let result = parser.parse(json, "results.json").unwrap();
    let json_str = serde_json::to_string(&result).unwrap();
    let report: serde_json::Value = serde_json::from_str(&json_str).unwrap();

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let tc = &test_cases[0];
    assert_eq!(tc["errorMessage"], "Fallback error message");
}

#[test]
fn test_extract_error_multiple_errors_joined() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let json = r#"{
        "config": { "projects": [{ "id": "default", "name": "default" }] },
        "suites": [{
            "title": "tests/example.spec.ts",
            "file": "tests/example.spec.ts",
            "line": 0,
            "column": 0,
            "specs": [{
                "title": "has multiple failures",
                "ok": false,
                "id": "spec-multi-err",
                "file": "tests/example.spec.ts",
                "line": 10,
                "column": 1,
                "tags": [],
                "tests": [{
                    "projectName": "",
                    "projectId": "",
                    "status": "unexpected",
                    "results": [{
                        "status": "failed",
                        "duration": 200,
                        "errors": [
                            { "message": "First assertion failed" },
                            { "message": "Second assertion failed" }
                        ],
                        "retry": 0,
                        "attachments": []
                    }],
                    "annotations": []
                }]
            }],
            "suites": []
        }],
        "errors": [],
        "stats": { "startTime": "2026-01-01T00:00:00Z", "duration": 200, "expected": 0, "unexpected": 1, "flaky": 0, "skipped": 0 }
    }"#;

    let parser = PlaywrightJsonParser;
    let result = parser.parse(json, "results.json").unwrap();
    let json_str = serde_json::to_string(&result).unwrap();
    let report: serde_json::Value = serde_json::from_str(&json_str).unwrap();

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let error_msg = test_cases[0]["errorMessage"].as_str().unwrap();
    assert!(error_msg.contains("First assertion failed"));
    assert!(error_msg.contains("Second assertion failed"));
    assert!(error_msg.contains('\n'), "Multiple errors should be joined with newline");
}

#[test]
fn test_global_errors_count() {
    use gaffer_parsers::registry::Parser;
    use gaffer_parsers::PlaywrightJsonParser;

    let json = r#"{
        "config": { "projects": [{ "id": "default", "name": "default" }] },
        "suites": [],
        "errors": [
            { "message": "Global setup failed" },
            { "message": "Config validation error" }
        ],
        "stats": { "startTime": "2026-01-01T00:00:00Z", "duration": 0, "expected": 0, "unexpected": 0, "flaky": 0, "skipped": 0 }
    }"#;

    let parser = PlaywrightJsonParser;
    let result = parser.parse(json, "results.json").unwrap();
    let json_str = serde_json::to_string(&result).unwrap();
    let report: serde_json::Value = serde_json::from_str(&json_str).unwrap();

    assert_eq!(report["data"]["metadata"]["globalErrors"]["count"], 2);
    let messages = report["data"]["metadata"]["globalErrors"]["messages"].as_array().unwrap();
    assert_eq!(messages[0], "Global setup failed");
    assert_eq!(messages[1], "Config validation error");
}

// ============================================================================
// Wall-clock timestamps (log-correlation foundation)
// ============================================================================

#[test]
fn test_playwright_started_at_and_worker_index() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    assert_eq!(test_cases[0]["startedAt"], "2026-02-25T10:00:01.000Z");
    assert_eq!(test_cases[0]["workerIndex"], 0);
    assert_eq!(test_cases[1]["startedAt"], "2026-02-25T10:00:01.500Z");
    assert_eq!(test_cases[1]["workerIndex"], 1);
}

#[test]
fn test_playwright_started_at_uses_last_attempt() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    // spec-3 retried twice; the parser keeps results.last(), so the window
    // must describe the final attempt, not the first.
    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let retried = test_cases.iter().find(|tc| tc["id"] == "spec-3-chromium").unwrap();
    assert_eq!(retried["startedAt"], "2026-02-25T10:00:16.000Z");
    assert_eq!(retried["workerIndex"], 3);
}

#[test]
fn test_playwright_started_at_absent_when_test_never_ran() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    // spec-4 is skipped and has no results — no start time to report, and we
    // must not invent one.
    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let skipped = test_cases.iter().find(|tc| tc["id"] == "spec-4-chromium").unwrap();
    assert!(skipped.get("startedAt").is_none());
    assert!(skipped.get("workerIndex").is_none());
}

// ============================================================================
// Real reporter output (GAF-413)
// ============================================================================

/// `--reporter=json` from @playwright/test 1.57.0: 51 tests over three files,
/// `retries: 1`, one flaky, two failing, one `test.skip`.
const REAL_REPORT: &str = "playwright-json-reporter-large.json";

#[test]
fn test_playwright_real_report_keeps_stats_past_the_detection_sample() {
    let json = load_fixture(REAL_REPORT);
    let stats = json.rfind("\"stats\"").unwrap();
    assert!(stats > 10240, "fixture no longer exercises GAF-413: stats at {}", stats);
    assert!(json.find("\"suites\"").unwrap() < stats);

    // Why the dashboard must detect on the whole file: the head alone misses.
    let registry = ParserRegistry::with_defaults();
    let head = &json[..10240];
    assert!(registry.detect(head, "results.json").is_none());
    assert_eq!(registry.detect(&json, "results.json").map(|m| m.parser_id).as_deref(), Some("playwright-json"));
}

#[test]
fn test_playwright_real_report_summary() {
    let json = load_fixture(REAL_REPORT);
    let report = parse_via_registry(&json, "results.json");

    let summary = &report["data"]["summary"];
    assert_eq!(summary["passed"], 47);
    assert_eq!(summary["failed"], 2);
    assert_eq!(summary["skipped"], 1);
    assert_eq!(summary["flaky"], 1);
    assert_eq!(summary["total"], 51);
    assert_eq!(report["data"]["testCases"].as_array().unwrap().len(), 51);
}

#[test]
fn test_playwright_skipped_result_with_negative_worker_index() {
    let json = load_fixture(REAL_REPORT);
    assert!(json.contains("\"workerIndex\": -1"));
    let report = parse_via_registry(&json, "results.json");

    let test_cases = report["data"]["testCases"].as_array().unwrap();
    let skipped = test_cases.iter().find(|tc| tc["status"] == "skipped").unwrap();
    assert!(skipped.get("workerIndex").is_none());
}

// ============================================================================
// Attachments (GAF-185)
// ============================================================================

/// `--reporter=json` from @playwright/test 1.57.0 with `trace: 'on'`,
/// `screenshot: 'on'`, `video: 'retain-on-failure'`: one pass, one failure,
/// one test that also attaches an inline `body`.
const ATTACHMENTS_REPORT: &str = "playwright-json-attachments.json";

fn attachments_of<'a>(report: &'a serde_json::Value, name: &str) -> &'a Vec<serde_json::Value> {
    report["data"]["testCases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tc| tc["name"] == name)
        .unwrap()["attachments"]
        .as_array()
        .unwrap()
}

#[test]
fn test_playwright_keeps_trace_and_screenshot_attachments() {
    let json = load_fixture(ATTACHMENTS_REPORT);
    let report = parse_via_registry(&json, "results.json");

    let attachments = attachments_of(&report, "fails with trace, screenshot and video");
    let names: Vec<&str> = attachments.iter().map(|a| a["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["screenshot", "video", "error-context", "trace"]);

    let trace = &attachments[3];
    assert_eq!(trace["contentType"], "application/zip");
    assert!(trace["path"]
        .as_str()
        .unwrap()
        .ends_with("/test-results/attachments-fails-with-trace-screenshot-and-video-chromium/trace.zip"));
}

#[test]
fn test_playwright_drops_inline_body_attachments() {
    let json = load_fixture(ATTACHMENTS_REPORT);
    assert!(json.contains("\"body\": \"aW5saW5lIHRleHQ=\""));
    let report = parse_via_registry(&json, "results.json");

    let attachments = attachments_of(&report, "attaches an inline body");
    let names: Vec<&str> = attachments.iter().map(|a| a["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["screenshot", "trace"]);
}

#[test]
fn test_playwright_omits_attachments_when_there_are_none() {
    let json = load_fixture("playwright-json-report.json");
    let report = parse_via_registry(&json, "playwright-results.json");

    for tc in report["data"]["testCases"].as_array().unwrap() {
        assert!(tc.get("attachments").is_none());
    }
}

// ============================================================================
// GAF-740: top-level errors[] (global setup, a file that fails to load, a worker
// teardown) are failures. Real Playwright 1.57.0 `--reporter=json` output. Playwright
// reports an error either on a test or in errors[], never both, so nothing counts twice.
// ============================================================================

fn failed_cases(report: &serde_json::Value) -> Vec<serde_json::Value> {
    report["data"]["testCases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tc| tc["status"] == "failed")
        .cloned()
        .collect()
}

#[test]
fn test_global_setup_error_is_a_failure() {
    let report = parse_via_registry(&load_fixture("playwright-json-global-setup-error.json"), "results.json");
    let summary = &report["data"]["summary"];
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["total"], 1);
    assert_eq!(report["data"]["metadata"]["ok"], false);

    let failed = failed_cases(&report);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["name"], "../global-setup.ts");
    assert_eq!(failed[0]["filePath"], "../global-setup.ts");
    assert_eq!(failed[0]["line"], 2);
    assert_eq!(failed[0]["errorMessage"], "Error: database seed failed: connection refused");
    assert!(failed[0]["errorStack"].as_str().unwrap().contains("at globalSetup"));
}

#[test]
fn test_file_load_error_is_a_failure() {
    let report = parse_via_registry(&load_fixture("playwright-json-load-error.json"), "results.json");
    assert_eq!(report["data"]["summary"]["failed"], 1);
    let failed = failed_cases(&report);
    assert_eq!(failed[0]["name"], "import-error.spec.ts");
    assert!(failed[0]["errorMessage"].as_str().unwrap().contains("Cannot find module './does-not-exist'"));
}

#[test]
fn test_teardown_error_adds_to_test_failures_without_double_counting() {
    // hook.spec.ts: beforeAll throws, Playwright marks the test unexpected and leaves errors[]
    // alone. teardown.spec.ts: a worker fixture throws after its test passed, only in errors[].
    let report = parse_via_registry(&load_fixture("playwright-json-teardown-error.json"), "results.json");
    let summary = &report["data"]["summary"];
    assert_eq!(summary["passed"], 2);
    assert_eq!(summary["failed"], 2);
    assert_eq!(summary["skipped"], 1);
    assert_eq!(summary["total"], 5);
    assert_eq!(failed_cases(&report).len(), 2);
    let teardown = failed_cases(&report).into_iter().find(|tc| tc["name"] == "teardown.spec.ts").unwrap();
    assert!(teardown["errorMessage"].as_str().unwrap().starts_with("Error: server did not shut down"));
    assert_eq!(report["data"]["metadata"]["globalErrors"]["count"], 1);
}

#[test]
fn test_global_error_without_location_gets_a_fixed_name() {
    let json = r#"{
        "config": { "projects": [{ "id": "", "name": "" }] },
        "suites": [],
        "errors": [{ "message": "Timed out waiting 60s for the global setup to run" }],
        "stats": { "startTime": "2026-01-01T00:00:00Z", "duration": 0, "expected": 0, "unexpected": 0, "flaky": 0, "skipped": 0 }
    }"#;
    let report = parse_via_registry(json, "results.json");
    let failed = failed_cases(&report);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["name"], "Global error");
    assert!(failed[0]["filePath"].is_null());
}

fn global_error_name(root_dir: &str, file: &str) -> serde_json::Value {
    let json = serde_json::json!({
        "config": { "rootDir": root_dir, "projects": [{ "id": "", "name": "" }] },
        "suites": [],
        "errors": [{ "message": "boom", "location": { "file": file, "line": 1, "column": 1 } }],
        "stats": { "startTime": "2026-01-01T00:00:00Z", "duration": 0, "expected": 0, "unexpected": 0, "flaky": 0, "skipped": 0 }
    });
    let report = parse_via_registry(&json.to_string(), "results.json");
    failed_cases(&report)[0]["name"].clone()
}

#[test]
fn test_global_error_path_is_relative_on_windows_reports() {
    assert_eq!(global_error_name(r"C:\proj\tests", r"C:\proj\tests\setup\global-setup.ts"), "setup/global-setup.ts");
    assert_eq!(global_error_name(r"C:\proj\tests", r"c:\proj\global-setup.ts"), "../global-setup.ts");
    assert_eq!(global_error_name(r"C:\proj\tests", r"D:\other\global-setup.ts"), "D:/other/global-setup.ts");
}

// ============================================================================
// GAF-952: a run stopped by maxFailures. Real Playwright 1.57.0 `--reporter=json` output with
// `maxFailures: 1`: one test failed, two never ran, and errors[] holds only the stop notice.
// ============================================================================

const STOP_NOTICE: &str = "\u{1b}[31mTesting stopped early after 1 maximum allowed failures.\u{1b}[39m";

#[test]
fn test_max_failures_stop_notice_is_not_a_failure() {
    let json = load_fixture("playwright-json-max-failures.json");
    assert!(json.contains(r#""message": "\u001b[31mTesting stopped early after 1 maximum allowed failures.\u001b[39m""#));
    let report = parse_via_registry(&json, "results.json");
    let summary = &report["data"]["summary"];
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["skipped"], 2);
    assert_eq!(summary["total"], 3);
    let failed = failed_cases(&report);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["name"], "one fails");
    assert!(report["data"]["metadata"].get("globalErrors").is_none());
}

fn report_with_errors(errors: serde_json::Value) -> serde_json::Value {
    let json = serde_json::json!({
        "config": { "rootDir": "/home/runner/work/app/app/tests", "projects": [{ "id": "", "name": "" }] },
        "suites": [],
        "errors": errors,
        "stats": { "startTime": "2026-01-01T00:00:00Z", "duration": 0, "expected": 0, "unexpected": 0, "flaky": 0, "skipped": 0 }
    });
    parse_via_registry(&json.to_string(), "results.json")
}

#[test]
fn test_real_global_error_is_kept_and_stop_notice_dropped() {
    let report = report_with_errors(serde_json::json!([
        { "message": "Error: database seed failed" },
        { "message": STOP_NOTICE }
    ]));
    assert_eq!(report["data"]["summary"]["failed"], 1);
    let failed = failed_cases(&report);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["errorMessage"], "Error: database seed failed");
}

#[test]
fn test_global_error_message_and_stack_are_stored_without_ansi() {
    let report = parse_via_registry(&load_fixture("playwright-json-teardown-error.json"), "results.json");
    let teardown = failed_cases(&report).into_iter().find(|tc| tc["name"] == "teardown.spec.ts").unwrap();
    assert_eq!(
        teardown["errorMessage"],
        "Error: server did not shut down\n\nFailed worker ran 1 test:\ntests/teardown.spec.ts:5:1 \u{203a} uses server"
    );
    assert!(!teardown["errorStack"].as_str().unwrap().contains('\u{1b}'));
    assert!(teardown["errorStack"].as_str().unwrap().contains("Failed worker ran 1 test:\ntests/"));
}

// ============================================================================
// GAF-996: an ESM spec that fails to import. Real Playwright 1.57.0 output: errors[] holds Node's
// "Cannot find module ... imported from <spec>" with no location, then "Error: No tests found".
// ============================================================================

const NO_TESTS_FOUND: &str = "Error: No tests found";

fn esm_load_error(kind: &str, spec: &str) -> serde_json::Value {
    let message = format!(
        "Error: Cannot find {kind} imported from /home/runner/work/app/app/tests/{spec}"
    );
    serde_json::json!({ "message": message, "stack": message })
}

#[test]
fn test_esm_load_error_is_one_failure_named_after_its_file() {
    let report = parse_via_registry(&load_fixture("playwright-json-esm-load-error.json"), "results.json");
    let summary = &report["data"]["summary"];
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["total"], 1);
    let failed = failed_cases(&report);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["name"], "broken.spec.mjs");
    assert_eq!(failed[0]["filePath"], "broken.spec.mjs");
    assert!(failed[0]["errorMessage"].as_str().unwrap().starts_with("Error: Cannot find module"));
    assert_eq!(report["data"]["metadata"]["globalErrors"]["count"], 1);
    assert_eq!(report["data"]["metadata"]["ok"], false);
}

#[test]
fn test_two_broken_esm_specs_are_two_failures_named_after_their_files() {
    let report = report_with_errors(serde_json::json!([
        esm_load_error("module '/home/runner/work/app/app/tests/does-not-exist.mjs'", "broken.spec.mjs"),
        esm_load_error("module '/home/runner/work/app/app/tests/does-not-exist.mjs'", "nested/other.spec.mjs"),
        { "message": NO_TESTS_FOUND, "stack": NO_TESTS_FOUND }
    ]));
    assert_eq!(report["data"]["summary"]["failed"], 2);
    let names: Vec<_> = failed_cases(&report).iter().map(|tc| tc["name"].clone()).collect();
    assert_eq!(names, ["broken.spec.mjs", "nested/other.spec.mjs"]);
    assert_eq!(report["data"]["metadata"]["globalErrors"]["count"], 2);
}

#[test]
fn test_missing_package_in_esm_spec_is_named_after_its_file() {
    let report = report_with_errors(serde_json::json!([
        esm_load_error("package 'no-such-pkg'", "broken.spec.mjs"),
        { "message": NO_TESTS_FOUND, "stack": NO_TESTS_FOUND }
    ]));
    let failed = failed_cases(&report);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["name"], "broken.spec.mjs");
}

#[test]
fn test_no_tests_found_alone_stays_a_failure() {
    let report = report_with_errors(serde_json::json!([{ "message": NO_TESTS_FOUND, "stack": NO_TESTS_FOUND }]));
    assert_eq!(report["data"]["summary"]["failed"], 1);
    let failed = failed_cases(&report);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["name"], "Global error");
    assert_eq!(failed[0]["errorMessage"], NO_TESTS_FOUND);
}

#[test]
fn test_no_tests_found_is_dropped_beside_another_error() {
    let report = report_with_errors(serde_json::json!([
        { "message": "boom", "location": { "file": "/home/runner/work/app/app/global-setup.ts", "line": 1, "column": 1 } },
        { "message": NO_TESTS_FOUND, "stack": NO_TESTS_FOUND }
    ]));
    assert_eq!(report["data"]["summary"]["failed"], 1);
    let failed = failed_cases(&report);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["name"], "../global-setup.ts");
    assert_eq!(report["data"]["metadata"]["globalErrors"]["messages"], serde_json::json!(["boom"]));
}

#[test]
fn test_cannot_find_module_without_imported_from_stays_global_error() {
    let report = report_with_errors(serde_json::json!([{ "message": "Error: Cannot find module 'x'" }]));
    let failed = failed_cases(&report);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["name"], "Global error");
    assert!(failed[0]["filePath"].is_null());
}
