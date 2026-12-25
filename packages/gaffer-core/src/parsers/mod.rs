//! Report file parsers — delegates detection and parsing to `gaffer_parsers::ParserRegistry`.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

pub use gaffer_parsers::ResultType;
use gaffer_parsers::ParserRegistry;

use crate::types::TestEvent;

/// Result of parsing a report file.
#[derive(Debug)]
pub struct ParsedReport {
    pub framework: String,
    pub tests: Vec<TestEvent>,
    pub duration_ms: Option<u64>,
}

/// Detect whether a file is a test report, coverage, a mutation report or SARIF findings, using `ParserRegistry`.
/// Returns `None` if no parser matched.
pub fn detect_result_type(path: &Path, content: &str) -> Option<ResultType> {
    let filename = path.file_name().and_then(|f| f.to_str()).unwrap_or("");
    let registry = ParserRegistry::with_defaults();
    registry.detect(content, filename).map(|m| m.result_type)
}

/// Parse a report file, auto-detecting format via `ParserRegistry`.
/// Returns Err if no parser matched or parsing fails.
pub fn parse_report(path: &Path, content: &str) -> Result<ParsedReport, String> {
    let filename = path.file_name().and_then(|f| f.to_str()).unwrap_or("");
    let registry = ParserRegistry::with_defaults();

    match registry.parse(content, filename) {
        Some(Ok(gaffer_parsers::ParseResult::TestReport(report))) => {
            Ok(convert_parsed_report(report))
        }
        Some(Ok(gaffer_parsers::ParseResult::Coverage(_))) => {
            Err("File is a coverage report, not a test report".to_string())
        }
        Some(Ok(gaffer_parsers::ParseResult::Mutation(_))) => {
            Err("File is a mutation report, not a test report".to_string())
        }
        Some(Ok(gaffer_parsers::ParseResult::Findings(_))) => {
            Err("File is a SARIF findings report, not a test report".to_string())
        }
        // A JUnit or TRX file that declares zero tests (Surefire's outer class of `@Nested` tests) holds nothing.
        Some(Err(_)) if declares_no_tests(&registry, content, filename) => {
            Ok(ParsedReport { framework: "unknown".to_string(), tests: Vec::new(), duration_ms: None })
        }
        Some(Err(e)) => Err(e.message),
        None => Err(format!("Unknown report format for {}", path.display())),
    }
}

/// A JUnit report whose root element says `tests="0"`, or a TRX whose counters say `total="0"`.
fn declares_no_tests(registry: &ParserRegistry, content: &str, filename: &str) -> bool {
    static JUNIT_ROOT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^(?:\s|<\?[^>]*\?>|<!--(?s:.*?)-->)*<testsuites?\s[^>]*\btests\s*=\s*["']0["']"#)
            .expect("JUNIT_ROOT: invalid regex literal")
    });
    static TRX_COUNTERS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"<Counters\s[^>]*\btotal\s*=\s*["']0["']"#).expect("TRX_COUNTERS: invalid regex literal")
    });
    let content = content.trim_start_matches('\u{feff}');
    match registry.detect(content, filename).map(|m| m.parser_id) {
        Some(id) if id == "junit" => JUNIT_ROOT.is_match(content),
        Some(id) if id == "trx" => TRX_COUNTERS.is_match(content),
        _ => false,
    }
}

/// Convert a gaffer_parsers::ParsedReport into gaffer_core's ParsedReport.
fn convert_parsed_report(report: gaffer_parsers::types::ParsedReport) -> ParsedReport {
    let multi_project = report.metadata["projects"].as_array().is_some_and(|p| p.len() > 1);
    let tests = report.test_cases.into_iter().map(|tc| convert_test_case(with_legacy_name(tc, multi_project))).collect();
    ParsedReport {
        framework: report.framework,
        tests: without_go_parents_failed_by_a_subtest(tests),
        duration_ms: report.summary.duration_ms,
    }
}

/// `tests` minus each Go test that failed only because a subtest of it (`TestDue/ten`) did: Go
/// fails the parent too, so one failure would count twice (GAF-1116). Such a parent's error is
/// gotestsum's placeholder message, `Failed`. A parent whose own output holds a line beyond go
/// test's framing has that line as its error and keeps its failure.
fn without_go_parents_failed_by_a_subtest(mut tests: Vec<TestEvent>) -> Vec<TestEvent> {
    let failed = tests.iter().filter(|t| t.status == crate::types::status::FAILED);
    let parents: HashSet<String> = failed.flat_map(|t| t.name.match_indices('/').map(|(i, _)| t.name[..i].to_string())).collect();
    tests.retain(|t| t.status != crate::types::status::FAILED || t.error.as_deref() != Some("Failed") || !parents.contains(&t.name));
    tests
}

/// Put back the ` [project]` suffix the parser moved into `variant` (GAF-794),
/// so local history and the upload keep one name per project, as before.
fn with_legacy_name(mut tc: gaffer_parsers::types::TestCase, multi_project: bool) -> gaffer_parsers::types::TestCase {
    if let (true, Some(variant)) = (multi_project, tc.variant.as_deref()) {
        tc.full_name = format!("{} [{}]", tc.full_name, variant);
    }
    tc
}

/// Convert a gaffer_parsers::TestCase into gaffer_core's TestEvent.
fn convert_test_case(tc: gaffer_parsers::types::TestCase) -> TestEvent {
    use crate::types::status;
    use gaffer_parsers::types::TestStatus;

    let (test_status, flaky) = match tc.status {
        TestStatus::Passed => (status::PASSED, None),
        TestStatus::Failed | TestStatus::TimedOut => (status::FAILED, None),
        TestStatus::Skipped => (status::SKIPPED, None),
        TestStatus::Flaky => (status::PASSED, Some(true)),
    };

    let (file_path, name, package) = whole_path(tc.source_path, tc.file_path, tc.full_name);
    TestEvent {
        name,
        status: test_status.to_string(),
        duration: tc.duration_ms.unwrap_or(0) as f64,
        file_path,
        suite: tc.suite,
        line: tc.line,
        error: error_headline(tc.error_message, tc.error_stack.as_deref(), &tc.name),
        error_stack: tc.error_stack,
        retry_count: tc.retry_attempt.map(|r| r as i32),
        flaky,
        variant: tc.variant,
        package,
    }
}

/// A path the parser shortened (`/repo/apps/web/src/a.test.ts` to `src/a.test.ts`) comes back
/// whole, with the cut-off folder as `package`, which the cloud key leaves out again
/// (`sync::cloud_identity`), so two packages' `src/a.test.ts` stay two tests (GAF-1096).
fn whole_path(source: Option<String>, file: Option<String>, name: String) -> (Option<String>, String, Option<String>) {
    let (Some(source), Some(short)) = (source, file.as_deref()) else { return (file, name, None) };
    let Some(package) = source.strip_suffix(short).and_then(|p| p.strip_suffix('/')).filter(|p| !p.is_empty()) else {
        return (file, name, None);
    };
    let name = match name.strip_prefix(short) {
        Some(rest) if rest.is_empty() || rest.starts_with(" > ") => format!("{source}{rest}"),
        _ => name,
    };
    let package = package.to_string();
    (Some(source), name, Some(package))
}

/// The error a reader sees first: the message, unless it is a placeholder (gotestsum's
/// `Failed`, a nextest panic header, the test's own name); then the first line of the
/// body that is neither a placeholder nor go test's `=== RUN` / `--- FAIL` framing.
fn error_headline(message: Option<String>, stack: Option<&str>, name: &str) -> Option<String> {
    let informative = |line: &str| {
        let line = line.trim();
        !(line.is_empty()
            || line.eq_ignore_ascii_case("failed")
            || line.eq_ignore_ascii_case("error")
            || line == name
            || (line.starts_with("thread '") && line.contains(" panicked at ")))
    };
    let framing = |line: &str| ["=== RUN", "=== PAUSE", "=== CONT", "--- FAIL"].iter().any(|p| line.starts_with(p));
    match message {
        Some(m) if informative(&m) => Some(m),
        m => stack
            .and_then(|s| s.lines().map(str::trim).find(|l| informative(l) && !framing(l)))
            .map(str::to_string)
            .or(m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_junit_xml() {
        let content = r#"<?xml version="1.0"?><testsuites><testsuite name="t"><testcase name="a" time="0.1"/></testsuite></testsuites>"#;
        let result = detect_result_type(Path::new("report.xml"), content);
        assert_eq!(result, Some(ResultType::TestReport));
    }

    #[test]
    fn detect_lcov() {
        let content = "TN:\nSF:src/file.ts\nDA:1,1\nLF:1\nLH:1\nend_of_record\n";
        let result = detect_result_type(Path::new("lcov.info"), content);
        assert_eq!(result, Some(ResultType::Coverage));
    }

    #[test]
    fn detect_unknown() {
        let result = detect_result_type(Path::new("readme.txt"), "hello world");
        assert_eq!(result, None);
    }

    #[test]
    fn detect_trx_file() {
        let content = r#"<?xml version="1.0"?><TestRun xmlns="http://microsoft.com/schemas/VisualStudio/TeamTest/2010"><Results><UnitTestResult testName="t" outcome="Passed" duration="00:00:01"/></Results></TestRun>"#;
        let result = detect_result_type(Path::new("results.trx"), content);
        assert_eq!(result, Some(ResultType::TestReport));
    }

    #[test]
    fn detect_cobertura_xml() {
        let content = r#"<?xml version="1.0"?><coverage line-rate="0.5" branch-rate="0.3"><packages><package name="p"><classes></classes></package></packages></coverage>"#;
        let result = detect_result_type(Path::new("cobertura.xml"), content);
        assert_eq!(result, Some(ResultType::Coverage));
    }

    #[test]
    fn detect_and_reject_stryker_mutation_report() {
        let content = r#"{"schemaVersion":"1","thresholds":{"high":80,"low":60},"files":{"a.js":{"language":"javascript","source":"","mutants":[]}}}"#;
        let path = Path::new("mutation.json");
        assert_eq!(detect_result_type(path, content), Some(ResultType::Mutation));
        let err = parse_report(path, content).unwrap_err();
        assert!(err.contains("mutation report"), "{err}");
    }

    #[test]
    fn detect_and_reject_sarif_findings_report() {
        let content = r#"{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"ruff"}},"results":[]}]}"#;
        let path = Path::new("results.sarif");
        assert_eq!(detect_result_type(path, content), Some(ResultType::Findings));
        let err = parse_report(path, content).unwrap_err();
        assert!(err.contains("SARIF findings report"), "{err}");
    }

    #[test]
    fn parse_junit_report() {
        let content = r#"<?xml version="1.0"?>
<testsuites>
  <testsuite name="tests" tests="2" time="0.5">
    <testcase name="passes" classname="tests" time="0.1"/>
    <testcase name="fails" classname="tests" time="0.2">
      <failure message="Expected 200, got 500"/>
    </testcase>
  </testsuite>
</testsuites>"#;
        let result = parse_report(Path::new("junit.xml"), content).unwrap();
        assert_eq!(result.tests.len(), 2);
        assert_eq!(result.tests[0].status, "passed");
        assert_eq!(result.tests[1].status, "failed");
    }

    #[test]
    fn parse_trx_report() {
        let content = r#"<?xml version="1.0"?>
            <TestRun id="abc" name="Test Run" xmlns="http://microsoft.com/schemas/VisualStudio/TeamTest/2010">
                <Results>
                    <UnitTestResult testName="Ns.Class.PassingTest" outcome="Passed" duration="00:00:01.000"/>
                    <UnitTestResult testName="Ns.Class.FailingTest" outcome="Failed" duration="00:00:00.500">
                        <Output><ErrorInfo><Message>Expected true</Message></ErrorInfo></Output>
                    </UnitTestResult>
                </Results>
            </TestRun>"#;
        let result = parse_report(Path::new("results.trx"), content).unwrap();
        assert_eq!(result.framework, "trx");
        assert_eq!(result.tests.len(), 2);
        assert_eq!(result.tests[0].status, "passed");
        assert_eq!(result.tests[1].status, "failed");
        assert!(result.tests[1].error.is_some());
    }

    #[test]
    fn parse_jest_vitest_json_fixture() {
        let content = r#"{
            "numTotalTests": 2,
            "numPassedTests": 1,
            "numFailedTests": 1,
            "numPendingTests": 0,
            "numTodoTests": 0,
            "numTotalTestSuites": 1,
            "numPassedTestSuites": 0,
            "numFailedTestSuites": 1,
            "numPendingTestSuites": 0,
            "startTime": 1700000000000,
            "success": false,
            "testResults": [
                {
                    "name": "/project/src/math.test.ts",
                    "startTime": 1700000000000,
                    "endTime": 1700000000100,
                    "assertionResults": [
                        {
                            "fullName": "math adds numbers",
                            "title": "adds numbers",
                            "status": "passed",
                            "duration": 5,
                            "failureMessages": []
                        },
                        {
                            "fullName": "math subtracts numbers",
                            "title": "subtracts numbers",
                            "status": "failed",
                            "duration": 3,
                            "failureMessages": ["Expected 1 to be 2"]
                        }
                    ]
                }
            ]
        }"#;

        let result = parse_report(Path::new("vitest-results.json"), content).unwrap();
        assert_eq!(result.tests.len(), 2);
        assert_eq!(result.tests[0].name, "math adds numbers");
        assert_eq!(result.tests[0].status, "passed");
        assert_eq!(result.tests[0].duration, 5.0);
        assert_eq!(result.tests[1].name, "math subtracts numbers");
        assert_eq!(result.tests[1].status, "failed");
        assert!(result.tests[1].error.is_some());
    }

    #[test]
    fn parse_playwright_json_fixture() {
        let content = r#"{
            "config": {
                "projects": [
                    { "id": "default", "name": "chromium" }
                ]
            },
            "suites": [
                {
                    "title": "login.spec.ts",
                    "file": "tests/login.spec.ts",
                    "line": 0,
                    "column": 0,
                    "specs": [
                        {
                            "title": "should log in",
                            "ok": true,
                            "id": "spec-1",
                            "file": "tests/login.spec.ts",
                            "line": 3,
                            "column": 1,
                            "tests": [
                                {
                                    "projectName": "chromium",
                                    "projectId": "default",
                                    "status": "expected",
                                    "results": [
                                        {
                                            "status": "passed",
                                            "duration": 1200,
                                            "retry": 0,
                                            "attachments": []
                                        }
                                    ]
                                }
                            ]
                        },
                        {
                            "title": "should show error",
                            "ok": false,
                            "id": "spec-2",
                            "file": "tests/login.spec.ts",
                            "line": 10,
                            "column": 1,
                            "tests": [
                                {
                                    "projectName": "chromium",
                                    "projectId": "default",
                                    "status": "unexpected",
                                    "results": [
                                        {
                                            "status": "failed",
                                            "duration": 800,
                                            "retry": 0,
                                            "errors": [
                                                { "message": "Locator not found" }
                                            ],
                                            "attachments": []
                                        }
                                    ]
                                }
                            ]
                        }
                    ]
                }
            ],
            "errors": [],
            "stats": {
                "startTime": "2024-01-01T00:00:00.000Z",
                "duration": 2000,
                "expected": 1,
                "unexpected": 1,
                "flaky": 0,
                "skipped": 0
            }
        }"#;

        let result = parse_report(Path::new("playwright-results.json"), content).unwrap();
        assert_eq!(result.framework, "playwright");
        assert_eq!(result.tests.len(), 2);
        assert_eq!(result.tests[0].status, "passed");
        assert_eq!(result.tests[1].status, "failed");
        assert!(result.tests[1].error.is_some());
    }

    /// Local names stay what they were before GAF-794 moved the project into `variant`.
    #[test]
    fn playwright_local_names_carry_the_project_only_with_several_projects() {
        let names = |content: &str| -> Vec<String> {
            let report = parse_report(Path::new("results.json"), content).unwrap();
            report.tests.into_iter().map(|t| t.name).collect()
        };

        let two = include_str!("../../../gaffer-parsers/tests/fixtures/playwright-json-variant-two-project.json");
        assert_eq!(
            names(two),
            [
                "variant.spec.ts > top level check [chromium]",
                "variant.spec.ts > top level check [webkit]",
                "variant.spec.ts > Math > adds numbers [chromium]",
                "variant.spec.ts > Math > adds numbers [webkit]",
            ]
        );

        let one = include_str!("../../../gaffer-parsers/tests/fixtures/playwright-json-variant-one-project.json");
        assert_eq!(names(one), ["variant.spec.ts > top level check", "variant.spec.ts > Math > adds numbers"]);
    }

    #[test]
    fn parse_report_keeps_junit_suite_and_line_on_the_event() {
        let content = r#"<testsuite name="s"><testcase classname="tests.test_bar.TestX" name="test_a" line="7" time="0.1"/></testsuite>"#;

        let result = parse_report(Path::new("junit.xml"), content).unwrap();

        let event = &result.tests[0];
        assert_eq!(event.name, "tests.test_bar.TestX > test_a");
        assert_eq!(event.suite.as_deref(), Some("tests.test_bar.TestX"));
        assert_eq!(event.line, Some(7));
        assert_eq!(event.file_path.as_deref(), Some("tests/test_bar.py"));
    }

    fn failed(fixture: &str) -> Vec<TestEvent> {
        let path = format!("{}/../gaffer-parsers/tests/fixtures/{fixture}", env!("CARGO_MANIFEST_DIR"));
        let content = std::fs::read_to_string(&path).unwrap();
        let report = parse_report(Path::new(&path), &content).unwrap();
        report.tests.into_iter().filter(|t| t.status == "failed").collect()
    }

    fn errors(tests: &[TestEvent]) -> Vec<&str> {
        tests.iter().map(|t| t.error.as_deref().unwrap()).collect()
    }

    #[test]
    fn gotestsum_failed_placeholder_takes_the_first_line_of_the_body() {
        let tests = failed("junit-gotestsum-failures.xml");
        assert_eq!(
            errors(&tests),
            [
                "checkout_test.go:21: gateway timeout: connection reset by peer",
                "report_test.go:19: known bug: title trims wrong",
            ]
        );
        assert!(tests[0].error_stack.as_deref().unwrap().starts_with("=== RUN   TestFlakyGateway"));
        assert_eq!(crate::intel::cluster::cluster_failures(&failed_tests(&tests)).len(), 2);
    }

    fn patterns(fixture: &str) -> Vec<String> {
        let mut p: Vec<_> = crate::intel::cluster::cluster_failures(&failed_tests(&failed(fixture))).into_iter().map(|c| format!("{} x{}", c.pattern, c.count)).collect();
        p.sort();
        p
    }

    /// GAF-1096: the same message in two files clusters, a different value does not, and no runner frame is in the label.
    #[test]
    fn vitest_failures_cluster_on_the_message_without_its_stack() {
        assert_eq!(
            patterns("vitest-monorepo-root.json"),
            [
                "AssertionError: expected 1 to be 2 // Object.is equality x2",
                "AssertionError: expected 3 to be 4 // Object.is equality x1",
                "test is not defined x1",
            ]
        );
    }

    #[test]
    fn jest_junit_tobe_failures_with_different_values_are_two_clusters() {
        assert_eq!(
            patterns("jest-junit-default.xml"),
            [
                "Error: expect(received).toBe(expected) // Object.is equality Expected: 0 Received: 1 x1",
                "Error: expect(received).toBe(expected) // Object.is equality Expected: 5 Received: 4 x1",
            ]
        );
    }

    /// GAF-1116: Go fails a parent with its subtest, and the parent's own output holds no error.
    #[test]
    fn go_parents_failed_only_by_a_subtest_are_not_failures() {
        assert_eq!(
            patterns("junit-gotestsum-subtests.xml"),
            [
                "checkout_test.go:23: Due(\"TEN\") = 800, want 900 x1",
                "report_test.go:24: Line(\"TEN\") = \"due $8.00\", want \"due $9.00\" x1",
            ]
        );
    }

    #[test]
    fn a_go_parent_is_dropped_only_when_a_subtest_of_it_explains_the_failure() {
        let failed_names = |cases: &[(&str, &str)]| -> Vec<String> {
            let cases: String = cases
                .iter()
                .map(|(name, body)| format!(r#"<testcase classname="ex.com/p" name="{name}"><failure message="Failed" type="">=== RUN   {name}&#xA;{body}--- FAIL: {name} (0.00s)&#xA;</failure></testcase>"#))
                .collect();
            let xml = format!(r#"<testsuites><testsuite name="ex.com/p">{cases}</testsuite></testsuites>"#);
            let report = parse_report(Path::new("junit.xml"), &xml).unwrap();
            report.tests.into_iter().map(|t| t.name.replace("ex.com/p > ", "")).collect()
        };
        let error = "    a_test.go:3: boom&#xA;";
        assert_eq!(failed_names(&[("TestA/b/c", error), ("TestA/b", ""), ("TestA", "")]), ["TestA/b/c"], "nested");
        assert_eq!(failed_names(&[("TestA/b", error), ("TestA", error)]), ["TestA/b", "TestA"], "the parent has its own error");
        assert_eq!(failed_names(&[("TestAB/c", error), ("TestA", "")]), ["TestAB/c", "TestA"], "another test's subtest");
        assert_eq!(failed_names(&[("TestA/b", ""), ("TestA", "")]), ["TestA/b"], "a subtest failed by t.Fail()");
    }

    /// GAF-1096: Surefire writes a `tests="0"` file for the outer class of `@Nested` tests.
    #[test]
    fn a_report_with_no_tests_is_empty_not_a_failure() {
        let path = format!("{}/../gaffer-parsers/tests/fixtures/surefire-nested-outer-empty.xml", env!("CARGO_MANIFEST_DIR"));
        let report = parse_report(Path::new(&path), &std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(report.tests.is_empty());
    }

    #[test]
    fn a_report_that_declares_tests_but_holds_none_still_fails() {
        let content = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.example.MathTest" time="0.052" tests="3" errors="0" skipped="0" failures="0">
</testsuite>"#;
        let err = parse_report(Path::new("TEST-com.example.MathTest.xml"), content).unwrap_err();
        assert!(err.contains("No test cases found"), "{err}");
    }

    #[test]
    fn nextest_panics_cluster_on_the_assertion_not_the_panic_header() {
        let tests = failed("junit-nextest-panics.xml");
        assert_eq!(
            errors(&tests),
            ["assertion `left == right` failed: shout must trim whitespace", "product must exceed ten"]
        );
        assert_eq!(crate::intel::cluster::cluster_failures(&failed_tests(&tests)).len(), 2);
    }

    #[test]
    fn surefire_failure_keeps_the_message_and_carries_the_stack_trace() {
        let tests = failed("junit-surefire-failure.xml");
        assert_eq!(errors(&tests), ["expected: <2> but was: <1>"]);
        assert!(tests[0].error_stack.as_deref().unwrap().contains("at com.acme.shop.PricingTest.roundsHalfUp(PricingTest.java:8)"));
    }

    fn failed_tests(tests: &[TestEvent]) -> Vec<crate::db::FailedTest> {
        tests
            .iter()
            .map(|t| crate::db::FailedTest {
                name: t.name.clone(),
                file_path: String::new(),
                error: t.error.clone().unwrap_or_default(),
                error_stack: t.error_stack.clone().unwrap_or_default(),
            })
            .collect()
    }

    #[test]
    fn convert_test_case_timed_out_maps_to_failed() {
        use gaffer_parsers::types::{TestCase, TestStatus};
        let tc = TestCase {
            id: "t1".to_string(),
            name: "slow test".to_string(),
            full_name: "slow test".to_string(),
            suite: None,
            status: TestStatus::TimedOut,
            duration_ms: Some(30000),
            error_message: Some("Timeout exceeded".to_string()),
            error_stack: None,
            file_path: None,
            source_path: None,
            line: None,
            retry_attempt: None,
            started_at: None,
            worker_index: None,
            variant: None,
            attachments: Vec::new(),
            tags: Vec::new(),
        };
        let result = convert_test_case(tc);
        assert_eq!(result.status, "failed");
        assert_eq!(result.flaky, None);
    }

    #[test]
    fn convert_test_case_flaky_maps_to_passed_with_flaky_flag() {
        use gaffer_parsers::types::{TestCase, TestStatus};
        let tc = TestCase {
            id: "t2".to_string(),
            name: "flaky test".to_string(),
            full_name: "flaky test".to_string(),
            suite: None,
            status: TestStatus::Flaky,
            duration_ms: Some(500),
            error_message: None,
            error_stack: None,
            file_path: None,
            source_path: None,
            line: None,
            retry_attempt: Some(1),
            started_at: None,
            worker_index: None,
            variant: None,
            attachments: Vec::new(),
            tags: Vec::new(),
        };
        let result = convert_test_case(tc);
        assert_eq!(result.status, "passed");
        assert_eq!(result.flaky, Some(true));
    }
}
