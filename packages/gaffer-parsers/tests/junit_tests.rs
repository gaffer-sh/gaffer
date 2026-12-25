use gaffer_parsers::{JUnitParser, Parser, ParseResult};

fn parse_and_check(input: &str) -> serde_json::Value {
    let parser = JUnitParser;
    let result = parser.parse(input, "report.xml").expect("Expected success but parse returned Err");
    match result {
        ParseResult::TestReport(report) => serde_json::to_value(&report).expect("Failed to serialize report"),
        other => panic!("Expected Report, got {:?}", other),
    }
}

fn load_fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/{}",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("Failed to read fixture: {}", path))
}

fn load_fixture_bytes(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/{}",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    std::fs::read(&path).unwrap_or_else(|_| panic!("Failed to read fixture: {}", path))
}

// ============================================================================
// valid-report.xml tests
// ============================================================================

#[test]
fn test_wrapped_format_all_passing() {
    let xml = load_fixture("valid-report.xml");
    let report = parse_and_check(&xml);

    assert_eq!(report["summary"]["total"], 5);
    assert_eq!(report["summary"]["passed"], 5);
    assert_eq!(report["summary"]["failed"], 0);
    assert_eq!(report["summary"]["skipped"], 0);
    assert_eq!(report["summary"]["flaky"], 0);
}

#[test]
fn test_duration_conversion() {
    let xml = load_fixture("valid-report.xml");
    let report = parse_and_check(&xml);

    // First test: time="0.15" → 150ms
    assert_eq!(report["testCases"][0]["durationMs"], 150);
}

#[test]
fn test_summary_duration_from_suites() {
    let xml = load_fixture("valid-report.xml");
    let report = parse_and_check(&xml);

    // Top-level suites: time="0.5" + time="0.734" = 1.234s = 1234ms
    assert_eq!(report["summary"]["durationMs"], 1234);
}

#[test]
fn test_fullname_construction() {
    let xml = load_fixture("valid-report.xml");
    let report = parse_and_check(&xml);

    // classname="tests/unit/math.spec.ts", name="adds numbers correctly"
    // classname != name → "classname > name"
    assert_eq!(
        report["testCases"][0]["fullName"],
        "tests/unit/math.spec.ts > adds numbers correctly"
    );
}

#[test]
fn test_test_case_ids() {
    let xml = load_fixture("valid-report.xml");
    let report = parse_and_check(&xml);

    assert_eq!(report["testCases"][0]["id"], "tc-1");
    assert_eq!(report["testCases"][1]["id"], "tc-2");
    assert_eq!(report["testCases"][4]["id"], "tc-5");
}

// ============================================================================
// with-failures.xml tests
// ============================================================================

#[test]
fn test_failures_and_errors() {
    let xml = load_fixture("with-failures.xml");
    let report = parse_and_check(&xml);

    assert_eq!(report["summary"]["total"], 6);
    assert_eq!(report["summary"]["passed"], 2);
    assert_eq!(report["summary"]["failed"], 3); // 2 failures + 1 error
    assert_eq!(report["summary"]["skipped"], 1);
}

#[test]
fn test_failure_error_message() {
    let xml = load_fixture("with-failures.xml");
    let report = parse_and_check(&xml);

    let test_cases = report["testCases"].as_array().unwrap();
    let failed_test = test_cases
        .iter()
        .find(|tc| tc["name"] == "rejects invalid credentials")
        .expect("Should find test");

    assert_eq!(failed_test["status"], "failed");
    assert_eq!(failed_test["errorMessage"], "Expected 401 but got 200");
}

#[test]
fn test_error_treated_as_failure() {
    let xml = load_fixture("with-failures.xml");
    let report = parse_and_check(&xml);

    let test_cases = report["testCases"].as_array().unwrap();
    let error_test = test_cases
        .iter()
        .find(|tc| tc["name"] == "handles timeout")
        .expect("Should find test");

    assert_eq!(error_test["status"], "failed");
    assert_eq!(error_test["errorMessage"], "Connection timeout");
}

#[test]
fn test_skipped_status() {
    let xml = load_fixture("with-failures.xml");
    let report = parse_and_check(&xml);

    let test_cases = report["testCases"].as_array().unwrap();
    let skipped_test = test_cases
        .iter()
        .find(|tc| tc["name"] == "pending feature")
        .expect("Should find test");

    assert_eq!(skipped_test["status"], "skipped");
}

// ============================================================================
// single-suite.xml tests
// ============================================================================

#[test]
fn test_bare_testsuite_format() {
    let xml = load_fixture("single-suite.xml");
    let report = parse_and_check(&xml);

    assert_eq!(report["summary"]["total"], 3);
    assert_eq!(report["summary"]["passed"], 3);
}

#[test]
fn test_file_and_line_extraction() {
    let xml = load_fixture("single-suite.xml");
    let report = parse_and_check(&xml);

    assert_eq!(report["testCases"][0]["filePath"], "tests/single.spec.ts");
    assert_eq!(report["testCases"][0]["line"], 5);
    assert_eq!(report["testCases"][1]["line"], 10);
}

// ============================================================================
// BOM handling
// ============================================================================

#[test]
fn test_bom_handling() {
    let bytes = load_fixture_bytes("bom.xml");
    // Verify it actually has a BOM
    assert_eq!(&bytes[0..3], &[0xEF, 0xBB, 0xBF], "Fixture should have BOM");

    let input = String::from_utf8(bytes).expect("Valid UTF-8");
    let report = parse_and_check(&input);

    assert_eq!(report["testCases"].as_array().unwrap().len(), 1);
    assert_eq!(report["testCases"][0]["name"], "handles BOM");
    assert_eq!(report["testCases"][0]["status"], "passed");
}

// ============================================================================
// Nested testsuites
// ============================================================================

#[test]
fn test_nested_testsuites() {
    let xml = load_fixture("nested-suites.xml");
    let report = parse_and_check(&xml);

    assert_eq!(report["summary"]["total"], 4);
    assert_eq!(report["summary"]["passed"], 3);
    assert_eq!(report["summary"]["failed"], 1);

    let test_cases = report["testCases"].as_array().unwrap();
    let api_test = test_cases
        .iter()
        .find(|tc| tc["name"] == "testApiEndpoint")
        .expect("Should find test");
    assert_eq!(api_test["status"], "failed");
    assert_eq!(api_test["errorMessage"], "Status code mismatch");
}

// ============================================================================
// Mixed nested/direct testcases (document order)
// ============================================================================

#[test]
fn test_mixed_nested_and_direct_testcases() {
    // When a <testsuite> has both direct <testcase> and nested <testsuite>
    // interspersed, the Rust streaming parser emits testcases in document order.
    // Note: the JS DOM parser (fast-xml-parser) groups by tag name and would
    // produce a different ordering. This pattern is rare in real-world JUnit XML.
    let xml = load_fixture("mixed-content.xml");
    let report = parse_and_check(&xml);

    assert_eq!(report["summary"]["total"], 3);
    assert_eq!(report["summary"]["passed"], 3);

    let test_cases = report["testCases"].as_array().unwrap();
    assert_eq!(test_cases[0]["name"], "direct-first");
    assert_eq!(test_cases[1]["name"], "nested-test");
    assert_eq!(test_cases[2]["name"], "direct-second");
}

// ============================================================================
// Edge cases
// ============================================================================

#[test]
fn test_missing_attributes() {
    let xml = r#"<?xml version="1.0"?>
        <testsuite name="minimal">
            <testcase name="test"/>
        </testsuite>"#;
    let report = parse_and_check(xml);

    assert_eq!(report["testCases"][0]["name"], "test");
    assert_eq!(report["testCases"][0]["durationMs"], 0);
}

#[test]
fn test_empty_testsuites_returns_error() {
    let xml = r#"<?xml version="1.0"?><testsuites></testsuites>"#;
    let parser = JUnitParser;
    let result = parser.parse(xml, "test.xml");
    assert!(result.is_err(), "Expected error for empty testsuites");
}

#[test]
fn test_invalid_xml_returns_error() {
    let xml = "not valid xml <testsuite";
    let parser = JUnitParser;
    let result = parser.parse(xml, "test.xml");
    assert!(result.is_err(), "Expected error for invalid XML");
}

#[test]
fn test_metadata() {
    let xml = load_fixture("valid-report.xml");
    let report = parse_and_check(&xml);

    assert_eq!(report["framework"], "junit");
    assert_eq!(report["metadata"]["suiteName"], "Vitest Tests");
    assert_eq!(report["metadata"]["suiteCount"], 2);
}

#[test]
fn test_self_closing_testcase() {
    // Self-closing <testcase .../> should work
    let xml = r#"<?xml version="1.0"?>
        <testsuite name="suite">
            <testcase name="self-closing" classname="suite" time="0.1"/>
        </testsuite>"#;
    let report = parse_and_check(xml);

    assert_eq!(report["testCases"].as_array().unwrap().len(), 1);
    assert_eq!(report["testCases"][0]["name"], "self-closing");
    assert_eq!(report["testCases"][0]["status"], "passed");
    assert_eq!(report["testCases"][0]["durationMs"], 100);
}

#[test]
fn test_self_closing_skipped() {
    let xml = r#"<?xml version="1.0"?>
        <testsuite name="suite">
            <testcase name="skipped-test" classname="suite" time="0">
                <skipped/>
            </testcase>
        </testsuite>"#;
    let report = parse_and_check(xml);

    assert_eq!(report["testCases"][0]["status"], "skipped");
}

#[test]
fn test_status_priority_skipped_over_error() {
    // If a testcase has both <skipped/> and <error>, skipped wins (matching JS priority)
    let xml = r#"<?xml version="1.0"?>
        <testsuite name="suite">
            <testcase name="both" classname="suite" time="0">
                <skipped/>
                <error message="some error"/>
            </testcase>
        </testsuite>"#;
    let report = parse_and_check(xml);

    assert_eq!(report["testCases"][0]["status"], "skipped");
}

#[test]
fn test_error_text_content_fallback() {
    // When <error> has no @message, fall back to text content
    let xml = r#"<?xml version="1.0"?>
        <testsuite name="suite">
            <testcase name="error-text" classname="suite" time="0.1">
                <error>NullPointerException at line 42</error>
            </testcase>
        </testsuite>"#;
    let report = parse_and_check(xml);

    assert_eq!(report["testCases"][0]["status"], "failed");
    assert_eq!(
        report["testCases"][0]["errorMessage"],
        "NullPointerException at line 42"
    );
}

#[test]
fn test_failure_text_content_fallback() {
    // When <failure> has no @message, fall back to text content
    let xml = r#"<?xml version="1.0"?>
        <testsuite name="suite">
            <testcase name="fail-text" classname="suite" time="0.1">
                <failure>assertion failed: expected true</failure>
            </testcase>
        </testsuite>"#;
    let report = parse_and_check(xml);

    assert_eq!(report["testCases"][0]["status"], "failed");
    assert_eq!(
        report["testCases"][0]["errorMessage"],
        "assertion failed: expected true"
    );
}

#[test]
fn test_summary_duration_fallback_to_testcase_times() {
    // When suite has no @time, summary duration should sum testcase times
    let xml = r#"<?xml version="1.0"?>
        <testsuite name="no-time-suite">
            <testcase name="a" classname="suite" time="0.5"/>
            <testcase name="b" classname="suite" time="0.3"/>
        </testsuite>"#;
    let report = parse_and_check(xml);

    // 0.5 + 0.3 = 0.8s = 800ms
    assert_eq!(report["summary"]["durationMs"], 800);
}

#[test]
fn test_fullname_same_as_name_when_classname_equals_name() {
    let xml = r#"<?xml version="1.0"?>
        <testsuite name="suite">
            <testcase name="mytest" classname="mytest" time="0.1"/>
        </testsuite>"#;
    let report = parse_and_check(xml);

    // When classname == name, fullName should just be name
    assert_eq!(report["testCases"][0]["fullName"], "mytest");
}

#[test]
fn test_bare_testsuite_metadata() {
    let xml = load_fixture("single-suite.xml");
    let report = parse_and_check(&xml);

    // No <testsuites> root, so suiteName should be null
    assert!(report["metadata"]["suiteName"].is_null());
    // One top-level suite
    assert_eq!(report["metadata"]["suiteCount"], 1);
}

#[test]
fn test_suite_file_inherited_by_testcase() {
    // Suite has @file, testcases inherit it
    let xml = load_fixture("single-suite.xml");
    let report = parse_and_check(&xml);

    // All testcases in single-suite.xml have explicit @file, but the suite also has @file
    // The testcase's own @file takes priority
    assert_eq!(report["testCases"][0]["filePath"], "tests/single.spec.ts");
}

#[test]
fn test_suite_carries_the_classname_separately_from_full_name() {
    let report = parse_and_check(r#"<testsuite name="s">
        <testcase classname="tests.test_bar.TestX" name="test_a" time="0.1"/>
        <testcase name="test_b" time="0.1"/>
    </testsuite>"#);

    assert_eq!(report["testCases"][0]["suite"], "tests.test_bar.TestX");
    assert_eq!(report["testCases"][0]["fullName"], "tests.test_bar.TestX > test_a");
    assert_eq!(report["testCases"][0]["name"], "test_a");
    // No classname: falls back to the enclosing suite, as full_name already does.
    assert_eq!(report["testCases"][1]["suite"], "s");
}

/// The filePath JUnit derives for a testcase with this classname and no `file` attribute.
fn derived_file_path(classname: &str) -> serde_json::Value {
    let xml = format!(r#"<testsuite name="s"><testcase classname="{classname}" name="t" time="0.1"/></testsuite>"#);
    parse_and_check(&xml)["testCases"][0]["filePath"].clone()
}

#[test]
fn test_file_path_derived_from_python_classname() {
    for (classname, expected) in [
        ("tests.integration.foo.test_bar.TestX", "tests/integration/foo/test_bar.py"),
        ("tests.integration.foo.test_bar", "tests/integration/foo/test_bar.py"),
        ("tests.test_helpers.test_bar.TestX.TestNested", "tests/test_helpers/test_bar.py"),
        ("app.orders.orders_test.TestX", "app/orders/orders_test.py"),
        ("test_bar", "test_bar.py"),
        ("my-pkg.tests.test_x.TestC", "my-pkg/tests/test_x.py"),
    ] {
        assert_eq!(derived_file_path(classname), expected, "classname {classname}");
    }
}

#[test]
fn test_file_path_not_invented_for_non_python_classnames() {
    for classname in [
        "com.example.billing.InvoiceTest",
        "tests/unit/math.spec.ts",
        "gaffer-parsers::junit::test_x",
        "pytest",
        "tests..test_bar",
        "core-lib.my-crate_test",
        "tests.test_x.Test-C",
    ] {
        assert!(derived_file_path(classname).is_null(), "classname {classname}");
    }
}

#[test]
fn test_file_path_not_invented_from_suite_name_fallback() {
    let report = parse_and_check(r#"<testsuite name="test_utils"><testcase name="t" time="0.1"/></testsuite>"#);

    assert!(report["testCases"][0]["filePath"].is_null());
    assert_eq!(report["testCases"][0]["suite"], "test_utils");
    assert_eq!(report["testCases"][0]["fullName"], "test_utils > t");
}

#[test]
fn test_file_attribute_wins_over_derived_file_path() {
    let report = parse_and_check(r#"<testsuite name="s" file="suite.py">
        <testcase classname="tests.test_bar.TestX" name="own" file="own.py" time="0.1"/>
        <testcase classname="tests.test_bar.TestX" name="inherited" time="0.1"/>
    </testsuite>"#);

    assert_eq!(report["testCases"][0]["filePath"], "own.py");
    assert_eq!(report["testCases"][1]["filePath"], "suite.py");
}

#[test]
fn test_junit_has_no_wall_clock_start_times() {
    // JUnit XML carries no per-test start time. The field must stay absent
    // rather than being filled with a plausible-looking substitute.
    let xml = load_fixture("valid-report.xml");
    let report = parse_and_check(&xml);

    for tc in report["testCases"].as_array().unwrap() {
        assert!(tc.get("startedAt").is_none());
        assert!(tc.get("workerIndex").is_none());
    }
}

fn find_test<'a>(report: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    report["testCases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tc| tc["name"] == name)
        .expect("Should find test")
}

#[test]
fn test_failure_body_kept_as_stack_when_message_attribute_exists() {
    let report = parse_and_check(&load_fixture("with-failures.xml"));
    let failed = find_test(&report, "rejects invalid credentials");

    assert_eq!(failed["errorMessage"], "Expected 401 but got 200");
    let stack = failed["errorStack"].as_str().expect("failure body should be the stack");
    assert!(stack.starts_with("AssertionError: Expected 401 but got 200"));
    assert!(stack.contains("at Object.<anonymous> (tests/unit/auth.spec.ts:25:5)"));
}

#[test]
fn test_error_body_kept_as_stack_when_message_attribute_exists() {
    let report = parse_and_check(&load_fixture("with-failures.xml"));
    let errored = find_test(&report, "handles timeout");

    assert_eq!(errored["errorMessage"], "Connection timeout");
    let stack = errored["errorStack"].as_str().expect("error body should be the stack");
    assert!(stack.contains("at Timeout._onTimeout (tests/unit/auth.spec.ts:40:11)"));
}

#[test]
fn test_cdata_failure_body_kept_as_stack() {
    let xml = r#"<testsuite name="s"><testcase name="t"><failure message="boom"><![CDATA[Error: boom
    at run (a.ts:1:1)]]></failure></testcase></testsuite>"#;
    let report = parse_and_check(xml);
    let failed = find_test(&report, "t");

    assert_eq!(failed["errorMessage"], "boom");
    assert_eq!(failed["errorStack"], "Error: boom\n    at run (a.ts:1:1)");
}

#[test]
fn test_body_without_message_attribute_stays_the_message_only() {
    let xml = r#"<testsuite name="s"><testcase name="t"><failure>only a body</failure></testcase></testsuite>"#;
    let report = parse_and_check(xml);
    let failed = find_test(&report, "t");

    assert_eq!(failed["errorMessage"], "only a body");
    assert!(failed.get("errorStack").is_none());
}

#[test]
fn test_body_repeating_the_message_is_not_a_stack() {
    let xml = r#"<testsuite name="s"><testcase name="t"><failure message="boom"> boom </failure></testcase></testsuite>"#;
    let report = parse_and_check(xml);

    assert!(find_test(&report, "t").get("errorStack").is_none());
}

#[test]
fn test_self_closing_failure_has_no_stack() {
    let xml = r#"<testsuite name="s"><testcase name="t"><failure message="boom"/></testcase></testsuite>"#;
    let report = parse_and_check(xml);

    assert!(find_test(&report, "t").get("errorStack").is_none());
}

#[test]
fn test_error_stack_wins_with_error_status_when_both_elements_exist() {
    let xml = r#"<testsuite name="s"><testcase name="t"><failure message="f">failure body</failure><error message="e">error body</error></testcase></testsuite>"#;
    let report = parse_and_check(xml);
    let failed = find_test(&report, "t");

    assert_eq!(failed["errorMessage"], "e");
    assert_eq!(failed["errorStack"], "error body");
}

// ============================================================================
// vitest-junit-entities.xml tests (GAF-298): attributes are entity-decoded once
// ============================================================================

const ENTITY_TEST_NAME: &str = r#"plan <tier> & "quota" > it's > rejects 'pro' > "free" & keeps <limits>"#;

#[test]
fn test_entities_decoded_in_name_and_suite() {
    let report = parse_and_check(&load_fixture("vitest-junit-entities.xml"));
    let tc = find_test(&report, ENTITY_TEST_NAME);

    assert_eq!(tc["suite"], "tests/entities.test.ts");
    assert_eq!(
        tc["fullName"],
        format!("tests/entities.test.ts > {}", ENTITY_TEST_NAME)
    );
    assert_eq!(
        find_test(&report, r#"plan <tier> & "quota" > it's > passes with & in the name"#)["status"],
        "passed"
    );
}

#[test]
fn test_entities_decoded_in_failure_message_and_body() {
    let report = parse_and_check(&load_fixture("vitest-junit-entities.xml"));
    let tc = find_test(&report, ENTITY_TEST_NAME);

    assert_eq!(
        tc["errorMessage"],
        "expected { Object (plan, note) } to deeply equal { plan: 'free' }"
    );
    let stack = tc["errorStack"].as_str().expect("failure body is the stack");
    assert!(stack.contains(r#"+   "note": "a < b & \"c\" > d","#), "{stack}");
    assert!(!stack.contains("&quot;"), "{stack}");
}

#[test]
fn test_entities_decoded_exactly_once() {
    let report = parse_and_check(&load_fixture("vitest-junit-entities.xml"));
    let tc = find_test(&report, r#"plan <tier> & "quota" > it's > keeps a literal &gt; once"#);

    assert_eq!(
        tc["errorMessage"],
        "expected '&gt; literal' to be '&lt; other' // Object.is equality"
    );
    assert!(tc["errorStack"].as_str().unwrap().contains(r#"Received: "&gt; literal""#));
}

// ============================================================================
// filePath sources (GAF-570): explicit `file` first, then a path-like suite name
// ============================================================================

#[test]
fn test_vitest_suite_name_becomes_file_path() {
    let report = parse_and_check(&load_fixture("vitest-junit-entities.xml"));
    let tc = find_test(&report, ENTITY_TEST_NAME);

    assert_eq!(tc["filePath"], "tests/entities.test.ts");
    assert_eq!(tc["suite"], "tests/entities.test.ts");
}

#[test]
fn test_pytest_explicit_file_attribute_is_file_path() {
    let report = parse_and_check(&load_fixture("pytest-junit-xunit1.xml"));
    let tc = find_test(&report, "test_discount");

    assert_eq!(tc["filePath"], "tests/test_checkout.py");
    assert_eq!(tc["line"], 4);
    assert_eq!(tc["suite"], "tests.test_checkout.TestCheckout");
}

#[test]
fn test_class_style_suite_name_has_no_file_path() {
    let report = parse_and_check(&load_fixture("swift-xunit.xml"));

    for tc in report["testCases"].as_array().unwrap() {
        assert!(tc.get("filePath").is_none(), "{tc}");
    }
    assert_eq!(find_test(&report, "testEmpty")["fullName"], "CartTests.CartTests > testEmpty");
}

#[test]
fn test_suite_name_path_uses_forward_slashes_and_rejects_non_paths() {
    let file_path = |suite: &str| {
        let xml = format!(r#"<testsuite name="{suite}"><testcase name="t"/></testsuite>"#);
        parse_and_check(&xml)["testCases"][0].get("filePath").cloned()
    };

    assert_eq!(file_path(r"tests\unit\a.spec.ts"), Some("tests/unit/a.spec.ts".into()));
    assert_eq!(file_path(r"App\Tests\Unit"), None);
    assert_eq!(file_path("lib/Foo.MJS"), Some("lib/Foo.MJS".into()));
    assert_eq!(file_path("com.example.CartTest"), None);
    assert_eq!(file_path("my suite.ts"), None);
    assert_eq!(file_path(".ts"), None);
}

// GAF-600: real Vitest 4.1.12 `--reporter=junit` output with setup failures. Vitest writes each
// failed suite or file as its own <testcase> with a <failure>, so JUnit already carries them.
#[test]
fn test_vitest_junit_setup_failures_are_failures() {
    let report = parse_and_check(&load_fixture("vitest-junit-setup-failures.xml"));
    assert_eq!(report["summary"]["failed"], 3);
    let hook = find_test(&report, "mutation state");
    assert_eq!(hook["status"], "failed");
    assert_eq!(hook["errorMessage"], "database not ready");
}

// GAF-739: a <failure> or <error> written directly under <testsuite> (a class or file setup or
// teardown failure) becomes one failed case named after the suite, as GAF-600 records a Vitest
// file that failed outside its tests. Covers both element forms, both tags, nested suites and
// suites that also hold ordinary testcases.
#[test]
fn test_suite_level_failures_are_failures() {
    let report = parse_and_check(&load_fixture("junit-suite-level-failures.xml"));
    assert_eq!(report["summary"]["failed"], 5);
    assert_eq!(report["summary"]["passed"], 3);
    assert_eq!(report["summary"]["total"], 8);
}

#[test]
fn test_suite_level_error_carries_message_and_body() {
    let report = parse_and_check(&load_fixture("junit-suite-level-failures.xml"));
    let setup = find_test(&report, "tests/setup.test.ts");
    assert_eq!(setup["status"], "failed");
    assert_eq!(setup["fullName"], "tests/setup.test.ts");
    assert_eq!(setup["filePath"], "tests/setup.test.ts");
    assert_eq!(setup["errorMessage"], "Cannot find module './db'");
    assert!(setup["errorStack"].as_str().unwrap().contains("tests/setup.test.ts:1:1"));

    let nested = find_test(&report, "integration.db");
    assert_eq!(nested["status"], "failed");
    assert_eq!(nested["errorMessage"], "migration lock held");
}

#[test]
fn test_suite_level_failure_beside_testcases_adds_one_case() {
    let report = parse_and_check(&load_fixture("junit-suite-level-failures.xml"));
    let cases = report["testCases"].as_array().unwrap();
    let named = |name: &str| cases.iter().filter(|tc| tc["name"] == name).count();
    assert_eq!(named("com.example.LoginTest"), 1);
    assert_eq!(named("integration"), 1);

    let login = find_test(&report, "com.example.LoginTest");
    assert_eq!(login["errorMessage"], "tearDownClass failed: server still running");
    assert_eq!(find_test(&report, "logs in")["status"], "passed");
    let inner = find_test(&report, "rejects a bad password");
    assert_eq!(inner["status"], "failed");
    assert_eq!(inner["errorMessage"], "expected 401 but was 200");

    // Both tags under one suite: the error wins, as it does inside a testcase.
    let both = find_test(&report, "integration");
    assert_eq!(both["errorMessage"], "worker crashed");
    assert_eq!(both["errorStack"], "Worker exited with code 1");
}

// ============================================================================
// Reruns, properties and attachments (GAF-785)
// surefire-rerun.xml: shape from maven-surefire StatelessXmlReporter (rerunFailingTestsCount=2)
// playwright-junit-retries.xml: shape from Playwright's junit.ts reporter (includeRetries)
// ============================================================================

#[test]
fn test_surefire_flaky_failure_is_flaky_with_first_error() {
    let report = parse_and_check(&load_fixture("surefire-rerun.xml"));
    let tc = &report["testCases"][1];
    assert_eq!(tc["status"], "flaky");
    assert_eq!(tc["retryAttempt"], 1);
    assert_eq!(tc["errorMessage"], "expected: <9.5> but was: <9.0>");
    assert_eq!(
        tc["errorStack"],
        "org.opentest4j.AssertionFailedError: expected: <9.5> but was: <9.0>\n\tat com.example.CheckoutTest.discountApplies(CheckoutTest.java:24)"
    );
}

#[test]
fn test_surefire_flaky_error_counts_every_retry_and_keeps_the_first() {
    let report = parse_and_check(&load_fixture("surefire-rerun.xml"));
    let tc = &report["testCases"][2];
    assert_eq!(tc["status"], "flaky");
    assert_eq!(tc["retryAttempt"], 2);
    assert_eq!(tc["errorMessage"], "Read timed out");
    assert!(tc["errorStack"].as_str().unwrap().starts_with("java.net.SocketTimeoutException"));
}

#[test]
fn test_surefire_rerun_failure_stays_failed_with_retry_count() {
    let report = parse_and_check(&load_fixture("surefire-rerun.xml"));
    let tc = &report["testCases"][3];
    assert_eq!(tc["status"], "failed");
    assert_eq!(tc["retryAttempt"], 2);
    assert_eq!(tc["errorMessage"], "expected exception");
}

#[test]
fn test_surefire_summary_counts_flaky_apart_from_passed() {
    let report = parse_and_check(&load_fixture("surefire-rerun.xml"));
    assert_eq!(report["summary"]["total"], 4);
    assert_eq!(report["summary"]["passed"], 1);
    assert_eq!(report["summary"]["flaky"], 2);
    assert_eq!(report["summary"]["failed"], 1);
    assert!(report["testCases"][0].get("retryAttempt").is_none());
}

#[test]
fn test_suite_level_properties_do_not_become_tags() {
    let report = parse_and_check(&load_fixture("surefire-rerun.xml"));
    for tc in report["testCases"].as_array().unwrap() {
        assert!(tc.get("tags").is_none(), "unexpected tags on {}", tc["name"]);
    }
}

#[test]
fn test_playwright_testcase_properties_become_tags() {
    let report = parse_and_check(&load_fixture("playwright-junit-retries.xml"));
    assert_eq!(report["testCases"][0]["tags"], serde_json::json!(["issue=GAF-785", "slow"]));
    assert!(report["testCases"][1].get("tags").is_none());
    assert_eq!(report["testCases"][2]["tags"], serde_json::json!(["owner=payments"]));
}

#[test]
fn test_playwright_flaky_keeps_stack_from_stack_trace_child() {
    let report = parse_and_check(&load_fixture("playwright-junit-retries.xml"));
    let tc = &report["testCases"][0];
    assert_eq!(tc["status"], "flaky");
    assert_eq!(tc["retryAttempt"], 1);
    assert_eq!(tc["errorMessage"], "expect(locator).toHaveText(expected) failed");
    assert_eq!(
        tc["errorStack"],
        "Error: expect(locator).toHaveText(expected) failed\n    at /work/tests/checkout.spec.ts:12:31"
    );
}

#[test]
fn test_playwright_attachment_markers_become_attachments() {
    let report = parse_and_check(&load_fixture("playwright-junit-retries.xml"));
    assert_eq!(
        report["testCases"][0]["attachments"],
        serde_json::json!([
            {"name": "trace.zip", "contentType": "application/zip", "path": "test-results/checkout-applies-a-discount-chromium/trace.zip"},
            {"name": "test-failed-1.png", "contentType": "image/png", "path": "test-results/checkout-applies-a-discount-chromium/test-failed-1.png"}
        ])
    );
    assert_eq!(
        report["testCases"][2]["attachments"],
        serde_json::json!([
            {"name": "test-failed-1.png", "contentType": "image/png", "path": "test-results/checkout-pays-by-card-chromium/test-failed-1.png"},
            {"name": "video.webm", "contentType": "video/webm", "path": "test-results/checkout-pays-by-card-chromium/video.webm"}
        ])
    );
    assert!(report["testCases"][1].get("attachments").is_none());
}

#[test]
fn test_playwright_rerun_error_stays_failed_with_final_error() {
    let report = parse_and_check(&load_fixture("playwright-junit-retries.xml"));
    let tc = &report["testCases"][2];
    assert_eq!(tc["status"], "failed");
    assert_eq!(tc["retryAttempt"], 1);
    assert_eq!(tc["errorMessage"], "page.click: Timeout 5000ms exceeded.");
    assert_eq!(report["summary"]["flaky"], 1);
    assert_eq!(report["summary"]["passed"], 1);
    assert_eq!(report["summary"]["failed"], 1);
}

#[test]
fn test_suite_level_system_out_is_not_a_testcase() {
    let xml = r#"<testsuite name="s"><testcase name="a" classname="s"/><system-out>[[ATTACHMENT|x.png]]</system-out></testsuite>"#;
    let report = parse_and_check(xml);
    assert_eq!(report["summary"]["total"], 1);
    assert!(report["testCases"][0].get("attachments").is_none());
}

// jest-junit with its default templates and addFileAttribute, real output: a test outside any
// describe gets a leading space in name and classname. Trimmed, both read as Jest's own full name,
// the name Jest's JSON report gives, so a test keeps its history across the two reporters.
#[test]
fn jest_junit_default_names_are_trimmed_to_jests_full_name() {
    let report = parse_and_check(&load_fixture("jest-junit-defaults.xml"));
    let cases = report["testCases"].as_array().unwrap();
    let names: Vec<(&str, &str, &str)> = cases
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["fullName"].as_str().unwrap(), c["filePath"].as_str().unwrap()))
        .collect();
    assert_eq!(
        names,
        vec![
            ("cart total is the sum", "cart total is the sum", "src/fail/cart.test.js"),
            ("cart is empty at first", "cart is empty at first", "src/fail/cart.test.js"),
        ]
    );
}
