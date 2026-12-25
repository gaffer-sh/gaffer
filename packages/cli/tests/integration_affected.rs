//! Integration tests for `gaffer test --affected` — exercises the flag dispatch path
//! that lives in `fn main()` and so isn't reachable from unit tests. Each test invokes
//! the built binary, asserts on the exit code, and inspects the diagnostic stderr.
//!
//! These are smoke tests, not full E2E coverage: we don't actually need the wrapped
//! runner to exist, only the `--affected` empty-path branches to behave as documented.

use std::process::Command;

fn gaffer() -> Command {
    Command::new(env!("CARGO_BIN_EXE_gaffer"))
}

/// `gaffer <args>` in `dir`, with the git hook's `GIT_*` variables removed.
fn gaffer_in(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mut cmd = gaffer();
    for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("GIT_")) {
        cmd.env_remove(key);
    }
    cmd.current_dir(dir).args(args).output().expect("failed to spawn gaffer")
}

/// GAF-1062: outside a git checkout and with no `--files`, the base can't be used: mode `all`.
#[test]
fn affected_without_files_outside_git_runs_everything_and_says_why() {
    let dir = tempfile::TempDir::new().unwrap();
    let output = gaffer_in(dir.path(), &["test", "--affected", "--dry-run", "--format", "json", "--no-cache"]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stderr.contains("[gaffer] cannot compare against main: ") && stderr.contains("is not a git checkout"), "stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}); stderr: {stderr}"));
    assert_eq!(json["selection"]["mode"], "all");
    assert_eq!(json["selection"]["fallback_reason"], "base_unavailable");
    assert_eq!(json["selection"]["base"], "main");
}

/// `gaffer test --affected --files README.md` in an empty directory, with `extra` args.
fn affected_on_docs_only(extra: &[&str]) -> std::process::Output {
    let dir = tempfile::TempDir::new().unwrap();
    gaffer()
        .current_dir(dir.path())
        .args(["test", "--no-cache", "--affected", "--files", "README.md"])
        .args(extra)
        .output()
        .expect("failed to spawn gaffer")
}

/// GAF-923: only ignored files changed is mode `none`: nothing runs, and only `fail` exits 1.
#[test]
fn affected_on_docs_only_runs_nothing_and_exits_by_on_empty() {
    for (extra, code) in [(&[][..], 0), (&["--on-empty", "skip"][..], 0), (&["--on-empty", "fail"][..], 1)] {
        let output = affected_on_docs_only(extra);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{extra:?}; stderr: {stderr}");
        assert!(stderr.contains("[gaffer] --affected: nothing to run"), "stderr: {stderr}");
    }
}

#[test]
fn no_command_and_no_affected_exits_with_usage_hint() {
    let output = gaffer()
        .arg("test")
        .output()
        .expect("failed to spawn gaffer");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Either the clap "required" error or our own "no command provided" message is fine —
    // both surface the missing usage clearly. We just need the user to see something useful.
    assert!(
        stderr.to_lowercase().contains("required")
            || stderr.contains("No command provided")
            || stderr.contains("--affected"),
        "stderr should explain missing command or --affected; got: {}",
        stderr
    );
}

/// A stand-in `pytest` that logs its working directory, writes a one-test JUnit report
/// named after that directory, and exits with the code in `./exit_code` (default 0).
#[cfg(unix)]
const FAKE_PYTEST: &str = r#"#!/bin/sh
echo "$(pwd -P) $*" >> "$GAFFER_TEST_LOG"
name=$(basename "$PWD")
mkdir -p test-results
printf '<?xml version="1.0"?><testsuite name="%s" tests="1"><testcase name="t_%s" classname="%s" time="0.1"/></testsuite>' "$name" "$name" "$name" > test-results/junit.xml
exit "$(cat exit_code 2>/dev/null || echo 0)"
"#;

/// Two pytest packages, `pkg-a` (exits `code_a`) and `pkg-b` (exits 0), with a fake `pytest`
/// on PATH. Runs `gaffer test --affected` on one source file in each; returns the output, the
/// directories the runner ran in with its arguments, and the project dir.
#[cfg(unix)]
fn run_two_packages(code_a: i32) -> (std::process::Output, Vec<String>, tempfile::TempDir) {
    let dir = two_packages(code_a);
    let (output, ran) = run_affected(dir.path(), &["pkg-a/pkg_a.py", "pkg-b/pkg_b.py"], &[]);
    (output, ran, dir)
}

/// The project `run_two_packages` runs in, with the fake `pytest` in `bin/`.
#[cfg(unix)]
fn two_packages(code_a: i32) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for pkg in ["pkg-a", "pkg-b"] {
        std::fs::create_dir(root.join(pkg)).unwrap();
        std::fs::write(root.join(pkg).join("pytest.ini"), "[pytest]\n").unwrap();
        let name = pkg.replace('-', "_");
        std::fs::write(root.join(pkg).join(format!("{name}.py")), "def f(): pass\n").unwrap();
        std::fs::write(root.join(pkg).join(format!("test_{name}.py")), format!("from {name} import f\ndef test_x(): f()\n")).unwrap();
    }
    std::fs::write(root.join("pkg-a").join("exit_code"), code_a.to_string()).unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("pytest"), FAKE_PYTEST).unwrap();
    std::fs::set_permissions(bin.join("pytest"), std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

/// `gaffer test --affected --files <files> [-- <run_all>]` in `dir` with the fake `pytest` on
/// PATH; returns the output and the runner's log lines (directory, then arguments).
#[cfg(unix)]
fn run_affected(dir: &std::path::Path, files: &[&str], run_all: &[&str]) -> (std::process::Output, Vec<String>) {
    run_affected_in(dir, "", files, run_all)
}

/// `run_affected`, started in `dir/start`.
#[cfg(unix)]
fn run_affected_in(dir: &std::path::Path, start: &str, files: &[&str], run_all: &[&str]) -> (std::process::Output, Vec<String>) {
    let root = dir.canonicalize().unwrap();
    let bin = root.join("bin");
    let log = root.join("cwd.log");

    let mut cmd = gaffer();
    for var in ["GAFFER_PROJECT_TOKEN", "GAFFER_UPLOAD_TOKEN", "GAFFER_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_URL"] {
        cmd.env_remove(var);
    }
    for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("GIT_")) {
        cmd.env_remove(key);
    }
    let output = cmd
        .current_dir(root.join(start))
        .env("XDG_CONFIG_HOME", &root)
        .env("GAFFER_TEST_LOG", &log)
        .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
        .args(["test", "--format", "json", "--no-cache", "--data-dir"])
        .arg(&root)
        .args(["--affected", "--files"])
        .args(files)
        .args(if run_all.is_empty() { &[][..] } else { &["--"][..] })
        .args(run_all)
        .output()
        .expect("failed to spawn gaffer");
    let ran = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(|l| l.strip_prefix(root.to_str().unwrap()).unwrap_or(l).to_string())
        .collect();
    (output, ran)
}

/// GAF-1061: one command per package, run in order in its own directory, as one run.
#[cfg(unix)]
#[test]
fn affected_runs_each_package_command_in_its_directory_as_one_run() {
    let (output, ran, dir) = run_two_packages(0);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(ran, ["/pkg-a test_pkg_a.py --junitxml=.gaffer/reports/gaffer-pytest.xml", "/pkg-b test_pkg_b.py --junitxml=.gaffer/reports/gaffer-pytest.xml"], "stderr: {stderr}");
    assert!(stderr.contains("[gaffer] --affected (1/2) in pkg-a: mkdir -p .gaffer/reports && pytest test_pkg_a.py"), "stderr: {stderr}");
    assert!(stderr.contains("[gaffer] --affected (2/2) in pkg-b: mkdir -p .gaffer/reports && pytest test_pkg_b.py"), "stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}); stderr: {stderr}"));
    assert_eq!(json["summary"]["total"].as_i64(), Some(2), "stderr: {stderr}");
    let db = gaffer_core::db::Database::open(&dir.path().join(".gaffer").join("data.db")).unwrap();
    assert_eq!(db.get_run_count().unwrap(), 1);
}

/// GAF-1061: a failing first command does not stop the second, and its exit code wins.
#[cfg(unix)]
#[test]
fn affected_runs_every_command_and_exits_with_the_first_failure() {
    let (output, ran, _dir) = run_two_packages(3);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(ran, ["/pkg-a test_pkg_a.py --junitxml=.gaffer/reports/gaffer-pytest.xml", "/pkg-b test_pkg_b.py --junitxml=.gaffer/reports/gaffer-pytest.xml"], "stderr: {stderr}");
    assert_eq!(output.status.code(), Some(3), "stderr: {stderr}");
}

/// GAF-923: an empty selection while history signals are unavailable runs every runner.
#[cfg(unix)]
#[test]
fn affected_with_an_empty_degraded_selection_runs_everything() {
    let dir = two_packages(0);
    std::fs::write(dir.path().join("pkg-a").join("untested.py"), "def g(): pass\n").unwrap();
    let (output, ran) = run_affected(dir.path(), &["pkg-a/untested.py"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stderr.contains("[gaffer] --affected: running everything: no affected tests found"), "stderr: {stderr}");
    assert_eq!(ran, ["/pkg-a --junitxml=.gaffer/reports/gaffer-pytest.xml", "/pkg-b --junitxml=.gaffer/reports/gaffer-pytest.xml"], "stderr: {stderr}");
    let listed = stderr.find("[gaffer] --affected will run in pkg-a: mkdir -p .gaffer/reports && pytest --junitxml=.gaffer/reports/gaffer-pytest.xml\n[gaffer] --affected will run in pkg-b: mkdir -p .gaffer/reports && pytest --junitxml=.gaffer/reports/gaffer-pytest.xml\n");
    assert!(listed.is_some_and(|at| at < stderr.find("--affected (1/2)").unwrap()), "GAF-1068 lists the commands first; stderr: {stderr}");
}

/// GAF-923: in mode `all`, the trailing command is the one command, run from the root.
#[cfg(unix)]
#[test]
fn affected_runs_the_trailing_command_when_it_runs_everything() {
    let dir = two_packages(0);
    let (output, ran) = run_affected(dir.path(), &["pkg-a/pkg_a.py", "uv.lock"], &["pytest", "-x"]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stderr.contains("[gaffer] --affected: running everything: uv.lock changed"), "stderr: {stderr}");
    assert_eq!(ran, [" -x"], "stderr: {stderr}");
    assert!(stderr.contains("[gaffer] --affected will run in .: pytest -x\n"), "GAF-1068; stderr: {stderr}");
    // GAF-1089: the trailing command names no framework, so the report's is stored, as without --affected.
    let db = gaffer_core::db::Database::open(&dir.path().join(".gaffer").join("data.db")).unwrap();
    assert_eq!(db.get_recent_runs(1).unwrap()[0].framework, "junit");
}

/// `git` in `dir` with the hook's `GIT_*` variables removed, so it never touches the real repo.
#[cfg(unix)]
fn git_in(dir: &std::path::Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("GIT_")) {
        cmd.env_remove(key);
    }
    let out = cmd
        .args(["-c", "init.defaultBranch=main", "-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// GAF-1062: `--dry-run` with no `--files` diffs against the default branch, prints what
/// `gaffer affected-tests` prints, runs nothing and creates no run in the local store.
#[cfg(unix)]
#[test]
fn affected_dry_run_prints_the_selection_and_runs_nothing() {
    let dir = two_packages(0);
    let root = dir.path().canonicalize().unwrap();
    git_in(&root, &["init", "-q"]);
    git_in(&root, &["add", "."]);
    git_in(&root, &["commit", "-q", "-m", "first"]);
    git_in(&root, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(root.join("pkg-a").join("pkg_a.py"), "def f(): return 1\n").unwrap();

    let path = format!("{}:{}", root.join("bin").display(), std::env::var("PATH").unwrap_or_default());
    let mut cmd = gaffer();
    for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("GIT_") || key.starts_with("GAFFER_")) {
        cmd.env_remove(key);
    }
    let output = cmd
        .current_dir(&root)
        .env("XDG_CONFIG_HOME", &root)
        .env("GAFFER_TEST_LOG", root.join("cwd.log"))
        .env("PATH", path)
        .args(["test", "--format", "json", "--no-cache", "--affected", "--dry-run"])
        .output()
        .expect("failed to spawn gaffer");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}); stderr: {stderr}"));
    assert_eq!(json["selection"]["mode"], "selected", "stderr: {stderr}");
    assert_eq!(json["selection"]["base"], "main");
    assert_eq!(json["selection"]["changed_files"], 1);
    assert_eq!(json["affected"][0]["test_file"], "pkg-a/test_pkg_a.py");
    let standalone = gaffer_in(&root, &["affected-tests", "--no-cache"]);
    assert_eq!(output.stdout, standalone.stdout, "dry-run prints what affected-tests prints");
    assert!(!root.join("cwd.log").exists(), "the runner ran");
    assert!(!root.join(".git/gaffer").exists() && !root.join(".gaffer/data.db").exists(), "a store was created");
}

/// A git repo on `feature` with `src/math.ts` changed: `tests/math.test.ts` imports it, and
/// `package.json`, `vitest.config.ts` and `pnpm-lock.yaml` sit at the root.
#[cfg(unix)]
fn vitest_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("package.json"), "{\"name\":\"m\"}\n").unwrap();
    std::fs::write(root.join("vitest.config.ts"), "export default {}\n").unwrap();
    std::fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
    std::fs::write(root.join("src/math.ts"), "export const add = (a: number, b: number) => a + b;\n").unwrap();
    std::fs::write(root.join("tests/math.test.ts"), "import { add } from '../src/math';\n").unwrap();
    git_in(&root, &["init", "-q"]);
    git_in(&root, &["add", "."]);
    git_in(&root, &["commit", "-q", "-m", "first"]);
    git_in(&root, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(root.join("src/math.ts"), "export const add = (a: number, b: number) => a + b;\nexport const one = 1;\n").unwrap();
    (dir, root)
}

#[cfg(unix)]
fn affected_json(dir: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let output = gaffer_in(dir, &[&["affected-tests", "--no-cache", "--format", "json"][..], args].concat());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}); stderr: {stderr}"))
}

/// GAF-1069: from a subfolder, the changes, graph and runners come from the git toplevel.
#[cfg(unix)]
#[test]
fn affected_tests_from_a_subfolder_selects_what_the_root_selects() {
    let (_dir, root) = vitest_repo();
    let at_root = affected_json(&root, &[]);
    let in_tests = affected_json(&root.join("tests"), &[]);
    assert_eq!(at_root["affected"][0]["test_file"], "tests/math.test.ts");
    assert_eq!(at_root["commands"][0]["argv"], serde_json::json!(["pnpm", "vitest", "run", "tests/math.test.ts", "--reporter=default", "--reporter=json", "--outputFile.json=.gaffer/reports/gaffer-vitest.json"]));
    for key in ["affected", "commands", "selection"] {
        assert_eq!(in_tests[key], at_root[key], "{key}");
    }

    let given = affected_json(&root.join("tests"), &["--files", "../src/math.ts"]);
    assert_eq!(given["selection"]["mode"], "selected");
    assert_eq!(given["commands"], at_root["commands"]);
}

/// GAF-1064: `--no-cache` is accepted and changes nothing, and no graph cache is written.
#[cfg(unix)]
#[test]
fn no_cache_is_accepted_and_ignored() {
    let (_dir, root) = vitest_repo();
    let json = |args: &[&str]| -> serde_json::Value {
        serde_json::from_slice(&gaffer_in(&root, args).stdout).expect("JSON")
    };
    let with_flag = json(&["affected-tests", "--no-cache", "--format", "json"]);
    let without = json(&["affected-tests", "--format", "json"]);

    assert_eq!(with_flag, without);
    assert_eq!(with_flag["selection"]["mode"], "selected");
    assert!(!root.join(".gaffer/graph.db").exists());
}

/// GAF-1069: in mode `all`, the command after `--` runs in the folder gaffer was started in.
#[cfg(unix)]
#[test]
fn affected_runs_the_trailing_command_in_the_start_folder() {
    let dir = two_packages(0);
    let root = dir.path().canonicalize().unwrap();
    git_in(&root, &["init", "-q"]);
    let (output, ran) = run_affected_in(&root, "pkg-a", &["../uv.lock"], &["pytest", "-x"]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(stderr.contains("[gaffer] --affected: running everything: uv.lock changed"), "stderr: {stderr}");
    assert_eq!(ran, ["/pkg-a -x"], "stderr: {stderr}");
}

/// GAF-1132: the command after `--` still runs alone, and stderr names the example test it may not run.
#[cfg(unix)]
#[test]
fn affected_names_the_example_test_the_trailing_command_may_not_run() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("examples/shop")).unwrap();
    for f in ["vitest.config.ts", "examples/shop/vitest.config.ts", "examples/shop/a.ts", "examples/shop/z.test.ts"] {
        std::fs::write(dir.path().join(f), "").unwrap();
    }
    let (output, _) = run_affected(dir.path(), &["examples/shop/a.ts"], &["true"]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(stderr.contains("`true` may not run these selected test files: examples/shop/z.test.ts."), "stderr: {stderr}");
    assert!(stderr.contains("--affected (1/1) in .: true"), "stderr: {stderr}");
}

/// GAF-1069: mode `all` with no runner and no command exits 1 and names the fix.
#[test]
fn affected_with_nothing_to_run_everything_asks_for_the_command() {
    let dir = tempfile::TempDir::new().unwrap();
    for f in ["src/a.ts", "src/a.test.ts"] {
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join(f), "").unwrap();
    }
    let output = gaffer_in(dir.path(), &["test", "--no-cache", "--affected", "--files", "src/a.ts"]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("running everything: no test runner found for src/a.test.ts"), "stderr: {stderr}");
    assert!(stderr.contains("pass the full test command after `--`"), "stderr: {stderr}");
}

/// GAF-1068: with no command given, running everything skips fixture and example folders and
/// names them on stderr.
#[test]
fn run_everything_skips_fixture_and_example_folders() {
    let dir = tempfile::TempDir::new().unwrap();
    for pkg in [".", "examples/demo", "tests/fixtures/app"] {
        std::fs::create_dir_all(dir.path().join(pkg)).unwrap();
        std::fs::write(dir.path().join(pkg).join("package.json"), "{}\n").unwrap();
        std::fs::write(dir.path().join(pkg).join("vitest.config.ts"), "export default {}\n").unwrap();
    }
    std::fs::write(dir.path().join("pnpm-lock.yaml"), "").unwrap();
    let output = gaffer_in(dir.path(), &["affected-tests", "--files", "pnpm-lock.yaml", "--format", "json"]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}); stderr: {stderr}"));
    assert_eq!(json["selection"]["mode"], "all");
    let cwds: Vec<&str> = json["commands"].as_array().unwrap().iter().map(|c| c["cwd"].as_str().unwrap()).collect();
    assert_eq!(cwds, ["."], "stderr: {stderr}");
    assert!(
        stderr.contains("[gaffer] running everything skips fixture, example and submodule folders: examples/demo, tests/fixtures/app\n"),
        "stderr: {stderr}"
    );
}

/// GAF-1077: a selected `cargo test` that fails and writes no report is reported as a run of the
/// selected tests with no readable results, and is not counted as a run that delivered no data.
#[cfg(unix)]
#[test]
fn a_failed_selected_run_with_no_report_shows_the_command_and_names_the_setup() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (file, body) in [
        ("Cargo.toml", "[package]\nname = \"a\"\n"),
        ("src/lib.rs", "pub fn f() {}\n"),
        ("tests/smoke.rs", "#[test]\nfn smoke() {}\n"),
        (".config/nextest.toml", "[profile.ci.junit]\npath = \"junit.xml\"\n"),
        ("bin/cargo", "#!/bin/sh\nexit 1\n"),
    ] {
        std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        std::fs::write(root.join(file), body).unwrap();
    }
    std::fs::set_permissions(root.join("bin/cargo"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cmd = gaffer();
    for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("GIT_") || key.starts_with("GAFFER_")) {
        cmd.env_remove(key);
    }
    let output = cmd
        .current_dir(&root)
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env("XDG_CONFIG_HOME", &root)
        .env("PATH", format!("{}:{}", root.join("bin").display(), std::env::var("PATH").unwrap_or_default()))
        .args(["test", "--no-cache", "--data-dir"])
        .arg(&root)
        .args(["--affected", "--files", "tests/smoke.rs"])
        .output()
        .expect("failed to spawn gaffer");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("in .: cargo test --test smoke"), "stderr: {stderr}");
    assert!(stderr.contains("the command failed (exit code 1) and wrote no report gaffer could find."), "stderr: {stderr}");
    assert!(stderr.contains("Command: in .: cargo test --test smoke"), "stderr: {stderr}");
    assert!(!stderr.contains("the tests ran"), "stderr: {stderr}");
    assert!(stderr.contains("Rust: install cargo-nextest; --affected then runs cargo nextest run --profile ci."), "stderr: {stderr}");
    assert!(!stderr.contains("before any test ran"), "stderr: {stderr}");
    assert!(!stderr.contains("No report files found"), "stderr: {stderr}");
    let db = gaffer_core::db::Database::open(&root.join(".gaffer").join("data.db")).unwrap();
    assert_eq!(db.count_zero_test_runs_since("2000-01-01T00:00:00Z").unwrap(), 0);
}

/// GAF-1077: two commands that write the same report path, as nextest does in a Cargo
/// workspace, each have their report read before the next one overwrites it.
#[cfg(unix)]
#[test]
fn commands_that_share_a_report_path_each_have_their_tests_read() {
    use std::os::unix::fs::PermissionsExt;
    let dir = two_packages(0);
    let root = dir.path().canonicalize().unwrap();
    let shared = r#"#!/bin/sh
echo "$(pwd -P) $*" >> "$GAFFER_TEST_LOG"
name=$(basename "$PWD")
mkdir -p ../test-results
printf '<?xml version="1.0"?><testsuite name="%s" tests="1"><testcase name="t_%s" classname="%s" time="0.1"/></testsuite>' "$name" "$name" "$name" > ../test-results/junit.xml
"#;
    std::fs::write(root.join("bin/pytest"), shared).unwrap();
    std::fs::set_permissions(root.join("bin/pytest"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let (output, ran) = run_affected(&root, &["pkg-a/pkg_a.py", "pkg-b/pkg_b.py"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(ran.len(), 2, "stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}); stderr: {stderr}"));
    assert_eq!(json["summary"]["total"].as_i64(), Some(2), "stderr: {stderr}");
}

/// A stand-in `pytest` for GAF-1095: in `pkg-a` it writes the report its `--junitxml` names and
/// the one its config would (`test-results/junit.xml`); in `pkg-b` it writes no report.
#[cfg(unix)]
const PYTEST_CONFIG_REPORTER: &str = r#"#!/bin/sh
echo "$(pwd -P) $*" >> "$GAFFER_TEST_LOG"
name=$(basename "$PWD")
[ "$name" = pkg-b ] && exit 0
report='<?xml version="1.0"?><testsuite name="a" tests="1"><testcase name="t_a" classname="a" time="0.1"/></testsuite>'
mkdir -p test-results && printf '%s' "$report" > test-results/junit.xml
for arg; do case "$arg" in --junitxml=*) f=${arg#--junitxml=}; mkdir -p "$(dirname "$f")"; printf '%s' "$report" > "$f";; esac; done
"#;

/// GAF-1095: a command that writes gaffer's report and the one its config sets has its tests
/// read once, and a command that wrote no report is named, with its results called missing.
#[cfg(unix)]
#[test]
fn a_config_reporter_is_not_read_twice_and_a_command_without_a_report_is_named() {
    use std::os::unix::fs::PermissionsExt;
    let dir = two_packages(0);
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("bin/pytest"), PYTEST_CONFIG_REPORTER).unwrap();
    std::fs::set_permissions(root.join("bin/pytest"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let (output, ran) = run_affected(&root, &["pkg-a/pkg_a.py", "pkg-b/pkg_b.py"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(ran.len(), 2, "stderr: {stderr}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}); stderr: {stderr}"));
    assert_eq!(json["summary"]["total"].as_i64(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("[gaffer] Warning: pytest in pkg-b ran but wrote no report gaffer reads"), "stderr: {stderr}");
    assert!(stderr.contains("These counts are missing the results of pytest in pkg-b"), "stderr: {stderr}");
}

/// GAF-1082 AC9: an untracked report file gaffer reads is not a reason to run everything.
#[cfg(unix)]
#[test]
fn an_untracked_report_does_not_make_the_run_select_everything() {
    let (_dir, root) = vitest_repo();
    std::fs::write(root.join("jest-results.json"), "{}").unwrap();
    std::fs::create_dir_all(root.join("build/test-results/test")).unwrap();
    std::fs::write(root.join("build/test-results/test/TEST-s.xml"), "<testsuite/>").unwrap();
    let json = affected_json(&root, &[]);
    assert_eq!(json["selection"]["mode"], "selected", "{json}");
}
