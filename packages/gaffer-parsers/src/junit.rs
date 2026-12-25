use quick_xml::events::Event;
use quick_xml::Reader;

use crate::registry::Parser;
use crate::types::{
    Attachment, ParseError, ParseResult, ParsedReport, ResultType, Summary, TestCase, TestStatus,
};
use crate::xml_helpers::{get_attr, strip_bom};

pub struct JUnitParser;

impl Parser for JUnitParser {
    fn id(&self) -> &str {
        "junit"
    }

    fn name(&self) -> &str {
        "JUnit XML Report"
    }

    fn priority(&self) -> u8 {
        90
    }

    fn result_type(&self) -> ResultType {
        ResultType::TestReport
    }

    fn detect(&self, sample: &str, filename: &str) -> u8 {
        if !filename.ends_with(".xml") {
            return 0;
        }
        let has_testsuites = sample.contains("<testsuites");
        let has_testsuite = sample.contains("<testsuite");
        if has_testsuites || has_testsuite {
            100
        } else {
            0
        }
    }

    fn parse(&self, content: &str, _filename: &str) -> Result<ParseResult, ParseError> {
        parse_junit(content)
            .map(ParseResult::TestReport)
            .map_err(ParseError::from)
    }
}

/// Context tracked while inside a `<testsuite>` element.
struct SuiteContext {
    name: String,
    file: Option<String>,
    /// A `<failure>`/`<error>` written directly under the suite (GAF-739).
    failure: Option<TestcaseContext>,
}

/// Context accumulated while inside a `<testcase>` element.
#[derive(Default)]
struct TestcaseContext {
    name: String,
    /// The testcase's own `classname` attribute, never the suite-name fallback.
    classname: Option<String>,
    suite_name: String,
    time: Option<f64>,
    file: Option<String>,
    line: Option<u64>,
    has_skipped: bool,
    has_error: bool,
    error_message: Option<String>,
    error_stack: Option<String>,
    has_failure: bool,
    failure_message: Option<String>,
    failure_stack: Option<String>,
    text_buf: String,
    /// Surefire/Playwright `<flakyFailure>`/`<flakyError>`: failed attempts before a pass.
    flaky_count: u32,
    flaky_message: Option<String>,
    flaky_stack: Option<String>,
    /// `<rerunFailure>`/`<rerunError>`: retries that failed again.
    rerun_count: u32,
    tags: Vec<String>,
    attachments: Vec<Attachment>,
    system_out_buf: String,
}

#[derive(PartialEq, Clone, Copy)]
enum InsideElement {
    None,
    Failure,
    Error,
    /// The first `<flakyFailure>`/`<flakyError>`, whose `<stackTrace>` becomes the error stack.
    Flaky,
    SystemOut,
    SystemErr,
}

fn testcase_from(e: &quick_xml::events::BytesStart, suites: &[SuiteContext]) -> TestcaseContext {
    TestcaseContext {
        // jest-junit's default templates give a test outside any describe a leading space.
        name: get_attr(e, b"name").map_or_else(|| "Unknown Test".to_string(), |n| n.trim().to_string()),
        classname: get_attr(e, b"classname").map(|c| c.trim().to_string()),
        suite_name: suites
            .last()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Unknown Suite".to_string()),
        time: get_attr(e, b"time").and_then(|s| s.parse::<f64>().ok()),
        file: get_attr(e, b"file"),
        line: get_attr(e, b"line").and_then(|s| s.parse::<u64>().ok()),
        ..Default::default()
    }
}

/// A testcase `<property name value>` as a tag: `name=value`, or `name` when the value is empty.
fn property_tag(e: &quick_xml::events::BytesStart) -> Option<String> {
    let name = get_attr(e, b"name")?;
    Some(match get_attr(e, b"value").filter(|v| !v.is_empty()) {
        Some(value) => format!("{}={}", name, value),
        None => name,
    })
}

/// Content type from a file extension, for the files test reporters attach.
fn attachment_content_type(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("webm") => "video/webm",
        Some("mp4") => "video/mp4",
        Some("zip") => "application/zip",
        Some("json") => "application/json",
        Some("html" | "htm") => "text/html",
        Some("txt" | "log") => "text/plain",
        _ => "application/octet-stream",
    }
}

/// Add each `[[ATTACHMENT|path]]` marker (the Jenkins JUnit Attachments form
/// Playwright writes) in a `<system-out>` body, skipping paths already kept.
fn collect_attachments(system_out: &str, attachments: &mut Vec<Attachment>) {
    for chunk in system_out.split("[[ATTACHMENT|").skip(1) {
        let Some((path, _)) = chunk.split_once("]]") else { continue };
        let path = path.trim();
        if path.is_empty() || attachments.iter().any(|a| a.path == path) {
            continue;
        }
        attachments.push(Attachment {
            name: path.rsplit(['/', '\\']).next().unwrap_or(path).to_string(),
            content_type: attachment_content_type(path).to_string(),
            path: path.to_string(),
        });
    }
}

/// Route element text to where it is kept: a `<system-out>` buffer, or the
/// failure body buffer. `<system-err>` text is dropped (GAF-530 owns output).
fn push_text(
    inside: InsideElement,
    testcase: &mut Option<TestcaseContext>,
    suites: &mut [SuiteContext],
    text: &str,
) {
    match inside {
        InsideElement::None | InsideElement::SystemErr => {}
        InsideElement::SystemOut => {
            if let Some(tc) = testcase.as_mut() {
                tc.system_out_buf.push_str(text);
            }
        }
        InsideElement::Failure | InsideElement::Error | InsideElement::Flaky => {
            if let Some(tc) = failure_target(testcase, suites) {
                tc.text_buf.push_str(text);
            }
        }
    }
}

/// Assign a `<failure>`/`<error>` body: it is the message when the element has
/// no `message` attribute, otherwise the stack trace. A body that only repeats
/// the attribute carries nothing new, so it is not a stack.
fn assign_element_body(body: &str, message: &mut Option<String>, stack: &mut Option<String>) {
    let body = body.trim();
    if body.is_empty() {
        return;
    }
    match message {
        None => *message = Some(body.to_string()),
        Some(existing) if existing != body => *stack = Some(body.to_string()),
        Some(_) => {}
    }
}

/// Derive a file path from a pytest-style dotted classname, which is the only
/// locality pytest's JUnit output carries. Only a `test_*` or `*_test` module
/// segment counts, pytest's default file patterns, so a Java
/// `com.foo.BarTest` never turns into an invented `.py` path. A folder above the
/// module may hold a hyphen (`my-pkg/tests/test_x.py`, GAF-1115).
fn file_path_from_python_classname(classname: &str) -> Option<String> {
    let segments: Vec<&str> = classname.split('.').collect();
    let is_identifier = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let module = segments
        .iter()
        .rposition(|s| s.starts_with("test_") || s.ends_with("_test"))?;
    let (folders, names) = segments.split_at(module);
    if !names.iter().all(|s| is_identifier(s)) || !folders.iter().all(|s| is_identifier(&s.replace('-', "_"))) {
        return None;
    }
    Some(format!("{}.py", segments[..=module].join("/")))
}

/// Source extensions a testsuite name must end in to be read as a test file.
const TEST_SOURCE_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "vue", "svelte", "py", "rb", "go",
    "rs", "java", "kt", "kts", "scala", "groovy", "cs", "fs", "vb", "php", "swift", "dart",
    "ex", "exs", "cpp", "cc", "cxx", "feature",
];

/// Vitest's JUnit reporter names each testsuite after its test file. Read the
/// name as a path only when it has no whitespace and a test-source extension,
/// so a `com.foo.BarTest` or `App\Tests\Unit` suite never becomes a path.
fn file_path_from_suite_name(name: &str) -> Option<String> {
    if name.chars().any(char::is_whitespace) {
        return None;
    }
    let path = name.replace('\\', "/");
    let file_name = path.rsplit('/').next()?;
    let (stem, ext) = file_name.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    (!stem.is_empty() && TEST_SOURCE_EXTENSIONS.contains(&ext.as_str())).then_some(path)
}

/// Where a `<failure>`/`<error>` belongs: the open testcase, or else the innermost suite,
/// recorded as one failed case named after the suite, as GAF-600 records a file that failed
/// outside its tests. `None` only outside any suite.
fn failure_target<'a>(
    testcase: &'a mut Option<TestcaseContext>,
    suites: &'a mut [SuiteContext],
) -> Option<&'a mut TestcaseContext> {
    if testcase.is_some() {
        return testcase.as_mut();
    }
    let suite = suites.last_mut()?;
    let name = suite.name.clone();
    Some(suite.failure.get_or_insert_with(|| TestcaseContext {
        name: name.clone(),
        suite_name: name,
        ..Default::default()
    }))
}

/// Flaky tests count their failed attempts, failed tests their failed reruns.
fn retry_count_for(status: &TestStatus, flaky_count: u32, rerun_count: u32) -> Option<u32> {
    let count = match status {
        TestStatus::Flaky => flaky_count,
        TestStatus::Failed => rerun_count,
        _ => 0,
    };
    (count > 0).then_some(count)
}

fn finalize_testcase(ctx: TestcaseContext, id: usize, suite_file: Option<&str>) -> TestCase {
    let name = ctx.name;
    let suite_name_file_path = file_path_from_suite_name(&ctx.suite_name);
    let derived_file_path = ctx.classname.as_deref().and_then(file_path_from_python_classname);
    let suite = ctx.classname.unwrap_or(ctx.suite_name);

    let full_name = if suite != name {
        format!("{} > {}", suite, name)
    } else {
        name.clone()
    };

    // Status priority: skipped > error > failure > flaky > passed
    let (status, error_message, error_stack) = if ctx.has_skipped {
        (TestStatus::Skipped, None, None)
    } else if ctx.has_error {
        let msg = ctx
            .error_message
            .unwrap_or_else(|| "Test error".to_string());
        (TestStatus::Failed, Some(msg), ctx.error_stack)
    } else if ctx.has_failure {
        let msg = ctx
            .failure_message
            .unwrap_or_else(|| "Test failed".to_string());
        (TestStatus::Failed, Some(msg), ctx.failure_stack)
    } else if ctx.flaky_count > 0 {
        (TestStatus::Flaky, ctx.flaky_message, ctx.flaky_stack)
    } else {
        (TestStatus::Passed, None, None)
    };

    let duration_ms = {
        let time = ctx.time.unwrap_or(0.0);
        let ms = time * 1000.0;
        if ms.is_finite() {
            Some(ms.round() as u64)
        } else {
            None
        }
    };

    let file_path = ctx
        .file
        .or_else(|| suite_file.map(|s| s.to_string()))
        .or(suite_name_file_path)
        .or(derived_file_path);

    let retry_attempt = retry_count_for(&status, ctx.flaky_count, ctx.rerun_count);

    TestCase {
        id: format!("tc-{}", id),
        name,
        full_name,
        suite: Some(suite),
        status,
        duration_ms,
        error_message,
        error_stack,
        file_path,
        source_path: None,
        line: ctx.line,
        retry_attempt,
        started_at: None,
        worker_index: None,
        variant: None,
        attachments: ctx.attachments,
        tags: ctx.tags,
    }
}

pub fn parse_junit(input: &str) -> Result<ParsedReport, String> {
    let input = strip_bom(input);

    let mut reader = Reader::from_str(input);
    reader.config_mut().trim_text(false);

    let mut test_cases: Vec<TestCase> = Vec::new();
    let mut id_counter: usize = 0;

    let mut suite_stack: Vec<SuiteContext> = Vec::new();
    let mut suite_depth: usize = 0;

    let mut testsuites_name: Option<String> = None;
    let mut has_testsuites_root = false;
    let mut top_level_suite_count: usize = 0;

    let mut current_testcase: Option<TestcaseContext> = None;
    let mut inside_element = InsideElement::None;
    let mut outer_element = InsideElement::None;

    let mut top_level_suite_times: Vec<f64> = Vec::new();

    loop {
        match reader.read_event() {
            Err(e) => {
                return Err(format!(
                    "XML parse error at position {}: {}",
                    reader.error_position(),
                    e
                ))
            }
            Ok(Event::Eof) => break,
            Ok(Event::Start(ref e)) => {
                let local = e.name().as_ref().to_vec();
                match local.as_slice() {
                    b"testsuites" => {
                        has_testsuites_root = true;
                        testsuites_name = get_attr(e, b"name");
                    }
                    b"testsuite" => {
                        suite_depth += 1;

                        if suite_depth == 1 {
                            top_level_suite_count += 1;

                            if let Some(t) = get_attr(e, b"time")
                                .and_then(|s| s.parse::<f64>().ok())
                            {
                                top_level_suite_times.push(t);
                            }
                        }

                        suite_stack.push(SuiteContext {
                            name: get_attr(e, b"name")
                                .unwrap_or_else(|| "Unknown Suite".to_string()),
                            file: get_attr(e, b"file"),
                            failure: None,
                        });
                    }
                    b"testcase" => {
                        current_testcase = Some(testcase_from(e, &suite_stack));
                    }
                    b"failure" => {
                        if let Some(tc) = failure_target(&mut current_testcase, &mut suite_stack) {
                            if !tc.has_failure {
                                tc.has_failure = true;
                                tc.failure_message = get_attr(e, b"message");
                                tc.text_buf.clear();
                                inside_element = InsideElement::Failure;
                            }
                        }
                    }
                    b"error" => {
                        if let Some(tc) = failure_target(&mut current_testcase, &mut suite_stack) {
                            if !tc.has_error {
                                tc.has_error = true;
                                tc.error_message = get_attr(e, b"message");
                                tc.text_buf.clear();
                                inside_element = InsideElement::Error;
                            }
                        }
                    }
                    b"skipped" => {
                        if let Some(ref mut tc) = current_testcase {
                            tc.has_skipped = true;
                        }
                    }
                    b"flakyFailure" | b"flakyError" => {
                        if let Some(ref mut tc) = current_testcase {
                            tc.flaky_count += 1;
                            if tc.flaky_count == 1 {
                                tc.flaky_message = get_attr(e, b"message").filter(|m| !m.is_empty());
                                tc.text_buf.clear();
                                inside_element = InsideElement::Flaky;
                            }
                        }
                    }
                    b"rerunFailure" | b"rerunError" => {
                        if let Some(ref mut tc) = current_testcase {
                            tc.rerun_count += 1;
                        }
                    }
                    b"system-out" | b"system-err" if current_testcase.is_some() => {
                        outer_element = inside_element;
                        inside_element = if local.as_slice() == b"system-out" {
                            InsideElement::SystemOut
                        } else {
                            InsideElement::SystemErr
                        };
                    }
                    b"property" => {
                        if let (Some(tc), Some(tag)) = (current_testcase.as_mut(), property_tag(e)) {
                            tc.tags.push(tag);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let local = e.name().as_ref().to_vec();
                match local.as_slice() {
                    b"testsuite"
                        // Self-closing <testsuite/> — count it but nothing to push/pop
                        if (!has_testsuites_root || suite_depth == 0) => {
                            top_level_suite_count += 1;
                        }
                    b"testcase" => {
                        let ctx = testcase_from(e, &suite_stack);
                        let suite_file =
                            suite_stack.last().and_then(|s| s.file.as_deref());

                        id_counter += 1;
                        test_cases.push(finalize_testcase(ctx, id_counter, suite_file));
                    }
                    b"skipped" => {
                        if let Some(ref mut tc) = current_testcase {
                            tc.has_skipped = true;
                        }
                    }
                    b"failure" => {
                        if let Some(tc) = failure_target(&mut current_testcase, &mut suite_stack) {
                            if !tc.has_failure {
                                tc.has_failure = true;
                                tc.failure_message = get_attr(e, b"message");
                            }
                        }
                    }
                    b"error" => {
                        if let Some(tc) = failure_target(&mut current_testcase, &mut suite_stack) {
                            if !tc.has_error {
                                tc.has_error = true;
                                tc.error_message = get_attr(e, b"message");
                            }
                        }
                    }
                    b"flakyFailure" | b"flakyError" => {
                        if let Some(ref mut tc) = current_testcase {
                            tc.flaky_count += 1;
                            if tc.flaky_count == 1 {
                                tc.flaky_message = get_attr(e, b"message").filter(|m| !m.is_empty());
                            }
                        }
                    }
                    b"rerunFailure" | b"rerunError" => {
                        if let Some(ref mut tc) = current_testcase {
                            tc.rerun_count += 1;
                        }
                    }
                    b"property" => {
                        if let (Some(tc), Some(tag)) = (current_testcase.as_mut(), property_tag(e)) {
                            tc.tags.push(tag);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::End(ref e)) => {
                let local = e.name().as_ref().to_vec();
                match local.as_slice() {
                    b"testsuites" => {}
                    b"testsuite" => {
                        if let Some(SuiteContext { failure: Some(ctx), file, .. }) = suite_stack.pop() {
                            id_counter += 1;
                            test_cases.push(finalize_testcase(ctx, id_counter, file.as_deref()));
                        }
                        suite_depth = suite_depth.saturating_sub(1);
                    }
                    b"testcase" => {
                        if let Some(ctx) = current_testcase.take() {
                            let suite_file =
                                suite_stack.last().and_then(|s| s.file.as_deref());
                            id_counter += 1;
                            test_cases.push(finalize_testcase(ctx, id_counter, suite_file));
                        }
                        inside_element = InsideElement::None;
                    }
                    b"failure"
                        if inside_element == InsideElement::Failure => {
                            if let Some(tc) = failure_target(&mut current_testcase, &mut suite_stack) {
                                assign_element_body(
                                    &tc.text_buf,
                                    &mut tc.failure_message,
                                    &mut tc.failure_stack,
                                );
                            }
                            inside_element = InsideElement::None;
                        }
                    b"error"
                        if inside_element == InsideElement::Error => {
                            if let Some(tc) = failure_target(&mut current_testcase, &mut suite_stack) {
                                assign_element_body(
                                    &tc.text_buf,
                                    &mut tc.error_message,
                                    &mut tc.error_stack,
                                );
                            }
                            inside_element = InsideElement::None;
                        }
                    b"flakyFailure" | b"flakyError"
                        if inside_element == InsideElement::Flaky => {
                            if let Some(ref mut tc) = current_testcase {
                                assign_element_body(
                                    &tc.text_buf,
                                    &mut tc.flaky_message,
                                    &mut tc.flaky_stack,
                                );
                            }
                            inside_element = InsideElement::None;
                        }
                    b"system-out" if inside_element == InsideElement::SystemOut => {
                        if let Some(ref mut tc) = current_testcase {
                            collect_attachments(&tc.system_out_buf, &mut tc.attachments);
                            tc.system_out_buf.clear();
                        }
                        inside_element = outer_element;
                    }
                    b"system-err" if inside_element == InsideElement::SystemErr => {
                        inside_element = outer_element;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref e))
                if inside_element != InsideElement::None => {
                    if let Ok(text) = e.unescape() {
                        push_text(inside_element, &mut current_testcase, &mut suite_stack, &text);
                    }
                }
            Ok(Event::CData(ref e))
                if inside_element != InsideElement::None => {
                    if let Ok(text) = std::str::from_utf8(e.as_ref()) {
                        push_text(inside_element, &mut current_testcase, &mut suite_stack, text);
                    }
                }
            _ => {}
        }
    }

    if test_cases.is_empty() {
        return Err("No test cases found in XML".to_string());
    }

    // Calculate summary
    let passed = test_cases.iter().filter(|tc| tc.status == TestStatus::Passed).count();
    let failed = test_cases.iter().filter(|tc| tc.status == TestStatus::Failed).count();
    let skipped = test_cases.iter().filter(|tc| tc.status == TestStatus::Skipped).count();
    let flaky = test_cases.iter().filter(|tc| tc.status == TestStatus::Flaky).count();
    let total = test_cases.len();

    // Duration: prefer sum of top-level suite times, fallback to sum of testcase times
    let suite_duration_ms: u64 = top_level_suite_times
        .iter()
        .map(|t| (t * 1000.0).round() as u64)
        .sum();

    let duration_ms = if suite_duration_ms > 0 {
        suite_duration_ms
    } else {
        test_cases.iter().map(|tc| tc.duration_ms.unwrap_or(0)).sum()
    };

    Ok(ParsedReport {
        framework: "junit".to_string(),
        summary: Summary {
            passed,
            failed,
            skipped,
            flaky,
            total,
            duration_ms: Some(duration_ms),
        },
        test_cases,
        metadata: serde_json::json!({
            "suiteName": testsuites_name,
            "suiteCount": top_level_suite_count,
        }),
    })
}
