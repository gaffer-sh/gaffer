//! Integration tests for the local run lifecycle of `gaffer test`: every exit path
//! after `start_run` must leave the run in a terminal status, never `running`.

use std::process::{Command, Stdio};

use gaffer_core::db::Database;
use gaffer_core::types::RunStatus;

#[test]
fn spawn_failure_ends_the_run_as_failed() {
    let dir = tempfile::TempDir::new().unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_gaffer"))
        .current_dir(dir.path())
        .env_remove("GAFFER_TOKEN")
        .args(["test", "--data-dir"])
        .arg(dir.path())
        .args(["--", "gaffer-no-such-command-gaf-554"])
        .output()
        .expect("failed to spawn gaffer");

    assert!(!output.status.success(), "expected non-zero exit");
    let db = Database::open(&dir.path().join(".gaffer").join("data.db")).unwrap();
    assert_eq!(db.get_run_count_by_status(RunStatus::Failed).unwrap(), 1);
    assert_eq!(db.get_run_count_by_status(RunStatus::Running).unwrap(), 0);
}

#[test]
fn a_run_with_no_token_says_results_were_not_uploaded() {
    let dir = tempfile::TempDir::new().unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaffer"));
    for var in [
        "GAFFER_PROJECT_TOKEN",
        "GAFFER_UPLOAD_TOKEN",
        "GAFFER_TOKEN",
        "ACTIONS_ID_TOKEN_REQUEST_URL",
        "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    ] {
        cmd.env_remove(var);
    }
    let output = cmd
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["test", "--data-dir"])
        .arg(dir.path())
        .args(["--", "true"])
        .output()
        .expect("failed to spawn gaffer");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Results were not uploaded")
            && stderr.contains("gaffer login")
            && stderr.contains("GAFFER_PROJECT_TOKEN"),
        "stderr was: {stderr}"
    );
}

const JUNIT_ONE_PASS: &str = r#"<?xml version="1.0"?><testsuite name="s" tests="1"><testcase name="a" classname="s" time="0.1"/></testsuite>"#;
const JEST_ONE_PASS: &str = r#"{"numTotalTests":1,"numPassedTests":1,"numFailedTests":0,"numPendingTests":0,"numTotalTestSuites":1,"numPassedTestSuites":1,"numFailedTestSuites":0,"numPendingTestSuites":0,"startTime":0,"success":true,"testResults":[{"name":"/p/a.test.js","startTime":0,"endTime":1,"assertionResults":[{"title":"a","fullName":"a","status":"passed","failureMessages":[]}]}]}"#;

/// Run `gaffer test --format json [extra] -- sh -c <script>` in a fresh git-like
/// project dir with `target/` and `TestResults/` gitignored, as stock projects do.
fn run_in_project(script: &str, extra: &[&str]) -> (serde_json::Value, String) {
    run_in_seeded_project(|_| {}, script, extra)
}

/// `run_in_project`, with `seed` writing files into the project before gaffer starts.
fn run_in_seeded_project(seed: impl FnOnce(&std::path::Path), script: &str, extra: &[&str]) -> (serde_json::Value, String) {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::fs::write(dir.path().join(".gitignore"), "target/\nTestResults/\n").unwrap();
    seed(dir.path());

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaffer"));
    for var in ["GAFFER_PROJECT_TOKEN", "GAFFER_UPLOAD_TOKEN", "GAFFER_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_URL"] {
        cmd.env_remove(var);
    }
    let output = cmd
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["test", "--format", "json", "--data-dir"])
        .arg(dir.path())
        .args(extra)
        .args(["--", "sh", "-c", script])
        .output()
        .expect("failed to spawn gaffer");

    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let json = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}); stderr: {stderr}"));
    (json, stderr)
}

fn total(json: &serde_json::Value) -> i64 {
    json["summary"]["total"].as_i64().unwrap()
}

fn assert_ran_unsaved(output: &std::process::Output, reason: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "stderr: {stderr}");
    assert_eq!(stderr.matches("not saved to the local history").count(), 1, "stderr: {stderr}");
    assert!(stderr.contains(reason), "stderr: {stderr}");
    assert!(stderr.contains("1 passed"), "stderr: {stderr}");
}

#[test]
fn a_store_that_cannot_be_opened_does_not_stop_the_tests() {
    let script = format!("echo '{JUNIT_ONE_PASS}' > junit.xml; exit 3");
    let dir = tempfile::TempDir::new().unwrap();
    let store = dir.path().join(".gaffer/data.db");
    let db = Database::open(&store).unwrap();
    let lock = db.write_lock().unwrap();
    assert_ran_unsaved(&gaffer_in(dir.path(), dir.path(), &["test", "--", "sh", "-c", &script]).output().unwrap(), "database is locked");
    drop(lock);
    assert!(db.get_recent_runs(10).unwrap().is_empty());

    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".gaffer")).unwrap();
    std::fs::write(dir.path().join(".gaffer/data.db"), "not a database, and long enough to have a header".repeat(9)).unwrap();
    assert_ran_unsaved(&gaffer_in(dir.path(), dir.path(), &["test", "--", "sh", "-c", &script]).output().unwrap(), "not a database");
}

/// The selection audit at the end of a full run (GAF-1057) writes to the store too: locked before
/// or during the run, the audit is still made and the one warning stays one.
#[test]
fn a_locked_store_does_not_stop_a_run_that_is_audited() {
    for locked_from_the_start in [true, false] {
        let (dir, root) = vitest_repo();
        std::fs::write(root.join("src/a.ts"), "export const a = 2\n").unwrap();
        let db = Database::open(&root.join(".git/gaffer/data.db")).unwrap();
        let early = locked_from_the_start.then(|| db.write_lock().unwrap());
        let script = format!(
            "mkdir -p .gaffer; touch .gaffer/started; while [ ! -f .gaffer/go ]; do sleep 0.05; done; {}; exit 3",
            vitest_script(&[("src/a.test.ts", true), ("src/b.test.ts", false)])
        );
        let child = gaffer_in(&root, dir.path(), &["test", "--format", "json", "--", "sh", "-c", &script])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        while !root.join(".gaffer/started").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _lock = early.unwrap_or_else(|| db.write_lock().unwrap());
        std::fs::write(root.join(".gaffer/go"), "").unwrap();
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
        assert_eq!(stderr.matches("Warning").count(), 1, "stderr: {stderr}");
        assert!(stderr.contains("not saved to the local history"), "stderr: {stderr}");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["selection_audit"]["failed"], 1, "{json}");
    }
}

/// A line number SQLite cannot hold costs that one test, not the run or its exit code.
#[test]
fn a_test_the_store_rejects_does_not_fail_the_run() {
    let junit = JUNIT_ONE_PASS.replace("<testcase ", r#"<testcase line="18446744073709551615" "#);
    let (json, stderr) = run_in_project(&format!("echo '{junit}' > junit.xml"), &[]);
    assert!(total(&json) == 1 && stderr.contains("failed to record test") && !stderr.contains("not saved"), "stderr: {stderr}");
}

/// The retry queue went with the run, so gaffer does not promise a retry.
#[test]
fn an_unsaved_run_that_fails_to_upload_does_not_promise_a_retry() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".gaffer")).unwrap();
    std::fs::write(dir.path().join(".gaffer/data.db"), "not a database, and long enough to have a header".repeat(9)).unwrap();
    let script = format!("echo '{JUNIT_ONE_PASS}' > junit.xml");
    let out = gaffer_in(dir.path(), dir.path(), &["test", "--token", "gfr_x", "--api-url", "http://127.0.0.1:1", "--", "sh", "-c", &script]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && stderr.contains("cannot be sent again") && !stderr.contains("will retry"), "stderr: {stderr}");
}

#[test]
fn a_store_locked_while_the_tests_run_keeps_their_exit_code() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = format!("touch started; while [ ! -f go ]; do sleep 0.05; done; echo '{JUNIT_ONE_PASS}' > junit.xml; exit 3");
    let child = gaffer_in(dir.path(), dir.path(), &["test", "--", "sh", "-c", &script]).stderr(std::process::Stdio::piped()).spawn().unwrap();
    while !dir.path().join("started").exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let db = Database::open(&dir.path().join(".gaffer/data.db")).unwrap();
    let _lock = db.write_lock().unwrap();
    std::fs::write(dir.path().join("go"), "").unwrap();
    assert_ran_unsaved(&child.wait_with_output().unwrap(), "database is locked");
}

#[test]
fn finds_surefire_xml_with_no_flag() {
    let (json, stderr) = run_in_project(
        &format!("mkdir -p target/surefire-reports && echo '{JUNIT_ONE_PASS}' > target/surefire-reports/TEST-s.xml"),
        &[],
    );
    assert_eq!(total(&json), 1, "stderr: {stderr}");
}

#[test]
fn finds_dotnet_trx_with_no_flag() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../gaffer-parsers/tests/fixtures/trx/xunit-results.trx");
    let (json, stderr) = run_in_project(&format!("mkdir -p Tests/TestResults && cp '{fixture}' Tests/TestResults/run.trx"), &[]);
    assert!(total(&json) > 0, "stderr: {stderr}");
}

#[test]
fn finds_jest_and_vitest_json_with_no_flag() {
    for name in ["jest-results.json", "vitest-results.json"] {
        let (json, stderr) = run_in_project(&format!("echo '{JEST_ONE_PASS}' > {name}"), &[]);
        assert_eq!(total(&json), 1, "{name}; stderr: {stderr}");
    }
}

#[test]
fn nothing_found_lists_the_patterns_it_checked() {
    let (_, stderr) = run_in_project("true", &[]);
    assert!(stderr.contains("**/target/surefire-reports/TEST-*.xml"), "stderr: {stderr}");
}

#[test]
fn unparseable_report_names_the_formats_and_gaffer_upload() {
    let (json, stderr) = run_in_project("echo '<html></html>' > index.html", &["--report", "index.html"]);
    assert_eq!(total(&json), 0);
    assert!(stderr.contains("JUnit XML") && stderr.contains("gaffer upload"), "stderr: {stderr}");
}

/// GAF-536 case 2: a report whose mtime predates the run is not summarised.
#[test]
fn report_older_than_the_run_is_ignored() {
    let (json, stderr) = run_in_project(
        &format!("mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit.xml && touch -t 202001010000 test-reports/junit.xml"),
        &[],
    );
    assert_eq!(total(&json), 0, "stderr: {stderr}");
    assert!(stderr.contains("No report files found"), "stderr: {stderr}");
}

/// Write `test-reports/junit.xml` with an mtime inside the run's window, as a runner that
/// finished a moment before the run (or a coarse filesystem clock) leaves it.
fn seed_report_in_the_window(dir: &std::path::Path) {
    std::fs::create_dir(dir.join("test-reports")).unwrap();
    let file = std::fs::File::create(dir.join("test-reports/junit.xml")).unwrap();
    std::io::Write::write_all(&mut &file, JUNIT_ONE_PASS.as_bytes()).unwrap();
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)).unwrap();
}

/// GAF-1074: a report the command never touched is not read, however recent its mtime.
#[test]
fn a_report_written_just_before_the_run_is_ignored() {
    let (json, stderr) = run_in_seeded_project(seed_report_in_the_window, "exit 2", &[]);
    assert_eq!(total(&json), 0, "stderr: {stderr}");
}

/// GAF-1074: a report the command rewrites in place is read, even with the same size and mtime.
#[test]
fn a_report_rewritten_with_the_same_size_and_mtime_is_read() {
    let rewrite = JUNIT_ONE_PASS.replace("name=\"a\"", "name=\"b\"");
    let (json, stderr) = run_in_seeded_project(
        seed_report_in_the_window,
        &format!("cp -p test-reports/junit.xml ref && printf '%s' '{rewrite}' > test-reports/junit.xml && touch -r ref test-reports/junit.xml"),
        &[],
    );
    assert_eq!(total(&json), 1, "stderr: {stderr}");
}

/// GAF-536 case 1: a discovered report that fails to parse is named after the summary,
/// not left as a bare "0 passed".
#[test]
fn discovered_report_that_fails_to_parse_is_named_after_the_summary() {
    let (json, stderr) = run_in_project(
        "mkdir -p .gaffer/reports && echo '{\"config\":{},\"suites\":[{\"title\":1}],\"stats\":{}}' > .gaffer/reports/playwright-results.json",
        &[],
    );
    assert_eq!(total(&json), 0);
    let note = stderr
        .lines()
        .find(|l| l.contains("could not be parsed"))
        .unwrap_or_else(|| panic!("no parse-failure note; stderr: {stderr}"));
    assert!(note.contains(".gaffer/reports/playwright-results.json"), "note: {note}");
    assert!(note.contains("not included in this run"), "note: {note}");
}

/// Run `gaffer test -- sh -c <script>` with human output in a fresh project dir; returns stderr.
fn run_human(script: &str) -> String {
    run_human_cmd(&["sh", "-c", script])
}

/// Run `gaffer test -- <argv>` with human output in a fresh project dir; returns stderr.
fn run_human_cmd(argv: &[&str]) -> String {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaffer"));
    for var in ["GAFFER_PROJECT_TOKEN", "GAFFER_UPLOAD_TOKEN", "GAFFER_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_URL"] {
        cmd.env_remove(var);
    }
    let output = cmd
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("NO_COLOR", "1")
        .args(["test", "--data-dir"])
        .arg(dir.path())
        .arg("--")
        .args(argv)
        .output()
        .expect("failed to spawn gaffer");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// GAF-793: a command that fails before writing any report gets no "0 passed" or Health line.
#[test]
fn a_failed_command_with_no_report_says_so_instead_of_a_score() {
    let stderr = run_human("exit 101");
    assert!(stderr.contains("exited with code 101 and gaffer read no test results"), "stderr: {stderr}");
    assert!(!stderr.contains("0 passed"), "stderr: {stderr}");
    assert!(!stderr.contains("Health:"), "stderr: {stderr}");
    assert!(stderr.contains("No report files found"), "stderr: {stderr}");
}

/// Jest does not create the folder of its --outputFile, so `gaffer test` creates `.gaffer/reports` first.
#[test]
fn a_command_writing_under_gaffer_reports_finds_the_folder() {
    let stderr = run_human(r#"echo '<testsuite name="s" tests="1"><testcase name="a"/></testsuite>' > .gaffer/reports/junit.xml"#);
    assert!(stderr.contains("1 passed"), "stderr: {stderr}");
}

/// GAF-793: a failed command whose report holds no tests gets the same line.
#[test]
fn a_failed_command_with_an_empty_report_says_so_instead_of_a_score() {
    let stderr = run_human(r#"mkdir -p test-reports && echo '<testsuite name="s" tests="0"/>' > test-reports/junit.xml && exit 1"#);
    assert!(stderr.contains("exited with code 1 and gaffer read no test results"), "stderr: {stderr}");
    assert!(!stderr.contains("0 passed"), "stderr: {stderr}");
    assert!(!stderr.contains("Health:"), "stderr: {stderr}");
}

/// GAF-929: plain `cargo test` writes no report, so gaffer says so and names nextest, at any exit code.
#[cfg(unix)]
#[test]
fn a_cargo_test_run_with_no_report_points_to_nextest() {
    for code in [0, 101] {
        let bin = tempfile::TempDir::new().unwrap();
        let cargo = bin.path().join("cargo");
        std::fs::write(&cargo, format!("#!/bin/sh\nexit {code}\n")).unwrap();
        std::fs::set_permissions(&cargo, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let stderr = run_human_cmd(&[cargo.to_str().unwrap(), "test"]);
        assert!(stderr.contains(&format!("cargo test writes no report file, so gaffer read no test results (the command exited with code {code}).")), "stderr: {stderr}");
        assert!(stderr.contains("cargo nextest run --profile ci"), "stderr: {stderr}");
        assert!(!stderr.contains("0 passed"), "stderr: {stderr}");
        assert!(!stderr.contains("Health:"), "stderr: {stderr}");
        // GAF-1089: the line above already says why; the generic hint would contradict it.
        assert!(!stderr.contains("No report files found"), "stderr: {stderr}");
    }
}

/// GAF-1098 AC3: `cargo nextest` without cargo-nextest exits 101 from cargo itself; the install line is printed.
#[test]
fn cargo_nextest_without_nextest_prints_the_install_line() {
    let bin = tempfile::TempDir::new().unwrap();
    let cargo = bin.path().join("cargo");
    std::fs::write(&cargo, "#!/bin/sh\necho 'error: no such command: `nextest`' >&2\nexit 101\n").unwrap();
    std::fs::set_permissions(&cargo, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let stderr = run_human_cmd(&[cargo.to_str().unwrap(), "nextest", "run"]);
    assert!(stderr.contains("cargo-nextest is not installed. Install it: cargo install cargo-nextest --locked"), "stderr: {stderr}");
    assert!(!stderr.contains("No report files found"), "stderr: {stderr}");
}

/// GAF-1097: the hint names no report path of a runner that may not be in use, and a run
/// that exited 0 is not said to have failed before its tests.
#[test]
fn the_no_report_hint_suggests_no_unrelated_pattern() {
    let stderr = run_human("true");
    assert!(stderr.contains("No report files found"), "stderr: {stderr}");
    assert!(!stderr.contains("report_patterns = ["), "stderr: {stderr}");
    assert!(!stderr.contains("before any test ran"), "stderr: {stderr}");
}

/// GAF-1097: a command not on PATH exits 127, as a shell does, and a runner gaffer recommends gets its install line.
#[test]
fn a_command_not_on_path_exits_127_with_the_install_line() {
    for (program, install) in [
        ("/gaf-1097-missing/gotestsum", Some("go install gotest.tools/gotestsum@latest")),
        ("/gaf-1097-missing/cargo-nextest", Some("cargo install cargo-nextest --locked")),
        ("gaffer-no-such-command-gaf-1097", None),
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_gaffer"))
            .current_dir(dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env_remove("GAFFER_PROJECT_TOKEN")
            .args(["test", "--data-dir"])
            .arg(dir.path())
            .args(["--", program])
            .output()
            .expect("failed to spawn gaffer");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(127), "{program}: {stderr}");
        match install {
            Some(line) => assert!(stderr.contains(line), "{program}: {stderr}"),
            None => assert!(!stderr.contains("install it"), "{program}: {stderr}"),
        }
    }
}

/// GAF-1097: a command that exists but cannot be spawned keeps exit 1.
#[cfg(unix)]
#[test]
fn a_command_that_cannot_be_spawned_for_another_reason_exits_1() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = dir.path().join("not-executable");
    std::fs::write(&script, "#!/bin/sh\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_gaffer"))
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["test", "--data-dir"])
        .arg(dir.path())
        .args(["--", script.to_str().unwrap()])
        .output()
        .expect("failed to spawn gaffer");
    assert_eq!(output.status.code(), Some(1), "{}", String::from_utf8_lossy(&output.stderr));
}

/// GAF-1103 AC6: Gradle that skips its UP-TO-DATE test task writes no new report; gaffer names
/// `--rerun-tasks`, gives no report setup advice, and the run is no zero-test delivery.
#[cfg(unix)]
#[test]
fn a_gradle_run_with_up_to_date_tests_names_rerun_tasks() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, root) = git_repo();
    std::fs::create_dir_all(root.join("build/test-results/test")).unwrap();
    std::fs::write(root.join("build/test-results/test/TEST-s.xml"), JUNIT_ONE_PASS).unwrap();
    std::fs::write(root.join("gradlew"), "#!/bin/sh\necho '> Task :test UP-TO-DATE'\n").unwrap();
    std::fs::set_permissions(root.join("gradlew"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = gaffer_in(&root, dir.path(), &["test", "--", "./gradlew", "test"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Gradle skipped the tests") && stderr.contains("./gradlew test --rerun-tasks"), "stderr: {stderr}");
    assert!(!stderr.contains("No report files found") && !stderr.contains("gaffer init"), "stderr: {stderr}");
    let db = Database::open(&root.join(".git/gaffer/data.db")).unwrap();
    assert_eq!(db.count_zero_test_runs_since("2000-01-01T00:00:00Z").unwrap(), 0);
    let out = gaffer_in(&root, dir.path(), &["test", "--format", "json", "--", "./gradlew", "test"]).output().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}; stderr: {}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(total(&json), 0);
}

/// GAF-1105 AC3: a Gradle run that writes a new report in one project of two that had one says
/// the other's test task was skipped or not reached, and names `--continue` and `--rerun-tasks`.
#[cfg(unix)]
#[test]
fn a_gradle_run_that_skips_a_project_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, root) = git_repo();
    for p in ["a", "b"] {
        std::fs::create_dir_all(root.join(p).join("build/test-results/test")).unwrap();
        std::fs::write(root.join(p).join("build/test-results/test/TEST-s.xml"), JUNIT_ONE_PASS).unwrap();
    }
    let script = |projects: &str| format!("#!/bin/sh\nfor p in {projects}; do echo '{JUNIT_ONE_PASS}' > $p/build/test-results/test/TEST-s.xml; done\n");
    std::fs::write(root.join("gradlew"), script("b")).unwrap();
    std::fs::set_permissions(root.join("gradlew"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = gaffer_in(&root, dir.path(), &["test", "--", "./gradlew", "test", "--continue"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no new test report in 1 project(s)") && stderr.contains("gaffer test -- ./gradlew test --continue --rerun-tasks\n"), "stderr: {stderr}");
    std::fs::write(root.join("gradlew"), script("a b")).unwrap();
    let out = gaffer_in(&root, dir.path(), &["test", "--", "./gradlew", "test"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("no new test report"), "stderr: {stderr}");
}

/// Classnames as pytest 9 writes them (GAF-1134).
#[test]
fn a_pytest_file_is_found_when_its_path_holds_a_dot_a_space_or_a_hyphen() {
    let files = ["v1.2/test_dot.py", "my tests/test_sp.py", "t/test_api-v2.py", "t/test_ok.py"];
    let cases = |from: &str| -> String { files
        .iter()
        .map(|f| format!(r#"<testcase classname="{from}{}.TestC" name="test_x" time="0.1"><failure message="m">b</failure></testcase>"#, f.trim_end_matches(".py").replace('/', ".")))
        .collect() };
    // The last one is pytest started in the package with its rootdir at the repository root.
    for (package, from) in [("", ""), ("pkgs/a/", ""), ("pkgs/a/", "pkgs.a.")] {
        let junit = format!(r#"<testsuites><testsuite name="pytest" tests="4" failures="4">{}</testsuite></testsuites>"#, cases(from));
        let seed = |dir: &std::path::Path| {
            for f in files {
                let file = dir.join(package).join(f);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, "").unwrap();
            }
            std::fs::write(dir.join(package).join("pyproject.toml"), "").unwrap();
        };
        let (json, stderr) = run_in_seeded_project(seed, &format!("mkdir -p '{package}.gaffer/reports' && echo '{junit}' > '{package}.gaffer/reports/junit.xml'"), &[]);
        let failures = json["failures"].as_array().unwrap();
        for (failure, file) in failures.iter().zip(files) {
            assert_eq!(failure["file"], format!("{package}{file}"), "stderr: {stderr}; {failure}");
        }
        assert_eq!(failures.len(), 4);
    }
}

/// GAF-1107 AC3: the Gradle short-count warning counts only projects of the build the command ran
/// and of the tasks it names, so a nested standalone build and an unnamed project are not short.
#[cfg(unix)]
#[test]
fn a_gradle_run_counts_only_the_projects_it_runs() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, root) = git_repo();
    std::fs::write(root.join("settings.gradle"), "include 'a', 'b'\n").unwrap();
    std::fs::create_dir_all(root.join("tools/t")).unwrap();
    std::fs::write(root.join("tools/t/settings.gradle"), "").unwrap();
    for p in ["a", "b", "tools/t"] {
        std::fs::create_dir_all(root.join(p).join("build/test-results/test")).unwrap();
        std::fs::write(root.join(p).join("build/test-results/test/TEST-s.xml"), JUNIT_ONE_PASS).unwrap();
    }
    let script = |projects: &str| format!("#!/bin/sh\nfor p in {projects}; do echo '{JUNIT_ONE_PASS}' > $p/build/test-results/test/TEST-s.xml; done\n");
    let run = |projects: &str, args: &[&str]| {
        std::fs::write(root.join("gradlew"), script(projects)).unwrap();
        std::fs::set_permissions(root.join("gradlew"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = gaffer_in(&root, dir.path(), &[&["test", "--", "./gradlew"], args].concat()).output().unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let stderr = run("a b", &["test"]);
    assert!(!stderr.contains("no new test report"), "nested build counted: {stderr}");
    let stderr = run("a", &[":a:test"]);
    assert!(!stderr.contains("no new test report"), "unnamed project counted: {stderr}");
    for args in [&["-p", "a", "test"][..], &["--project-dir=a", "test"], &["-p", "a", ":a:test"]] {
        let stderr = run("a", args);
        assert!(!stderr.contains("no new test report"), "{args:?} counted the other project: {stderr}");
    }
    for (wrote, args) in [("b", &["-p", "a", "test"][..]), ("a", &["-p", "a", ":b:test"])] {
        let stderr = run(wrote, args);
        assert!(stderr.contains("no new test report in 1 project(s)"), "{args:?}; stderr: {stderr}");
    }
    let stderr = run("a", &["test"]);
    assert!(stderr.contains("no new test report in 1 project(s)"), "stderr: {stderr}");
}

/// GAF-1114: `gradlew -p ..` from inside a subproject counts every project Gradle ran, and warns
/// when one of them wrote no new report.
#[cfg(unix)]
#[test]
fn a_gradle_run_pointed_at_the_parent_build_counts_every_project() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, root) = git_repo();
    std::fs::write(root.join("settings.gradle"), "include 'a', 'b'\n").unwrap();
    for p in ["a", "b"] {
        std::fs::create_dir_all(root.join(p).join("build/test-results/test")).unwrap();
    }
    let run = |projects: &str, flag: &[&str]| {
        let script = format!("#!/bin/sh\nfor p in {projects}; do echo '{JUNIT_ONE_PASS}' > ../$p/build/test-results/test/TEST-s.xml; done\n");
        std::fs::write(root.join("a/gradlew"), script).unwrap();
        std::fs::set_permissions(root.join("a/gradlew"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = gaffer_in(&root.join("a"), dir.path(), &[&["test", "--format", "json", "--", "./gradlew"], flag, &["test"]].concat()).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        (total(&serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}; stderr: {stderr}"))), stderr)
    };
    for flag in [&["-p", ".."][..], &["-p=.."], &["-p.."], &["--project-dir", ".."], &["--project-dir=.."]] {
        let (total, stderr) = run("a b", flag);
        assert_eq!(total, 2, "{flag:?}; stderr: {stderr}");
        assert!(!stderr.contains("no new test report"), "{flag:?}; stderr: {stderr}");
    }
    let (total, stderr) = run("a", &["-p", ".."]);
    assert!(total == 1 && stderr.contains("no new test report in 1 project(s)"), "stderr: {stderr}");
    let (total, stderr) = run("a", &[]);
    assert!(total == 1 && !stderr.contains("no new test report"), "stderr: {stderr}");
}

/// GAF-1107 AC4: a Maven run that stops at a failing module, leaving modules with only an older
/// surefire report, says its counts are short and names `--fail-at-end`.
#[cfg(unix)]
#[test]
fn a_maven_run_that_stops_at_a_failing_module_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, root) = git_repo();
    std::fs::write(root.join("pom.xml"), "<project><modules><module>a</module><module>b</module></modules></project>").unwrap();
    for p in ["a", "b"] {
        std::fs::create_dir_all(root.join(p).join("target/surefire-reports")).unwrap();
        std::fs::write(root.join(p).join("target/surefire-reports/TEST-s.xml"), JUNIT_ONE_PASS).unwrap();
    }
    std::fs::write(root.join("mvnw"), format!("#!/bin/sh\necho '{JUNIT_ONE_PASS}' > a/target/surefire-reports/TEST-s.xml\nexit 1\n")).unwrap();
    std::fs::set_permissions(root.join("mvnw"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = gaffer_in(&root, dir.path(), &["test", "--", "./mvnw", "test"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no new test report in 1 module(s)") && stderr.contains("gaffer test -- ./mvnw test --fail-at-end\n"), "stderr: {stderr}");
    for flag in ["--fail-at-end", "-N"] {
        let out = gaffer_in(&root, dir.path(), &["test", "--", "./mvnw", "test", flag]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("no new test report"), "{flag}: {stderr}");
    }
}

/// GAF-1107 AC5: a run that reads reports above its folder warns about a run that started and
/// ended while it ran, not only one still running when it reads. GAF-1112: it leaves out the
/// report that run read as its own.
#[test]
fn a_run_that_came_and_went_during_this_one_is_named() {
    let (dir, root) = git_repo();
    for p in ["a", "b"] {
        std::fs::create_dir(root.join(p)).unwrap();
    }
    let mark = |name: &str| dir.path().join(name).display().to_string();
    let wait = |name: &str| format!("i=0; while [ ! -e {} ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done", mark(name));
    let write = |p: &str| format!("mkdir -p ../test-results && echo '{JUNIT_ONE_PASS}' > ../test-results/junit-{p}.xml");
    let b = {
        let script = format!("touch {}; {}; {}", mark("b-started"), wait("a-done"), write("b"));
        let (cwd, home) = (root.join("b"), dir.path().to_path_buf());
        std::thread::spawn(move || json_run(&cwd, &home, &script))
    };
    assert!(Command::new("sh").args(["-c", &wait("b-started")]).status().unwrap().success());
    json_run(&root.join("a"), dir.path(), &write("a"));
    std::fs::write(mark("a-done"), "").unwrap();
    let (json_b, stderr_b) = b.join().unwrap();
    assert!(stderr_b.contains("counts may include") && stderr_b.contains("repo/a"), "stderr: {stderr_b}");
    assert!(total(&json_b) == 1 && stderr_b.contains("junit-a.xml: another gaffer test wrote it"), "stderr: {stderr_b}");
}

/// GAF-1112: a run that was already going when this one started, and ended before this one read its
/// reports, keeps the report it read as its own.
#[test]
fn a_run_that_started_first_and_ended_first_keeps_its_report() {
    let (dir, root) = git_repo();
    for p in ["a", "b"] {
        std::fs::create_dir(root.join(p)).unwrap();
    }
    let mark = |name: &str| dir.path().join(name).display().to_string();
    let wait = |name: &str| format!("i=0; while [ ! -e {} ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done", mark(name));
    let write = |p: &str| format!("mkdir -p ../test-results && echo '{JUNIT_ONE_PASS}' > ../test-results/junit-{p}.xml");
    let run = |p: &str, script: String| {
        let (cwd, home) = (root.join(p), dir.path().to_path_buf());
        std::thread::spawn(move || json_run(&cwd, &home, &script))
    };
    let a = run("a", format!("touch {}; {}; {}", mark("a-started"), wait("b-started"), write("a")));
    assert!(Command::new("sh").args(["-c", &wait("a-started")]).status().unwrap().success());
    let b = run("b", format!("touch {}; {}; {}", mark("b-started"), wait("a-ended"), write("b")));
    let (json_a, stderr_a) = a.join().unwrap();
    std::fs::write(mark("a-ended"), "").unwrap();
    let (json_b, stderr_b) = b.join().unwrap();
    assert_eq!((total(&json_a), total(&json_b)), (1, 1), "a: {stderr_a}\nb: {stderr_b}");
}

/// Two runs at once in `a` and `b`, each writing one report of one test to the `test-results` above
/// both, and both reports written before either run reads. `names_report` passes each command its
/// report's path; `names_test` names in each report a test file only its own folder has.
fn two_runs_sharing_a_report_folder(names_report: bool, names_test: bool) -> [(serde_json::Value, String); 2] {
    let (dir, root) = git_repo();
    for p in ["a", "b"] {
        std::fs::create_dir(root.join(p)).unwrap();
        std::fs::write(root.join(p).join(format!("{p}.test.js")), "").unwrap();
    }
    let home = dir.path().to_path_buf();
    let mark = |name: &str| home.join(name).display().to_string();
    let wait = |name: &str| format!("i=0; while [ ! -e {} ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done", mark(name));
    let write = |p: &str| {
        let report = if names_test { JUNIT_ONE_PASS.replace("<testcase", &format!(r#"<testcase file="{p}.test.js""#)) } else { JUNIT_ONE_PASS.to_string() };
        format!("mkdir -p ../test-results && echo '{report}' > ../test-results/junit-{p}.xml")
    };
    let run = |p: &str, script: String| {
        let (cwd, home, output) = (root.join(p), home.clone(), format!("--junitxml=../test-results/junit-{p}.xml"));
        std::thread::spawn(move || {
            let mut args = vec!["test", "--format", "json", "--", "sh", "-c", &script];
            args.extend(names_report.then_some(output.as_str()));
            let out = gaffer_in(&cwd, &home, &args).output().unwrap();
            (serde_json::from_slice(&out.stdout).unwrap(), String::from_utf8_lossy(&out.stderr).into_owned())
        })
    };
    let a = run("a", format!("touch {}; {}; {}; touch {}", mark("a-started"), wait("b-wrote"), write("a"), mark("a-wrote")));
    assert!(Command::new("sh").args(["-c", &wait("a-started")]).status().unwrap().success());
    // b outlives a's read, so a sees it running; b started while a ran, so b saw a.
    let b = run("b", format!("{}; touch {}; {}; sleep 1", write("b"), mark("b-wrote"), wait("a-wrote")));
    [a.join().unwrap(), b.join().unwrap()]
}

/// GAF-1105 AC5: two runs at once in two folders whose reports are found at the repository root,
/// above both, each warn that their counts may include the other's tests when nothing tells the
/// reports apart.
#[test]
fn two_runs_reading_reports_above_their_folders_warn() {
    for (_, stderr) in two_runs_sharing_a_report_folder(false, false) {
        assert!(stderr.contains("counts may include"), "stderr: {stderr}");
    }
}

/// GAF-1112 AC1: two runs at once that write to one folder above both each count only their own
/// report: the one their command names, or whose test files are in their folder.
#[test]
fn two_runs_sharing_a_report_folder_each_count_their_own_report() {
    for (names_report, names_test) in [(true, false), (false, true)] {
        for (json, stderr) in two_runs_sharing_a_report_folder(names_report, names_test) {
            assert_eq!(total(&json), 1, "names_report: {names_report}; stderr: {stderr}");
            assert!(!stderr.contains("counts may include"), "names_report: {names_report}; stderr: {stderr}");
        }
    }
}

/// GAF-1109 AC1: a Jest or Vitest run at the root leaves out the tests of a fixture or example
/// project, unless the command names it, and passes the command on unchanged.
#[test]
fn a_root_jest_run_leaves_out_the_tests_of_example_projects() {
    let (dir, root) = git_repo();
    let files = ["src/a.test.js", "examples/app/b.test.js", "src/__fixtures__/data/c.test.js"];
    for file in files {
        std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        std::fs::write(root.join(file), "").unwrap();
    }
    for project in [".", "examples/app"] {
        std::fs::write(root.join(project).join("package.json"), r#"{"devDependencies":{"jest":"*"}}"#).unwrap();
    }
    let result = |file: &str| format!(r#"{{"name":"{}","startTime":0,"endTime":1,"assertionResults":[{{"title":"t","fullName":"t","status":"passed","failureMessages":[]}}]}}"#, root.join(file).display());
    let jest = JEST_ONE_PASS.replace(r#"{"name":"/p/a.test.js","startTime":0,"endTime":1,"assertionResults":[{"title":"a","fullName":"a","status":"passed","failureMessages":[]}]}"#, &files.map(result).join(","));
    let junit = |by: &str| {
        let cases: String = files.iter().map(|f| format!(r#"<testcase name="t" classname="{f}" file="{f}" time="0.1"/>"#)).collect();
        format!(r#"<testsuites name="{by} tests" tests="3"><testsuite name="s" tests="3">{cases}</testsuite></testsuites>"#)
    };
    // Copied from a file, so the command does not name the example folder.
    let write = |report: &str, name: &str| {
        std::fs::write(dir.path().join(name), report).unwrap();
        format!("mkdir -p .gaffer/reports && cp {} .gaffer/reports/", dir.path().join(name).display())
    };
    // A folder with no package.json or runner config is part of the root's own suite, whatever its name.
    for (report, name) in [(&jest, "jest.json"), (&junit("jest"), "junit.xml"), (&junit("vitest"), "junit.xml")] {
        let (json, stderr) = json_run(&root, dir.path(), &write(report, name));
        assert_eq!(total(&json), 2, "stderr: {stderr}");
        assert!(stderr.contains("Left out 1 test(s) of fixture, example or submodule projects: examples/app."), "stderr: {stderr}");
    }
    let (json, stderr) = json_run(&root, dir.path(), &format!("true examples; {}", write(&jest, "jest.json")));
    assert_eq!(total(&json), 3, "stderr: {stderr}");
    // Another runner's report is not filtered.
    let (json, stderr) = json_run(&root, dir.path(), &write(&junit("mocha"), "junit.xml"));
    assert_eq!(total(&json), 3, "stderr: {stderr}");
    // `--affected` picked the example's test, for a change to it or its source, and then ran the whole command. A deleted file keeps the project's tests too.
    std::fs::write(root.join("examples/app/b.js"), "").unwrap();
    let script = write(&jest, "jest.json");
    for changed in [files[1], "examples/app/b.js", "examples/app/deleted.js"] {
        let args = ["test", "--affected", "--files", changed, "package.json", "--format", "json", "--", "sh", "-c", &script];
        let out = gaffer_in(&root, dir.path(), &args).output().unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(total(&json), 3, "{changed}; stderr: {}", String::from_utf8_lossy(&out.stderr));
    }
}

/// GAF-1109: a failed test of an example project stays out of the counts, but is listed as a failure
/// and fails `--fail-on new`, also when the report holds no other test.
#[test]
fn a_failed_test_of_an_example_project_is_still_listed() {
    let (dir, root) = git_repo();
    std::fs::create_dir_all(root.join("examples/app")).unwrap();
    std::fs::write(root.join("examples/app/package.json"), "{}").unwrap();
    let own = r#"<testcase name="ok" classname="src/a.test.js" file="src/a.test.js"/>"#;
    let failed = r#"<testcase name="breaks" classname="b" file="examples/app/b.test.js"><failure message="expected 2 to be 3"/></testcase>"#;
    for (cases, passed) in [(format!("{own}{failed}"), 1), (failed.to_string(), 0)] {
        let report = format!(r#"<testsuites name="jest tests"><testsuite name="s">{cases}</testsuite></testsuites>"#);
        std::fs::write(dir.path().join("junit.xml"), report).unwrap();
        let script = format!("mkdir -p .gaffer/reports && cp {} .gaffer/reports/; exit 1", dir.path().join("junit.xml").display());

        let (json, stderr) = json_run(&root, dir.path(), &script);
        assert_eq!((json["summary"]["passed"].as_i64(), json["summary"]["failed"].as_i64()), (Some(passed), Some(0)), "stderr: {stderr}");
        assert_eq!(json["failures"][0]["file"], "examples/app/b.test.js", "{json}");

        let out = gaffer_in(&root, dir.path(), &["test", "--fail-on", "new", "--", "sh", "-c", &script]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
        assert!(stderr.contains("breaks") && stderr.contains("Left out 1 test(s) (1 failed, listed as failures above)"), "stderr: {stderr}");
        assert!(!stderr.contains("no failed tests in the report") && !stderr.contains("read no test results"), "stderr: {stderr}");
    }
}

/// GAF-1109: when `--affected` selects more tests than it lists, an example's tests all count.
#[test]
fn an_affected_run_over_the_cap_leaves_out_no_example_test() {
    let (dir, root) = git_repo();
    std::fs::create_dir_all(root.join("examples/app")).unwrap();
    std::fs::write(root.join("examples/app/package.json"), r#"{"devDependencies":{"jest":"*"}}"#).unwrap();
    let changed: Vec<String> = (0..101).map(|i| format!("a{i}.test.js")).collect();
    changed.iter().for_each(|f| std::fs::write(root.join(f), "").unwrap());
    std::fs::write(dir.path().join("jest.json"), JEST_ONE_PASS.replace("/p/a.test.js", &root.join("examples/app/z.test.js").display().to_string())).unwrap();
    let script = format!("mkdir -p .gaffer/reports && cp {} .gaffer/reports/", dir.path().join("jest.json").display());
    let mut args = vec!["test", "--affected", "--format", "json", "--files"];
    args.extend(changed.iter().map(String::as_str));
    args.extend(["--", "sh", "-c", &script]);
    let out = gaffer_in(&root, dir.path(), &args).output().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(total(&json), 1, "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

/// GAF-1103 AC5: `gaffer doctor | head -1` exits quietly when the reader has closed the pipe.
#[test]
fn a_closed_stdout_pipe_exits_quietly() {
    let dir = tempfile::TempDir::new().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaffer"));
    for var in ["GAFFER_PROJECT_TOKEN", "GAFFER_UPLOAD_TOKEN", "GAFFER_TOKEN", "GAFFER_API_URL", "ACTIONS_ID_TOKEN_REQUEST_URL"] {
        cmd.env_remove(var);
    }
    let out = cmd.current_dir(dir.path()).env("XDG_CONFIG_HOME", dir.path()).arg("doctor").stdout(writer).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked") && !stderr.contains("Broken pipe"), "stderr: {stderr}");
    assert_ne!(out.status.code(), Some(101), "stderr: {stderr}");
}

/// GAF-1097: `doctor` reports a missing token on one line, and `config list` says `default` once per value.
#[test]
fn doctor_and_config_list_say_each_thing_once() {
    let dir = tempfile::TempDir::new().unwrap();
    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaffer"));
        for var in ["GAFFER_PROJECT_TOKEN", "GAFFER_UPLOAD_TOKEN", "GAFFER_TOKEN", "GAFFER_API_URL", "ACTIONS_ID_TOKEN_REQUEST_URL"] {
            cmd.env_remove(var);
        }
        let out = cmd.current_dir(dir.path()).env("XDG_CONFIG_HOME", dir.path()).env("NO_COLOR", "1").args(args).output().unwrap();
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    };
    let doctor = run(&["doctor"]);
    assert_eq!(doctor.matches("Token").count(), 1, "{doctor}");
    let list = run(&["config", "list"]);
    let api_url = list.lines().find(|l| l.contains("api_url:")).unwrap();
    assert_eq!(api_url.matches("default").count(), 1, "{list}");
}

#[cfg(unix)]
#[test]
fn a_go_test_run_with_no_report_points_to_gotestsum() {
    let bin = tempfile::TempDir::new().unwrap();
    let go = bin.path().join("go");
    std::fs::write(&go, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&go, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let stderr = run_human_cmd(&[go.to_str().unwrap(), "test", "./..."]);
    assert!(stderr.contains("go test writes no report file, so gaffer read no test results (the command exited with code 0)."), "stderr: {stderr}");
    assert!(stderr.contains("gotestsum --junitfile"), "stderr: {stderr}");
    assert!(!stderr.contains("0 passed"), "stderr: {stderr}");
    // GAF-1097: the line above already says why, as for cargo test.
    assert!(!stderr.contains("No report files found"), "stderr: {stderr}");
}

#[test]
fn the_no_report_hint_names_the_config_file_init_writes() {
    let (_, stderr) = run_in_project("true", &[]);
    assert!(stderr.contains("under [test] in gaffer.toml,"), "stderr: {stderr}");
    // Patterns in the file an older init wrote win, so the hint names that one.
    let old = |root: &std::path::Path| {
        std::fs::create_dir_all(root.join(".gaffer")).unwrap();
        std::fs::write(root.join(".gaffer/config.toml"), "[test]\nreport_patterns = [\"mine.xml\"]\n").unwrap();
    };
    let (_, stderr) = run_in_seeded_project(old, "true", &[]);
    assert!(stderr.contains(".gaffer/config.toml,"), "stderr: {stderr}");
}

/// GAF-727: a runner that exits non-zero with an all-pass report is not read as healthy.
#[test]
fn a_nonzero_exit_with_an_all_pass_report_is_marked_incomplete() {
    let stderr = run_human(&format!("mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit.xml && exit 1"));
    let lines: Vec<&str> = stderr.lines().collect();
    let top = lines.iter().position(|l| l.starts_with("gaffer  1 passed")).unwrap_or_else(|| panic!("stderr: {stderr}"));
    assert!(
        lines[top + 1].starts_with("Runner exited 1 with no failed tests in the report: the run may be incomplete."),
        "stderr: {stderr}"
    );
    assert_eq!(lines[top + 2], "Health: not shown (runner exited 1)", "stderr: {stderr}");
}

/// GAF-951: a failure on a known commit where git cannot read the tree says flaky detection skips the run.
#[test]
fn a_failure_with_an_unreadable_tree_says_flaky_detection_skips_it() {
    let dir = tempfile::TempDir::new().unwrap();
    let junit_fail = r#"<?xml version="1.0"?><testsuite name="s" tests="1"><testcase name="a" classname="s"><failure message="boom"/></testcase></testsuite>"#;
    let output = Command::new(env!("CARGO_BIN_EXE_gaffer"))
        .current_dir(dir.path())
        .env_remove("GAFFER_TOKEN")
        .env("GITHUB_SHA", "abc123")
        // Inside a git hook these point git at the hook's repo, not the temp dir.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["test", "--data-dir"])
        .arg(dir.path())
        .args(["--", "sh", "-c", &format!("mkdir -p test-reports && echo '{junit_fail}' > test-reports/junit.xml && exit 1")])
        .output()
        .expect("failed to spawn gaffer");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(UNKNOWN_TREE_WARNING), "stderr: {stderr}");
}

const UNKNOWN_TREE_WARNING: &str =
    "[gaffer] Warning: flaky detection skips this run: git could not tell whether the working tree had uncommitted changes.";

/// GAF-713: Ctrl-C (SIGINT) or SIGTERM to the foreground process group records the run
/// as `interrupted` and passes on the child's exit code (128 + signal).
#[cfg(unix)]
#[test]
fn a_signal_to_the_process_group_records_the_run_as_interrupted() {
    for (signal, expected_code) in [("INT", 130), ("TERM", 143)] {
        assert_signal_interrupts_the_run(signal, expected_code);
    }
}

/// GAF-967: a child that dies of Ctrl-C before gaffer's own handler runs still ends the run
/// as `interrupted`. Simulated without a signal, so the handler never runs at all.
#[cfg(unix)]
#[test]
fn a_child_killed_by_sigint_records_the_run_as_interrupted() {
    let dir = tempfile::TempDir::new().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_gaffer"))
        .current_dir(dir.path())
        .env_remove("GAFFER_TOKEN")
        .args(["test", "--data-dir"])
        .arg(dir.path())
        .args(["--", "sh", "-c", "kill -INT $$"])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("failed to spawn gaffer");

    assert_eq!(status.code(), Some(130), "status {status:?}");
    let db = Database::open(&dir.path().join(".gaffer").join("data.db")).unwrap();
    assert_eq!(db.get_run_count_by_status(RunStatus::Interrupted).unwrap(), 1);
    assert_eq!(db.get_run_count_by_status(RunStatus::Running).unwrap(), 0);
}

/// GAF-713: a signal sent to gaffer alone never reaches the child; a second one stops gaffer.
#[cfg(unix)]
#[test]
fn a_second_signal_to_gaffer_alone_exits_while_the_child_runs() {
    let (dir, mut child, _guard) = spawn_gaffer_in_own_group();
    let sleep_pid = std::fs::read_to_string(dir.path().join("started")).unwrap().trim().to_string();

    kill(&["-INT", &child.id().to_string()]);
    // Two signals pending at once coalesce into one, so give the first time to be handled.
    std::thread::sleep(std::time::Duration::from_millis(200));
    kill(&["-INT", &child.id().to_string()]);

    let status = wait_for_exit(&mut child, "second SIGINT");
    assert_eq!(status.code(), Some(130), "status {status:?}");
    assert!(
        Command::new("kill").args(["-0", &sleep_pid]).status().unwrap().success(),
        "the test command should still be running"
    );
}

/// Kills the whole group on drop, so a failed assertion never leaves a `sleep` behind.
#[cfg(unix)]
struct KillGroup(u32);

#[cfg(unix)]
impl Drop for KillGroup {
    fn drop(&mut self) {
        let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", self.0)]).stderr(std::process::Stdio::null()).status();
    }
}

#[cfg(unix)]
fn kill(args: &[&str]) {
    assert!(Command::new("kill").args(args).status().unwrap().success(), "kill {args:?} failed");
}

/// Start `gaffer test -- sh -c '… exec sleep 30'` in its own process group and return once
/// the test command runs. The `started` file holds the `sleep` pid.
#[cfg(unix)]
fn spawn_gaffer_in_own_group() -> (tempfile::TempDir, std::process::Child, KillGroup) {
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};

    let dir = tempfile::TempDir::new().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaffer"));
    for var in ["GAFFER_PROJECT_TOKEN", "GAFFER_UPLOAD_TOKEN", "GAFFER_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_URL"] {
        cmd.env_remove(var);
    }
    let child = cmd
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["test", "--data-dir"])
        .arg(dir.path())
        .args(["--", "sh", "-c", "echo $$ > pid && mv pid started && exec sleep 30"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .expect("failed to spawn gaffer");
    let guard = KillGroup(child.id());

    // The child starts only after `start_run`, so the marker means the run row exists.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.path().join("started").exists() {
        assert!(Instant::now() < deadline, "test command never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    (dir, child, guard)
}

#[cfg(unix)]
fn wait_for_exit(child: &mut std::process::Child, what: &str) -> std::process::ExitStatus {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "{what}: gaffer did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn assert_signal_interrupts_the_run(signal: &str, expected_code: i32) {
    let (dir, mut child, _guard) = spawn_gaffer_in_own_group();
    kill(&[&format!("-{signal}"), "--", &format!("-{}", child.id())]);

    let status = wait_for_exit(&mut child, &format!("SIG{signal}"));
    assert_eq!(status.code(), Some(expected_code), "SIG{signal}: status {status:?}");
    let db = Database::open(&dir.path().join(".gaffer").join("data.db")).unwrap();
    assert_eq!(db.get_run_count_by_status(RunStatus::Interrupted).unwrap(), 1, "SIG{signal}");
    assert_eq!(db.get_run_count_by_status(RunStatus::Running).unwrap(), 0, "SIG{signal}");
    let runs = gaffer_in(dir.path(), dir.path(), &["query", "--data-dir", dir.path().to_str().unwrap(), "runs", "--pretty"]).env("NO_COLOR", "1").output().unwrap();
    let runs = String::from_utf8_lossy(&runs.stderr).into_owned();
    assert!(runs.trim_end().ends_with("(interrupted, no results read)") && !runs.contains("0 passed"), "{runs}");
}

/// `git` in `dir` with the hook's `GIT_*` variables removed, so it never touches the real repo.
fn git_in(dir: &std::path::Path, args: &[&str]) {
    git_out(dir, args);
}

/// `git_in`, returning what git printed.
fn git_out(dir: &std::path::Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("GIT_")) {
        cmd.env_remove(key);
    }
    let out = cmd
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.com")
        .env("GIT_COMMITTER_NAME", "Grace")
        .env("GIT_COMMITTER_EMAIL", "grace@example.com")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `gaffer <args>` in `dir`: no token, no global config, no hook `GIT_*` variables, no CI branch or commit.
fn gaffer_in(dir: &std::path::Path, home: &std::path::Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaffer"));
    for (key, _) in std::env::vars().filter(|(key, _)| ["GIT_", "GAFFER_", "GITHUB_"].iter().any(|p| key.starts_with(p))) {
        cmd.env_remove(key);
    }
    cmd.current_dir(dir).env("XDG_CONFIG_HOME", home).env_remove("ACTIONS_ID_TOKEN_REQUEST_URL").args(args);
    cmd
}

/// GAF-1058: two `gaffer test` runs in two worktrees of one repo finish at once into one
/// store, and `gaffer query` in either reads it.
#[test]
fn two_worktrees_write_one_store_at_the_same_time() {
    let dir = tempfile::TempDir::new().unwrap();
    let main = dir.path().join("main");
    std::fs::create_dir(&main).unwrap();
    git_in(&main, &["init", "-q"]);
    git_in(&main, &["commit", "-q", "--allow-empty", "-m", "first"]);
    git_in(&main, &["worktree", "add", "-q", "../wt"]);
    let wt = dir.path().join("wt");

    // Each run waits for the other to start, so both hold the store at once.
    let script = |me: &str, other: &str| {
        format!(
            "touch {d}/{me}; i=0; while [ ! -e {d}/{other} ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done; \
             mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit.xml",
            d = dir.path().display()
        )
    };
    let handles: Vec<_> = [(main.clone(), script("a", "b")), (wt.clone(), script("b", "a"))]
        .into_iter()
        .map(|(cwd, s)| {
            let home = dir.path().to_path_buf();
            std::thread::spawn(move || gaffer_in(&cwd, &home, &["test", "--", "sh", "-c", &s]).output().unwrap())
        })
        .collect();
    for h in handles {
        let out = h.join().unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    }

    let store = main.join(".git/gaffer/data.db");
    assert!(store.exists());
    assert!(!main.join(".gaffer/data.db").exists() && !wt.join(".gaffer/data.db").exists());
    for cwd in [&main, &wt] {
        let out = gaffer_in(cwd, dir.path(), &["query", "runs"]).output().unwrap();
        let runs: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}; stderr: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(runs.as_array().unwrap().len(), 2, "store {}", store.display());
    }
}

/// GAF-1079: two packages of a monorepo each hold `src/math.test.ts > math > adds`, one passing
/// and one failing. Each is stored under its root-relative path, and neither is flaky.
#[test]
fn the_same_test_in_two_packages_is_two_tests() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    let report = |failure: &str| {
        format!(
            r#"<testsuites name="vitest tests"><testsuite name="src/math.test.ts" tests="1"><testcase classname="src/math.test.ts" name="math &gt; adds" time="0.001">{failure}</testcase></testsuite></testsuites>"#
        )
    };
    for (pkg, failure) in [("packages/a", ""), ("packages/b", r#"<failure message="expected 2 to be 3"/>"#)] {
        std::fs::create_dir_all(root.join(pkg)).unwrap();
        std::fs::write(root.join(pkg).join("package.json"), "{}").unwrap();
        std::fs::write(root.join(pkg).join("report.xml"), report(failure)).unwrap();
    }
    std::fs::write(root.join(".gitignore"), ".gaffer/\ntest-results/\n").unwrap();
    git_in(root, &["init", "-q"]);
    git_in(root, &["add", "."]);
    git_in(root, &["commit", "-q", "-m", "first"]);
    let script = "for p in a b; do mkdir -p packages/$p/test-results && cp packages/$p/report.xml packages/$p/test-results/junit.xml; done";
    let data_dir = root.to_str().unwrap();

    let out = gaffer_in(root, root, &["test", "--format", "json", "--data-dir", data_dir, "--", "sh", "-c", script]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}; stderr: {stderr}"));
    assert_eq!(total(&json), 2, "stderr: {stderr}");
    assert_eq!(json["intelligence"]["flaky_tests"], serde_json::json!([]), "stderr: {stderr}");

    let out = gaffer_in(root, root, &["query", "--data-dir", data_dir, "history", "adds"]).output().unwrap();
    let history: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}; stderr: {}", String::from_utf8_lossy(&out.stderr)));
    let mut names: Vec<&str> = history.as_array().unwrap().iter().map(|h| h["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["packages/a/src/math.test.ts > math > adds", "packages/b/src/math.test.ts > math > adds"]);
}

/// `gaffer test --format json -- sh -c <script>` in `dir`, as `gaffer_in` runs it: the JSON and stderr.
fn json_run(dir: &std::path::Path, home: &std::path::Path, script: &str) -> (serde_json::Value, String) {
    let out = gaffer_in(dir, home, &["test", "--format", "json", "--", "sh", "-c", script]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let json = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}); stderr: {stderr}"));
    (json, stderr)
}

/// A git repo at `<tmp>/repo` with one commit and `.gaffer/` and `target/` gitignored.
fn git_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join(".gitignore"), ".gaffer/\ntarget/\n").unwrap();
    git_in(&root, &["init", "-q"]);
    git_in(&root, &["add", "."]);
    git_in(&root, &["commit", "-q", "-m", "first"]);
    (dir, root)
}

/// GAF-1082 AC1: from a package folder with no local config, a report the run wrote at the
/// repository root (nextest's `target/nextest/<profile>/junit.xml`) is read.
#[test]
fn a_report_at_the_repository_root_is_read_from_a_subfolder() {
    let (dir, root) = git_repo();
    std::fs::create_dir(root.join("store")).unwrap();
    let (json, stderr) = json_run(
        &root.join("store"),
        dir.path(),
        &format!("mkdir -p ../target/nextest/ci && echo '{JUNIT_ONE_PASS}' > ../target/nextest/ci/junit.xml"),
    );
    assert_eq!(total(&json), 1, "stderr: {stderr}");
}

/// GAF-1103 AC2: a report found by the fallback search from the repository root takes the
/// package of the folder the command ran in, so the test keeps the name it has when found there.
#[test]
fn a_report_found_at_the_root_keeps_the_command_folders_package() {
    let (dir, root) = git_repo();
    let pkg = root.join("pkg");
    std::fs::create_dir(&pkg).unwrap();
    std::fs::write(pkg.join("package.json"), "{}").unwrap();
    for out in ["test-results", "../test-results"] {
        let (json, stderr) = json_run(&pkg, dir.path(), &format!("mkdir -p {out} && echo '{JUNIT_ONE_PASS}' > {out}/junit.xml"));
        assert_eq!(total(&json), 1, "stderr: {stderr}");
    }
    let out = gaffer_in(&pkg, dir.path(), &["query", "history", "a"]).output().unwrap();
    let history: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}; stderr: {}", String::from_utf8_lossy(&out.stderr)));
    let names: std::collections::BTreeSet<&str> = history.as_array().unwrap().iter().map(|h| h["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names.iter().all(|n| n.starts_with("pkg")), "{names:?}");
}

/// GAF-1113: `dotnet test --results-directory <root>/TestResults` writes every project's TRX in one
/// folder. Each test takes the project its assembly was built in, so same-named tests stay two.
#[test]
fn same_named_dotnet_tests_reported_at_the_root_stay_two_tests() {
    let (dir, root) = git_repo();
    let trx = |project: &str| {
        let dll = root.join(project).join("bin/Debug/net8.0").join(format!("{project}.dll"));
        format!(
            r#"<TestRun id="r" xmlns="http://microsoft.com/schemas/VisualStudio/TeamTest/2010"><Results><UnitTestResult testId="t" testName="Shop.SharedTests.Same_name" outcome="Passed" duration="00:00:00.001"/></Results><TestDefinitions><UnitTest name="Shop.SharedTests.Same_name" id="t"><TestMethod codeBase="{}" className="Shop.SharedTests" name="Same_name"/></UnitTest></TestDefinitions></TestRun>"#,
            dll.display().to_string().replace('&', "&amp;")
        )
    };
    for project in ["A.Tests", "R&D.Tests"] {
        std::fs::create_dir(root.join(project)).unwrap();
        std::fs::write(root.join(project).join(format!("{project}.csproj")), "").unwrap();
        std::fs::write(root.join(project).join("out.txt"), trx(project)).unwrap();
    }
    let (json, stderr) = json_run(&root, dir.path(), "mkdir TestResults && cp A.Tests/out.txt TestResults/a.trx && cp 'R&D.Tests/out.txt' TestResults/b.trx");
    assert_eq!(total(&json), 2, "stderr: {stderr}");
    let (json, stderr) = json_run(&root.join("A.Tests"), dir.path(), "mkdir TestResults && cp out.txt TestResults/a.trx");
    assert_eq!(total(&json), 1, "stderr: {stderr}");
    let out = gaffer_in(&root, dir.path(), &["query", "history", "Same_name"]).output().unwrap();
    let history: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut names: Vec<&str> = history.as_array().unwrap().iter().map(|h| h["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(names, ["A.Tests > Shop.SharedTests > Same_name", "A.Tests > Shop.SharedTests > Same_name", "R&D.Tests > Shop.SharedTests > Same_name"]);
}

/// GAF-1103 AC3: a run at the root that reads only its own report while another run works in a
/// package folder below it gives no warning that its counts may include the other run's tests.
#[test]
fn a_run_reading_only_its_own_report_gives_no_mixed_warning() {
    let (dir, root) = git_repo();
    std::fs::create_dir(root.join("a")).unwrap();
    let (started, go) = (dir.path().join("a-started"), dir.path().join("go"));
    let other = {
        let (cwd, home) = (root.join("a"), dir.path().to_path_buf());
        let script = format!(
            "touch {}; i=0; while [ ! -e {} ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done; \
             mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit.xml",
            started.display(),
            go.display()
        );
        std::thread::spawn(move || json_run(&cwd, &home, &script))
    };
    let script = format!(
        "while [ ! -e {} ]; do sleep 0.05; done; mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit.xml",
        started.display()
    );
    let (json, stderr) = json_run(&root, dir.path(), &script);
    std::fs::write(&go, "").unwrap();
    assert_eq!(total(&json), 1, "stderr: {stderr}");
    assert!(!stderr.contains("counts may include"), "stderr: {stderr}");
    let (json, stderr) = other.join().unwrap();
    assert_eq!(total(&json), 1, "stderr: {stderr}");
}

/// GAF-1082 AC2: two runs at once in two folders under one local config each read only the
/// report written in their own folder.
#[test]
fn two_runs_in_two_folders_each_read_their_own_report() {
    let (dir, root) = git_repo();
    std::fs::create_dir(root.join(".gaffer")).unwrap();
    std::fs::write(root.join(".gaffer/config.toml"), "[project]\n").unwrap();
    for pkg in ["a", "b"] {
        std::fs::create_dir(root.join(pkg)).unwrap();
    }
    // Each writes its report, then waits until the other has written its own.
    let script = |me: &str, other: &str| {
        format!(
            "mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit.xml && touch {d}/{me}; \
             i=0; while [ ! -e {d}/{other} ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done",
            d = dir.path().display()
        )
    };
    let handles: Vec<_> = [("a", script("a", "b")), ("b", script("b", "a"))]
        .into_iter()
        .map(|(pkg, s)| {
            let (cwd, home) = (root.join(pkg), dir.path().to_path_buf());
            std::thread::spawn(move || json_run(&cwd, &home, &s))
        })
        .collect();
    for h in handles {
        let (json, stderr) = h.join().unwrap();
        assert_eq!(total(&json), 1, "stderr: {stderr}");
    }
}

/// GAF-1082 AC3: a second run in the same folder waits for the first, says so, and neither
/// counts the other's report.
#[test]
fn a_second_run_in_the_same_folder_waits_for_the_first() {
    let (dir, root) = git_repo();
    let started = dir.path().join("a-started");
    let first = {
        let (cwd, home) = (root.clone(), dir.path().to_path_buf());
        let script = format!(
            "touch {}; sleep 1; mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit-a.xml",
            started.display()
        );
        std::thread::spawn(move || json_run(&cwd, &home, &script))
    };
    while !started.exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (second, stderr) =
        json_run(&root, dir.path(), &format!("mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit-b.xml"));
    assert_eq!(total(&second), 1, "stderr: {stderr}");
    assert!(stderr.contains("waiting"), "stderr: {stderr}");
    let (first, stderr) = first.join().unwrap();
    assert_eq!(total(&first), 1, "stderr: {stderr}");
}

/// GAF-1082 AC4: Gradle's `build/test-results/` is read when `.gitignore` lists `build/`.
#[test]
fn a_report_in_a_gitignored_folder_is_read() {
    let (json, stderr) = run_in_seeded_project(
        |dir| std::fs::write(dir.join(".gitignore"), "build/\n").unwrap(),
        &format!("mkdir -p build/test-results/test && echo '{JUNIT_ONE_PASS}' > build/test-results/test/TEST-s.xml"),
        &[],
    );
    assert_eq!(total(&json), 1, "stderr: {stderr}");
}

/// GAF-1082 AC7: a run started inside an `examples` folder reads the report it wrote there.
#[test]
fn a_run_inside_an_examples_folder_reads_its_report() {
    let dir = tempfile::TempDir::new().unwrap();
    let demo = dir.path().join("examples/demo");
    std::fs::create_dir_all(&demo).unwrap();
    let (json, stderr) = json_run(
        &demo,
        dir.path(),
        &format!("mkdir -p .gaffer/reports && echo '{JEST_ONE_PASS}' > .gaffer/reports/gaffer-jest.json"),
    );
    assert_eq!(total(&json), 1, "stderr: {stderr}");
}

/// GAF-1082 AC8: Jest JSON and a jest-junit XML of the same tests count the tests once.
#[test]
fn a_junit_copy_of_a_native_report_is_not_counted_twice() {
    let (json, stderr) = run_in_project(&format!("echo '{JEST_ONE_PASS}' > jest-results.json && echo '{JUNIT_ONE_PASS}' > junit.xml"), &[]);
    assert_eq!(total(&json), 1, "stderr: {stderr}");
}

/// A JUnit report of other tests than the package's runner report is still read.
#[test]
fn a_junit_report_of_other_tests_is_not_dropped() {
    let other = JUNIT_ONE_PASS.replace("name=\"a\"", "name=\"b\"");
    let (json, stderr) = run_in_project(&format!("echo '{JEST_ONE_PASS}' > jest-results.json && echo '{other}' > junit.xml"), &[]);
    assert_eq!(total(&json), 2, "stderr: {stderr}");
}

/// GAF-1082 AC10: `gaffer doctor` in a subfolder with no local config names the repository
/// root and the runners found from it.
#[test]
fn doctor_in_a_subfolder_names_the_repository_root_and_its_runners() {
    let (dir, root) = git_repo();
    std::fs::write(root.join("pom.xml"), "<project/>").unwrap();
    std::fs::create_dir(root.join("docs")).unwrap();
    let out = gaffer_in(&root.join("docs"), dir.path(), &["doctor"]).env("NO_COLOR", "1").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let root_line = stdout.lines().find(|l| l.contains("Root")).unwrap_or_else(|| panic!("stdout: {stdout}"));
    assert!(root_line.trim_end().ends_with(&root.display().to_string()), "stdout: {stdout}");
    assert!(stdout.contains("maven (pom.xml)"), "stdout: {stdout}");
}

/// GAF-1111: a git hook of another repository exports `GIT_*` variables that name it; gaffer
/// still finds the root, the branch, the commit and the store of the project it runs in.
#[test]
fn inside_another_repos_git_hook_the_projects_own_repository_is_used() {
    let (dir, root) = git_repo();
    git_in(&root, &["checkout", "-q", "-b", "project-branch"]);
    std::fs::create_dir(root.join("docs")).unwrap();
    let (_hook_dir, hook) = git_repo();
    git_in(&hook, &["checkout", "-q", "-b", "hook-branch"]);
    let in_hook = |args: &[&str]| {
        gaffer_in(&root.join("docs"), dir.path(), args)
            .env("GIT_DIR", hook.join(".git"))
            .env("GIT_WORK_TREE", &hook)
            .env("GIT_INDEX_FILE", hook.join(".git/index"))
            .env("GIT_COMMON_DIR", hook.join(".git"))
            .env("GIT_OBJECT_DIRECTORY", hook.join(".git/objects"))
            .env("GIT_PREFIX", "")
            .env("NO_COLOR", "1")
            .env_remove("GITHUB_HEAD_REF")
            .env_remove("GITHUB_REF_NAME")
            .env_remove("GITHUB_SHA")
            .output()
            .unwrap()
    };

    let out = in_hook(&["doctor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let root_line = stdout.lines().find(|l| l.contains("Root")).unwrap_or_else(|| panic!("stdout: {stdout}"));
    assert!(root_line.trim_end().ends_with(&root.display().to_string()), "stdout: {stdout}");

    let out = in_hook(&["test", "--", "sh", "-c", &format!("mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit.xml")]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let db = Database::open(&root.join(".git/gaffer/data.db")).unwrap();
    let runs = db.get_recent_runs(10).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].branch.as_deref(), Some("project-branch"));
    let head = std::fs::read_to_string(root.join(".git/refs/heads/project-branch")).unwrap();
    assert_eq!(runs[0].commit_sha.as_deref(), Some(head.trim()));
}

/// A Vitest-style repo on `main` where `src/a.test.ts` imports `src/a.ts` and `src/b.test.ts`
/// reads `src/a.ts` by path, which no import shows.
fn vitest_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let (dir, root) = git_repo();
    std::fs::create_dir(root.join("src")).unwrap();
    for (file, text) in [
        ("package.json", r#"{"devDependencies":{"vitest":"1"}}"#),
        ("vitest.config.ts", ""),
        (".gitignore", ".gaffer/\ntest-results/\n"),
        ("src/a.ts", "export const a = 1\n"),
        ("src/a.test.ts", "import { a } from './a'\n"),
        ("src/b.test.ts", "readFileSync('src/a.ts')\n"),
    ] {
        std::fs::write(root.join(file), text).unwrap();
    }
    git_in(&root, &["branch", "-M", "main"]);
    git_in(&root, &["add", "."]);
    git_in(&root, &["commit", "-q", "-m", "tests"]);
    (dir, root)
}

/// A script that writes a report where each `(file, passed)` holds one test.
fn vitest_script(tests: &[(&str, bool)]) -> String {
    let suites: String = tests
        .iter()
        .map(|(file, passed)| {
            let failure = if *passed { "" } else { r#"<failure message="broken"/>"# };
            format!(r#"<testsuite name="{file}"><testcase classname="{file}" name="works" time="0.001">{failure}</testcase></testsuite>"#)
        })
        .collect();
    format!(r#"mkdir -p test-results && echo '<testsuites name="vitest tests">{suites}</testsuites>' > test-results/junit.xml"#)
}

/// `gaffer query selection` in `dir`.
fn query_selection(dir: &std::path::Path, home: &std::path::Path) -> serde_json::Value {
    let out = gaffer_in(dir, home, &["query", "selection"]).output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}; stderr: {}", String::from_utf8_lossy(&out.stderr)))
}

/// GAF-1057: a full run stores which failed tests `--affected` would have skipped, for committed
/// and uncommitted changes, and leaves the selection as it was.
#[test]
fn a_full_run_records_the_failed_test_affected_would_have_skipped() {
    let (dir, root) = vitest_repo();
    let (json, stderr) = json_run(&root, dir.path(), &vitest_script(&[("src/a.test.ts", true), ("src/b.test.ts", true)]));
    assert!(json.get("selection_audit").is_none(), "nothing changed on main: {json}");
    assert!(!stderr.contains("--affected"), "stderr: {stderr}");

    git_in(&root, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(root.join("src/a.ts"), "export const a = 2\n").unwrap();
    git_in(&root, &["commit", "-qam", "change a"]);
    std::fs::write(root.join("notes.md"), "uncommitted").unwrap();
    let selection = || {
        let out = gaffer_in(&root, dir.path(), &["test", "--affected", "--dry-run", "--format", "json"]).output().unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let before = selection();
    assert_eq!(before["affected"].as_array().unwrap().iter().map(|t| &t["test_file"]).collect::<Vec<_>>(), ["src/a.test.ts"], "{before}");

    let (json, stderr) = json_run(&root, dir.path(), &vitest_script(&[("src/a.test.ts", false), ("src/b.test.ts", false)]));
    let audit = serde_json::json!({
        "changed_files": ["notes.md", "src/a.ts"],
        "selected": 1,
        "failed": 2,
        "missed": 1,
        "unplaced": 0,
        "missed_tests": [{ "name": "src/b.test.ts > works", "file": "src/b.test.ts", "classification": "new" }],
    });
    assert_eq!(json["selection_audit"], audit, "stderr: {stderr}");
    assert!(!stderr.contains("--affected"), "stderr: {stderr}");
    assert_eq!(selection(), before, "an audited run must not change what --affected selects");

    let report = query_selection(&root, dir.path());
    assert_eq!((&report["runs_audited"], &report["runs_that_could_miss"], &report["runs_with_miss"]), (&1.into(), &1.into(), &1.into()), "{report}");
    assert_eq!(report["misses"][0]["branch"], "feature");
    assert_eq!(report["misses"][0]["changed_files"], audit["changed_files"]);
    assert_eq!(report["misses"][0]["missed_tests"], audit["missed_tests"]);

    let out = gaffer_in(&root, dir.path(), &["query", "selection", "--pretty"]).env("NO_COLOR", "1").output().unwrap();
    let pretty = String::from_utf8_lossy(&out.stderr);
    assert!(pretty.contains("1 run audited, 1 with a failed test that --affected would have skipped"), "{pretty}");
    assert!(pretty.contains("src/b.test.ts > works") && pretty.contains("changed: notes.md, src/a.ts"), "{pretty}");
}

/// GAF-1057: a test that already failed on main is no evidence against the selection, and a run
/// where `--affected` would have run everything cannot miss.
#[test]
fn a_failure_from_before_the_change_or_a_run_everything_change_is_no_miss() {
    let (dir, root) = vitest_repo();
    let failing = vitest_script(&[("src/a.test.ts", true), ("src/b.test.ts", false)]);
    json_run(&root, dir.path(), &failing);
    std::fs::write(root.join("src/a.ts"), "export const a = 2\n").unwrap();
    let (json, stderr) = json_run(&root, dir.path(), &failing);
    assert_eq!((&json["selection_audit"]["failed"], &json["selection_audit"]["missed"]), (&1.into(), &0.into()), "{json}; stderr: {stderr}");

    std::fs::write(root.join("package.json"), r#"{"devDependencies":{"vitest":"2"}}"#).unwrap();
    let (json, stderr) = json_run(&root, dir.path(), &vitest_script(&[("src/a.test.ts", false)]));
    assert_eq!((&json["selection_audit"]["selected"], &json["selection_audit"]["missed"]), (&serde_json::Value::Null, &0.into()), "{json}; stderr: {stderr}");

    let report = query_selection(&root, dir.path());
    assert_eq!((&report["runs_audited"], &report["runs_that_could_miss"], &report["runs_with_miss"]), (&2.into(), &1.into(), &0.into()), "{report}");
}

/// GAF-1057: the audit reads the run's failure list, which keeps a failed test of an example
/// project that the counts leave out (GAF-1109). `--affected` would have skipped it.
#[test]
fn a_failed_test_of_an_example_project_is_a_miss() {
    let (dir, root) = vitest_repo();
    std::fs::create_dir_all(root.join("examples/app")).unwrap();
    std::fs::write(root.join("examples/app/package.json"), "{}").unwrap();
    std::fs::write(root.join("examples/app/c.test.ts"), "").unwrap();
    git_in(&root, &["add", "."]);
    git_in(&root, &["commit", "-q", "-m", "example"]);
    std::fs::write(root.join("src/a.ts"), "export const a = 2\n").unwrap();
    let example = ("examples/app/c.test.ts", false);
    for tests in [&[("src/a.test.ts", true), example][..], &[example]] {
        // From a script file, so the command does not name the example folder.
        std::fs::write(dir.path().join("run.sh"), vitest_script(tests)).unwrap();
        let (json, stderr) = json_run(&root, dir.path(), &format!("sh {}", dir.path().join("run.sh").display()));
        assert_eq!(json["summary"]["failed"], 0, "{json}");
        let audit = &json["selection_audit"];
        assert_eq!((&audit["failed"], &audit["missed"], &audit["unplaced"]), (&1.into(), &1.into(), &0.into()), "{json}; stderr: {stderr}");
        assert_eq!(audit["missed_tests"][0]["file"], example.0);
    }
}

/// GAF-1057: an `--affected` run, a run outside git and a run with no base to compare against
/// are not audited, and say nothing about it.
#[test]
fn a_run_with_nothing_to_compare_is_not_audited() {
    let (dir, root) = vitest_repo();
    std::fs::write(root.join("src/a.ts"), "export const a = 2\n").unwrap();
    let script = vitest_script(&[("src/a.test.ts", false)]);
    let out = gaffer_in(&root, dir.path(), &["test", "--format", "json", "--affected", "--", "sh", "-c", &script]).output().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json.get("selection_audit").is_none() && total(&json) == 1, "{json}");

    git_in(&root, &["branch", "-M", "trunk"]);
    let plain = tempfile::TempDir::new().unwrap();
    for project in [root.as_path(), plain.path()] {
        let (json, stderr) = json_run(project, dir.path(), &script);
        assert!(json.get("selection_audit").is_none() && total(&json) == 1, "{json}");
        assert!(!stderr.contains("--affected"), "stderr: {stderr}");
    }
}

/// GAF-1057: when git cannot list the changes, the run prints one warning and keeps its exit code.
#[test]
fn an_audit_that_fails_prints_one_warning_and_keeps_the_exit_code() {
    let (dir, root) = vitest_repo();
    std::fs::write(root.join(".git/index"), "broken").unwrap();
    for code in [0, 3] {
        let script = format!("{}; exit {code}", vitest_script(&[("src/a.test.ts", true)]));
        let out = gaffer_in(&root, dir.path(), &["test", "--format", "json", "--", "sh", "-c", &script]).output().unwrap();
        let (json, stderr) = (serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(code), "{stderr}");
        assert!(json.get("selection_audit").is_none() && total(&json) == 1, "{json}");
        assert_eq!(stderr.matches("could not check what --affected would have selected").count(), 1, "{stderr}");
    }
}

/// A folder for the front of `PATH` whose `git` does `act` when gaffer's selection calls it, after
/// writing the selection's process id to `<folder>/pid`, and is the real git for everyone else.
#[cfg(unix)]
fn git_in_selection(act: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().unwrap();
    let path = std::env::var("PATH").unwrap();
    let real = std::env::split_paths(&path).map(|d| d.join("git")).find(|g| g.is_file()).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \"$(ps -o args= -p $PPID)\" in *' affected-tests '*) echo $PPID > '{0}/pid.new'; mv '{0}/pid.new' '{0}/pid'; {act};; esac\nexec '{1}' \"$@\"\n",
        dir.path().display(),
        real.display()
    );
    std::fs::write(dir.path().join("git"), script).unwrap();
    std::fs::set_permissions(dir.path().join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

/// Wait for the selection of `git_in_selection` to be gone.
#[cfg(unix)]
fn assert_selection_ended(shim: &std::path::Path) {
    let pid = std::fs::read_to_string(shim.join("pid")).unwrap();
    let alive = || Command::new("ps").args(["-p", pid.trim()]).output().unwrap().status.success();
    let ended = (0..50).any(|_| !alive() || { std::thread::sleep(std::time::Duration::from_millis(100)); false });
    assert!(ended, "the selection outlived gaffer");
}

/// GAF-1057: whatever goes wrong in the audit, the run's exit code, the command's own output and
/// the summary are those of a run without it. A selection that hangs is dropped with no word.
#[cfg(unix)]
#[test]
fn a_broken_audit_changes_nothing_else_about_the_run() {
    let script = format!("{}; echo to-stdout; echo to-stderr >&2; exit 3", vitest_script(&[("src/a.test.ts", true), ("src/b.test.ts", false)]));
    let warning = "could not check what --affected would have selected";
    // A broken index also stops the dirty check every run makes.
    let dirty_check = "flaky detection skips this run";
    // The run with `PATH` as `path`: its stdout, and its stderr less the audit's warnings and the time it took.
    let run = |path: Option<&std::ffi::OsStr>, change: bool, break_index: bool| {
        let (dir, root) = vitest_repo();
        if change {
            std::fs::write(root.join("src/a.ts"), "export const a = 2\n").unwrap();
        }
        if break_index {
            std::fs::write(root.join(".git/index"), "broken").unwrap();
        }
        let mut cmd = gaffer_in(&root, dir.path(), &["test", "--", "/bin/sh", "-c", &script]);
        if let Some(path) = path {
            cmd.env("PATH", path);
        }
        let started = std::time::Instant::now();
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(3), "{stderr}");
        assert!(started.elapsed().as_secs() < 30, "the run waited for the selection");
        let is_time = |word: &str| word.strip_suffix('s').is_some_and(|n| n.parse::<f64>().is_ok());
        let rest: Vec<String> = stderr.lines().filter(|l| !l.contains(warning) && !l.contains(dirty_check)).map(|l| l.split(' ').filter(|w| !is_time(w)).collect::<Vec<_>>().join(" ")).collect();
        let audited = query_selection(&root, dir.path())["runs_audited"].as_u64().unwrap();
        (String::from_utf8(out.stdout).unwrap(), rest, stderr.matches(warning).count(), audited)
    };
    let with_shim = |shim: &tempfile::TempDir| {
        let path = std::env::var_os("PATH").unwrap();
        std::env::join_paths(std::iter::once(shim.path().to_path_buf()).chain(std::env::split_paths(&path))).unwrap()
    };

    let (stdout, summary, warnings, audited) = run(None, false, false);
    assert_eq!((stdout.as_str(), warnings, audited), ("to-stdout\n", 0, 0));
    assert!(summary.iter().any(|l| l.contains("1 passed  1 failed")) && summary.contains(&"to-stderr".to_string()), "{summary:?}");

    let hangs = git_in_selection("exec sleep 60");
    assert_eq!(run(Some(&with_shim(&hangs)), true, false), (stdout.clone(), summary.clone(), 0, 0), "the selection hangs");
    assert_selection_ended(hangs.path());
    let dies = git_in_selection("kill -9 $PPID");
    assert_eq!(run(Some(&with_shim(&dies)), true, false), (stdout.clone(), summary.clone(), 1, 0), "the selection dies");
    assert_eq!(run(None, true, true), (stdout.clone(), summary.clone(), 1, 0), "git fails");

    let no_git = tempfile::TempDir::new().unwrap();
    std::os::unix::fs::symlink("/bin/mkdir", no_git.path().join("mkdir")).unwrap();
    let (out, rest, warnings, _) = run(Some(no_git.path().as_os_str()), true, false);
    assert_eq!((out, warnings), (stdout, 0), "git is missing");
    assert!(rest.iter().any(|l| l.contains("1 passed  1 failed")), "{rest:?}");
}

/// GAF-1138: the test command does not wait for the audit's git, and a git still going 2 seconds
/// after the tests costs the run its audit and nothing else.
#[cfg(unix)]
#[test]
fn slow_git_does_not_hold_up_the_test_command() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, root) = vitest_repo();
    std::fs::write(root.join("src/a.ts"), "export const a = 2\n").unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&path).map(|d| d.join("git")).find(|g| g.is_file()).unwrap();
    let shim = tempfile::TempDir::new().unwrap();
    // Only the audit lists untracked files.
    let script = format!("#!/bin/sh\ncase \"$*\" in *ls-files\\ --others*) touch '{}/slow'; exec sleep 20;; esac\nexec '{}' \"$@\"\n", shim.path().display(), real.display());
    std::fs::write(shim.path().join("git"), script).unwrap();
    std::fs::set_permissions(shim.path().join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(shim.path().to_path_buf()).chain(std::env::split_paths(&path))).unwrap();

    let started_file = dir.path().join("started");
    let script = format!("touch '{}'; {}; echo to-stdout; exit 3", started_file.display(), vitest_script(&[("src/a.test.ts", false)]));
    let started = std::time::SystemTime::now();
    let out = gaffer_in(&root, dir.path(), &["test", "--", "sh", "-c", &script]).env("PATH", path).output().unwrap();
    let total = started.elapsed().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(shim.path().join("slow").exists(), "the audit ran no slow git; stderr: {stderr}");
    let delay = std::fs::metadata(&started_file).unwrap().modified().unwrap().duration_since(started).unwrap_or_default();
    // Well under the 20 seconds git takes, and well over what a busy machine adds.
    assert!(delay.as_secs() < 10, "the test command started after {delay:?}");
    assert!(total.as_secs() < 15, "the run took {total:?}");
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).as_ref()), (Some(3), "to-stdout\n"), "{stderr}");
    assert!(stderr.contains("0 passed  1 failed") && !stderr.contains("--affected"), "{stderr}");
    assert_eq!(query_selection(&root, dir.path())["runs_audited"], 0);
}

/// GAF-1057: Ctrl-C while gaffer waits for a hung selection stops the selection too.
#[cfg(unix)]
#[test]
fn an_interrupted_run_leaves_no_selection_behind() {
    let (dir, root) = vitest_repo();
    std::fs::write(root.join("src/a.ts"), "export const a = 2\n").unwrap();
    let shim = git_in_selection("exec sleep 60");
    let path = std::env::join_paths(std::iter::once(shim.path().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
    // The command ends once the selection hangs, so the signal comes while gaffer waits for it.
    let script = format!("while [ ! -f '{}/pid' ]; do sleep 0.05; done; {}", shim.path().display(), vitest_script(&[("src/a.test.ts", true)]));
    let mut gaffer = gaffer_in(&root, dir.path(), &["test", "--", "sh", "-c", &script]).env("PATH", path).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    while !root.join("test-results/junit.xml").is_file() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert!(Command::new("kill").args(["-INT", &gaffer.id().to_string()]).status().unwrap().success());
    assert_eq!(gaffer.wait().unwrap().code(), Some(130));
    assert_selection_ended(shim.path());
}

/// GAF-1117: Gradle's stack trace starts with the failure message, so the message is printed once.
#[test]
fn show_errors_prints_a_gradle_message_once() {
    let dir = tempfile::TempDir::new().unwrap();
    let report = r#"<testsuite name="AppTest"><testcase name="adds()" classname="AppTest"><failure message="Error: expected 5">Error: expected 5
	at AppTest.adds(AppTest.java:9)
</failure></testcase><testcase name="other()" classname="AppTest"><failure message="own message">at Other.java:1</failure></testcase></testsuite>"#;
    std::fs::write(dir.path().join("r.xml"), report).unwrap();
    let out = gaffer_in(dir.path(), dir.path(), &["test", "--show-errors", "--", "sh", "-c", "mkdir test-reports; cp r.xml test-reports/junit.xml; exit 1"]).env("NO_COLOR", "1").output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let errors = stderr.split("Errors: 2 failed tests").nth(1).unwrap_or_else(|| panic!("{stderr}"));
    assert_eq!(errors.matches("Error: expected 5").count(), 1, "{stderr}");
    for kept in ["at AppTest.adds(AppTest.java:9)", "own message", "at Other.java:1"] {
        assert!(errors.contains(kept), "{kept}: {stderr}");
    }
}

/// GAF-1117: `dotnet test --filter` that matches nothing exits 0 and writes a TRX with no test.
#[test]
fn a_report_with_no_tests_says_the_filter_may_match_none() {
    let hint = "The test report was read and lists no tests. If the command filters tests, the filter matched none.";
    let trx = r#"<?xml version="1.0"?><TestRun xmlns="http://microsoft.com/schemas/VisualStudio/TeamTest/2010"><ResultSummary outcome="Completed"><Counters total="0"/></ResultSummary></TestRun>"#;
    let stderr = run_human(&format!("mkdir TestResults && echo '{trx}' > TestResults/r.trx"));
    assert!(stderr.contains("0 passed") && stderr.contains(hint), "stderr: {stderr}");
    for other in ["true".to_string(), format!("mkdir test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit.xml")] {
        assert!(!run_human(&other).contains(hint), "{other}");
    }
}

/// GAF-1117: a flaky failure moves the pass rate, so the line beside the delta does not say "no changes";
/// and a run that delivered tests does not repeat that an earlier one did not.
#[test]
fn compare_and_delivery_lines_do_not_contradict_the_run() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join(".gitignore"), "test-reports/\n.gaffer/\n").unwrap();
    git_in(&root, &["init", "-q", "-b", "main"]);
    git_in(&root, &["add", "."]);
    git_in(&root, &["commit", "-q", "-m", "one"]);
    let run = |script: &str| {
        let out = gaffer_in(&root, dir.path(), &["test", "--compare", "main", "--", "sh", "-c", script]).env("NO_COLOR", "1").output().unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let report = |b: &str| format!(r#"mkdir -p test-reports; echo '<testsuite name="s"><testcase name="a" classname="s"/><testcase name="b" classname="s">{b}</testcase></testsuite>' > test-reports/junit.xml"#);
    let fail = report(r#"<failure message="boom"/>"#);

    assert!(run("true").contains("Delivery: 1 run in the last 7 days"));
    let delivered = run(&report(""));
    assert!(delivered.contains("Health: ") && !delivered.contains("Delivery:"), "{delivered}");
    run(&fail);
    run(&report(""));
    git_in(&root, &["checkout", "-q", "-b", "feat"]);
    git_in(&root, &["commit", "-q", "--allow-empty", "-m", "two"]);
    let flaky = run(&fail);
    assert!(flaky.contains("vs main: no new or fixed failures  pass rate -50.0%"), "{flaky}");
}

const HAND_EDITED_CONFIG: &str = "# mine\n[project]\ntoken = \"gfr_fake\"\nteam = \"core\"\n\n[test]\nreport_patterns = [\"mine.xml\"]\n\n[other]\nkey = 1\n";

/// GAF-1137: a second `gaffer init` leaves the config that is there alone, and says so.
#[test]
fn a_second_init_keeps_the_token_patterns_and_unknown_keys() {
    let dir = tempfile::TempDir::new().unwrap();
    let config = dir.path().join(".gaffer/config.toml");
    let init = |args: &[&str]| {
        let out = gaffer_in(dir.path(), dir.path(), args).env("NO_COLOR", "1").stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    std::fs::create_dir(dir.path().join(".gaffer")).unwrap();
    std::fs::write(&config, HAND_EDITED_CONFIG).unwrap();

    let stdout = init(&["init"]);
    assert!(stdout.contains("Kept:") && stdout.contains("capture and sync") && !stdout.contains("Skipped connecting"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), HAND_EDITED_CONFIG);

    let no_project = "# mine\n[test]\nreport_patterns = [\"mine.xml\"]\n";
    std::fs::write(&config, no_project).unwrap();
    init(&["init"]);
    assert_eq!(std::fs::read_to_string(&config).unwrap(), no_project);
    std::fs::write(&config, HAND_EDITED_CONFIG).unwrap();

    // The token stays with its server, so a new one needs a login.
    let stdout = init(&["init", "--api-url", "https://custom.example"]);
    assert!(stdout.contains("Kept:") && stdout.contains("gaffer login --api-url https://custom.example"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), HAND_EDITED_CONFIG);

    std::fs::write(&config, no_project).unwrap();
    let stdout = init(&["init", "--api-url", "https://custom.example"]);
    assert!(stdout.contains("Updated:") && !stdout.contains("gaffer login --api-url"), "{stdout}");
    assert!(std::fs::read_to_string(&config).unwrap().contains("https://custom.example"));
}

/// GAF-1137: a config gaffer cannot parse is left as it is, before any login starts, and the
/// error does not print the token.
#[test]
fn a_malformed_config_is_not_overwritten() {
    let broken = "[project]\ntoken = \"gfr_fake\n";
    for (path, args) in [
        (".gaffer/config.toml", &["init"][..]),
        ("gaffer.toml", &["init"]),
        (".gaffer/config.toml", &["login"]),
        ("gaffer/config.toml", &["login"]),
        ("gaffer/config.toml", &["login", "--scope", "read"]),
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let config = dir.path().join(path);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, broken).unwrap();
        // The dead proxy keeps a regression from starting a login on the real server.
        let out = gaffer_in(dir.path(), dir.path(), args).env("HTTPS_PROXY", "http://127.0.0.1:1").stdin(Stdio::null()).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?} {stderr}");
        assert!(stderr.contains(path) && stderr.contains("line 2") && !stderr.contains("gfr_fake"), "{args:?} {stderr}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), broken, "{args:?}");
    }
    // Without a login, `gaffer init` needs nothing from the machine-wide config.
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("gaffer")).unwrap();
    std::fs::write(dir.path().join("gaffer/config.toml"), broken).unwrap();
    let (code, text) = gaffer_offline(dir.path(), dir.path(), &["init"]);
    assert!(code == Some(0) && !text.contains("gfr_fake"), "{code:?} {text}");
}

/// GAF-1139: no command prints what is in a config it cannot parse, only where and why.
#[test]
fn a_malformed_config_is_never_quoted() {
    let bodies = [
        ("missing quote", "[project]\ntoken = gfr_LEAKED\"\n", "line 2, column 9"),
        ("truncated", "[project]\ntoken = \"gfr_LEAKED", "line 2, column 20: not valid TOML"),
        ("no key", "[project]\ngfr_LEAKED\n", "line 2"),
        ("wrong shape", "project = \"gfr_LEAKED\"\n", "line 1, column 11: wrong type, expected struct"),
        ("message in the value", "project = \"gfr_x, expected LEAKED\"\n", "line 1"),
        ("duplicate key", "[project]\ngfr_LEAKED = 1\ngfr_LEAKED = 2\n", "line 3"),
        ("dotted key", "gfr_LEAKED = 1\ngfr_LEAKED.b = 2\n", "line 2"),
        ("duplicate header", "[gfr_LEAKED]\n[gfr_LEAKED]\n", "line 2"),
        ("dotted header", "gfr_LEAKED = 1\n[gfr_LEAKED.b]\n", "line 2"),
    ];
    let (local, global, explicit) = (".gaffer/config.toml", "gaffer/config.toml", "explicit.toml");
    let commands: [(&[&str], i32, &[&str]); 12] = [
        (&["test", "--", "true"], 0, &[local, global]),
        (&["test", "--config", explicit, "--", "true"], 0, &[explicit, global]),
        (&["doctor"], 0, &[local, global]),
        (&["doctor", "--config", explicit], 0, &[explicit, global]),
        (&["sync"], 1, &[local, global]),
        (&["sync", "--config", explicit], 1, &[explicit, global]),
        (&["config", "list"], 0, &[local, global]),
        (&["config", "--config", explicit, "list"], 0, &[explicit, global]),
        (&["upload", explicit], 1, &[local, global]),
        (&["init"], 1, &[local]),
        (&["login", "--scope", "read"], 1, &[global]),
        (&["login"], 1, &[global]),
    ];
    let mut wrong = Vec::new();
    for (case, body, place) in bodies {
        let dir = tempfile::TempDir::new().unwrap();
        for path in [local, global, explicit] {
            std::fs::create_dir_all(dir.path().join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.path().join(path), body).unwrap();
        }
        for (args, code, paths) in commands {
            // The dead proxy keeps a regression from reaching the real server.
            let out = gaffer_in(dir.path(), dir.path(), args).env("GAFFER_DEBUG", "1").env("HTTPS_PROXY", "http://127.0.0.1:1").stdin(Stdio::null()).output().unwrap();
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let named = paths.iter().all(|p| text.contains(p)) && text.contains(place);
            if text.contains("LEAKED") || out.status.code() != Some(code) || !named {
                wrong.push(format!("{case} {args:?} exit {:?}\n{text}", out.status.code()));
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// GAF-1137: the saved `api_url` stays in the file, so the new token has to come from that server.
#[test]
fn login_goes_to_the_saved_api_url() {
    use std::io::{Read, Write};
    let dir = tempfile::TempDir::new().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config = dir.path().join("gaffer/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let saved = format!("[project]\napi_url = \"http://{}\"\n", listener.local_addr().unwrap());
    std::fs::write(&config, &saved).unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });

    let out = gaffer_in(dir.path(), dir.path(), &["login"]).env("HTTPS_PROXY", "http://127.0.0.1:1").env("NO_PROXY", "127.0.0.1").output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("does not support the device authorization flow"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), saved);
}

/// A Gaffer server that grants every login the token `gfr_granted` and takes every upload.
/// Returns its origin and the uploads so far, as the raw requests.
fn gaffer_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let uploads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&uploads);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (mut request, mut buffer) = (String::new(), [0u8; 65536]);
            let whole = |request: &str| {
                request.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                    let length = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok());
                    body.len() >= length.unwrap_or(0)
                })
            };
            while !whole(&request) {
                let Ok(n @ 1..) = stream.read(&mut buffer) else { break };
                request.push_str(&String::from_utf8_lossy(&buffer[..n]));
            }
            let mut status = "200 OK";
            let body = if request.starts_with("POST /oauth/device_authorization") {
                // A file that does not exist, so no browser opens.
                r#"{"device_code":"d","user_code":"U","verification_uri":"file:///nonexistent-gaffer-test","interval":0}"#
            } else if request.starts_with("POST /oauth/token") {
                r#"{"access_token":"gfr_granted","project_id":"prj_1"}"#
            } else if request.starts_with("POST ") {
                seen.lock().unwrap().push(request);
                status = "202 Accepted";
                r#"{"uploadSessionId":"upl_1","projectId":"prj_1"}"#
            } else {
                if request.contains("gfr_") {
                    seen.lock().unwrap().push(request);
                }
                "{}"
            };
            let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    (origin, uploads)
}

/// `gaffer <args>` in `dir` that reaches no server but one on this machine. Exit code and both streams.
fn gaffer_offline(dir: &std::path::Path, home: &std::path::Path, args: &[&str]) -> (Option<i32>, String) {
    let out = gaffer_in(dir, home, args)
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (out.status.code(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

fn one_pass() -> String {
    format!("mkdir -p test-reports && echo '{JUNIT_ONE_PASS}' > test-reports/junit.xml")
}

/// GAF-1059: one login links the repository, its subfolders and worktrees, and nothing else.
#[test]
fn a_login_links_one_repository_and_its_worktrees() {
    let (dir, root) = git_repo();
    let home = dir.path();
    git_in(&root, &["worktree", "add", "-q", "../worktree"]);
    let sub = root.join("sub");
    let other = home.join("other");
    for folder in [&sub, &other] {
        std::fs::create_dir(folder).unwrap();
    }
    git_in(&other, &["init", "-q"]);
    let (origin, uploads) = gaffer_server();

    let (code, text) = gaffer_offline(&sub, home, &["login", "--api-url", &origin]);

    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("Linked:") && !text.contains("gfr_granted"), "{text}");
    let link = std::fs::read_to_string(root.join(".git/gaffer/config.toml")).unwrap();
    assert!(link.contains("gfr_granted"), "{link}");
    assert_eq!(git_out(&root, &["status", "--porcelain"]), "", "git sees no new file");
    assert!(!home.join("gaffer/config.toml").exists(), "nothing is saved for the machine");
    for (i, folder) in [&root, &sub, &home.join("worktree")].into_iter().enumerate() {
        let (_, text) = gaffer_offline(folder, home, &["test", "--", "sh", "-c", &one_pass()]);
        let uploads = uploads.lock().unwrap();
        assert_eq!(uploads.len(), i + 1, "{}: {text}", folder.display());
        assert!(uploads[i].contains("gfr_granted"), "{}", uploads[i]);
        assert!(!text.contains("not uploaded"), "{text}");
    }
    let (_, text) = gaffer_offline(&other, home, &["test", "--", "sh", "-c", &one_pass()]);
    assert_eq!(uploads.lock().unwrap().len(), 3, "{text}");
    assert!(text.contains("not linked to a Gaffer project. Run `gaffer login` here once"), "{text}");
    // The link follows the folder the run is in, not `--data-dir`.
    let (_, text) = gaffer_offline(&root, home, &["test", "--data-dir", other.to_str().unwrap(), "--", "sh", "-c", &one_pass()]);
    assert_eq!(uploads.lock().unwrap().len(), 4, "{text}");
}

/// GAF-1059: after an upgrade, the token an older `gaffer login` or `gaffer init --global` saved for
/// the machine uploads nothing, and every command says what to run.
#[test]
fn a_machine_wide_token_uploads_nothing_and_the_run_says_how_to_link() {
    let (dir, root) = git_repo();
    let (origin, uploads) = gaffer_server();
    std::fs::create_dir(dir.path().join("gaffer")).unwrap();
    std::fs::write(dir.path().join("gaffer/config.toml"), format!("[project]\ntoken = \"gfr_machine_wide\"\napi_url = \"{origin}\"\n")).unwrap();
    let script = format!("{}; exit 3", one_pass());

    let (code, text) = gaffer_offline(&root, dir.path(), &["test", "--", "sh", "-c", &script]);

    assert_eq!(code, Some(3), "{text}");
    let line = "[gaffer] Results were not uploaded: this folder is not linked to a Gaffer project. Run `gaffer login` here once to link it. In CI, set GAFFER_PROJECT_TOKEN or pass --token <gfr_…>.";
    assert_eq!(text.lines().filter(|l| l.contains("gaffer login")).collect::<Vec<_>>(), [line], "{text}");
    for (args, expected) in [(&["sync"][..], 1), (&["upload", "test-reports/junit.xml"], 1), (&["doctor"], 0), (&["config", "list"], 0)] {
        let (code, text) = gaffer_offline(&root, dir.path(), args);
        assert_eq!(code, Some(expected), "{args:?} {text}");
        assert!(text.contains("gaffer login") || args[0] == "config", "{args:?} {text}");
        assert!(!text.contains("machine_wide") && !text.contains("gfr_***"), "{args:?} {text}");
    }
    assert_eq!(*uploads.lock().unwrap(), Vec::<String>::new());

    // An environment token still decides, and the machine-wide `api_url` still counts.
    let out = gaffer_in(&root, dir.path(), &["test", "--", "sh", "-c", &script]).env("GAFFER_PROJECT_TOKEN", "gfr_env").output().unwrap();
    let uploads = uploads.lock().unwrap();
    assert!(uploads.len() == 1 && uploads[0].contains("gfr_env"), "{out:?}");
}

/// GAF-1059: a config an older `gaffer init` wrote, with token and patterns, still uploads and a new
/// login replaces the token in it.
#[test]
fn a_config_with_token_and_patterns_keeps_working() {
    let (dir, root) = git_repo();
    let (origin, uploads) = gaffer_server();
    let config = root.join(".gaffer/config.toml");
    let body = |token: &str| format!("[project]\ntoken = \"{token}\"\napi_url = \"{origin}\"\n\n[test]\nreport_patterns = [\"mine/*.xml\"]\n");
    std::fs::create_dir_all(root.join(".gaffer")).unwrap();
    std::fs::write(&config, body("gfr_old")).unwrap();
    let script = format!("mkdir -p mine && echo '{JUNIT_ONE_PASS}' > mine/r.xml");

    let (_, text) = gaffer_offline(&root, dir.path(), &["test", "--", "sh", "-c", &script]);
    assert!(text.contains("1 passed"), "{text}");
    assert!(uploads.lock().unwrap()[0].contains("gfr_old"), "{text}");

    let sub = root.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let (code, text) = gaffer_offline(&sub, dir.path(), &["upload", "../mine/r.xml"]);
    assert_eq!(uploads.lock().unwrap().len(), 2, "an upload from a subfolder: {code:?} {text}");

    let (code, text) = gaffer_offline(&root, dir.path(), &["login"]);
    assert_eq!(code, Some(0), "{text}");
    let saved = std::fs::read_to_string(&config).unwrap();
    assert_eq!(saved.parse::<toml::Table>().unwrap(), body("gfr_granted").parse::<toml::Table>().unwrap());
    // The other worktrees read the link.
    assert!(std::fs::read_to_string(root.join(".git/gaffer/config.toml")).unwrap().contains("gfr_granted"));

    // A `gaffer.toml` below hides that config, and init says what is true for the new folder.
    std::fs::remove_file(root.join(".git/gaffer/config.toml")).unwrap();
    let (_, text) = gaffer_offline(&sub, dir.path(), &["init"]);
    assert!(text.contains("capture test results locally"), "{text}");
}

/// GAF-1059: a token goes only to the server it came from, whatever a branch's `gaffer.toml` says,
/// and a `--data-dir` with its own token keeps using that one.
#[test]
fn a_linked_token_goes_only_to_its_own_server() {
    let (dir, root) = git_repo();
    let (origin, uploads) = gaffer_server();
    let (other_origin, other_uploads) = gaffer_server();
    std::fs::create_dir(dir.path().join("gaffer")).unwrap();
    let machine = dir.path().join("gaffer/config.toml");
    std::fs::write(&machine, format!("[project]\napi_url = \"{origin}\"\n")).unwrap();
    let (code, text) = gaffer_offline(&root, dir.path(), &["login"]);
    assert_eq!(code, Some(0), "{text}");
    for path in [&machine, &root.join("gaffer.toml")] {
        std::fs::write(path, format!("[project]\napi_url = \"{other_origin}\"\n")).unwrap();
    }

    let (_, text) = gaffer_offline(&root, dir.path(), &["test", "--", "sh", "-c", &one_pass()]);

    assert_eq!((uploads.lock().unwrap().len(), other_uploads.lock().unwrap().len()), (1, 0), "{text}");

    let data = dir.path().join("data");
    std::fs::create_dir_all(data.join(".gaffer")).unwrap();
    std::fs::write(data.join(".gaffer/config.toml"), format!("[project]\ntoken = \"gfr_data\"\napi_url = \"{other_origin}\"\n")).unwrap();
    let (_, text) = gaffer_offline(&root, dir.path(), &["test", "--data-dir", data.to_str().unwrap(), "--", "sh", "-c", &one_pass()]);
    let other_uploads = other_uploads.lock().unwrap();
    assert!(other_uploads.len() == 1 && other_uploads[0].contains("gfr_data"), "{text}");
}

/// GAF-1059: `gaffer init` writes settings to the file teammates get, with no token in it, and
/// `gaffer config list` names the file each value came from.
/// Every file of the project at `root` that can hold a token.
const TOKEN_FILES: [&str; 3] = [".gaffer/config.toml", "gaffer.toml", ".git/gaffer/config.toml"];

fn write_project(path: &std::path::Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("[project]\n{body}\n")).unwrap();
}

#[test]
fn a_saved_token_never_goes_to_a_server_another_file_names() {
    let script = one_pass();
    let commands: [&[&str]; 3] = [&["test", "--", "sh", "-c", &script], &["upload", "report.xml"], &["doctor"]];
    // How many requests carry the token when `api_url_file` alone names the server.
    let sent = |command: &[&str], token_file: &str, api_url_file: &str| {
        let (dir, root) = git_repo();
        let (origin, requests) = gaffer_server();
        let (token, api_url) = ("token = \"gfr_abcdef123456\"", format!("api_url = \"{origin}\""));
        std::fs::write(root.join("report.xml"), JUNIT_ONE_PASS).unwrap();
        write_project(&root.join(api_url_file), &api_url);
        let body = if token_file == api_url_file { format!("{token}\n{api_url}") } else { token.to_string() };
        write_project(&root.join(token_file), &body);
        let flags: &[&str] = if token_file == "explicit.toml" { &["--config", token_file] } else { &[] };
        gaffer_offline(&root, dir.path(), &[&command[..1], flags, &command[1..]].concat());
        let count = requests.lock().unwrap().len();
        count
    };

    // In parallel, since an upload that cannot reach its server retries for seconds.
    std::thread::scope(|scope| {
        for command in commands {
            for token_file in [&TOKEN_FILES[..], &["explicit.toml"]].concat() {
                if token_file == "explicit.toml" && command[0] == "upload" {
                    continue; // It has no `--config`.
                }
                // The last one is `$XDG_CONFIG_HOME/gaffer/config.toml`.
                for api_url_file in [&TOKEN_FILES[..], &["../gaffer/config.toml", token_file]].concat() {
                    let sent = &sent;
                    scope.spawn(move || {
                        let reached = sent(command, token_file, api_url_file) > 0;
                        assert_eq!(reached, token_file == api_url_file, "{command:?}, token in {token_file}, api_url in {api_url_file}");
                    });
                }
            }
        }
    });
}

#[test]
fn init_with_another_server_and_no_login_keeps_the_token_on_its_own() {
    for token_file in TOKEN_FILES {
        let (dir, root) = git_repo();
        let (origin, uploads) = gaffer_server();
        let (other_origin, other_uploads) = gaffer_server();
        write_project(&root.join(token_file), &format!("token = \"gfr_abcdef123456\"\napi_url = \"{origin}\""));

        let (code, text) = gaffer_offline(&root, dir.path(), &["init", "--api-url", &other_origin]);
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains(&format!("run: gaffer login --api-url {other_origin}")), "{token_file}: {text}");

        let (_, text) = gaffer_offline(&root, dir.path(), &["test", "--", "sh", "-c", &one_pass()]);
        assert_eq!((uploads.lock().unwrap().len(), other_uploads.lock().unwrap().len()), (1, 0), "{token_file}: {text}");

        let (code, text) = gaffer_offline(&root, dir.path(), &["login", "--api-url", &other_origin]);
        assert_eq!(code, Some(0), "{text}");
        let (_, text) = gaffer_offline(&root, dir.path(), &["test", "--", "sh", "-c", &one_pass()]);
        assert_eq!((uploads.lock().unwrap().len(), other_uploads.lock().unwrap().len()), (1, 1), "{token_file}: {text}");
        assert!(other_uploads.lock().unwrap()[0].contains("gfr_granted"), "{token_file}");
    }
}

#[cfg(unix)]
#[test]
fn git_is_asked_for_each_folder_once_before_the_tests_start() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, root) = git_repo();
    write_project(&root.join(TOKEN_FILES[2]), "token = \"gfr_abcdef123456\"\napi_url = \"http://127.0.0.1:1\"");
    std::fs::write(root.join("gaffer.toml"), "").unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    let (bin, calls) = (dir.path().join("bin"), dir.path().join("calls"));
    std::fs::create_dir(&bin).unwrap();
    let path = std::env::var("PATH").unwrap();
    let wrapper = format!("#!/bin/sh\necho \"$@\" >> '{}'\nPATH='{path}' exec git \"$@\"\n", calls.display());
    std::fs::write(bin.join("git"), wrapper).unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = gaffer_in(&root.join("sub"), dir.path(), &["test", "--", "sh", "-c", "cp ../../calls ../../before"])
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let before = std::fs::read_to_string(dir.path().join("before")).unwrap();
    for question in ["--git-common-dir", "--show-toplevel"] {
        assert_eq!(before.matches(question).count(), 1, "{before}");
    }
}

#[test]
fn init_writes_settings_to_gaffer_toml_and_config_list_names_each_file() {
    let (dir, root) = git_repo();
    let root = root.canonicalize().unwrap();
    let (code, text) = gaffer_offline(&root, dir.path(), &["init"]);
    assert_eq!(code, Some(0), "{text}");
    let settings = std::fs::read_to_string(root.join("gaffer.toml")).unwrap();
    assert!(settings.contains("report_patterns") && !settings.contains("token"), "{settings}");
    assert!(!root.join(".gaffer/config.toml").exists());

    std::fs::create_dir_all(root.join(".gaffer")).unwrap();
    std::fs::write(root.join(".gaffer/config.toml"), "[project]\ntoken = \"gfr_abcdef123456\"\n").unwrap();
    let (_, text) = gaffer_offline(&root, dir.path(), &["config", "list"]);
    for (field, file) in [("token:", ".gaffer/config.toml"), ("patterns:", "gaffer.toml")] {
        let line = text.lines().find(|l| l.contains(field)).unwrap();
        assert!(line.ends_with(&format!("(from {})", root.join(file).display())), "{text}");
    }
    assert!(!text.contains("may be committed"), "{text}");

    // A token in the committed file still works, and says so once.
    std::fs::remove_file(root.join(".gaffer/config.toml")).unwrap();
    std::fs::write(root.join("gaffer.toml"), "[project]\ntoken = \"gfr_abcdef123456\"\n").unwrap();
    let (_, text) = gaffer_offline(&root, dir.path(), &["config", "list"]);
    assert!(text.contains("gfr_***3456"), "{text}");
    assert_eq!(text.matches("may be committed").count(), 1, "{text}");
}

/// GAF-1059: a login in the home folder would link every folder below it.
#[test]
fn a_login_in_the_home_folder_is_refused() {
    let home = tempfile::TempDir::new().unwrap();
    let (origin, _) = gaffer_server();
    // The second time with the home folder as a git checkout, as for dotfiles.
    for _ in 0..2 {
        let out = gaffer_in(home.path(), home.path(), &["login", "--api-url", &origin]).env("HOME", home.path()).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("is not a project folder"), "{stderr}");
        assert!(!home.path().join(".gaffer").exists());
        git_in(home.path(), &["init", "-q"]);
    }

    // A project folder in that checkout is told what works there.
    let project = home.path().join("proj");
    std::fs::create_dir(&project).unwrap();
    let login = || gaffer_in(&project, home.path(), &["login", "--api-url", &origin]).env("HOME", home.path()).output().unwrap();
    let stderr = String::from_utf8(login().stderr).unwrap();
    assert!(stderr.contains("run `git init` and log in again, or run `gaffer init`") && stderr.trim().lines().count() == 1, "{stderr}");
    git_in(&project, &["init", "-q"]);
    let out = login();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(project.join(".git/gaffer/config.toml").exists());
}

#[test]
fn init_global_says_what_to_run_instead() {
    let dir = tempfile::TempDir::new().unwrap();
    let (code, text) = gaffer_offline(dir.path(), dir.path(), &["init", "--global"]);
    assert_eq!((code, text.lines().count()), (Some(1), 1), "{text}");
    assert!(text.contains("Run `gaffer login` once in the repository"), "{text}");
}
