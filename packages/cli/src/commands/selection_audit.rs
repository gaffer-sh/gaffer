//! On a full `gaffer test` run, which failed tests `--affected` would have skipped (GAF-1057).

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use gaffer_core::graph::{rust_workspace_crates, walk_dirs};
use gaffer_core::types::{
    AffectedCommand, AffectedTestsResult, ClassificationResult, FailureClassification, MissedTest, SelectionAudit, SelectionMode, TestEvent,
    TestIntelligence,
};
use gaffer_core::GafferCore;

use crate::framework::{self, Framework};
use crate::git;

/// How long a finished run waits for an audit that is still going before it drops it.
const GRACE: Duration = Duration::from_secs(2);

/// The audit's one process under way, a git command or the selection, where the Ctrl-C handler
/// can reach it.
static RUNNING: Mutex<Running> = Mutex::new(Running { process: None, stopped: false });

struct Running {
    process: Option<Child>,
    /// No further process may start.
    stopped: bool,
}

/// The changed files and all that the selection printed; `None` when there is nothing to audit.
type Selection = Result<Option<(Vec<String>, String)>>;

/// An audit under way beside the test command. Dropping it stops its work.
pub struct Audit {
    root: PathBuf,
    /// Sent once the selection ends.
    selection: Receiver<Selection>,
}

impl Drop for Audit {
    fn drop(&mut self) {
        stop();
    }
}

/// Stop the audit's process, if one is under way, and start no other. The selection never opens
/// the store, so it leaves no lock.
pub fn stop() {
    let Ok(mut running) = RUNNING.lock() else { return };
    running.stopped = true;
    if let Some(mut process) = running.process.take() {
        let _ = process.kill();
        // Reaped, so no zombie is left where nothing adopts it (a container with no init). Not
        // for longer than this: a process stuck on a dead disk does not end when killed.
        for _ in 0..100 {
            if !matches!(process.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// `Command::output` without stderr, for a process that `stop` can end. An error once it did.
fn output(command: &mut Command) -> std::io::Result<Output> {
    let lock = || RUNNING.lock().map_err(|e| std::io::Error::other(e.to_string()));
    let stopped = || std::io::Error::other("stopped");
    let mut running = lock()?;
    if running.stopped {
        return Err(stopped());
    }
    let mut process = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let pipe = process.stdout.take();
    running.process = Some(process);
    drop(running);

    let mut stdout = Vec::new();
    let read = pipe.map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut stdout));
    // Polled, so `stop` can reach a process that closed its stdout and did not end.
    let status = loop {
        let mut running = lock()?;
        if let Some(status) = running.process.as_mut().ok_or_else(stopped)?.try_wait()? {
            running.process = None;
            break status;
        }
        drop(running);
        std::thread::sleep(Duration::from_millis(1));
    };
    read?;
    Ok(Output { status, stdout, stderr: Vec::new() })
}

fn warn(error: &str) {
    eprintln!("[gaffer] Warning: could not check what --affected would have selected: {error}");
}

/// Read the files changed in the checkout at `root` and select from them, on a thread of its own:
/// the test command waits for none of it (GAF-1138).
pub fn start(root: &Path) -> Audit {
    let (send, selection) = channel();
    let dir = root.to_path_buf();
    // Without a thread there is no audit, as with any other work that does not end in time.
    let _ = std::thread::Builder::new().spawn(move || {
        let selection = select(&dir);
        if RUNNING.lock().is_ok_and(|running| !running.stopped) {
            let _ = send.send(selection);
        }
    });
    Audit { root: root.to_path_buf(), selection }
}

/// `None` with no git checkout, no changed file, or no base to compare against (a shallow clone).
/// The selection is `gaffer affected-tests` as a process of its own: the run does not show what
/// it prints, and it is the selection `--affected` makes.
fn select(root: &Path) -> Selection {
    let changed_files = match git::changed_files_with(root, None, output).1 {
        Ok(files) if !files.is_empty() => files,
        // Any other reason is a checkout with nothing to compare against, which is no failure.
        Err(why) if why.ends_with(" failed") => anyhow::bail!(why),
        _ => return Ok(None),
    };
    let gaffer = std::env::current_exe()?;
    let printed = output(Command::new(gaffer).arg("affected-tests").args(changed_files.iter().map(|f| format!("--files={f}"))).current_dir(root))?;
    Ok(Some((changed_files, String::from_utf8(printed.stdout)?)))
}

impl Audit {
    /// Compare the selection with this run's failures and store the result with the run.
    /// `None` after a warning when that fails, and with no word when there is nothing to audit or
    /// the work is still going after `GRACE`.
    pub fn record(self, core: &GafferCore, run_id: &str, tests: &[TestEvent], failures: &ClassificationResult, intelligence: Option<&TestIntelligence>) -> Option<SelectionAudit> {
        let audit = self.finish(tests, failures, intelligence).and_then(|audit| {
            if let Some(audit) = &audit {
                core.record_selection_audit(run_id, audit)?;
            }
            Ok(audit)
        });
        audit.inspect_err(|e| warn(&format!("{e:#}"))).ok().flatten()
    }

    fn finish(&self, tests: &[TestEvent], failures: &ClassificationResult, intelligence: Option<&TestIntelligence>) -> Result<Option<SelectionAudit>> {
        let Ok(selection) = self.selection.recv_timeout(GRACE) else { return Ok(None) };
        let Some((changed_files, output)) = selection? else { return Ok(None) };
        let result: AffectedTestsResult = serde_json::from_str(&output).context("gaffer affected-tests printed no selection")?;
        let failures = &failures.classified_failures;
        let mut audit = SelectionAudit {
            changed_files,
            selected: (result.selection.mode != SelectionMode::All).then_some(result.selection.selected),
            failed: failures.len(),
            missed: 0,
            unplaced: 0,
            missed_tests: Vec::new(),
        };
        if audit.selected.is_none() || failures.is_empty() {
            return Ok(Some(audit));
        }
        let flaky: HashSet<(&str, &str)> = intelligence.into_iter().flat_map(|i| &i.flaky_tests).map(|t| (t.file_path.as_str(), t.test_name.as_str())).collect();
        let events: HashMap<(Option<&str>, &str), &TestEvent> = tests.iter().map(|t| ((t.file_path.as_deref(), t.name.as_str()), t)).collect();
        let selected = Selected::new(&self.root, result.affected.into_iter().map(|t| t.test_file).collect(), result.commands);
        for f in failures {
            let known = matches!(f.classification, FailureClassification::Flaky | FailureClassification::PreExisting);
            if known || flaky.contains(&(f.file_path.as_deref().unwrap_or(""), f.name.as_str())) {
                continue;
            }
            match events.get(&(f.file_path.as_deref(), f.name.as_str())).and_then(|t| selected.runs(t)) {
                Some(true) => {}
                Some(false) => audit.missed_tests.push(MissedTest { name: f.name.clone(), file: f.file_path.clone(), classification: f.classification.clone() }),
                None => audit.unplaced += 1,
            }
        }
        audit.missed = audit.missed_tests.len();
        Ok(Some(audit))
    }
}

/// The selected test files, relative to `root`, the commands that run them, and what is needed to find a failed test among them.
struct Selected<'a> {
    root: &'a Path,
    files: Vec<String>,
    commands: Vec<AffectedCommand>,
    /// Every file of the repository by file name, read when a report's path is not one from the root.
    by_name: OnceCell<HashMap<std::ffi::OsString, Vec<PathBuf>>>,
    /// Folder and name of each crate.
    crates: OnceCell<Vec<(PathBuf, String)>>,
    /// Folder and module path of each `go.mod`.
    go_modules: OnceCell<Vec<(PathBuf, String)>>,
}

impl<'a> Selected<'a> {
    fn new(root: &'a Path, files: Vec<String>, commands: Vec<AffectedCommand>) -> Self {
        Selected { root, files, commands, by_name: OnceCell::new(), crates: OnceCell::new(), go_modules: OnceCell::new() }
    }

    /// Whether the selected files run `test`; `None` when its report does not say where it is.
    /// Cargo, Go, Maven, Gradle and .NET reports name no file: those runners run a target, a
    /// package or a build as a whole.
    fn runs(&self, test: &TestEvent) -> Option<bool> {
        if self.files.is_empty() {
            return Some(false);
        }
        if let Some(file) = &test.file_path {
            let file = self.file(file, test.package.as_deref())?;
            return Some(self.files.contains(&file));
        }
        if let Some(suite) = &test.suite {
            if let Some(runs) = self.runs_cargo(suite) {
                return Some(runs);
            }
            // gotestsum: the package's import path.
            if let Some(dir) = self.go_package(suite) {
                return Some(self.files.iter().any(|f| f.ends_with(".go") && Path::new(f).parent() == Some(dir.as_path())));
            }
        }
        let package = Path::new(test.package.as_deref().unwrap_or(""));
        match framework::detect_frameworks(&self.root.join(package)).as_slice() {
            [Framework::DotNet(_)] => Some(self.files.iter().any(|f| Path::new(f).starts_with(package))),
            [Framework::Maven | Framework::Gradle(_)] => {
                let dir = self.root.join(package);
                Some(self.commands.iter().any(|c| matches!(c.framework.as_str(), "maven" | "gradle") && dir.starts_with(self.root.join(&c.cwd))))
            }
            _ => None,
        }
    }

    fn crates(&self) -> &[(PathBuf, String)] {
        self.crates.get_or_init(|| rust_workspace_crates(self.root).into_iter().map(|c| (c.dir, c.name)).collect())
    }

    fn go_modules(&self) -> &[(PathBuf, String)] {
        self.go_modules.get_or_init(|| {
            let module = |dir: PathBuf| {
                let text = std::fs::read_to_string(dir.join("go.mod")).ok()?;
                let path = text.lines().find_map(|l| l.trim().strip_prefix("module "))?.split("//").next()?.trim().trim_matches('"').to_string();
                Some((dir, path))
            };
            walk_dirs(self.root).filter_map(module).collect()
        })
    }

    /// Whether the selected commands run a nextest suite, `<crate>` or `<crate>::<target>`; `None`
    /// when it names no crate. A command with `--test <target>` runs those targets alone.
    fn runs_cargo(&self, suite: &str) -> Option<bool> {
        let (name, target) = suite.split_once("::").unwrap_or((suite, ""));
        let krate = self.crates().iter().find(|(_, n)| n == name)?;
        let mut of_crate = self.commands.iter().filter(|c| c.framework == "cargo" && self.root.join(&c.cwd) == krate.0);
        Some(of_crate.any(|c| {
            let mut targets = c.argv.windows(2).filter(|w| w[0] == "--test").map(|w| w[1].as_str()).peekable();
            targets.peek().is_none() || targets.any(|t| t == target)
        }))
    }

    /// The folder, relative to the root, of the Go package with this import path.
    fn go_package(&self, import: &str) -> Option<PathBuf> {
        let dirs = self.go_modules().iter().filter_map(|(dir, module)| {
            let sub = import.strip_prefix(module.as_str()).filter(|s| s.is_empty() || s.starts_with('/'))?;
            Some(dir.join(sub.trim_start_matches('/')))
        });
        dirs.filter(|d| d.is_dir()).max_by_key(|d| d.components().count())?.strip_prefix(self.root).ok().map(Path::to_path_buf)
    }

    /// A report's `file` relative to the root. A path that is not one from the root (Playwright
    /// writes it from its `testDir`) is the one file below `package` that ends with it, if only one does.
    fn file(&self, file: &str, package: Option<&str>) -> Option<String> {
        let relative = |p: &Path| p.strip_prefix(self.root).ok().map(|p| p.to_string_lossy().replace('\\', "/"));
        let file = file.replace('\\', "/");
        let whole = self.root.join(file.trim_start_matches("./"));
        if whole.is_file() {
            return relative(&whole);
        }
        let below = self.root.join(package.unwrap_or(""));
        let tail = whole.strip_prefix(&below).ok()?;
        let by_name = self.by_name.get_or_init(|| {
            let mut index: HashMap<_, Vec<PathBuf>> = HashMap::new();
            for entry in walk_dirs(self.root).filter_map(|d| std::fs::read_dir(d).ok()).flatten().flatten() {
                index.entry(entry.file_name()).or_default().push(entry.path());
            }
            index
        });
        let mut found = by_name.get(tail.file_name()?)?.iter().filter(|p| p.starts_with(&below) && p.ends_with(tail));
        match (found.next(), found.next()) {
            (Some(only), None) => relative(only),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::affected_tests;
    use gaffer_core::types::AffectedTest;

    fn write(root: &Path, file: &str, text: &str) {
        std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        std::fs::write(root.join(file), text).unwrap();
    }

    /// (file, suite, package) of a failed test, as its runner's report gives them.
    fn runs(root: &Path, selected: &[&str], (file, suite, package): (Option<&str>, &str, Option<&str>)) -> Option<bool> {
        let test: TestEvent = serde_json::from_value(serde_json::json!({
            "name": "t", "status": "failed", "duration": 1.0, "file_path": file, "suite": suite, "package": package,
        }))
        .unwrap();
        let affected: Vec<AffectedTest> = selected
            .iter()
            .map(|f| AffectedTest { test_file: f.to_string(), confidence: 1.0, strategy: String::new(), source_file: String::new(), signals: Vec::new() })
            .collect();
        let commands = affected_tests::build_commands(root, &affected, false);
        Selected::new(root, selected.iter().map(|f| f.to_string()).collect(), commands).runs(&test)
    }

    /// GAF-1138: a process that ended and one that was stopped are both reaped, and none starts after.
    #[cfg(unix)]
    fn no_process_of_the_audit_is_left_a_zombie() {
        // `ps` lists a zombie too.
        let listed = |pid: &str| Command::new("ps").args(["-p", pid]).output().unwrap().status.success();
        let ended = output(Command::new("sh").args(["-c", "echo $$; exit 3"])).unwrap();
        assert_eq!(ended.status.code(), Some(3));
        assert!(!listed(String::from_utf8(ended.stdout).unwrap().trim()), "a process that ended");

        let hung = std::thread::spawn(|| output(Command::new("sleep").arg("60")).map(|o| o.status));
        let pid = loop {
            if let Some(process) = &RUNNING.lock().unwrap().process {
                break process.id().to_string();
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(listed(&pid));
        stop();
        assert!(!listed(&pid), "a process that was stopped");
        assert!(hung.join().unwrap().is_err());
        assert!(output(&mut Command::new("true")).is_err(), "nothing starts once stopped");
    }

    /// AC5: a failure inside the audit leaves the run without one, and nothing else.
    /// One test with the zombie check, which must come first: dropping an audit stops all of them.
    #[test]
    fn an_audit_that_ends_leaves_no_process_and_one_that_fails_no_result() {
        #[cfg(unix)]
        no_process_of_the_audit_is_left_a_zombie();
        let dir = tempfile::tempdir().unwrap();
        let core = GafferCore::open(serde_json::from_value(serde_json::json!({ "project_root": dir.path() })).unwrap(), &dir.path().join("data.db")).unwrap();
        for printed in ["", "git version 2"] {
            let (send, selection) = channel();
            send.send(Ok(Some((vec!["a.ts".into()], printed.into())))).unwrap();
            let audit = Audit { root: dir.path().to_path_buf(), selection };
            let none = ClassificationResult { baseline_branch: None, classified_failures: Vec::new() };
            assert_eq!(audit.record(&core, "run", &[], &none, None), None, "{printed}");
        }
        assert_eq!(core.query_selection().unwrap().runs_audited, 0);
        let audit = SelectionAudit { changed_files: Vec::new(), selected: None, failed: 0, missed: 0, unplaced: 0, missed_tests: Vec::new() };
        assert!(core.record_selection_audit("no such run", &audit).is_err(), "a write that stores nothing is an error");
    }

    #[test]
    fn a_failed_test_is_found_among_the_selected_files_of_its_runner() {
        let dir = tempfile::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        for (file, text) in [
            ("web/package.json", "{}"), ("web/src/a.test.ts", ""), ("web/src/b.test.ts", ""), ("web/e2e/login.spec.ts", ""),
            ("web/x/same.spec.ts", ""), ("web/y/same.spec.ts", ""),
            ("core/Cargo.toml", "[package]\nname = \"core-lib\"\n"), ("core/src/lib.rs", ""),
            ("cli/Cargo.toml", "[package]\nname = \"cli\"\n"), ("cli/src/main.rs", ""), ("cli/tests/it.rs", ""),
            ("svc/go.mod", "module example.com/shop\n"), ("svc/cart/cart.go", "package cart\n"), ("svc/pay/pay.go", "package pay\n"), ("svc/e2e/e2e_test.go", "package e2e\n"),
            ("app/pom.xml", "<project/>"), ("app/core/pom.xml", "<project/>"), ("lib/pom.xml", "<project/>"), ("Shop.Tests/Shop.Tests.csproj", "Microsoft.NET.Test.Sdk"),
        ] {
            write(root, file, text);
        }
        let selected = ["web/src/a.test.ts", "web/e2e/login.spec.ts", "core/src/lib.rs", "svc/cart/cart_test.go"];
        let cases = [
            ((Some("web/src/a.test.ts"), "a", Some("web")), Some(true)),
            ((Some("./web/src/a.test.ts"), "a", None), Some(true)),
            ((Some("web/src/b.test.ts"), "b", Some("web")), Some(false)),
            // Playwright names a file from its testDir.
            ((Some("web/login.spec.ts"), "", Some("web")), Some(true)),
            ((Some("web/same.spec.ts"), "", Some("web")), None),
            ((None, "core-lib", None), Some(true)),
            ((None, "core-lib::it", None), Some(true)),
            ((None, "cli", None), Some(false)),
            ((None, "example.com/shop/cart", None), Some(true)),
            ((None, "example.com/shop/pay", None), Some(false)),
            // A package of only `_test.go` files.
            ((None, "example.com/shop/e2e", None), Some(false)),
            ((None, "com.example.MathTest", Some("app")), Some(false)),
            ((None, "Shop.CartTests", Some("Shop.Tests")), Some(false)),
            // jest-junit without `addFileAttribute`: the report does not say which file.
            ((None, "math", Some("web")), None),
        ];
        for (test, expected) in cases {
            assert_eq!(runs(root, &selected, test), expected, "{test:?}");
        }
        // `cargo test --test it` runs that one target.
        assert_eq!(runs(root, &["cli/tests/it.rs"], (None, "cli::it", None)), Some(true));
        assert_eq!(runs(root, &["cli/tests/it.rs"], (None, "cli", None)), Some(false));
        assert_eq!(runs(root, &[], (None, "math", Some("web"))), Some(false), "nothing selected runs no test");
        assert_eq!(runs(root, &["app/src/test/java/ATest.java"], (None, "com.example.MathTest", Some("app"))), Some(true));
        assert_eq!(runs(root, &["app/src/test/java/ATest.java"], (None, "com.example.MathTest", Some("app/core"))), Some(true), "a module of the build");
        assert_eq!(runs(root, &["app/src/test/java/ATest.java"], (None, "com.example.MathTest", Some("lib"))), Some(false), "another build");
    }
}
