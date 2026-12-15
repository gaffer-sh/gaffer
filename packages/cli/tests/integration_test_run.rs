//! Integration tests for the local run lifecycle of `gaffer test`: every exit path
//! after `start_run` must leave the run in a terminal status, never `running`.

use std::process::Command;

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
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::fs::write(dir.path().join(".gitignore"), "target/\nTestResults/\n").unwrap();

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
    }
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
}
