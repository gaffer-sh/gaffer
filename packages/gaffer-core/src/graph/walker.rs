//! Walk a project tree and build an `ImportGraph` from all source files.
//!
//! `build_graph` is the one entry point: a full in-memory build on every call.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;

use walkdir::{DirEntry, WalkDir};

use super::typescript::vue_scripts;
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
    extractors: Vec<Box<dyn ImportExtractor + Sync>>,
    by_ext: HashMap<&'static str, usize>,
}

impl Extractors {
    fn new() -> Self {
        let extractors: Vec<Box<dyn ImportExtractor + Sync>> = vec![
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

    fn for_extension(&self, ext: &str) -> Option<&(dyn ImportExtractor + Sync)> {
        self.by_ext.get(ext).map(|i| self.extractors[*i].as_ref())
    }
}

/// Build an import graph for the project rooted at `project_root`.
/// Returns the graph plus a count of files scanned (for diagnostics).
pub fn build_graph(project_root: &Path) -> (ImportGraph, usize) {
    build_graph_on(project_root, thread::available_parallelism().map_or(1, usize::from))
}

fn build_graph_on(project_root: &Path, threads: usize) -> (ImportGraph, usize) {
    let extractors = Extractors::new();
    let files: Vec<(PathBuf, &(dyn ImportExtractor + Sync))> = walk(project_root)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            let extractor = extractors.for_extension(entry.path().extension()?.to_str()?)?;
            Some((entry.into_path(), extractor))
        })
        .take(MAX_FILES)
        .collect();

    let mut imports: Vec<io::Result<Vec<PathBuf>>> = files.iter().map(|_| Ok(Vec::new())).collect();
    let chunk = files.len().div_ceil(threads).max(1);
    thread::scope(|scope| {
        for (files, imports) in files.chunks(chunk).zip(imports.chunks_mut(chunk)) {
            scope.spawn(move || {
                for ((path, extractor), found) in files.iter().zip(imports) {
                    *found = imports_of(path, *extractor, project_root);
                }
            });
        }
    });

    let mut graph = ImportGraph::new();
    for ((path, _), targets) in files.iter().zip(imports) {
        let Ok(rel) = path.strip_prefix(project_root) else { continue };
        match targets {
            Ok(targets) => {
                for target in targets {
                    graph.add_edge(rel.to_path_buf(), target);
                }
            }
            Err(e) => eprintln!("[gaffer] graph: skipping {}: {}", rel.display(), e),
        }
    }

    (graph, files.len())
}

/// The project files `path` imports, relative to `project_root`.
fn imports_of(path: &Path, extractor: &dyn ImportExtractor, project_root: &Path) -> io::Result<Vec<PathBuf>> {
    let source = fs::read_to_string(path)?;
    let source = if path.extension().is_some_and(|ext| ext == "vue") { vue_scripts(&source) } else { source };
    Ok(extractor
        .extract_imports(&source)
        .iter()
        .flat_map(|spec| extractor.resolve_many(spec, path, project_root))
        .collect())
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

    /// GAF-1055 AC2: both script blocks give edges, the template around them does not.
    #[test]
    fn vue_script_blocks_give_edges() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["a.ts", "b.ts", "c.ts", "Child.vue"] {
            fs::write(dir.path().join(f), "").unwrap();
        }
        fs::write(
            dir.path().join("Page.vue"),
            r#"<template>
  <input accept="image/*">
  <code>import c from './c'</code>
</template>
<script lang="ts">
import a from './a'
</script>
<script setup lang="ts" generic="T extends Record<string, number>">
import b from './b'
import Child from './Child.vue'
</script>
"#,
        )
        .unwrap();

        let (graph, _) = build_graph(dir.path());
        for (file, imported) in [("a.ts", true), ("b.ts", true), ("Child.vue", true), ("c.ts", false)] {
            let importers = graph.reverse_reachable(Path::new(file), 1);
            assert_eq!(importers.contains(Path::new("Page.vue")), imported, "{file}");
        }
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
    fn threads_build_the_same_graph_as_one_thread() {
        // Each language resolves through an index the first thread to need it builds.
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: String, source: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
        };
        write("ts/shared/package.json".into(), r#"{"name": "@x/shared", "main": "index.ts"}"#);
        write("ts/shared/index.ts".into(), "export const s = 1;");
        write("rs/foo/Cargo.toml".into(), "[package]\nname = \"foo\"\nversion = \"0.1.0\"\n");
        write("rs/foo/src/lib.rs".into(), "pub fn x() {}");
        write("py/shop/__init__.py".into(), "");
        write("py/shop/util.py".into(), "x = 1\n");
        write("go/go.mod".into(), "module example.com/app\n\ngo 1.21\n");
        write("go/utils/a.go".into(), "package utils\n");
        for i in 0..10 {
            write(format!("ts/app/t{i}.ts"), "import { s } from '@x/shared';\nimport { t } from './t0';");
            write(format!("rs/bar/tests/t{i}.rs"), "use foo::x;");
            write(format!("py/tests/test_{i}.py"), "from shop.util import x\n");
            write(format!("go/svc/t{i}.go"), "package svc\n\nimport \"example.com/app/utils\"\n");
        }
        fs::write(dir.path().join("ts/app/not_utf8.ts"), [0xff, 0xfe]).unwrap();

        let (one, scanned) = build_graph_on(dir.path(), 1);
        assert_eq!(scanned, 46);
        for target in ["ts/shared/index.ts", "rs/foo/src/lib.rs", "py/shop/util.py", "go/utils/a.go"] {
            assert_eq!(one.reverse_reachable(Path::new(target), 1).len(), 10, "{target}");
        }
        for threads in [2, 7, 64] {
            let (many, many_scanned) = build_graph_on(dir.path(), threads);
            assert_eq!(many.forward, one.forward, "{threads} threads");
            assert_eq!(many_scanned, scanned);
        }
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
