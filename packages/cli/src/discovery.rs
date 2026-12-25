//! Artifact discovery — find files written during the current test run.
//!
//! Two strategies:
//! - `discover_reports`: files matching the report patterns, gitignored or not.
//! - `discover_context_files`: gitignore-disabled, finds modified non-report files
//!   for diagnostic context (screenshots, logs, etc.).

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ignore::overrides::OverrideBuilder;
use ignore::WalkBuilder;

/// Path segments that indicate test fixtures (not real reports).
const EXCLUDED_SEGMENTS: &[&str] = &["fixtures", "__snapshots__", "examples"];

/// Returns true if the entry is a regular file modified at or after `not_before`.
fn is_fresh_file(entry: &ignore::DirEntry, not_before: SystemTime) -> bool {
    entry.file_type().is_some_and(|ft| ft.is_file())
        && entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .is_some_and(|mtime| mtime >= not_before)
}

/// Folders never searched for reports: dependencies, VCS data and tool caches, too large to walk.
const REPORT_EXCLUDED_DIRS: &[&str] = &["node_modules", ".git", "__pycache__", ".tox", ".venv", "venv", ".gradle", ".m2"];

/// Discover report files matching the given glob patterns, rooted at `root`. `.gitignore` is not
/// read: reports usually sit in ignored build output (`build/`, `target/`). Only returns files
/// modified at or after `not_before` (filters out stale reports from previous runs).
pub fn discover_reports(root: &Path, patterns: &[String], not_before: SystemTime) -> Vec<PathBuf> {
    let mut ob = OverrideBuilder::new(root);
    for pattern in patterns {
        if let Err(e) = ob.add(pattern) {
            eprintln!("[gaffer] Warning: invalid glob pattern '{}': {}", pattern, e);
        }
    }

    let overrides = match ob.build() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("[gaffer] Warning: failed to compile patterns: {}", e);
            return Vec::new();
        }
    };

    let walker = WalkBuilder::new(root)
        .standard_filters(false)
        .overrides(overrides)
        .filter_entry(|e| e.depth() == 0 || !e.file_name().to_str().is_some_and(|n| REPORT_EXCLUDED_DIRS.contains(&n)))
        .build();

    walker
        .flatten()
        .filter(|entry| is_fresh_file(entry, not_before))
        // Only below `root`, so a run started inside an `examples` folder reads its own report.
        .filter(|entry| !is_fixture_path(entry.path().strip_prefix(root).unwrap_or(entry.path())))
        .map(ignore::DirEntry::into_path)
        .collect()
}

/// True when `rel`, a path relative to the repository root, matches a default report pattern.
pub fn is_report_path(rel: &str) -> bool {
    let mut ob = OverrideBuilder::new("");
    for pattern in crate::config::DEFAULT_REPORT_PATTERNS {
        let _ = ob.add(pattern);
    }
    ob.build().is_ok_and(|o| o.matched(rel, false).is_whitelist())
}

/// Held while a `gaffer test` reads the reports written in `dir`: `<store dir>/runs/<key>.lock`,
/// beside it `<key>.dir`, the folder's path and then the command's arguments, separated by NUL (no argument can hold one), and
/// `<key>.read`, the reports its runs read as their own. The OS drops the lock when gaffer exits.
pub struct RunLock {
    _file: std::fs::File,
    runs: PathBuf,
    key: String,
}

/// Another `gaffer test` run of this store: the folder it runs in and its command.
#[derive(Clone)]
pub struct OtherRun {
    pub dir: PathBuf,
    pub argv: Vec<String>,
}

/// One version of the report at `path`: its fingerprint and path, as a line of a `.read` file.
fn report_version(path: &Path) -> Option<String> {
    let (modified, size, hash) = fingerprint(path)?;
    Some(format!("{} {size} {hash}\t{}", modified.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos(), path.display()))
}

/// Write `body` to `file` by renaming it into place, so another run never reads half of it.
fn write_whole(file: &Path, body: &str) -> std::io::Result<()> {
    let mut partial = file.as_os_str().to_owned();
    partial.push(".tmp");
    std::fs::write(&partial, body).and_then(|()| std::fs::rename(&partial, file))
}

impl RunLock {
    /// Lock `dir`, first saying so on stderr and waiting when another run holds it. `None`
    /// after a warning when the lock file cannot be made: the run goes on unlocked.
    pub fn acquire(store_dir: &Path, dir: &Path, argv: &[String]) -> Option<Self> {
        let runs = store_dir.join("runs");
        // FNV-1a: stable across gaffer builds, unlike `DefaultHasher`.
        let hash = dir.to_string_lossy().bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3));
        let key = format!("{hash:016x}");
        let opened = std::fs::create_dir_all(&runs).and_then(|()| {
            std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(runs.join(format!("{key}.lock")))
        });
        let file = match opened {
            Ok(file) => file,
            Err(e) => {
                eprintln!("[gaffer] Warning: could not create a lock in {}: {}; a second run here at the same time could count this run's tests", runs.display(), e);
                return None;
            }
        };
        if let Err(std::fs::TryLockError::WouldBlock) = file.try_lock() {
            eprintln!("[gaffer] Another gaffer test is running in {}: waiting for it to finish, so neither reads the other's reports.", dir.display());
        }
        if let Err(e) = file.lock() {
            eprintln!("[gaffer] Warning: could not lock {}: {}", runs.display(), e);
        }
        let _ = write_whole(&runs.join(format!("{key}.dir")), &format!("{}\0{}", dir.display(), argv.join("\0")));
        Some(RunLock { _file: file, runs, key })
    }

    /// The other `gaffer test` runs of this store running right now, or started at or after
    /// `since` (their `.dir` was written then), so a run that came and went is named too.
    pub fn others(&self, since: SystemTime) -> Vec<OtherRun> {
        let Ok(entries) = std::fs::read_dir(&self.runs) else { return Vec::new() };
        let started = |p: &Path| std::fs::metadata(p.with_extension("dir")).and_then(|m| m.modified()).is_ok_and(|t| t >= since);
        entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "lock") && p.file_stem().is_some_and(|s| *s != *self.key))
            .filter(|p| started(p) || std::fs::File::open(p).is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock))))
            .filter_map(|p| std::fs::read_to_string(p.with_extension("dir")).ok())
            .filter_map(|run| {
                let mut fields = run.split('\0');
                Some(OtherRun { dir: PathBuf::from(fields.next()?), argv: fields.map(str::to_string).collect() })
            })
            .collect()
    }

    /// Record `reports` as written by this run, so a run that ends later leaves them out. Records
    /// of a report since replaced or deleted are dropped.
    pub fn claim(&self, reports: &[PathBuf]) {
        let file = self.runs.join(format!("{}.read", self.key));
        let old = std::fs::read_to_string(&file).unwrap_or_default();
        let current = old.lines().filter(|l| l.split_once('\t').and_then(|(_, p)| report_version(Path::new(p))).as_deref() == Some(*l));
        let lines: Vec<String> = current.map(str::to_string).chain(reports.iter().filter_map(|p| report_version(p))).collect();
        if let Err(e) = write_whole(&file, &lines.join("\n")) {
            eprintln!("[gaffer] Warning: could not write {}: {}; another run could count this run's tests", file.display(), e);
        }
    }

    /// Those of `reports` that a run in another folder recorded as its own.
    pub fn claimed_by_others(&self, reports: &[PathBuf]) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(&self.runs) else { return Vec::new() };
        let claimed: std::collections::HashSet<String> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "read") && p.file_stem().is_some_and(|s| *s != *self.key))
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .flat_map(|f| f.lines().map(str::to_string).collect::<Vec<_>>())
            .collect();
        reports.iter().filter(|p| report_version(p).is_some_and(|v| claimed.contains(&v))).cloned().collect()
    }
}

/// Each report file present before a run, keyed by path, with its (mtime, size, content hash).
pub type Snapshot = HashMap<PathBuf, (SystemTime, u64, u64)>;

fn fingerprint(path: &Path) -> Option<(SystemTime, u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mut hasher = DefaultHasher::new();
    std::fs::read(path).ok()?.hash(&mut hasher);
    Some((meta.modified().ok()?, meta.len(), hasher.finish()))
}

/// Fingerprint every file matching `patterns` before the run, so `changed_since` can tell a
/// report the run wrote from one it left untouched, whatever the filesystem clock's resolution.
pub fn snapshot_reports(project_root: &Path, patterns: &[String]) -> Snapshot {
    discover_reports(project_root, patterns, SystemTime::UNIX_EPOCH)
        .into_iter()
        .filter_map(|path| fingerprint(&path).map(|print| (path, print)))
        .collect()
}

/// Keep the files that are new since `before`, or whose mtime, size or content changed.
pub fn changed_since(files: Vec<PathBuf>, before: &Snapshot) -> Vec<PathBuf> {
    files.into_iter().filter(|path| before.get(path).is_none_or(|old| fingerprint(path).as_ref() != Some(old))).collect()
}

/// Directories excluded from context file discovery at any nesting depth.
/// Pruned in `filter_entry()` — the walker never descends into them.
const CONTEXT_EXCLUDED_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".gaffer",
    ".next",
    ".nuxt",
    ".turbo",
    ".svelte-kit",
    "target",
    "dist",
    "__pycache__",
    ".tox",
    ".venv",
    "venv",
    ".gradle",
    ".m2",
];

/// `bin/` and `obj/` beside a `*.csproj`: .NET build output. A `bin/` elsewhere (`src/bin` in Rust) is source.
fn is_dotnet_build_output(name: &str, path: &Path) -> bool {
    matches!(name, "bin" | "obj")
        && path.parent().and_then(|p| std::fs::read_dir(p).ok()).is_some_and(|entries| {
            entries.flatten().any(|e| e.path().extension().is_some_and(|x| x == "csproj"))
        })
}

/// Maximum entries per top-level subdirectory before bailing out (layer 2).
const SUBTREE_ENTRY_LIMIT: usize = 1000;

/// Maximum total context files returned (layer 3).
const CONTEXT_FILE_CAP: usize = 50;

/// Discover files modified during the test run that aren't test reports.
/// Does not respect .gitignore rules — gitignored files like test-results/ and
/// logs/ are valuable context. Uses three layers of noise filtering:
/// known exclusions (`CONTEXT_EXCLUDED_DIRS`), subtree bail-out at
/// `SUBTREE_ENTRY_LIMIT` entries, and a `CONTEXT_FILE_CAP`-file result cap.
/// Paths in the returned vec are relative to `project_root`.
pub fn discover_context_files(
    project_root: &Path,
    not_before: SystemTime,
    exclude: &[PathBuf],
) -> Vec<PathBuf> {
    use std::collections::HashSet;

    let exclude_set: HashSet<&Path> = exclude.iter().map(|p| p.as_path()).collect();

    // Entry counts per immediate child directory of project root (layer 2).
    let mut subtree_counts: HashMap<PathBuf, usize> = HashMap::new();
    let mut walk_errors: usize = 0;
    let mut found: Vec<PathBuf> = Vec::new();

    let walker = WalkBuilder::new(project_root)
        .hidden(false)
        .git_ignore(false)
        .ignore(false)
        .filter_entry(|e| {
            if let Some(name) = e.file_name().to_str() {
                if e.depth() > 0 && (CONTEXT_EXCLUDED_DIRS.contains(&name) || is_dotnet_build_output(name, e.path())) {
                    return false;
                }
            }
            true
        })
        .build();

    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                walk_errors += 1;
                continue;
            }
        };

        let path = entry.path();

        // Layer 2: bail out of subtrees with too many entries.
        if let Ok(rel) = path.strip_prefix(project_root) {
            if let Some(top_component) = rel.components().next() {
                let top_dir = PathBuf::from(top_component.as_os_str());
                let count = subtree_counts.entry(top_dir.clone()).or_insert(0);
                *count += 1;
                if *count == SUBTREE_ENTRY_LIMIT + 1 {
                    eprintln!(
                        "[gaffer] Warning: skipping '{}/': exceeded {} entries during context discovery",
                        top_dir.display(),
                        SUBTREE_ENTRY_LIMIT,
                    );
                }
                if *count > SUBTREE_ENTRY_LIMIT {
                    continue;
                }
            }
        }

        if !is_fresh_file(&entry, not_before) {
            continue;
        }

        // Exclude files already parsed as reports (compared before relativizing).
        if exclude_set.contains(path) {
            continue;
        }

        let rel_path = path.strip_prefix(project_root)
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|_| path.to_path_buf());

        found.push(rel_path);

        // Layer 3: result cap
        if found.len() >= CONTEXT_FILE_CAP {
            eprintln!(
                "[gaffer] Warning: context file limit reached ({}), some files omitted",
                CONTEXT_FILE_CAP,
            );
            break;
        }
    }

    if walk_errors > 0 {
        eprintln!(
            "[gaffer] Warning: {} entries skipped during context file discovery (permission denied or I/O error)",
            walk_errors,
        );
    }

    found.sort();
    found
}

/// Returns true if the path contains segments that indicate it's a test fixture.
fn is_fixture_path(path: &Path) -> bool {
    path.components().any(|c| {
        if let std::path::Component::Normal(s) = c {
            if let Some(s) = s.to_str() {
                return EXCLUDED_SEGMENTS.contains(&s);
            }
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_runs_command_is_read_back_whole() {
        let store = tempfile::tempdir().unwrap();
        let argv = ["sh".to_string(), "-c".to_string(), "npx jest\nexit 0".to_string()];
        let _running = RunLock::acquire(store.path(), Path::new("/r/a"), &argv).unwrap();
        let others = RunLock::acquire(store.path(), Path::new("/r/b"), &[]).unwrap().others(SystemTime::now());
        assert_eq!(others.len(), 1);
        assert_eq!((others[0].dir.as_path(), others[0].argv.as_slice()), (Path::new("/r/a"), &argv[..]));
    }

    #[test]
    fn a_claim_does_not_cover_a_report_rewritten_with_the_same_mtime() {
        let store = tempfile::tempdir().unwrap();
        let report = store.path().join("junit.xml");
        std::fs::write(&report, "one").unwrap();
        let mtime = std::fs::metadata(&report).unwrap().modified().unwrap();
        let reports = [report.clone()];
        RunLock::acquire(store.path(), Path::new("/r/a"), &[]).unwrap().claim(&reports);
        let other = RunLock::acquire(store.path(), Path::new("/r/b"), &[]).unwrap();
        assert_eq!(other.claimed_by_others(&reports), reports);
        std::fs::write(&report, "two").unwrap();
        std::fs::File::options().write(true).open(&report).unwrap().set_modified(mtime).unwrap();
        assert!(other.claimed_by_others(&reports).is_empty());
    }

    #[test]
    fn context_files_leave_out_dotnet_build_output() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["Tests/Tests.csproj", "Tests/bin/Debug/Tests.dll", "Tests/obj/project.assets.json", "src/bin/tool.rs"] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        let found = discover_context_files(dir.path(), SystemTime::UNIX_EPOCH, &[]);
        let mut found = found;
        found.sort();
        assert_eq!(found, [PathBuf::from("Tests/Tests.csproj"), PathBuf::from("src/bin/tool.rs")]);
    }
}
