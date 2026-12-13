//! `gaffer affected-tests --files <paths>` — map changed source files to relevant test specs.

use std::path::Path;

use anyhow::Result;
use gaffer_core::affected::{self, NoHistoryProvider};
use gaffer_core::types::{AffectedTestsResult, AffectedTestsSignalCoverage};

use crate::framework;
use crate::OutputFormat;

/// Most affected tests listed in the output. Past it, `run_command` runs the
/// whole suite: hundreds of spec paths would not fit a shell command line.
pub(crate) const RESULT_CAP: usize = 100;

/// Compute affected tests + run command without printing.
///
/// Used by the standalone CLI command. For the integrated `gaffer test --affected`
/// path, use [`compute_with_argv`] instead: it returns the same result plus the
/// pre-tokenized argv so the spawn path doesn't have to round-trip through a
/// shell.
///
/// When `graph` is true, the import-graph strategy runs. By default the
/// graph is persisted at `<project>/.gaffer/graph.db` and incrementally
/// updated on subsequent calls (~10–50× faster than rebuilding from
/// scratch). Setting `no_cache` to true forces an in-memory build —
/// useful for ephemeral CI runs or read-only filesystems where writing
/// to `.gaffer/` is undesirable. Cache failures (corrupt DB, permission
/// denied) automatically degrade to in-memory with a stderr warning;
/// the user always gets a result.
///
/// History-derived signals (coverage_history, failure_history) require a
/// `HistorySignalProvider`. The CLI currently threads `NoHistoryProvider`,
/// which reports both signals as unavailable; callers (and agents) read
/// `signals.unavailable` to tell whether the run was degraded.
pub fn compute(
    project_root: &Path,
    files: &[String],
    graph: bool,
    no_cache: bool,
) -> AffectedTestsResult {
    compute_with_argv(project_root, files, graph, no_cache).0
}

/// Like [`compute`] but also returns the argv form of the `run_command`.
/// The argv is `Some` whenever `result.run_command` is `Some` and references
/// the same affected tests; integrated callers should spawn argv directly
/// rather than parsing the string back into tokens through a shell.
pub fn compute_with_argv(
    project_root: &Path,
    files: &[String],
    graph: bool,
    no_cache: bool,
) -> (AffectedTestsResult, Option<Vec<String>>) {
    let (mut affected, signals) = if graph {
        run_graph_strategy(project_root, files, no_cache)
    } else {
        run_heuristic_strategy(project_root, files)
    };

    let total_matches = affected.len();
    let truncated = total_matches > RESULT_CAP;
    let frameworks = framework::detect_frameworks(project_root);
    let (argv, framework_name) = build_run_argv(project_root, &frameworks, &affected, truncated);
    let run_command = argv.as_ref().map(|a| a.join(" "));
    affected.truncate(RESULT_CAP);

    let result = AffectedTestsResult {
        affected,
        run_command,
        framework: framework_name,
        signals,
        truncated,
        total_matches,
    };
    (result, argv)
}

/// Run the affected-tests command: compute results, print JSON / human / cmd-only.
///
/// `print_cmd` short-circuits all other output: stdout gets the bare `run_command`
/// string when one is available, and the process exits 1 when no command is
/// available so `gaffer test -- $(gaffer affected-tests --files X --print-cmd)`
/// naturally fails fast rather than spawning gaffer-test with an empty wrapped
/// command.
pub fn run(
    project_root: &Path,
    files: &[String],
    format: &OutputFormat,
    graph: bool,
    no_cache: bool,
    print_cmd: bool,
) -> Result<i32> {
    let result = compute(project_root, files, graph, no_cache);

    if print_cmd {
        match &result.run_command {
            Some(cmd) => {
                println!("{}", cmd);
                return Ok(0);
            }
            None => {
                if result.signals.unavailable.is_empty() {
                    eprintln!("[gaffer] No affected tests for the given files.");
                } else {
                    eprintln!(
                        "[gaffer] No affected tests, but signals were unavailable: {}. \
                         Consider escalating scope.",
                        result.signals.unavailable.join(", ")
                    );
                }
                return Ok(1);
            }
        }
    }

    match format {
        OutputFormat::Json => {
            let json = serde_json::to_string_pretty(&result)?;
            println!("{}", json);
        }
        OutputFormat::Human => {
            print_human(&result);
        }
    }

    Ok(0)
}

/// Heuristic mode: naming + proximity, no graph build. Wraps the legacy
/// `find_affected_tests` so we can tack on the history-mode signal
/// coverage uniformly.
fn run_heuristic_strategy(
    project_root: &Path,
    files: &[String],
) -> (Vec<gaffer_core::types::AffectedTest>, AffectedTestsSignalCoverage) {
    let affected = affected::find_affected_tests(project_root, files);
    let signals = AffectedTestsSignalCoverage {
        attempted: vec!["naming_convention".into(), "directory_proximity".into()],
        unavailable: vec!["import_graph".into(), "coverage_history".into(), "failure_history".into()],
    };
    (affected, signals)
}

/// Run the graph strategy with cache-first / in-memory fallback. Cache
/// errors are non-fatal: we log to stderr and rebuild from scratch.
/// Threads `NoHistoryProvider` through `find_affected_tests_with_history`
/// so the JSON output carries `signals.unavailable: [coverage_history,
/// failure_history]` — telling agent callers explicitly that the run is
/// in graph-only / degraded mode.
fn run_graph_strategy(
    project_root: &Path,
    files: &[String],
    no_cache: bool,
) -> (Vec<gaffer_core::types::AffectedTest>, AffectedTestsSignalCoverage) {
    if no_cache {
        return run_graph_in_memory(project_root, files);
    }
    let cache_db = project_root.join(".gaffer").join("graph.db");
    match affected::find_affected_tests_with_graph_cached(project_root, files, &cache_db) {
        Ok(affected) => {
            // The cached entry point returns only `affected`; reconstruct the matching
            // signal coverage here so JSON consumers see a consistent shape across
            // graph-cached, graph-rebuilt, and heuristic-only paths.
            let signals = AffectedTestsSignalCoverage {
                attempted: vec![
                    "naming_convention".into(),
                    "directory_proximity".into(),
                    "import_graph".into(),
                ],
                unavailable: vec!["coverage_history".into(), "failure_history".into()],
            };
            (affected, signals)
        }
        Err(e) => {
            eprintln!(
                "[gaffer] graph cache unavailable ({}); falling back to in-memory build. \
                 Pass --no-cache to silence this warning.",
                e
            );
            run_graph_in_memory(project_root, files)
        }
    }
}

/// In-memory graph build via the history-aware entry point. `NoHistoryProvider`
/// marks `coverage_history` / `failure_history` as unavailable, which is what
/// the CLI wants today (no Gaffer connection threaded through).
fn run_graph_in_memory(
    project_root: &Path,
    files: &[String],
) -> (Vec<gaffer_core::types::AffectedTest>, AffectedTestsSignalCoverage) {
    let run = affected::find_affected_tests_with_history(
        project_root,
        files,
        &NoHistoryProvider,
        /* use_graph */ true,
    );
    (run.affected, run.signals)
}

/// Build the argv (program + args, one element per token) for the detected framework
/// and affected test files. Used by both the JSON-formatted `run_command` string
/// (for display / external consumers) and the integrated `gaffer test --affected`
/// spawn path (no shell parsing, so paths with spaces or shell metacharacters are
/// passed through verbatim). With `whole_suite`, the argv names no files and
/// runs every test the framework finds.
pub(crate) fn build_run_argv(
    project_root: &Path,
    frameworks: &[framework::Framework],
    affected: &[gaffer_core::types::AffectedTest],
    whole_suite: bool,
) -> (Option<Vec<String>>, Option<String>) {
    if affected.is_empty() || frameworks.is_empty() {
        return (None, frameworks.first().map(|f| f.to_string()));
    }

    let fw = &frameworks[0];
    let pkg_mgr = affected::detect_package_manager(project_root).to_string();

    let (mut argv, name): (Vec<String>, &str) = match fw {
        framework::Framework::Vitest(_) => (vec![pkg_mgr, "vitest".into()], "vitest"),
        framework::Framework::Playwright(_) => {
            (vec![pkg_mgr, "playwright".into(), "test".into()], "playwright")
        }
        framework::Framework::Jest(_) => (vec![pkg_mgr, "jest".into()], "jest"),
        framework::Framework::Mocha(_) => (vec![pkg_mgr, "mocha".into()], "mocha"),
        framework::Framework::Pytest(_) => (vec!["pytest".into()], "pytest"),
        framework::Framework::Go => (vec!["go".into(), "test".into()], "go"),
        framework::Framework::Rspec => (vec!["rspec".into()], "rspec"),
        framework::Framework::DotNet(_) => (vec!["dotnet".into(), "test".into()], "dotnet"),
        framework::Framework::CargoTest => (vec!["cargo".into(), "test".into()], "cargo"),
        framework::Framework::PHPUnit(_) => (vec!["phpunit".into()], "phpunit"),
    };

    if whole_suite {
        if let framework::Framework::Go = fw {
            argv.push("./...".into());
        }
    } else {
        let files = affected
            .iter()
            .map(|a| relative(project_root, &a.test_file));
        match fw {
            framework::Framework::Go => argv.extend(go_packages(files)),
            framework::Framework::CargoTest => argv.extend(cargo_test_targets(project_root, files)),
            framework::Framework::DotNet(_) => argv.extend(dotnet_project(project_root, files)),
            _ => argv.extend(affected.iter().map(|a| a.test_file.clone())),
        }
    }
    (Some(argv), Some(name.to_string()))
}

fn relative<'a>(project_root: &Path, file: &'a str) -> &'a Path {
    let path = Path::new(file);
    path.strip_prefix(project_root).unwrap_or(path)
}

/// `go test` takes packages: each test file's directory as `./<dir>`, deduplicated.
fn go_packages<'a>(files: impl Iterator<Item = &'a Path>) -> Vec<String> {
    let mut pkgs: Vec<String> = Vec::new();
    for file in files {
        let dir = file.parent().unwrap_or(Path::new(""));
        let pkg = if dir.as_os_str().is_empty() {
            ".".to_string()
        } else {
            format!("./{}", dir.display())
        };
        if !pkgs.contains(&pkg) {
            pkgs.push(pkg);
        }
    }
    pkgs
}

/// `--test <stem>` per integration-test target (`<crate root>/tests/<stem>.rs`). Empty,
/// so the whole suite runs, when any file is a unit test or a nested `tests/` module.
fn cargo_test_targets<'a>(
    project_root: &Path,
    files: impl Iterator<Item = &'a Path>,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    for file in files {
        let in_tests_dir = file.parent().is_some_and(|tests| {
            tests.file_name().is_some_and(|d| d == "tests")
                && tests
                    .parent()
                    .is_some_and(|krate| project_root.join(krate).join("Cargo.toml").is_file())
        });
        let stem = match file.file_stem() {
            Some(stem) if in_tests_dir && file.extension().is_some_and(|e| e == "rs") => {
                stem.to_string_lossy().into_owned()
            }
            _ => return Vec::new(),
        };
        if !args.contains(&stem) {
            args.extend(["--test".to_string(), stem]);
        }
    }
    args
}

/// The one test project (nearest directory with a `*.csproj`) holding every file.
/// Empty, so the whole suite runs, when the files span projects or have none.
fn dotnet_project<'a>(project_root: &Path, files: impl Iterator<Item = &'a Path>) -> Vec<String> {
    let has_csproj = |dir: &Path| {
        std::fs::read_dir(project_root.join(dir)).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "csproj"))
        })
    };
    let mut project: Option<&Path> = None;
    for file in files {
        let found = file
            .parent()
            .and_then(|dir| dir.ancestors().find(|d| has_csproj(d)));
        match (found, project) {
            (None, _) => return Vec::new(),
            (Some(dir), Some(seen)) if dir != seen => return Vec::new(),
            (Some(dir), _) => project = Some(dir),
        }
    }
    project
        .map(|dir| {
            if dir.as_os_str().is_empty() {
                ".".into()
            } else {
                dir.display().to_string()
            }
        })
        .into_iter()
        .collect()
}

fn print_human(result: &AffectedTestsResult) {
    if result.affected.is_empty() {
        eprintln!("No affected test files found.");
        return;
    }

    eprintln!("Affected tests: {} files", result.total_matches);
    eprintln!();

    for test in &result.affected {
        eprintln!(
            "  {:.0}%  {}  ({})",
            test.confidence * 100.0,
            test.test_file,
            test.strategy,
        );
    }

    if result.truncated {
        let run_note = if result.run_command.is_some() { "; Run covers the whole suite" } else { "" };
        eprintln!(
            "  ... and {} more not listed ({} total){}.",
            result.total_matches - result.affected.len(),
            result.total_matches,
            run_note,
        );
    }

    if let Some(cmd) = &result.run_command {
        eprintln!();
        eprintln!("Run: {}", cmd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn past_the_cap_reports_truncation_and_suggests_the_whole_suite() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("vitest.config.ts"), "").unwrap();
        fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(root.join("src/util.ts"), "export const x = 1;").unwrap();
        for i in 0..120 {
            fs::write(
                root.join(format!("tests/t{i}.test.ts")),
                "import { x } from '../src/util';\ntest('x', () => {});",
            )
            .unwrap();
        }

        let (result, argv) =
            compute_with_argv(root, &["src/util.ts".to_string()], true, true);

        assert!(result.truncated);
        assert_eq!(result.total_matches, 120);
        assert_eq!(result.affected.len(), RESULT_CAP);
        assert_eq!(result.run_command.as_deref(), Some("pnpm vitest"));
        assert_eq!(argv, Some(vec!["pnpm".to_string(), "vitest".to_string()]));
    }

    #[test]
    fn under_the_cap_lists_every_file_in_run_command() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("vitest.config.ts"), "").unwrap();
        fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/auth.ts"), "").unwrap();
        fs::write(root.join("src/auth.test.ts"), "").unwrap();

        let result = compute(root, &["src/auth.ts".to_string()], false, true);

        assert!(!result.truncated);
        assert_eq!(result.total_matches, 1);
        assert_eq!(
            result.run_command.as_deref(),
            Some("pnpm vitest src/auth.test.ts")
        );
    }

    fn tests_for(files: &[&str]) -> Vec<gaffer_core::types::AffectedTest> {
        files
            .iter()
            .map(|f| gaffer_core::types::AffectedTest {
                test_file: (*f).to_string(),
                confidence: 1.0,
                strategy: "test".into(),
                source_file: (*f).to_string(),
                signals: vec![],
            })
            .collect()
    }

    fn argv_for(root: &Path, fw: framework::Framework, files: &[&str]) -> Vec<String> {
        build_run_argv(root, &[fw], &tests_for(files), false)
            .0
            .unwrap()
    }

    #[test]
    fn go_runs_the_affected_packages() {
        let dir = tempfile::tempdir().unwrap();
        let argv = argv_for(
            dir.path(),
            framework::Framework::Go,
            &[
                "pkg/a/x_test.go",
                "pkg/a/y_test.go",
                "root_test.go",
                "cmd/b_test.go",
            ],
        );
        assert_eq!(argv, ["go", "test", "./pkg/a", ".", "./cmd"]);
    }

    #[test]
    fn cargo_runs_each_integration_test_target() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("packages/cli")).unwrap();
        fs::write(dir.path().join("packages/cli/Cargo.toml"), "").unwrap();
        fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        let argv = argv_for(
            dir.path(),
            framework::Framework::CargoTest,
            &[
                "packages/cli/tests/integration_affected.rs",
                "tests/smoke.rs",
                "tests/smoke.rs",
            ],
        );
        assert_eq!(
            argv,
            [
                "cargo",
                "test",
                "--test",
                "integration_affected",
                "--test",
                "smoke"
            ]
        );
    }

    #[test]
    fn cargo_runs_the_whole_suite_for_inline_or_nested_tests() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        for files in [
            &["tests/smoke.rs", "src/lib.rs"][..],
            &["tests/helpers/mod.rs"][..],
            &["src/foo/tests/bar.rs"][..],
        ] {
            let argv = argv_for(dir.path(), framework::Framework::CargoTest, files);
            assert_eq!(argv, ["cargo", "test"]);
        }
    }

    #[test]
    fn dotnet_runs_the_one_test_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("tests/Api.Tests/Auth")).unwrap();
        fs::write(root.join("tests/Api.Tests/Api.Tests.csproj"), "").unwrap();
        let fw = framework::Framework::DotNet(root.join("tests/Api.Tests/Api.Tests.csproj"));
        let argv = argv_for(
            root,
            fw,
            &[
                "tests/Api.Tests/Auth/LoginTests.cs",
                "tests/Api.Tests/UserTests.cs",
            ],
        );
        assert_eq!(argv, ["dotnet", "test", "tests/Api.Tests"]);
    }

    #[test]
    fn dotnet_runs_the_whole_suite_across_projects_or_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for p in ["A.Tests", "B.Tests"] {
            fs::create_dir_all(root.join(p)).unwrap();
            fs::write(root.join(format!("{p}/{p}.csproj")), "").unwrap();
        }
        fs::create_dir_all(root.join("loose")).unwrap();
        let fw = || framework::Framework::DotNet(root.join("A.Tests/A.Tests.csproj"));
        for files in [&["A.Tests/X.cs", "B.Tests/Y.cs"][..], &["loose/Z.cs"][..]] {
            assert_eq!(argv_for(root, fw(), files), ["dotnet", "test"]);
        }
    }
}
