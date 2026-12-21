//! `gaffer affected-tests --files <paths>` — map changed source files to relevant test specs.

use std::path::{Path, PathBuf};

use anyhow::Result;
use gaffer_core::affected::{self, NoHistoryProvider};
use gaffer_core::types::{
    AffectedCommand, AffectedSelection, AffectedTest, AffectedTestSignal, AffectedTestsResult,
    AffectedTestsSignalCoverage, FallbackReason, SelectionMode,
};

use crate::framework;
use crate::git;
use crate::OutputFormat;

/// Most affected tests listed in the output. Past it, `run_command` runs the
/// whole suite: hundreds of spec paths would not fit a shell command line.
pub(crate) const RESULT_CAP: usize = 100;

/// Compute affected tests + run command without printing.
///
/// Used by the standalone CLI command and by `gaffer test --affected`, which spawns
/// each entry of `commands` by its pre-tokenized `argv`, with no shell in between.
///
/// When `graph` is true, the import-graph strategy runs, built in memory on every call.
///
/// History-derived signals (coverage_history, failure_history) require a
/// `HistorySignalProvider`. The CLI currently threads `NoHistoryProvider`,
/// which reports both signals as unavailable; callers (and agents) read
/// `signals.unavailable` to tell whether the run was degraded.
///
/// This is the one place that decides what runs: `selection.mode` is `all` when a
/// run-everything trigger applies (see [`trigger`]), `none` when nothing is affected and
/// no signal was unavailable, and `selected` otherwise. In mode `all`, `run_all` (the
/// trailing `-- <cmd>` of `gaffer test --affected`) is the one command when not empty.
pub fn compute(
    project_root: &Path,
    changes: &Changes,
    graph: bool,
    run_all: &[String],
) -> AffectedTestsResult {
    let changed = changed_set(project_root, &changes.files);
    let (found, signals) = if changed.is_empty() {
        (Vec::new(), AffectedTestsSignalCoverage::default())
    } else if graph {
        run_graph_strategy(project_root, &changed)
    } else {
        run_heuristic_strategy(project_root, &changed)
    };
    let submodules = submodule_paths(project_root);
    // A changed file that holds its own tests selects itself even in a skipped folder, as a changed test file does.
    let found = found
        .into_iter()
        .filter(|t| changed.contains(&t.test_file) || !skipped_in_fallback(dir_of(&t.test_file), &submodules))
        .collect();
    let mut affected = with_changed_tests(found, &changed);

    let total_matches = affected.len();
    let degraded = !signals.unavailable.is_empty();
    let fallback = trigger(project_root, &changed, total_matches, degraded, changes.base_unavailable)
        .or_else(|| no_runner(project_root, &affected));
    let (mode, commands) = match fallback {
        Some(_) => (SelectionMode::All, run_all_commands(project_root, &changes.cwd, run_all)),
        None if total_matches == 0 => (SelectionMode::None, Vec::new()),
        None => (SelectionMode::Selected, build_commands(project_root, &affected, false)),
    };
    let (run_command, framework_name) = top_level(project_root, &commands);
    let no_runner: Vec<String> = if mode == SelectionMode::All && run_all.is_empty() {
        affected
            .iter()
            .filter(|t| framework::runner_for(project_root, relative(project_root, &t.test_file)).is_none())
            .map(|t| t.test_file.clone())
            .collect()
    } else {
        Vec::new()
    };
    // A test no runner runs is named in `no_runner` alone, not counted as selected.
    affected.retain(|t| !no_runner.contains(&t.test_file));
    let total_matches = affected.len();
    affected.truncate(RESULT_CAP);
    let (fallback_reason, fallback_file) = fallback.unzip();

    AffectedTestsResult {
        selection: AffectedSelection {
            mode,
            selected: affected.len(),
            total: total_matches,
            degraded,
            fallback_reason,
            fallback_file: fallback_file.flatten(),
            base: changes.base.clone(),
            changed_files: changes.files.len(),
            no_runner,
        },
        affected,
        run_command,
        framework: framework_name,
        signals,
        truncated: total_matches > RESULT_CAP,
        total_matches,
        commands,
    }
}

/// The changed files `compute` selects from, relative to the root, and the base they came from.
#[derive(Debug, Default)]
pub struct Changes {
    pub files: Vec<String>,
    /// The folder the command was started in, relative to the root: the command after `--` runs there.
    pub cwd: PathBuf,
    /// `None` when the files were given with `--files`.
    pub base: Option<String>,
    /// The base could not be diffed against, so the changed files are unknown.
    pub base_unavailable: bool,
}

/// For a command started in `start` and working from `root` (see [`git::repo_root`]):
/// `files` when given, read relative to `start`, and then `--base` is ignored with a stderr
/// line. Otherwise the files changed against `base` (else the default branch), from git; when
/// the base can't be used, a stderr line names it and why, and `compute` runs everything.
pub fn changes(root: &Path, start: &Path, files: Vec<String>, base: Option<&str>) -> Changes {
    let cwd = start_in(root, start);
    if !files.is_empty() {
        if base.is_some() {
            eprintln!("[gaffer] --base is ignored: --files was given");
        }
        let files = files.iter().map(|f| rooted(&cwd, f)).collect();
        return Changes { files, cwd, ..Changes::default() };
    }
    match git::changed_files(root, base) {
        (base, Ok(files)) => Changes { files, cwd, base: Some(base), base_unavailable: false },
        (base, Err(why)) => {
            eprintln!("[gaffer] cannot compare against {base}: {why}");
            Changes { files: Vec::new(), cwd, base: Some(base), base_unavailable: true }
        }
    }
}

/// `start` relative to `root`; empty when it is the root or outside it.
fn start_in(root: &Path, start: &Path) -> PathBuf {
    let (Ok(root), Ok(start)) = (root.canonicalize(), start.canonicalize()) else {
        return PathBuf::new();
    };
    start.strip_prefix(&root).map(Path::to_path_buf).unwrap_or_default()
}

/// A relative `file` given in `cwd` as a root-relative, `/`-separated path, with `.` and `..`
/// resolved. An absolute file, or one that leaves the root, is returned as given.
fn rooted(cwd: &Path, file: &str) -> String {
    let file = file.replace('\\', "/");
    if Path::new(&file).is_absolute() {
        return file;
    }
    let mut parts: Vec<String> = Vec::new();
    for part in cwd.join(&file).components() {
        match part {
            std::path::Component::ParentDir => {
                if parts.pop().is_none() {
                    return file;
                }
            }
            std::path::Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            _ => {}
        }
    }
    parts.join("/")
}

/// Lockfiles and manifests: a change can alter what every test runs against.
const RUN_ALL_FILES: &[&str] = &[
    "pnpm-lock.yaml", "package-lock.json", "yarn.lock", "bun.lock", "bun.lockb", "Cargo.lock",
    "go.sum", "poetry.lock", "uv.lock", "package.json", "Cargo.toml", "go.mod", "pyproject.toml",
    "pytest.ini", "conftest.py",
];

/// Runner and compiler config file name prefixes (`vitest.config.ts`, `tsconfig.base.json`).
const RUN_ALL_PREFIXES: &[&str] = &["vitest.config.", "vitest.workspace.", "jest.config.", "playwright.config."];

/// Changed files that never affect a test, outside a [`TEST_DATA_DIRS`] folder.
const IGNORED_SUFFIXES: &[&str] = &[".md", ".mdx", ".txt"];

/// Folders whose `.md`, `.mdx` and `.txt` files a test may read (input, golden output, snapshots).
const TEST_DATA_DIRS: &[&str] = &[
    "testdata", "fixtures", "__fixtures__", "__snapshots__", "snapshots", "golden", "test", "tests", "__tests__",
];

/// Source extensions beyond those the import extractors handle.
const EXTRA_SOURCE_EXTENSIONS: &[&str] = &["vue"];

/// The input files relative to the project root, `/`-separated, minus ignored files.
fn changed_set(project_root: &Path, files: &[String]) -> Vec<String> {
    let root = project_root.to_string_lossy().replace('\\', "/");
    let mut changed: Vec<String> = Vec::new();
    for file in files {
        let file = file.replace('\\', "/");
        let rel = file.strip_prefix(&format!("{root}/")).unwrap_or(&file);
        let rel = rel.strip_prefix("./").unwrap_or(rel).to_string();
        if !is_ignored(&rel) && !changed.contains(&rel) {
            changed.push(rel);
        }
    }
    changed
}

/// The folder part of a `/`-separated path; empty for a file at the root.
fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `requirements*.txt` is a manifest, not an ignored text file, and a text file in a test or
/// test-data folder may be a test's input. `.gaffer/` holds gaffer's own cache and reports:
/// untracked where it is not gitignored, and never a reason to run everything.
fn is_ignored(path: &str) -> bool {
    if path.starts_with(".gaffer/") || path.contains("/.gaffer/") {
        return true;
    }
    let name = file_name(path).to_lowercase();
    let manifest = name.starts_with("requirements") && name.ends_with(".txt");
    let test_data = dir_of(path).split('/').any(|d| TEST_DATA_DIRS.contains(&d.to_lowercase().as_str()));
    IGNORED_SUFFIXES.iter().any(|s| name.ends_with(s)) && !manifest && !test_data
}

fn is_run_all_file(path: &str, source_extensions: &[&str]) -> bool {
    let name = file_name(path);
    let named = RUN_ALL_FILES.contains(&name)
        || RUN_ALL_PREFIXES.iter().any(|p| name.starts_with(p))
        || (name.starts_with("tsconfig") && name.ends_with(".json"))
        || (name.starts_with("requirements") && name.ends_with(".txt"));
    let is_source = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| source_extensions.contains(&e) || EXTRA_SOURCE_EXTENSIONS.contains(&e));
    named || (!is_source && !affected::is_test_file(path))
}

/// The first run-everything trigger that applies, with the file behind it.
fn trigger(
    project_root: &Path,
    changed: &[String],
    total: usize,
    degraded: bool,
    base_unavailable: bool,
) -> Option<(FallbackReason, Option<String>)> {
    if base_unavailable {
        return Some((FallbackReason::BaseUnavailable, None));
    }
    let source_extensions = gaffer_core::graph::source_extensions();
    if let Some(f) = changed.iter().find(|f| is_run_all_file(f, &source_extensions)) {
        return Some((FallbackReason::RunAllFile, Some(f.clone())));
    }
    if let Some(f) = changed.iter().find(|f| !project_root.join(f).exists()) {
        return Some((FallbackReason::DeletedFile, Some(f.clone())));
    }
    if total > RESULT_CAP {
        return Some((FallbackReason::Truncated, None));
    }
    (total == 0 && degraded).then_some((FallbackReason::EmptyDegraded, None))
}

/// The first selected test with no runner on the way up: selecting would drop it.
fn no_runner(project_root: &Path, affected: &[AffectedTest]) -> Option<(FallbackReason, Option<String>)> {
    affected
        .iter()
        .find(|t| framework::runner_for(project_root, relative(project_root, &t.test_file)).is_none())
        .map(|t| (FallbackReason::NoRunner, Some(t.test_file.clone())))
}

/// Changed test files first, each selected as itself, then the strategies' matches.
fn with_changed_tests(found: Vec<AffectedTest>, changed: &[String]) -> Vec<AffectedTest> {
    let mut affected: Vec<AffectedTest> = changed
        .iter()
        .filter(|f| affected::is_test_file(f))
        .map(|f| AffectedTest {
            test_file: f.clone(),
            confidence: 1.0,
            strategy: "changed_test".into(),
            source_file: f.clone(),
            signals: vec![AffectedTestSignal { strategy: "changed_test".into(), confidence: 1.0 }],
        })
        .collect();
    let changed_count = affected.len();
    for test in found {
        if !affected[..changed_count].iter().any(|t| t.test_file == test.test_file) {
            affected.push(test);
        }
    }
    affected
}

/// Mode `all`: `run_all` as one command in `cwd` (where the user started) when given, else
/// every runner of every directory the import graph walks, each naming no files, minus the
/// folders [`skipped_in_fallback`] names, which one stderr line lists.
fn run_all_commands(project_root: &Path, cwd: &Path, run_all: &[String]) -> Vec<AffectedCommand> {
    if !run_all.is_empty() {
        return vec![AffectedCommand {
            cwd: cwd_string(cwd),
            framework: String::new(),
            argv: run_all.to_vec(),
            run_command: shell_line(run_all),
        }];
    }
    let pkg_mgr = affected::detect_package_manager(project_root).to_string();
    let submodules = submodule_paths(project_root);
    let mut commands: Vec<AffectedCommand> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for dir in gaffer_core::graph::walk_dirs(project_root) {
        let rel = dir.strip_prefix(project_root).unwrap_or(&dir).to_path_buf();
        let frameworks = framework::detect_frameworks(&dir);
        if !frameworks.is_empty() && skipped_in_fallback(&cwd_string(&rel), &submodules) {
            skipped.push(cwd_string(&rel));
            continue;
        }
        for fw in frameworks {
            let in_build = match fw {
                framework::Framework::Maven => in_maven_module(project_root, &rel),
                framework::Framework::Gradle(_) => in_gradle_build(project_root, &rel),
                _ => false,
            };
            if !in_build {
                commands.push(command(project_root, &rel, &pkg_mgr, &fw, &[], true));
            }
        }
    }
    if !skipped.is_empty() {
        skipped.sort();
        eprintln!("[gaffer] running everything skips fixture, example and submodule folders: {}", skipped.join(", "));
    }
    commands.sort_by(|a, b| a.cwd.cmp(&b.cwd));
    commands
}

/// True when a `pom.xml` above `rel` lists it, or a folder above it, in its `<modules>`:
/// `mvn test` there already builds and tests it.
pub(crate) fn in_maven_module(project_root: &Path, rel: &Path) -> bool {
    let rel = cwd_string(rel);
    rel.as_str() != "." && Path::new(&rel).ancestors().skip(1).any(|dir| {
        // An unreadable pom lists nothing, so the folder runs by itself. Comments and profiles are not active modules.
        let pom = std::fs::read_to_string(project_root.join(dir).join("pom.xml")).unwrap_or_default();
        let pom = without_blocks(&without_blocks(&pom, "<!--", "-->"), "<profiles>", "</profiles>");
        pom.split("<module>").skip(1).filter_map(|rest| rest.split_once("</module>")).any(|(module, _)| {
            let module = rooted(dir, module.trim());
            !module.is_empty() && (rel == module || rel.starts_with(&format!("{module}/")))
        })
    })
}

/// True when a folder above `rel` holds a `settings.gradle(.kts)`: `gradle test` there runs its
/// subprojects. A `rel` with its own settings file is a build of its own unless one above `include`s
/// it: Gradle does not run the tests of an `includeBuild` build.
pub(crate) fn in_gradle_build(project_root: &Path, rel: &Path) -> bool {
    let settings = |dir: &Path| {
        ["settings.gradle", "settings.gradle.kts"].iter().find_map(|f| std::fs::read_to_string(project_root.join(dir).join(f)).ok())
    };
    if settings(rel).is_none() {
        return rel.ancestors().skip(1).any(|dir| settings(dir).is_some());
    }
    rel.ancestors().skip(1).any(|dir| {
        let Some(text) = settings(dir) else { return false };
        let project = cwd_string(rel.strip_prefix(dir).unwrap_or(rel)).replace('/', ":");
        // shortcut: matches the quoted project name on any line without `includeBuild`, comments and `projectDir` remaps not read; parse the include calls if that misfires
        text.lines().filter(|l| !l.contains("includeBuild")).any(|line| {
            ['"', '\''].iter().any(|q| [project.clone(), format!(":{project}")].iter().any(|name| line.contains(&format!("{q}{name}{q}"))))
        })
    })
}

/// `text` without every `open`…`close` span; an unclosed `open` drops the rest.
fn without_blocks(text: &str, open: &str, close: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(open) {
        out.push_str(before);
        rest = after.split_once(close).map_or("", |(_, tail)| tail);
    }
    out + rest
}

/// Folder names that hold test data or example projects, not a suite of the repository's own.
const NOT_A_SUITE: &[&str] = &["fixtures", "__fixtures__", "fixture", "testdata", "examples", "example"];

/// True when the generated run-everything fallback skips `rel`, a folder relative to the root:
/// a part of its path is in [`NOT_A_SUITE`], or it is a `submodules` path or lies inside one.
fn skipped_in_fallback(rel: &str, submodules: &[String]) -> bool {
    let rel = rel.replace('\\', "/");
    rel.split('/').any(|part| NOT_A_SUITE.contains(&part))
        || submodules.iter().any(|s| rel == *s || rel.starts_with(&format!("{s}/")))
}

/// The `path = <dir>` entries of `.gitmodules` at the root, `/`-separated; none when it is missing.
fn submodule_paths(project_root: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(project_root.join(".gitmodules")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("path")?.trim_start().strip_prefix('='))
        .map(|path| path.trim().replace('\\', "/").trim_end_matches('/').to_string())
        .filter(|path| !path.is_empty())
        .collect()
}

/// The one-line account of `selection`: what runs, and for mode `all` why.
pub fn mode_line(result: &AffectedTestsResult) -> String {
    let line = selection_line(result);
    let s = &result.selection;
    match s.no_runner.as_slice() {
        [] => line,
        [only] if s.fallback_reason == Some(FallbackReason::NoRunner) && s.fallback_file.as_ref() == Some(only) => line,
        files => format!("{line}; no test runner found for {} test file(s), which do not run: {}", files.len(), files.join(", ")),
    }
}

fn selection_line(result: &AffectedTestsResult) -> String {
    let s = &result.selection;
    let file = s.fallback_file.as_deref().unwrap_or("");
    match (s.mode, s.fallback_reason) {
        (SelectionMode::None, _) if s.changed_files == 0 => format!(
            "nothing to run: no files changed against {}",
            s.base.as_deref().unwrap_or("the base")
        ),
        (SelectionMode::None, _) => "nothing to run: no test is affected by the changed files".to_string(),
        (SelectionMode::Selected, _) => format!(
            "selected {} test file(s) in {} command(s)",
            s.total,
            result.commands.len()
        ),
        (SelectionMode::All, Some(FallbackReason::BaseUnavailable)) => format!(
            "running everything: the files changed against {} are unknown",
            s.base.as_deref().unwrap_or("the base")
        ),
        (SelectionMode::All, Some(FallbackReason::RunAllFile)) => format!("running everything: {file} changed"),
        (SelectionMode::All, Some(FallbackReason::DeletedFile)) => format!("running everything: {file} was deleted"),
        (SelectionMode::All, Some(FallbackReason::NoRunner)) => {
            format!("running everything: no test runner found for {file}, so that file itself does not run")
        }
        (SelectionMode::All, Some(FallbackReason::Truncated)) => format!(
            "running everything: {} affected test files, more than {RESULT_CAP}",
            s.total
        ),
        (SelectionMode::All, _) => format!(
            "running everything: no affected tests found while signals were unavailable ({})",
            result.signals.unavailable.join(", ")
        ),
    }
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
    changes: &Changes,
    format: &OutputFormat,
    graph: bool,
    print_cmd: bool,
) -> Result<i32> {
    let result = compute(project_root, changes, graph, &[]);

    if print_cmd {
        match print_cmd_line(&result) {
            Some(cmd) => {
                println!("{}", cmd);
                return Ok(0);
            }
            None => {
                if result.selection.fallback_reason == Some(FallbackReason::NoRunner) {
                    eprintln!("[gaffer] {}; run your full test command instead.", mode_line(&result));
                } else if result.selection.mode == SelectionMode::All {
                    eprintln!(
                        "[gaffer] {}, but no test runner was found to run them; \
                         run your full test command instead.",
                        mode_line(&result)
                    );
                } else if result.signals.unavailable.is_empty() {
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

    print(&result, format)?;
    Ok(0)
}

/// The selection as `gaffer affected-tests` prints it: JSON on stdout, or human on stderr.
/// `gaffer test --affected --dry-run` prints it the same way.
pub fn print(result: &AffectedTestsResult, format: &OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(result)?),
        OutputFormat::Human => print_human(result),
    }
    Ok(())
}

/// Heuristic mode: naming + proximity, no graph build. Wraps the legacy
/// `find_affected_tests` so we can tack on the history-mode signal
/// coverage uniformly.
fn run_heuristic_strategy(
    project_root: &Path,
    files: &[String],
) -> (Vec<AffectedTest>, AffectedTestsSignalCoverage) {
    let affected = affected::find_affected_tests(project_root, files);
    let signals = AffectedTestsSignalCoverage {
        attempted: vec!["naming_convention".into(), "directory_proximity".into()],
        unavailable: vec!["import_graph".into(), "coverage_history".into(), "failure_history".into()],
    };
    (affected, signals)
}

/// In-memory graph build via the history-aware entry point. `NoHistoryProvider`
/// marks `coverage_history` / `failure_history` as unavailable, which is what
/// the CLI wants today (no Gaffer connection threaded through).
fn run_graph_strategy(
    project_root: &Path,
    files: &[String],
) -> (Vec<AffectedTest>, AffectedTestsSignalCoverage) {
    let run = affected::find_affected_tests_with_history(
        project_root,
        files,
        &NoHistoryProvider,
        /* use_graph */ true,
    );
    (run.affected, run.signals)
}

/// One command per package directory and runner (see [`framework::runner_for`]), ordered
/// by `cwd`. A test file with no runner on the way up belongs to no command. With
/// `whole_suite`, every command names no files.
pub fn build_commands(
    project_root: &Path,
    affected: &[AffectedTest],
    whole_suite: bool,
) -> Vec<AffectedCommand> {
    let mut groups: Vec<(PathBuf, framework::Framework, Vec<PathBuf>)> = Vec::new();
    for test in affected {
        let file = relative(project_root, &test.test_file);
        let Some((dir, fw)) = framework::runner_for(project_root, file) else {
            continue;
        };
        let in_pkg = file.strip_prefix(&dir).unwrap_or(file).to_path_buf();
        match groups.iter_mut().find(|(d, f, _)| *d == dir && *f == fw) {
            Some((_, _, files)) => files.push(in_pkg),
            None => groups.push((dir, fw, vec![in_pkg])),
        }
    }
    let pkg_mgr = affected::detect_package_manager(project_root).to_string();
    let mut commands: Vec<AffectedCommand> = groups
        .into_iter()
        .map(|(dir, fw, files)| command(project_root, &dir, &pkg_mgr, &fw, &files, whole_suite))
        .collect();
    commands.sort_by(|a, b| a.cwd.cmp(&b.cwd));
    commands
}

/// The command that runs `files` (relative to `dir`, itself relative to the root) with `fw`.
fn command(
    project_root: &Path,
    dir: &Path,
    pkg_mgr: &str,
    fw: &framework::Framework,
    files: &[PathBuf],
    whole_suite: bool,
) -> AffectedCommand {
    let cwd = project_root.join(dir);
    let mut argv = build_run_argv(&cwd, pkg_mgr, fw, files, whole_suite);
    if let framework::Framework::Pytest(_) = fw {
        argv.extend(pytest_ignores(project_root, dir, &argv[1..]));
    }
    let argv = with_reporter(&cwd, fw, argv, &succeeds);
    AffectedCommand {
        cwd: cwd_string(dir),
        framework: framework_name(fw).to_string(),
        run_command: run_line(&argv),
        argv,
    }
}

/// `argv` as a shell line, after `mkdir -p .gaffer/reports && ` when it writes a report there:
/// Jest exits 1 when the folder of its `--outputFile` is missing.
fn run_line(argv: &[String]) -> String {
    let mkdir = if argv.iter().any(|a| a.contains(".gaffer/reports/")) { "mkdir -p .gaffer/reports && " } else { "" };
    format!("{mkdir}{}", shell_line(argv))
}

/// Top-level `run_command` and `framework` derived from `commands`.
fn top_level(project_root: &Path, commands: &[AffectedCommand]) -> (Option<String>, Option<String>) {
    match commands {
        [] => (None, framework::detect_frameworks(project_root).first().map(|f| f.to_string())),
        [c] if c.cwd == "." => (
            Some(c.run_command.clone()),
            (!c.framework.is_empty()).then(|| c.framework.clone()),
        ),
        [c] => (Some(format!("cd {} && {}", shell_quote(&c.cwd), c.run_command)), Some(c.framework.clone())),
        _ => (None, None),
    }
}

/// What `--print-cmd` prints: the top-level `run_command`, else every command as
/// `(cd <cwd> && <run_command>)` joined by `&&`. `None` when there is nothing to run.
fn print_cmd_line(result: &AffectedTestsResult) -> Option<String> {
    if result.run_command.is_some() || result.commands.is_empty() {
        return result.run_command.clone();
    }
    let parts: Vec<String> = result
        .commands
        .iter()
        .map(|c| format!("(cd {} && {})", shell_quote(&c.cwd), c.run_command))
        .collect();
    Some(parts.join(" && "))
}

/// `argv` as one POSIX shell line that parses back to the same words.
fn shell_line(argv: &[String]) -> String {
    argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
}

/// `arg` as is when every character is safe in a shell word, else single-quoted.
fn shell_quote(arg: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !arg.is_empty() && arg.chars().all(safe) {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn cwd_string(dir: &Path) -> String {
    if dir.as_os_str().is_empty() {
        ".".to_string()
    } else {
        dir.to_string_lossy().replace('\\', "/")
    }
}

fn framework_name(fw: &framework::Framework) -> &'static str {
    match fw {
        framework::Framework::Vitest(_) => "vitest",
        framework::Framework::Playwright(_) => "playwright",
        framework::Framework::Jest(_) => "jest",
        framework::Framework::Mocha(_) => "mocha",
        framework::Framework::Pytest(_) => "pytest",
        framework::Framework::Go => "go",
        framework::Framework::Rspec => "rspec",
        framework::Framework::DotNet(_) => "dotnet",
        framework::Framework::CargoTest => "cargo",
        framework::Framework::PHPUnit(_) => "phpunit",
        framework::Framework::Maven => "maven",
        framework::Framework::Gradle(_) => "gradle",
    }
}

/// Build the argv (program + args, one element per token) that runs `files` (relative
/// to `cwd`) with `fw` from `cwd`. Spawned directly by `gaffer test --affected` (no shell
/// parsing, so paths with spaces or shell metacharacters pass through verbatim). With
/// `whole_suite`, the argv names no files and runs every test the framework finds.
pub(crate) fn build_run_argv(
    cwd: &Path,
    pkg_mgr: &str,
    fw: &framework::Framework,
    files: &[PathBuf],
    whole_suite: bool,
) -> Vec<String> {
    let pm = || pkg_mgr.to_string();
    let mut argv: Vec<String> = match fw {
        framework::Framework::Vitest(_) => vec![pm(), "vitest".into(), "run".into()],
        framework::Framework::Playwright(_) => vec![pm(), "playwright".into(), "test".into()],
        framework::Framework::Jest(_) => vec![pm(), "jest".into()],
        framework::Framework::Mocha(_) => vec![pm(), "mocha".into()],
        framework::Framework::Pytest(_) => vec!["pytest".into()],
        // Go reports a cached result as a pass without running the test again.
        framework::Framework::Go => vec!["go".into(), "test".into(), "-count=1".into()],
        framework::Framework::Rspec => vec!["rspec".into()],
        framework::Framework::DotNet(_) => vec!["dotnet".into(), "test".into()],
        framework::Framework::CargoTest => vec!["cargo".into(), "test".into()],
        framework::Framework::PHPUnit(_) => vec!["phpunit".into()],
        framework::Framework::Maven => vec!["mvn".into(), "test".into(), "--fail-at-end".into()],
        // `cleanTest` reruns an UP-TO-DATE test task, `--continue` the projects after a failing one: either would leave the counts short.
        framework::Framework::Gradle(build) => vec![framework::gradle_program(build).into(), "cleanTest".into(), "test".into(), "--continue".into()],
    };

    if whole_suite || matches!(fw, framework::Framework::Maven | framework::Framework::Gradle(_)) {
        if let framework::Framework::Go = fw {
            argv.push("./...".into());
        }
        return argv;
    }
    let files = files.iter().map(PathBuf::as_path);
    match fw {
        framework::Framework::Go => argv.extend(go_packages(files)),
        framework::Framework::CargoTest => argv.extend(cargo_test_targets(cwd, files)),
        framework::Framework::DotNet(_) => argv.extend(dotnet_project(cwd, files)),
        framework::Framework::Pytest(_) => argv.extend(pytest_paths(files)),
        // Without it Jest reads each path as a regex, and `src/[id]/a.test.js` matches no file.
        framework::Framework::Jest(_) => argv.extend(std::iter::once("--runTestsByPath".to_string()).chain(files.map(|f| f.to_string_lossy().into_owned()))),
        _ => argv.extend(files.map(|f| f.to_string_lossy().into_owned())),
    }
    argv
}

/// Where gotestsum writes its JUnit report, relative to the command's own directory, so two
/// packages' commands never share a file. gotestsum creates the folder.
const GOTESTSUM_REPORT: &str = ".gaffer/reports/gotestsum.xml";
const PYTEST_REPORT: &str = ".gaffer/reports/gaffer-pytest.xml";
/// Jest does not create the folder: `gaffer test` does, and `run_command` starts with a `mkdir -p`.
const JEST_REPORT: &str = ".gaffer/reports/gaffer-jest.json";
const VITEST_REPORT: &str = ".gaffer/reports/gaffer-vitest.json";

/// The reports the commands gaffer builds write, relative to the command's directory. When one
/// of them was written, `gaffer test` reads no other test report that command wrote, so a
/// reporter the runner config also sets does not count the tests twice.
pub(crate) const COMMAND_REPORTS: &[&str] = &[GOTESTSUM_REPORT, PYTEST_REPORT, JEST_REPORT, VITEST_REPORT];

/// `argv` with the flags that make its runner write a report gaffer reads, beside the runner's
/// own output: pytest, Jest and Vitest to a file per command, .NET to a TRX file. `cargo test`
/// and `go test` run through `cargo nextest run --profile <junit profile>` or
/// `gotestsum --junitfile …` when `succeeds` says the tool runs, with the same selection.
/// Otherwise `argv` is returned as built.
fn with_reporter(cwd: &Path, fw: &framework::Framework, mut argv: Vec<String>, succeeds: &dyn Fn(&[&str]) -> bool) -> Vec<String> {
    let flags: Vec<String> = match fw {
        framework::Framework::Pytest(_) => vec![format!("--junitxml={PYTEST_REPORT}")],
        framework::Framework::Jest(_) => vec!["--json".into(), format!("--outputFile={JEST_REPORT}")],
        framework::Framework::Vitest(_) => {
            vec!["--reporter=default".into(), "--reporter=json".into(), format!("--outputFile.json={VITEST_REPORT}")]
        }
        framework::Framework::DotNet(_) => vec!["--logger".into(), "trx".into()],
        _ => Vec::new(),
    };
    if !flags.is_empty() {
        argv.extend(flags);
        return argv;
    }
    let reporter: Vec<String> = match fw {
        framework::Framework::CargoTest => match framework::nextest_junit_profile(cwd) {
            Some(profile) if succeeds(&["cargo", "nextest", "--version"]) => {
                // nextest stops at the first failure by default, which would leave the counts short.
                vec!["cargo".into(), "nextest".into(), "run".into(), "--no-fail-fast".into(), "--profile".into(), profile]
            }
            _ => return argv,
        },
        framework::Framework::Go if succeeds(&["gotestsum", "--version"]) => {
            vec!["gotestsum".into(), "--junitfile".into(), GOTESTSUM_REPORT.into(), "--".into()]
        }
        _ => return argv,
    };
    reporter.into_iter().chain(argv.into_iter().skip(2)).collect()
}

/// True when `argv` runs and exits 0.
pub(crate) fn succeeds(argv: &[&str]) -> bool {
    std::process::Command::new(argv[0])
        .args(&argv[1..])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn relative<'a>(project_root: &Path, file: &'a str) -> &'a Path {
    let path = Path::new(file);
    path.strip_prefix(project_root).unwrap_or(path)
}

/// Each file, or where its path has `[` or `]` (pytest reads them as a parametrize id and
/// rejects the path) its nearest folder without them. Deduplicated.
fn pytest_paths<'a>(files: impl Iterator<Item = &'a Path>) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for file in files {
        let clean = file.ancestors().find(|p| !p.to_string_lossy().contains(['[', ']'])).unwrap_or(Path::new(""));
        let path = if clean.as_os_str().is_empty() { ".".to_string() } else { clean.to_string_lossy().replace('\\', "/") };
        if clean != file {
            eprintln!("[gaffer] pytest cannot take a path with [ or ], so {} runs the whole folder {path}", file.display());
        }
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// `--ignore=<folder>` for each folder below `dir` that running everything skips (see
/// [`skipped_in_fallback`]) and that one of `paths` collects, the whole suite when there are none.
fn pytest_ignores(project_root: &Path, dir: &Path, paths: &[String]) -> Vec<String> {
    let submodules = submodule_paths(project_root);
    let cwd = project_root.join(dir);
    let collects = |rel: &str| paths.is_empty() || paths.iter().any(|p| p == "." || rel.starts_with(&format!("{p}/")));
    gaffer_core::graph::walk_dirs(&cwd)
        .filter(|d| *d != cwd && !framework::detect_frameworks(d).is_empty())
        .filter_map(|d| {
            let rel = cwd_string(d.strip_prefix(&cwd).ok()?);
            let from_root = cwd_string(d.strip_prefix(project_root).ok()?);
            (collects(&rel) && skipped_in_fallback(&from_root, &submodules)).then(|| format!("--ignore={rel}"))
        })
        .collect()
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
                cargo_test_name(project_root, file).unwrap_or_else(|| stem.to_string_lossy().into_owned())
            }
            _ => return Vec::new(),
        };
        if !args.contains(&stem) {
            args.extend(["--test".to_string(), stem]);
        }
    }
    args
}

/// The `name` of the `[[test]]` entry in the crate's `Cargo.toml` whose `path` is `file`
/// (`<crate>/tests/<file>.rs`, relative to `project_root`), when there is one.
fn cargo_test_name(project_root: &Path, file: &Path) -> Option<String> {
    let krate = file.parent()?.parent()?;
    let in_crate = file.strip_prefix(krate).ok()?.to_string_lossy().replace('\\', "/");
    let manifest: toml::Table = std::fs::read_to_string(project_root.join(krate).join("Cargo.toml")).ok()?.parse().ok()?;
    manifest.get("test")?.as_array()?.iter().find_map(|t| {
        let path = t.get("path")?.as_str()?.replace('\\', "/");
        if path.trim_start_matches("./") != in_crate {
            return None;
        }
        t.get("name")?.as_str().map(str::to_string)
    })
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
    eprintln!("{}", mode_line(result));

    if !result.affected.is_empty() {
        eprintln!();
        for test in &result.affected {
            eprintln!("  {}  ({})", test.test_file, test.strategy);
        }
    }

    if result.truncated {
        eprintln!(
            "  ... and {} more not listed ({} total).",
            result.total_matches - result.affected.len(),
            result.total_matches,
        );
    }

    if let Some(cmd) = print_cmd_line(result) {
        eprintln!();
        eprintln!("Run: {}", cmd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A built vitest argv, joined: `$cmd` and then the flags that write gaffer's report.
    macro_rules! vitest_argv {
        ($cmd:literal) => {
            concat!($cmd, " --reporter=default --reporter=json --outputFile.json=.gaffer/reports/gaffer-vitest.json")
        };
    }

    /// A built vitest `run_command`: the argv after the `mkdir` of its report folder.
    macro_rules! vitest {
        ($cmd:literal) => {
            concat!("mkdir -p .gaffer/reports && ", vitest_argv!($cmd))
        };
    }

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

        let result = compute(root, &given(&["src/util.ts"]), true, &[]);

        assert!(result.truncated);
        assert_eq!(result.total_matches, 120);
        assert_eq!(result.affected.len(), RESULT_CAP);
        let mut first: Vec<String> = (0..120).map(|i| format!("tests/t{i}.test.ts")).collect();
        first.sort();
        first.truncate(RESULT_CAP);
        let kept: Vec<String> = result.affected.iter().map(|t| t.test_file.clone()).collect();
        assert_eq!(kept, first);
        let json = serde_json::to_string(&result).unwrap();
        for _ in 0..3 {
            let again = compute(root, &given(&["src/util.ts"]), true, &[]);
            assert_eq!(serde_json::to_string(&again).unwrap(), json);
        }
        assert_eq!(result.run_command.as_deref(), Some(vitest!("pnpm vitest run")));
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

        let result = compute(root, &given(&["src/auth.ts"]), false, &[]);

        assert!(!result.truncated);
        assert_eq!(result.total_matches, 1);
        assert_eq!(
            result.run_command.as_deref(),
            Some(vitest!("pnpm vitest run src/auth.test.ts"))
        );
    }

    #[test]
    fn the_same_input_gives_the_same_json_and_command_on_every_run() {
        let dir = monorepo();
        for i in 0..12 {
            touch(dir.path(), &format!("packages/lib/src/__tests__/t{i}.test.ts"));
            touch(dir.path(), &format!("apps/web/src/__tests__/t{i}.test.ts"));
        }
        touch(dir.path(), "packages/lib/src/b.ts");
        touch(dir.path(), "apps/web/src/a.ts");
        let files = ["packages/lib/src/b.ts", "apps/web/src/a.ts"];
        let first = select(dir.path(), &files);
        let json = serde_json::to_string(&first).unwrap();
        for _ in 0..5 {
            let again = select(dir.path(), &files);
            assert_eq!(serde_json::to_string(&again).unwrap(), json);
            assert_eq!(print_cmd_line(&again), print_cmd_line(&first));
        }
    }

    #[test]
    fn shell_quote_leaves_safe_words_and_quotes_the_rest() {
        let cases = [
            ("src/auth.test.ts", "src/auth.test.ts"),
            ("--test=a,b@1%2+:x", "--test=a,b@1%2+:x"),
            ("routes/[id].spec.ts", "'routes/[id].spec.ts'"),
            ("my dir/a.test.ts", "'my dir/a.test.ts'"),
            ("it's.test.ts", r"'it'\''s.test.ts'"),
            ("", "''"),
        ];
        for (arg, quoted) in cases {
            assert_eq!(shell_quote(arg), quoted);
        }
    }

    #[test]
    fn run_command_and_print_cmd_quote_paths_and_cwd_but_argv_does_not() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["pnpm-lock.yaml", "my app/vitest.config.ts", "my app/package.json", "my app/routes/[id].ts", "my app/routes/[id].spec.ts"] {
            touch(dir.path(), f);
        }
        let result = select(dir.path(), &["my app/routes/[id].ts"]);
        assert_eq!(result.commands[0].argv[..4], ["pnpm", "vitest", "run", "routes/[id].spec.ts"]);
        assert_eq!(result.commands[0].run_command, vitest!("pnpm vitest run 'routes/[id].spec.ts'"));
        assert_eq!(
            result.run_command.as_deref(),
            Some(concat!("cd 'my app' && ", vitest!("pnpm vitest run 'routes/[id].spec.ts'")))
        );
        assert_eq!(print_cmd_line(&result), result.run_command);
    }

    #[cfg(unix)]
    #[test]
    fn the_printed_command_parses_back_to_the_same_argv_in_sh() {
        let argv: Vec<String> = ["printf", "%s\\n", "routes/[id].spec.ts", "my dir/a b.ts", "it's.ts", "plain/x.ts", "$HOME", "*"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let out = std::process::Command::new("sh").arg("-c").arg(shell_line(&argv)).output().unwrap();
        let printed: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(printed, &argv[2..]);
    }

    fn tests_for(files: &[&str]) -> Vec<AffectedTest> {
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
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        build_run_argv(root, "pnpm", &fw, &files, false)
    }

    fn touch(root: &Path, file: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }

    fn monorepo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in [
            "pnpm-lock.yaml",
            "apps/web/vitest.config.ts",
            "apps/web/playwright.config.ts",
            "apps/web/src/a.test.ts",
            "apps/web/e2e/login.spec.ts",
            "packages/lib/vitest.config.ts",
            "packages/lib/src/b.test.ts",
            "scripts/c.test.ts",
        ] {
            touch(root, f);
        }
        dir
    }

    #[test]
    fn a_monorepo_gets_one_command_per_package_and_runner() {
        let dir = monorepo();
        let files = [
            "packages/lib/src/b.test.ts",
            "apps/web/e2e/login.spec.ts",
            "apps/web/src/a.test.ts",
            "scripts/c.test.ts",
        ];
        let commands = build_commands(dir.path(), &tests_for(&files), false);
        let got: Vec<(&str, &str, String)> = commands
            .iter()
            .map(|c| (c.cwd.as_str(), c.framework.as_str(), c.run_command.clone()))
            .collect();
        assert_eq!(
            got,
            [
                ("apps/web", "playwright", "pnpm playwright test e2e/login.spec.ts".to_string()),
                ("apps/web", "vitest", vitest!("pnpm vitest run src/a.test.ts").to_string()),
                ("packages/lib", "vitest", vitest!("pnpm vitest run src/b.test.ts").to_string()),
            ]
        );
        assert_eq!(commands[2].argv[..4], ["pnpm", "vitest", "run", "src/b.test.ts"]);
    }

    #[test]
    fn a_monorepo_package_command_is_the_top_level_one_and_print_cmd_cds_into_it() {
        let dir = monorepo();
        touch(dir.path(), "packages/lib/src/b.ts");

        let result = compute(dir.path(), &given(&["packages/lib/src/b.ts"]), false, &[]);

        assert_eq!(result.commands.len(), 1);
        assert_eq!(
            result.run_command.as_deref(),
            Some(concat!("cd packages/lib && ", vitest!("pnpm vitest run src/b.test.ts")))
        );
        assert_eq!(result.framework.as_deref(), Some("vitest"));
        assert_eq!(print_cmd_line(&result), result.run_command);
    }

    #[test]
    fn several_commands_clear_the_top_level_and_print_cmd_chains_them() {
        let dir = monorepo();
        let commands = build_commands(
            dir.path(),
            &tests_for(&["packages/lib/src/b.test.ts", "apps/web/src/a.test.ts"]),
            false,
        );
        let (run_command, framework) = top_level(dir.path(), &commands);
        assert_eq!((run_command.clone(), framework), (None, None));

        let result = AffectedTestsResult {
            affected: vec![],
            run_command,
            framework: None,
            signals: AffectedTestsSignalCoverage::default(),
            truncated: false,
            total_matches: 2,
            commands,
            selection: AffectedSelection::default(),
        };
        assert_eq!(
            print_cmd_line(&result).as_deref(),
            Some(concat!("(cd apps/web && ", vitest!("pnpm vitest run src/a.test.ts"), ") && (cd packages/lib && ", vitest!("pnpm vitest run src/b.test.ts"), ")"))
        );
    }

    #[test]
    fn truncated_commands_name_no_files() {
        let dir = monorepo();
        let commands = build_commands(
            dir.path(),
            &tests_for(&["packages/lib/src/b.test.ts", "apps/web/src/a.test.ts"]),
            true,
        );
        assert!(commands.iter().all(|c| c.argv.join(" ") == vitest_argv!("pnpm vitest run")));
    }

    #[test]
    fn a_root_runner_gives_one_root_command_with_todays_output() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in ["vitest.config.ts", "pnpm-lock.yaml", "src/auth.ts", "src/auth.test.ts"] {
            touch(root, f);
        }

        let result = compute(root, &given(&["src/auth.ts"]), false, &[]);

        assert_eq!(result.run_command.as_deref(), Some(vitest!("pnpm vitest run src/auth.test.ts")));
        assert_eq!(result.framework.as_deref(), Some("vitest"));
        assert_eq!(result.affected.len(), 1);
        assert_eq!(result.affected[0].test_file, "src/auth.test.ts");
        assert_eq!(result.commands[0].argv[..4], ["pnpm", "vitest", "run", "src/auth.test.ts"]);
        assert_eq!(result.commands.len(), 1);
        assert_eq!(result.commands[0].cwd, ".");
        assert_eq!(print_cmd_line(&result), result.run_command);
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
        assert_eq!(argv, ["go", "test", "-count=1", "./pkg/a", ".", "./cmd"]);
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
    fn cargo_runs_a_test_target_by_its_cargo_toml_name() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"store\"\n\n[[test]]\nname = \"odd_named\"\npath = \"tests/odd [name] x.rs\"\n",
        )
        .unwrap();
        let argv = argv_for(dir.path(), framework::Framework::CargoTest, &["tests/odd [name] x.rs", "tests/plain.rs"]);
        assert_eq!(argv, ["cargo", "test", "--test", "odd_named", "--test", "plain"]);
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
    fn cargo_runs_through_nextest_when_it_has_a_junit_profile_and_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let krate = dir.path().join("crates/a");
        let cargo = |files: &[&str], installed: bool| {
            let argv = argv_for(&krate, framework::Framework::CargoTest, files);
            with_reporter(&krate, &framework::Framework::CargoTest, argv, &|_| installed).join(" ")
        };
        touch(&krate, "Cargo.toml");
        fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
        assert_eq!(cargo(&["tests/smoke.rs"], true), "cargo test --test smoke", "no nextest.toml");

        touch(dir.path(), ".config/nextest.toml");
        fs::write(dir.path().join(".config/nextest.toml"), "[profile.ci.junit]\npath = \"junit.xml\"\n").unwrap();
        assert_eq!(cargo(&["tests/smoke.rs"], true), "cargo nextest run --no-fail-fast --profile ci --test smoke");
        assert_eq!(cargo(&["src/lib.rs"], true), "cargo nextest run --no-fail-fast --profile ci");
        assert_eq!(cargo(&["tests/smoke.rs"], false), "cargo test --test smoke", "nextest not installed");
    }

    #[test]
    fn go_runs_through_gotestsum_when_it_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let go = |installed: bool| {
            let argv = argv_for(dir.path(), framework::Framework::Go, &["pkg/a/x_test.go", "root_test.go"]);
            with_reporter(dir.path(), &framework::Framework::Go, argv, &|_| installed).join(" ")
        };
        assert_eq!(go(true), "gotestsum --junitfile .gaffer/reports/gotestsum.xml -- -count=1 ./pkg/a .");
        assert_eq!(go(false), "go test -count=1 ./pkg/a .");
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

    /// A root vitest project: `src/auth.ts` has a test, `src/lonely.ts` has none.
    fn vitest_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for f in ["vitest.config.ts", "pnpm-lock.yaml", "src/auth.ts", "src/auth.test.ts", "src/lonely.ts", "README.md"] {
            touch(dir.path(), f);
        }
        dir
    }

    /// Changed files given with `--files`.
    fn given(files: &[&str]) -> Changes {
        Changes { files: files.iter().map(|f| (*f).to_string()).collect(), ..Changes::default() }
    }

    fn select(root: &Path, files: &[&str]) -> AffectedTestsResult {
        compute(root, &given(files), false, &[])
    }

    fn fallback(result: &AffectedTestsResult) -> (SelectionMode, Option<FallbackReason>, Option<&str>) {
        let s = &result.selection;
        (s.mode, s.fallback_reason, s.fallback_file.as_deref())
    }

    #[test]
    fn a_lockfile_manifest_config_or_unknown_file_runs_everything() {
        let dir = vitest_project();
        for file in [
            "pnpm-lock.yaml",
            "apps/web/package.json",
            "requirements-dev.txt",
            "vitest.config.ts",
            "tsconfig.base.json",
            "conftest.py",
            "infra/deploy.sh",
        ] {
            let result = select(dir.path(), &["src/auth.ts", file]);
            assert_eq!(fallback(&result), (SelectionMode::All, Some(FallbackReason::RunAllFile), Some(file)));
            assert_eq!(result.commands.len(), 1);
            assert_eq!(result.commands[0].argv.join(" "), vitest_argv!("pnpm vitest run"));
        }
        assert_eq!(select(dir.path(), &["pnpm-lock.yaml"]).selection.selected, 0);
    }

    #[test]
    fn a_deleted_source_file_runs_everything() {
        let dir = vitest_project();
        let result = select(dir.path(), &["src/auth.ts", "src/gone.ts"]);
        assert_eq!(fallback(&result), (SelectionMode::All, Some(FallbackReason::DeletedFile), Some("src/gone.ts")));
        assert_eq!(mode_line(&result), "running everything: src/gone.ts was deleted");
    }

    #[test]
    fn past_the_cap_runs_everything() {
        let dir = vitest_project();
        for i in 0..=RESULT_CAP {
            touch(dir.path(), &format!("src/t{i}.test.ts"));
        }
        let changed: Vec<String> = (0..=RESULT_CAP).map(|i| format!("src/t{i}.test.ts")).collect();
        let result = compute(dir.path(), &Changes { files: changed, ..Changes::default() }, false, &[]);
        assert_eq!(fallback(&result), (SelectionMode::All, Some(FallbackReason::Truncated), None));
        assert_eq!((result.selection.selected, result.selection.total), (RESULT_CAP, RESULT_CAP + 1));
    }

    #[test]
    fn an_empty_selection_while_signals_are_unavailable_runs_everything() {
        let dir = vitest_project();
        let result = select(dir.path(), &["src/lonely.ts"]);
        assert!(result.selection.degraded);
        assert_eq!(fallback(&result), (SelectionMode::All, Some(FallbackReason::EmptyDegraded), None));
        assert_eq!(result.run_command.as_deref(), Some(vitest!("pnpm vitest run")));
    }

    #[test]
    fn a_changed_test_file_selects_itself_alone_and_with_a_source_file() {
        let dir = vitest_project();
        touch(dir.path(), "src/other.test.ts");

        let alone = select(dir.path(), &["src/other.test.ts"]);
        assert_eq!(alone.selection.mode, SelectionMode::Selected);
        let got: Vec<(&str, &str, f64)> = alone.affected.iter().map(|t| (t.test_file.as_str(), t.strategy.as_str(), t.confidence)).collect();
        assert_eq!(got, [("src/other.test.ts", "changed_test", 1.0)]);

        let both = select(dir.path(), &["./src/auth.test.ts", "src/auth.ts", "src/other.test.ts"]);
        let got: Vec<(&str, &str)> = both.affected.iter().map(|t| (t.test_file.as_str(), t.strategy.as_str())).collect();
        assert_eq!(got, [("src/auth.test.ts", "changed_test"), ("src/other.test.ts", "changed_test")]);
        assert_eq!(both.run_command.as_deref(), Some(vitest!("pnpm vitest run src/auth.test.ts src/other.test.ts")));
    }

    #[test]
    fn only_md_or_txt_changes_select_nothing() {
        let dir = vitest_project();
        let result = select(dir.path(), &["README.md", "docs/notes.txt", "docs/guide.mdx", "CHANGELOG.MD", "docs/requirements.md", ".gaffer/graph.db", "apps/web/.gaffer/reports/junit.xml"]);
        assert_eq!(fallback(&result), (SelectionMode::None, None, None));
        assert!(result.commands.is_empty());
        assert!(result.run_command.is_none());
    }

    #[test]
    fn a_text_file_in_a_test_or_test_data_folder_runs_everything() {
        let dir = vitest_project();
        for file in [
            "svc/a/testdata/input.txt", "fixtures/a.md", "src/__fixtures__/a.mdx", "src/__snapshots__/a.txt",
            "snapshots/a.md", "pkg/golden/out.txt", "Test/data.txt", "tests/README.md", "src/__tests__/notes.md",
        ] {
            let result = select(dir.path(), &[file]);
            assert_eq!(fallback(&result), (SelectionMode::All, Some(FallbackReason::RunAllFile), Some(file)), "{file}");
        }
        let result = select(dir.path(), &["LICENSE.txt", "docs/a/b.md", "latest/notes.txt", "contest.md"]);
        assert_eq!(fallback(&result), (SelectionMode::None, None, None));
    }

    #[test]
    fn the_selection_json_has_the_contract_shape_in_every_mode() {
        let dir = vitest_project();
        let cases = [
            (vec!["pnpm-lock.yaml"], serde_json::json!({"mode": "all", "selected": 0, "total": 0, "degraded": true, "fallback_reason": "run_all_file", "fallback_file": "pnpm-lock.yaml", "base": null, "changed_files": 1})),
            (vec!["src/auth.ts"], serde_json::json!({"mode": "selected", "selected": 1, "total": 1, "degraded": true, "fallback_reason": null, "fallback_file": null, "base": null, "changed_files": 1})),
            (vec!["README.md"], serde_json::json!({"mode": "none", "selected": 0, "total": 0, "degraded": false, "fallback_reason": null, "fallback_file": null, "base": null, "changed_files": 1})),
        ];
        for (files, want) in cases {
            let json = serde_json::to_value(select(dir.path(), &files)).unwrap();
            assert_eq!(json["selection"], want, "files: {files:?}");
        }
    }

    #[test]
    fn a_base_that_cannot_be_used_runs_everything_like_any_mode_all() {
        let dir = vitest_project();
        let changes = changes(dir.path(), dir.path(), Vec::new(), Some("main"));
        assert_eq!((changes.base.as_deref(), changes.base_unavailable), (Some("main"), true));
        let result = compute(dir.path(), &changes, false, &[]);
        assert_eq!(fallback(&result), (SelectionMode::All, Some(FallbackReason::BaseUnavailable), None));
        assert_eq!(result.run_command.as_deref(), Some(vitest!("pnpm vitest run")));
        assert_eq!(mode_line(&result), "running everything: the files changed against main are unknown");
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!((&json["selection"]["fallback_reason"], &json["selection"]["base"]), (&serde_json::json!("base_unavailable"), &serde_json::json!("main")));
    }

    #[test]
    fn given_files_win_over_a_base() {
        let changes = changes(Path::new("/nonexistent"), Path::new("/nonexistent"), vec!["src/auth.ts".to_string()], Some("main"));
        assert_eq!((changes.files.as_slice(), changes.base, changes.base_unavailable), (&["src/auth.ts".to_string()][..], None, false));
    }

    #[test]
    fn mode_all_runs_the_given_command_or_every_runner_directory() {
        let dir = monorepo();
        let run_all = ["make".to_string(), "test".to_string()];
        let result = compute(dir.path(), &given(&["pnpm-lock.yaml"]), false, &run_all);
        assert_eq!(result.commands.len(), 1);
        assert_eq!((result.commands[0].cwd.as_str(), result.commands[0].argv.as_slice()), (".", &run_all[..]));
        assert_eq!(result.run_command.as_deref(), Some("make test"));

        let result = select(dir.path(), &["pnpm-lock.yaml"]);
        let got: Vec<(&str, &str)> = result.commands.iter().map(|c| (c.cwd.as_str(), c.run_command.as_str())).collect();
        assert_eq!(
            got,
            [
                ("apps/web", vitest!("pnpm vitest run")),
                ("apps/web", "pnpm playwright test"),
                ("packages/lib", vitest!("pnpm vitest run")),
            ]
        );
    }

    #[test]
    fn a_selected_test_with_no_runner_runs_everything_or_the_given_command() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["pnpm-lock.yaml", "src/a.ts", "src/a.test.ts"] {
            touch(dir.path(), f);
        }
        let result = select(dir.path(), &["src/a.ts"]);
        assert_eq!(fallback(&result), (SelectionMode::All, Some(FallbackReason::NoRunner), Some("src/a.test.ts")));
        assert!(result.commands.is_empty());
        assert_eq!(mode_line(&result), "running everything: no test runner found for src/a.test.ts, so that file itself does not run");
        assert_eq!(serde_json::to_value(&result).unwrap()["selection"]["fallback_reason"], "no_runner");
        assert_eq!(serde_json::to_value(&result).unwrap()["selection"]["no_runner"], serde_json::json!(["src/a.test.ts"]));

        // GAF-1102 AC5: running everything for another reason still names the test it cannot run.
        touch(dir.path(), "src/b.test.ts");
        let result = select(dir.path(), &["src/a.ts", "pnpm-lock.yaml"]);
        assert_eq!(
            mode_line(&result),
            "running everything: pnpm-lock.yaml changed; no test runner found for 1 test file(s), which do not run: src/a.test.ts"
        );

        let run_all = ["make".to_string(), "test".to_string()];
        let changes = Changes { cwd: PathBuf::from("src"), ..given(&["src/a.ts"]) };
        let result = compute(dir.path(), &changes, false, &run_all);
        let got: Vec<(&str, &[String])> = result.commands.iter().map(|c| (c.cwd.as_str(), c.argv.as_slice())).collect();
        assert_eq!(got, [("src", &run_all[..])]);
    }

    #[test]
    fn an_inline_tested_file_in_a_crate_without_tests_dir_runs_cargo_test_there() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
        touch(root, "crates/a/Cargo.toml");
        fs::write(root.join("crates/a/Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        touch(root, "crates/a/src/lib.rs");
        fs::write(root.join("crates/a/src/lib.rs"), "pub fn f() {}\n#[cfg(test)]\nmod tests {}\n").unwrap();

        let result = compute(root, &given(&["crates/a/src/lib.rs"]), true, &[]);
        let got: Vec<(&str, &str)> = result.commands.iter().map(|c| (c.cwd.as_str(), c.run_command.as_str())).collect();
        assert_eq!(got, [("crates/a", "cargo test")]);

        let result = select(root, &["Cargo.lock"]);
        let got: Vec<(&str, &str)> = result.commands.iter().map(|c| (c.cwd.as_str(), c.run_command.as_str())).collect();
        assert_eq!(got, [("crates/a", "cargo test")]);
    }

    #[test]
    fn no_changed_file_says_so_and_ignored_files_count_as_changed() {
        let dir = vitest_project();
        let none = compute(dir.path(), &Changes { base: Some("main".into()), ..Changes::default() }, false, &[]);
        assert_eq!(mode_line(&none), "nothing to run: no files changed against main");
        let docs = select(dir.path(), &["README.md", "docs/a.md"]);
        assert_eq!((docs.selection.mode, docs.selection.changed_files), (SelectionMode::None, 2));
        assert_eq!(mode_line(&docs), "nothing to run: no test is affected by the changed files");
    }

    #[test]
    fn given_files_are_read_from_the_start_folder() {
        let cwd = Path::new("tests");
        assert_eq!(rooted(cwd, "../src/a.ts"), "src/a.ts");
        assert_eq!(rooted(cwd, "./a.test.ts"), "tests/a.test.ts");
        assert_eq!(rooted(Path::new(""), "src/a.ts"), "src/a.ts");
        assert_eq!(rooted(Path::new(""), "../x.ts"), "../x.ts");
    }

    /// GAF-1068: the skip rule written in the issue before the build.
    #[test]
    fn run_everything_skips_fixtures_examples_and_submodules() {
        let submodules = vec!["vendor/lib".to_string()];
        for (rel, skipped) in [
            ("packages/a", false),
            ("examples/x", true),
            ("packages/a/tests/fixtures/app", true),
            ("testdata", true),
            ("src/__fixtures__/b", true),
            ("pkg/example", true),
            ("vendor/lib", true),
            ("vendor/lib/sub", true),
            ("vendor/library", false),
            ("", false),
            (".", false),
            ("examples-site", false),
            ("fixtures2", false),
            ("packages\\a\\fixture\\c", true),
        ] {
            assert_eq!(skipped_in_fallback(rel, &submodules), skipped, "{rel}");
        }
    }

    #[test]
    fn submodule_paths_reads_the_path_lines_of_gitmodules() {
        let dir = tempfile::tempdir().unwrap();
        assert!(submodule_paths(dir.path()).is_empty());
        fs::write(
            dir.path().join(".gitmodules"),
            "[submodule \"ex\"]\n\tpath = examples\n\turl = https://x/pathname=no\n[submodule \"w\"]\n  path=vendor\\lib/\n\tpathname = nope\n",
        )
        .unwrap();
        assert_eq!(submodule_paths(dir.path()), ["examples", "vendor/lib"]);
    }

    /// GAF-1095 AC1 and AC2: Jest gets every file by path and a JSON report; --print-cmd makes its folder.
    #[test]
    fn jest_runs_files_by_path_and_writes_a_json_report() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["package-lock.json", "jest.config.js", "src/[id]/route.js", "src/[id]/route.test.js"] {
            touch(dir.path(), f);
        }
        let result = select(dir.path(), &["src/[id]/route.js"]);
        assert_eq!(
            result.commands[0].argv,
            ["npx", "jest", "--runTestsByPath", "src/[id]/route.test.js", "--json", "--outputFile=.gaffer/reports/gaffer-jest.json"]
        );
        assert_eq!(print_cmd_line(&result), result.run_command, "the JSON command runs as printed");
        assert_eq!(
            print_cmd_line(&result).as_deref(),
            Some("mkdir -p .gaffer/reports && npx jest --runTestsByPath 'src/[id]/route.test.js' --json --outputFile=.gaffer/reports/gaffer-jest.json")
        );
    }

    /// GAF-1095 AC1 and AC3: pytest writes JUnit, and a bracket path gives its folder.
    #[test]
    fn pytest_writes_junit_and_passes_the_folder_of_a_bracket_path() {
        let dir = tempfile::tempdir().unwrap();
        let fw = framework::Framework::Pytest(framework::PytestConfig::PytestIni(dir.path().join("pytest.ini")));
        let argv = argv_for(dir.path(), fw.clone(), &["tests/test_br[x].py", "tests/test_a.py", "tests/[v]/test_b.py", "test_[c].py"]);
        assert_eq!(argv, ["pytest", "tests", "tests/test_a.py", "."]);
        let argv = with_reporter(dir.path(), &fw, argv, &|_| false);
        assert_eq!(argv.last().map(String::as_str), Some("--junitxml=.gaffer/reports/gaffer-pytest.xml"));
    }

    /// GAF-1099 AC3 and AC4: pytest does not collect a fixture project that running everything skips.
    #[test]
    fn pytest_ignores_the_fixture_projects_running_everything_skips() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["pytest.ini", "tests/test_br[x].py", "tests/unit/test_a.py", "tests/fixtures/app/pytest.ini", "tests/fixtures/app/tests/test_s.py", "tests/fixtures/data/test_d.py"] {
            touch(dir.path(), f);
        }
        let argv = |files: &[&str]| select(dir.path(), files).commands[0].argv.clone();
        assert_eq!(argv(&["pytest.ini"]), ["pytest", "--ignore=tests/fixtures/app", "--junitxml=.gaffer/reports/gaffer-pytest.xml"]);
        assert_eq!(argv(&["tests/test_br[x].py"]), ["pytest", "tests", "--ignore=tests/fixtures/app", "--junitxml=.gaffer/reports/gaffer-pytest.xml"]);
        assert_eq!(argv(&["tests/unit/test_a.py"]), ["pytest", "tests/unit/test_a.py", "--junitxml=.gaffer/reports/gaffer-pytest.xml"]);
    }

    /// GAF-1095 AC8: dotnet test writes TRX.
    #[test]
    fn dotnet_writes_trx() {
        let dir = tempfile::tempdir().unwrap();
        let fw = framework::Framework::DotNet(dir.path().join("A.csproj"));
        let argv = build_run_argv(dir.path(), "npx", &fw, &[], true);
        assert_eq!(with_reporter(dir.path(), &fw, argv, &|_| false), ["dotnet", "test", "--logger", "trx"]);
    }

    /// GAF-1095 AC4: a test in a fixture folder is selected only when it changed itself.
    #[test]
    fn a_test_in_a_fixture_folder_is_selected_only_when_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["pytest.ini", "shop/__init__.py", "shop/money.py", "tests/test_money.py", "tests/fixtures/app/pytest.ini", "tests/fixtures/app/test_money.py"] {
            touch(dir.path(), f);
        }
        for f in ["tests/test_money.py", "tests/fixtures/app/test_money.py"] {
            fs::write(dir.path().join(f), "from shop.money import x\n").unwrap();
        }
        let tests = |files: &[&str]| -> Vec<String> {
            compute(dir.path(), &given(files), true, &[]).affected.into_iter().map(|t| t.test_file).collect()
        };
        assert_eq!(tests(&["shop/money.py"]), ["tests/test_money.py"]);
        assert_eq!(tests(&["tests/fixtures/app/test_money.py"]), ["tests/fixtures/app/test_money.py"]);
    }

    /// GAF-1098 AC1: a changed Rust file with inline tests in an example crate selects itself, alone or with others.
    #[test]
    fn an_inline_tested_file_in_an_example_crate_selects_itself() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"core\"]\nexclude = [\"examples/demo\"]\n"),
            ("core/Cargo.toml", "[package]\nname = \"core\"\n"),
            ("core/src/lib.rs", "pub fn f() {}\n#[cfg(test)]\nmod tests {}\n"),
            ("examples/demo/Cargo.toml", "[package]\nname = \"demo\"\n\n[workspace]\n"),
            ("examples/demo/src/lib.rs", "pub fn hi() {}\n#[cfg(test)]\nmod tests {}\n"),
        ];
        for (f, text) in files {
            touch(root, f);
            fs::write(root.join(f), text).unwrap();
        }
        let got = |changed: &[&str]| {
            let result = compute(root, &given(changed), true, &[]);
            let commands: Vec<(String, String)> = result.commands.iter().map(|c| (c.cwd.clone(), c.run_command.clone())).collect();
            (result.selection.mode, commands)
        };
        let demo = ("examples/demo".to_string(), "cargo test".to_string());
        let core = ("core".to_string(), "cargo test".to_string());
        assert_eq!(got(&["examples/demo/src/lib.rs"]), (SelectionMode::Selected, vec![demo.clone()]));
        assert_eq!(got(&["examples/demo/src/lib.rs", "core/src/lib.rs"]), (SelectionMode::Selected, vec![core, demo]));
    }

    /// GAF-1095 AC5: Maven runs `mvn test` once, at the top pom.
    #[test]
    fn maven_runs_everything_at_the_top_pom() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["pom.xml", "core/pom.xml", "app/pom.xml", "app/src/main/java/App.java"] {
            touch(dir.path(), f);
        }
        fs::write(dir.path().join("pom.xml"), "<modules><module>core</module><module>app</module></modules>").unwrap();
        let result = select(dir.path(), &["app/src/main/java/App.java"]);
        assert_eq!(fallback(&result), (SelectionMode::All, Some(FallbackReason::RunAllFile), Some("app/src/main/java/App.java")));
        let got: Vec<(&str, &str)> = result.commands.iter().map(|c| (c.cwd.as_str(), c.run_command.as_str())).collect();
        assert_eq!(got, [(".", "mvn test --fail-at-end")]);
    }

    /// GAF-1102: a folder with its own settings file that the build above does not `include` runs by
    /// itself; an `includeBuild` build too, as the root's test task does not run its tests.
    #[test]
    fn gradle_runs_a_nested_build_the_root_does_not_include() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["settings.gradle", "build.gradle", "gradlew", "app/build.gradle", "app/settings.gradle", "tools/t/build.gradle", "tools/t/settings.gradle", "inc/build.gradle", "inc/settings.gradle"] {
            touch(dir.path(), f);
        }
        fs::write(dir.path().join("settings.gradle"), "include 'app'\nincludeBuild('inc')\n").unwrap();
        let got: Vec<(String, String)> =
            run_all_commands(dir.path(), Path::new(""), &[]).into_iter().map(|c| (c.cwd, c.run_command)).collect();
        let want = [(".", "./gradlew cleanTest test --continue"), ("inc", "gradle cleanTest test --continue"), ("tools/t", "gradle cleanTest test --continue")];
        assert_eq!(got, want.map(|(a, b)| (a.to_string(), b.to_string())));
    }

    /// GAF-1082 AC5: Gradle runs `./gradlew test` once, at the build with the settings file.
    #[test]
    fn gradle_runs_everything_at_the_settings_build() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["settings.gradle", "build.gradle", "gradlew", "app/build.gradle.kts", "app/src/main/java/App.java"] {
            touch(dir.path(), f);
        }
        let result = select(dir.path(), &["app/src/main/java/App.java"]);
        let got: Vec<(&str, &str)> = result.commands.iter().map(|c| (c.cwd.as_str(), c.run_command.as_str())).collect();
        assert_eq!(got, [(".", "./gradlew cleanTest test --continue")]);
    }

    /// GAF-1105 AC4: Gradle does not run a JavaScript test, so a changed one has no runner.
    #[test]
    fn a_js_test_in_a_gradle_build_has_no_runner() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["settings.gradle", "build.gradle", "gradlew", "web/a.test.js"] {
            touch(dir.path(), f);
        }
        let result = select(dir.path(), &["web/a.test.js"]);
        assert_eq!(fallback(&result), (SelectionMode::All, Some(FallbackReason::NoRunner), Some("web/a.test.js")));
        assert_eq!(result.selection.no_runner, ["web/a.test.js"]);
    }

    /// GAF-1107 AC1: a test with no runner is in `no_runner` only, whatever runs everything.
    #[test]
    fn a_test_with_no_runner_is_not_counted_as_selected() {
        for manifest in ["go.mod", "Cargo.toml", "pom.xml", "pytest.ini", "A.csproj"] {
            let dir = tempfile::tempdir().unwrap();
            for f in [manifest, "web/a.test.js"] {
                touch(dir.path(), f);
            }
            let result = select(dir.path(), &["web/a.test.js"]);
            assert_eq!(result.selection.no_runner, ["web/a.test.js"], "{manifest}");
            assert!(result.affected.is_empty(), "{manifest}");
            assert_eq!((result.selection.selected, result.selection.total, result.total_matches), (0, 0, 0), "{manifest}");
        }
    }

    /// GAF-1095 review: a pom only covers the folders its `<modules>` list.
    #[test]
    fn maven_skips_only_folders_an_aggregator_pom_lists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in ["pom.xml", "core/pom.xml", "backend/pom.xml", "backend/api/pom.xml", "vendored/lib/pom.xml"] {
            touch(root, f);
        }
        fs::write(root.join("pom.xml"), "<project><modules>\n  <module>core</module>\n  <module>./backend/</module>\n  <!-- <module>old</module> -->\n</modules><profiles><profile><modules><module>slow</module></modules></profile></profiles></project>").unwrap();
        fs::write(root.join("backend/pom.xml"), "<modules><module>api</module></modules>").unwrap();
        for (rel, skipped) in [("", false), ("core", true), ("backend", true), ("backend/api", true), ("vendored/lib", false), ("core2", false), ("old", false), ("slow", false)] {
            assert_eq!(in_maven_module(root, Path::new(rel)), skipped, "{rel}");
        }
        let result = select(root, &["pom.xml"]);
        let got: Vec<(&str, &str)> = result.commands.iter().map(|c| (c.cwd.as_str(), c.run_command.as_str())).collect();
        assert_eq!(got, [(".", "mvn test --fail-at-end"), ("vendored/lib", "mvn test --fail-at-end")]);
    }
}
