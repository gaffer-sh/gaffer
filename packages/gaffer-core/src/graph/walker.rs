//! Walk a project tree and build an `ImportGraph` from all source files.
//!
//! `build_graph` is the one entry point: a full in-memory build on every call.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use walkdir::{DirEntry, WalkDir};

use super::{
    GoExtractor, ImportExtractor, ImportGraph, PythonExtractor, RustExtractor, TypeScriptExtractor,
};

/// Hard cap on files scanned. Beyond this, the graph is partial — better
/// to return *something* than to hang on a giant monorepo.
const MAX_FILES: usize = 10_000;

/// Directory names skipped during the walk (matched anywhere in the tree).
/// Conservative defaults across language ecosystems. A future improvement
/// is to honor `.gitignore` instead of (or in addition to) this list.
const SKIP_DIRS: &[&str] = &[
    // VCS / tooling
    ".git",
    ".hg",
    ".svn",
    // JS/TS ecosystem
    "node_modules",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".output",
    ".turbo",
    ".vercel",
    "coverage",
    ".cache",
    // Rust
    "target",
    // Python
    "__pycache__",
    ".venv",
    "venv",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "site-packages",
    ".tox",
    "egg-info",
    // Ruby
    "vendor",
    ".bundle",
    // Java / Kotlin / Android / iOS
    ".gradle",
    ".idea",
    "Pods",
    "DerivedData",
    // Go vendoring lives under `vendor/` (shared with Ruby above)
    // Tool-specific
    ".gaffer",
    // Worktree-style sibling checkouts of the same repo. Without these,
    // the walker double-counts every source file and the Rust crate
    // index can resolve crates to the wrong copy.
    "worktrees",
    ".worktrees",
];

/// Bundle of language-specific extractors keyed by file extension.
/// The extractors own per-project state (crate/package/module indexes)
/// that's lazy-built on first resolution call, so the bundle should
/// outlive a single graph build but not be reused across project roots.
struct Extractors {
    extractors: Vec<Box<dyn ImportExtractor>>,
    by_ext: HashMap<&'static str, usize>,
}

impl Extractors {
    fn new() -> Self {
        let extractors: Vec<Box<dyn ImportExtractor>> = vec![
            Box::new(TypeScriptExtractor::new()),
            Box::new(RustExtractor::new()),
            Box::new(PythonExtractor::new()),
            Box::new(GoExtractor::new()),
        ];
        let mut by_ext = HashMap::new();
        for (i, ex) in extractors.iter().enumerate() {
            for ext in ex.extensions() {
                by_ext.insert(*ext, i);
            }
        }
        Self { extractors, by_ext }
    }

    fn for_extension(&self, ext: &str) -> Option<&dyn ImportExtractor> {
        self.by_ext.get(ext).map(|i| self.extractors[*i].as_ref())
    }
}

/// Build an import graph for the project rooted at `project_root`.
/// Returns the graph plus a count of files scanned (for diagnostics).
pub fn build_graph(project_root: &Path) -> (ImportGraph, usize) {
    let mut graph = ImportGraph::new();
    let mut scanned: usize = 0;
    let extractors = Extractors::new();

    for entry in walk(project_root) {
        if scanned >= MAX_FILES {
            break;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let ext = match path.extension().and_then(|e| e.to_str()) {
            Some(e) => e,
            None => continue,
        };
        let extractor = match extractors.for_extension(ext) {
            Some(e) => e,
            None => continue,
        };

        scanned += 1;
        let rel = match path.strip_prefix(project_root) {
            Ok(r) => r.to_path_buf(),
            Err(_) => continue,
        };

        let source = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[gaffer] graph: skipping {}: {}", rel.display(), e);
                continue;
            }
        };

        for spec in extractor.extract_imports(&source) {
            for target in extractor.resolve_many(&spec, path, project_root) {
                graph.add_edge(rel.clone(), target);
            }
        }
    }

    (graph, scanned)
}

/// File extensions the import extractors handle.
pub fn source_extensions() -> Vec<&'static str> {
    Extractors::new().by_ext.into_keys().collect()
}

/// Every directory the graph walk visits under `project_root` (absolute paths), root included.
pub fn walk_dirs(project_root: &Path) -> impl Iterator<Item = PathBuf> {
    walk(project_root)
        .filter(|e| e.file_type().is_dir())
        .map(walkdir::DirEntry::into_path)
}

pub(super) fn walk(project_root: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
    WalkDir::new(project_root)
        .into_iter()
        .filter_entry(|e| !is_skipped_dir(e))
        .filter_map(|res| match res {
            Ok(e) => Some(e),
            Err(err) => {
                // Permission denied, broken symlink, transient I/O — keep
                // walking, but make the failure visible so users don't get
                // silently-incomplete affected-tests results.
                eprintln!("[gaffer] graph: walk error: {}", err);
                None
            }
        })
}

fn is_skipped_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    entry
        .file_name()
        .to_str()
        .map(|n| SKIP_DIRS.contains(&n))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn builds_graph_for_simple_project() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();

        // a.ts imports b
        fs::write(
            src.join("a.ts"),
            "import { thing } from './b';\nexport const x = thing;",
        )
        .unwrap();
        // b.ts imports c
        fs::write(
            src.join("b.ts"),
            "import c from './c';\nexport const thing = c;",
        )
        .unwrap();
        // c.ts has no imports
        fs::write(src.join("c.ts"), "export default 42;").unwrap();

        let (graph, scanned) = build_graph(dir.path());
        assert_eq!(scanned, 3);
        assert_eq!(graph.node_count(), 3);
        assert_eq!(graph.edge_count(), 2);

        // Reverse-reachable from c should find both b and a (depth >= 2).
        let reachable = graph.reverse_reachable(Path::new("src/c.ts"), 5);
        assert!(reachable.iter().any(|p| p.ends_with("a.ts")), "got {:?}", reachable);
        assert!(reachable.iter().any(|p| p.ends_with("b.ts")), "got {:?}", reachable);
    }

    #[test]
    fn rust_cross_crate_use_chain() {
        // Mimic a workspace: packages/foo/{Cargo.toml,src/{lib.rs,inner.rs}}
        // Plus a tests/foo_tests.rs at the workspace root that does
        // `use foo::*;`. Reverse-reachable from inner.rs should include
        // foo_tests.rs at depth 3.
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("packages/foo");
        let src = pkg.join("src");
        let tests = dir.path().join("tests");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();
        fs::write(pkg.join("Cargo.toml"), "[package]\nname = \"foo\"\nversion = \"0.1.0\"\n").unwrap();
        fs::write(src.join("lib.rs"), "pub mod inner;").unwrap();
        fs::write(src.join("inner.rs"), "pub fn x() {}").unwrap();
        fs::write(tests.join("foo_tests.rs"), "use foo::x;\n#[test] fn it() {}").unwrap();

        let (graph, _scanned) = build_graph(dir.path());

        // Edges expected:
        //   tests/foo_tests.rs -> packages/foo/src/lib.rs   (cross-crate use)
        //   packages/foo/src/lib.rs -> packages/foo/src/inner.rs   (mod inner;)
        let reachable = graph.reverse_reachable(Path::new("packages/foo/src/inner.rs"), 3);
        assert!(
            reachable.iter().any(|p| p.ends_with("lib.rs")),
            "expected lib.rs in reverse-reachable, got {:?}",
            reachable,
        );
        assert!(
            reachable.iter().any(|p| p.ends_with("foo_tests.rs")),
            "expected foo_tests.rs in reverse-reachable, got {:?}",
            reachable,
        );
    }

    #[test]
    fn go_test_discovery_via_module_index() {
        // myapp module with utils package, plus an _test.go in a sibling
        // package that imports utils. Reverse-reachable from utils/a.go
        // should include the test file.
        let dir = tempfile::tempdir().unwrap();
        let mod_root = dir.path().join("myapp");
        let utils = mod_root.join("utils");
        let svc = mod_root.join("svc");
        fs::create_dir_all(&utils).unwrap();
        fs::create_dir_all(&svc).unwrap();
        fs::write(
            mod_root.join("go.mod"),
            "module github.com/example/myapp\n\ngo 1.21\n",
        )
        .unwrap();
        fs::write(utils.join("a.go"), "package utils\n").unwrap();
        fs::write(utils.join("b.go"), "package utils\n").unwrap();
        fs::write(
            svc.join("svc_test.go"),
            r#"package svc

import (
    "testing"
    "github.com/example/myapp/utils"
)

func TestThing(t *testing.T) { _ = utils.Thing }
"#,
        )
        .unwrap();

        let (graph, _scanned) = build_graph(dir.path());

        // Reverse-reachable from utils/a.go should include svc_test.go
        // (the import edge fans out to both a.go and b.go).
        let reachable = graph.reverse_reachable(Path::new("myapp/utils/a.go"), 3);
        assert!(
            reachable.iter().any(|p| p.ends_with("svc_test.go")),
            "expected svc_test.go in reachable, got {:?}",
            reachable,
        );
    }

    #[test]
    fn skips_node_modules() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let nm = dir.path().join("node_modules/some-pkg");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&nm).unwrap();

        fs::write(src.join("a.ts"), "export const x = 1;").unwrap();
        fs::write(nm.join("index.js"), "module.exports = 1;").unwrap();

        let (_, scanned) = build_graph(dir.path());
        assert_eq!(scanned, 1, "node_modules should be skipped");
    }
}
