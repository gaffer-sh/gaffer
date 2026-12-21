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
    let stderr = run("a", &["test"]);
    assert!(stderr.contains("no new test report in 1 project(s)"), "stderr: {stderr}");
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
/// ended while it ran, not only one still running when it reads.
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
    let (_, stderr_b) = b.join().unwrap();
    assert!(stderr_b.contains("counts may include") && stderr_b.contains("repo/a"), "stderr: {stderr_b}");
}

/// GAF-1105 AC5: two runs at once in two folders whose reports are found at the repository root,
/// above both, each warn that their counts may include the other's tests.
#[test]
fn two_runs_reading_reports_above_their_folders_warn() {
    let (dir, root) = git_repo();
    for p in ["a", "b"] {
        std::fs::create_dir(root.join(p)).unwrap();
    }
    let mark = |name: &str| dir.path().join(name).display().to_string();
    let wait = |name: &str| format!("i=0; while [ ! -e {} ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done", mark(name));
    let write = |p: &str| format!("mkdir -p ../test-results && echo '{JUNIT_ONE_PASS}' > ../test-results/junit-{p}.xml");
    let a = {
        let script = format!("touch {}; {}; {}; touch {}", mark("a-started"), wait("b-wrote"), write("a"), mark("a-wrote"));
        let (cwd, home) = (root.join("a"), dir.path().to_path_buf());
        std::thread::spawn(move || json_run(&cwd, &home, &script))
    };
    let started = wait("a-started");
    assert!(Command::new("sh").args(["-c", &started]).status().unwrap().success());
    // b outlives a's read, so a sees it running; b started while a ran, so b saw a.
    let script = format!("{}; touch {}; {}; sleep 1", write("b"), mark("b-wrote"), wait("a-wrote"));
    let (_, stderr_b) = json_run(&root.join("b"), dir.path(), &script);
    let (_, stderr_a) = a.join().unwrap();
    for stderr in [stderr_a, stderr_b] {
        assert!(stderr.contains("counts may include"), "stderr: {stderr}");
    }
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
    assert!(stderr.contains(".gaffer/config.toml") && !stderr.contains("in gaffer.toml"), "stderr: {stderr}");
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

/// `git` in `dir` with the hook's `GIT_*` variables removed, so it never touches the real repo.
fn git_in(dir: &std::path::Path, args: &[&str]) {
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
}

/// `gaffer <args>` in `dir`: no token, no global config, no hook `GIT_*` variables.
fn gaffer_in(dir: &std::path::Path, home: &std::path::Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaffer"));
    for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("GIT_") || key.starts_with("GAFFER_")) {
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
