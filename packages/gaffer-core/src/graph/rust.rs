//! Rust import extractor (v0.1).
//!
//! Two edge sources, fundamentally different from JS-style imports:
//!
//! 1. `mod foo;` declarations → file edge to sibling `foo.rs` or `foo/mod.rs`.
//!    Forms the module tree within a single crate.
//! 2. `use <crate_name>::...` or an inline `<crate_name>::path`, where
//!    `<crate_name>` is a workspace crate (its `[lib] name`, else its
//!    `[package] name` with `-` as `_`) → edge to that crate's `lib.rs`,
//!    whose `mod` edges reach the rest of the crate.
//! 3. Every file under a crate's `tests/` → edge to that crate's own entry
//!    file: Cargo links integration tests against the crate (and builds its
//!    binaries for them) whether or not the test names it.
//!
//! Inline `#[cfg(test)] mod tests` blocks are handled separately as a
//! "self-test" strategy in `affected.rs`, not via the import graph (a file
//! containing its own tests isn't an *edge* — it's a property of the file).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use walkdir::WalkDir;

use super::ImportExtractor;

/// Encodes the resolution intent in the specifier string so a single trait
/// method can return both `mod` declarations and `use` chains. The walker
/// passes these back to `resolve()` for path resolution.
const MOD_PREFIX: &str = "mod:";
const USE_PREFIX: &str = "use:";
/// Emitted for every file; resolves only for files under a crate's `tests/`.
const OWN_CRATE: &str = "integration-test:";

pub struct RustExtractor {
    /// Lazy workspace crate index — built once on first `resolve()` call,
    /// reused for the lifetime of the extractor.
    crate_index: Mutex<Option<HashMap<String, PathBuf>>>,
}

impl RustExtractor {
    pub fn new() -> Self {
        Self {
            crate_index: Mutex::new(None),
        }
    }

    /// Look up a crate's src/ dir in the workspace crate index (crate name,
    /// underscored → src/ dir), building the index on first use.
    fn crate_src_dir(&self, crate_name: &str, project_root: &Path) -> Option<PathBuf> {
        // A poisoned lock still holds a usable index: dropping it would silently lose every cross-crate edge.
        let mut guard = self.crate_index.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get_or_insert_with(|| build_crate_index(project_root))
            .get(crate_name)
            .cloned()
    }
}

impl Default for RustExtractor {
    fn default() -> Self {
        Self::new()
    }
}

fn mod_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // `mod foo;` — must be terminated with `;` to be a module declaration
        // (vs `mod foo { ... }` which is an inline module, no file edge).
        Regex::new(r"(?m)^\s*(?:pub(?:\([^)]+\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;").unwrap()
    })
}

fn use_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Captures the leading path segment of a `use` statement.
        // Matches `use foo::...`, `use foo::{...}`, `use foo;`, but skips
        // `crate::`, `self::`, `super::` (which are within-crate references
        // that the mod-tree already covers).
        Regex::new(r"(?m)^\s*(?:pub(?:\([^)]+\))?\s+)?use\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()
    })
}

fn path_head_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // The first segment of an inline path such as `corelib::text::shout`:
        // a lowercase identifier followed by `::` and not preceded by `::`.
        Regex::new(r"(?:^|[^:A-Za-z0-9_])([a-z_][a-z0-9_]*)::").unwrap()
    })
}

impl ImportExtractor for RustExtractor {
    fn extensions(&self) -> &'static [&'static str] {
        &["rs"]
    }

    fn extract_imports(&self, source: &str) -> Vec<String> {
        let cleaned = strip_rust_comments(source);
        let mut specifiers = Vec::new();

        for caps in mod_regex().captures_iter(&cleaned) {
            if let Some(name) = caps.get(1) {
                specifiers.push(format!("{}{}", MOD_PREFIX, name.as_str()));
            }
        }

        // Heads that are not workspace crates (local modules, external
        // crates) resolve to nothing, so over-collecting here is harmless.
        let heads = use_regex()
            .captures_iter(&cleaned)
            .chain(path_head_regex().captures_iter(&cleaned))
            .filter_map(|caps| caps.get(1).map(|m| m.as_str()));
        for head in heads {
            // Skip within-crate references — covered by mod tree.
            if matches!(head, "crate" | "self" | "super" | "std" | "core" | "alloc") {
                continue;
            }
            let spec = format!("{}{}", USE_PREFIX, head);
            if !specifiers.contains(&spec) {
                specifiers.push(spec);
            }
        }

        specifiers.push(OWN_CRATE.to_string());
        specifiers
    }

    fn resolve(&self, specifier: &str, importing_file: &Path, project_root: &Path) -> Option<PathBuf> {
        if let Some(name) = specifier.strip_prefix(MOD_PREFIX) {
            return resolve_mod(name, importing_file, project_root);
        }
        if let Some(crate_name) = specifier.strip_prefix(USE_PREFIX) {
            // Cross-crate use → edge to the crate's lib.rs as the canonical
            // entry point. The walker emits one edge per use; the crate's
            // public surface is reachable from lib.rs via mod declarations,
            // so BFS will find downstream files via existing mod: edges.
            let src_dir = self.crate_src_dir(crate_name, project_root)?;
            return resolve_crate_entry(&src_dir, project_root);
        }
        if specifier == OWN_CRATE {
            let src_dir = integration_test_crate(importing_file)?.join("src");
            return resolve_crate_entry(&src_dir, project_root);
        }
        None
    }
}

/// The crate directory of a Cargo integration test: the nearest ancestor
/// `tests/` directory whose parent holds a `Cargo.toml`.
fn integration_test_crate(importing_file: &Path) -> Option<PathBuf> {
    importing_file
        .ancestors()
        .filter(|dir| dir.file_name().is_some_and(|n| n == "tests"))
        .filter_map(Path::parent)
        .find(|crate_dir| crate_dir.join("Cargo.toml").is_file())
        .map(Path::to_path_buf)
}

/// Resolve `mod foo;` from `importing_file` to the corresponding source file.
/// Rust's rules: in `src/lib.rs` or `src/main.rs`, `mod foo;` resolves to
/// `src/foo.rs` or `src/foo/mod.rs`. In `src/bar.rs`, it resolves to
/// `src/bar/foo.rs` or `src/bar/foo/mod.rs`. (We don't handle the `#[path]`
/// attribute override — uncommon in practice.)
fn resolve_mod(name: &str, importing_file: &Path, project_root: &Path) -> Option<PathBuf> {
    let parent = importing_file.parent()?;
    let stem = importing_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    // If the importer is `lib.rs`, `main.rs`, or `mod.rs`, sibling files apply.
    // Otherwise the module lives in a subdirectory named after the importer.
    let search_dir: PathBuf = if matches!(stem, "lib" | "main" | "mod") {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    };

    // Try `<dir>/<name>.rs` first, then `<dir>/<name>/mod.rs`.
    let direct = search_dir.join(format!("{}.rs", name));
    if direct.is_file() {
        return canonicalize_within(&direct, project_root);
    }
    let mod_form = search_dir.join(name).join("mod.rs");
    if mod_form.is_file() {
        return canonicalize_within(&mod_form, project_root);
    }
    None
}

/// Resolve a crate's `src/` dir to its entry source file (lib.rs or
/// main.rs). The entry file links to every module file through `mod`
/// edges, so a change to any module reaches the crate's importers.
fn resolve_crate_entry(src_dir: &Path, project_root: &Path) -> Option<PathBuf> {
    for entry_name in ["lib.rs", "main.rs"] {
        let entry = src_dir.join(entry_name);
        if entry.is_file() {
            return canonicalize_within(&entry, project_root);
        }
    }
    None
}

/// Walk Cargo.toml files under the project and build a `crate_name → src/ dir` index.
/// Crate names are normalized to underscore form (Rust import-path convention).
fn build_crate_index(project_root: &Path) -> HashMap<String, PathBuf> {
    let mut index = HashMap::new();
    for (crate_root, contents) in cargo_manifests(project_root) {
        if let Some(name) = parse_crate_name(&contents) {
            // Library crate src/ is conventional. Skip workspace-only Cargo.toml
            // files (which have [workspace] but no [package]/no name).
            let src = crate_root.join("src");
            if src.is_dir() {
                index.insert(name.replace('-', "_"), src);
            }
        }
    }
    index
}

/// Each readable `Cargo.toml` under the project: its folder and its text.
fn cargo_manifests(project_root: &Path) -> Vec<(PathBuf, String)> {
    let mut manifests = Vec::new();
    for entry in WalkDir::new(project_root)
        .max_depth(8)
        .into_iter()
        .filter_entry(|e| {
            // Smaller skip list than the main walker — we only need to find
            // Cargo.toml files, so we can be aggressive about skipping. The
            // worktree skip is load-bearing: without it, the index resolves
            // workspace crates to the wrong copy.
            !matches!(
                e.file_name().to_str(),
                Some(
                    "node_modules"
                        | "target"
                        | ".git"
                        | ".gaffer"
                        | "dist"
                        | ".venv"
                        | "venv"
                        | "vendor"
                        | "worktrees"
                        | ".worktrees"
                )
            )
        })
        .filter_map(|res| match res {
            Ok(e) => Some(e),
            Err(err) => {
                eprintln!("[gaffer] graph: crate-index walk error: {}", err);
                None
            }
        })
    {
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.file_name() != "Cargo.toml" {
            continue;
        }
        let path = entry.path();
        let contents = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                // Skipping a Cargo.toml means the crate's source files won't
                // appear as `use:` resolution targets, which silently shrinks
                // the import graph. Surface it.
                eprintln!(
                    "[gaffer] graph: could not read {} for crate index: {}",
                    path.display(),
                    e,
                );
                continue;
            }
        };
        if let Some(crate_root) = path.parent() {
            manifests.push((crate_root.to_path_buf(), contents));
        }
    }
    manifests
}

/// The name other crates import this crate by: `[lib] name`, else
/// `[package] name` (the caller turns `-` into `_`).
// shortcut: line-based reader that misses inline-table or dotted `lib.name` forms, move to the `toml` crate if a real workspace uses them
fn parse_crate_name(toml: &str) -> Option<String> {
    let mut section = "";
    let (mut package, mut lib) = (None, None);
    for line in toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            section = trimmed;
            continue;
        }
        let slot = match section {
            "[package]" => &mut package,
            "[lib]" => &mut lib,
            _ => continue,
        };
        if slot.is_none() {
            *slot = parse_name_value(trimmed);
        }
    }
    lib.or(package)
}

/// The value of a `name = "foo"` line, or `None` for any other line.
fn parse_name_value(line: &str) -> Option<String> {
    let value = line.strip_prefix("name")?.trim_start().strip_prefix('=')?.trim();
    let value = value.trim_matches('"').trim_matches('\'');
    (!value.is_empty()).then(|| value.to_string())
}

/// Strip Rust comments. Naive but matches the TS extractor's approach;
/// false-positive direction (counting an import inside a string literal) is safe.
fn strip_rust_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn canonicalize_within(path: &Path, project_root: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    let root = project_root.canonicalize().ok()?;
    canonical
        .strip_prefix(&root)
        .ok()
        .map(|p| p.to_path_buf())
        .or(Some(canonical))
}

/// Detect whether a Rust source file contains an inline `#[cfg(test)]` test
/// module. Used by `affected.rs::find_affected_tests_with_graph` to surface
/// the file itself as its own test target — the dominant Rust test layout.
pub fn has_inline_tests(source: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?m)^\s*#\[cfg\(test\)\]").expect("inline-test cfg regex compiles")
    });
    re.is_match(source)
}

/// A crate's `Cargo.toml` as test selection reads it.
#[derive(Debug, Clone, Default)]
pub struct CrateManifest {
    pub dir: PathBuf,
    /// `[package] name`.
    pub name: String,
    /// Every dependency the crate names, in any `*dependencies` table, by package name.
    pub deps: Vec<String>,
    /// The `path` of each `[[test]]` target, relative to `dir`.
    pub test_paths: Vec<String>,
}

/// Every crate (a `Cargo.toml` with a `[package]`) under `project_root`, skipping the folders
/// [`build_crate_index`] skips.
pub fn workspace_crates(project_root: &Path) -> Vec<CrateManifest> {
    cargo_manifests(project_root)
        .into_iter()
        .filter_map(|(dir, text)| parse_manifest(dir, &text))
        .collect()
}

/// Every test of the crate that holds `source_file` (relative to `project_root`), and of each
/// crate in `crates` that depends on it, directly or through others: each `src/` file with
/// inline tests, each `tests/*.rs`, each `tests/<dir>/main.rs` and each `[[test]]` path. A
/// crate compiles as one unit, so a change anywhere in it can break any of them. Skips
/// `target/` and nested crates. Empty when no `Cargo.toml` with a `[package]` holds the file.
pub fn crate_tests(project_root: &Path, crates: &[CrateManifest], source_file: &str) -> Vec<String> {
    let manifest = |dir: &Path| parse_manifest(dir.to_path_buf(), &fs::read_to_string(dir.join("Cargo.toml")).ok()?);
    let Some(krate) = project_root
        .join(source_file)
        .parent()
        .and_then(|p| p.ancestors().take_while(|d| d.starts_with(project_root)).find_map(manifest))
    else {
        return Vec::new();
    };
    let key = |name: &str| name.replace('-', "_");
    let mut names = vec![key(&krate.name)];
    let mut selected = vec![krate];
    while let Some(dependant) = crates.iter().find(|c| {
        !names.contains(&key(&c.name)) && c.deps.iter().any(|d| names.contains(&key(d)))
    }) {
        names.push(key(&dependant.name));
        selected.push(dependant.clone());
    }
    let mut files: Vec<String> = selected
        .iter()
        .flat_map(own_tests)
        .filter_map(|p| p.strip_prefix(project_root).ok().map(|p| p.to_string_lossy().replace('\\', "/")))
        .collect();
    files.sort();
    files.dedup();
    files
}

/// The test files of one crate, as absolute paths under its `dir`.
fn own_tests(krate: &CrateManifest) -> Vec<PathBuf> {
    let src = krate.dir.join("src");
    let mut found: Vec<PathBuf> = WalkDir::new(&src)
        .into_iter()
        .filter_entry(|e| e.path() == src || !(e.file_name() == "target" || e.path().join("Cargo.toml").is_file()))
        .flatten()
        .map(walkdir::DirEntry::into_path)
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .filter(|p| fs::read_to_string(p).is_ok_and(|s| has_inline_tests(&s)))
        .collect();
    for entry in fs::read_dir(krate.dir.join("tests")).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        } else if path.join("main.rs").is_file() && !path.join("Cargo.toml").is_file() {
            found.push(path.join("main.rs"));
        }
    }
    found.extend(
        krate
            .test_paths
            .iter()
            .map(|p| krate.dir.join(p.trim_start_matches("./")))
            .filter(|p| p.is_file()),
    );
    found
}

/// A crate's manifest from its text; `None` without a `[package] name`.
// shortcut: line-based reader that misses multi-line inline tables and `package =` renames in `[dependencies.<name>]` tables, move to the `toml` crate if a real workspace uses them
fn parse_manifest(dir: PathBuf, toml: &str) -> Option<CrateManifest> {
    let mut section = "";
    let mut krate = CrateManifest { dir, ..CrateManifest::default() };
    for line in toml.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if line.starts_with('[') {
            section = line;
            if let Some(dep) = dependency_table(section).and_then(|rest| rest.strip_prefix('.')) {
                krate.deps.push(dep.trim_matches('"').to_string());
            }
            continue;
        }
        match section {
            "[package]" if krate.name.is_empty() => krate.name = parse_name_value(line).unwrap_or_default(),
            "[[test]]" => krate.test_paths.extend(parse_key_value(line, "path")),
            s if dependency_table(s) == Some("") => {
                let key = line.split(['=', '.']).next().unwrap_or("").trim().trim_matches('"');
                let value = line.split_once('=').map_or("", |(_, v)| v);
                let renamed = value.split(['{', ',']).find_map(|part| parse_key_value(part.trim_start(), "package"));
                krate.deps.extend(renamed.or((!key.is_empty()).then(|| key.to_string())));
            }
            _ => {}
        }
    }
    (!krate.name.is_empty()).then_some(krate)
}

/// For a `[dependencies]`-like header (`[dev-dependencies]`, `[target.'cfg(unix)'.dependencies]`),
/// what follows the table name: `""`, or `.<name>` for a `[dependencies.<name>]` table.
/// `None` for any other header, `[workspace.dependencies]` included.
fn dependency_table(header: &str) -> Option<&str> {
    let inner = header.strip_prefix('[')?.strip_suffix(']')?;
    if inner.starts_with("workspace") || inner.starts_with('[') {
        return None;
    }
    ["build-dependencies", "dev-dependencies", "dependencies"].iter().find_map(|t| {
        let at = inner.find(t)?;
        let before = &inner[..at];
        (before.is_empty() || before.ends_with('.')).then(|| &inner[at + t.len()..]).filter(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// The quoted value of `<key> = "…"` at the start of `line`.
fn parse_key_value(line: &str, key: &str) -> Option<String> {
    let value = line.strip_prefix(key)?.trim_start().strip_prefix('=')?.trim_start();
    let quote = value.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let value = value[1..].split(quote).next()?;
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_mod_declarations() {
        let src = r#"
            pub mod affected;
            mod private_thing;
            pub mod intel { /* inline mod, no edge */ }
        "#;
        let extractor = RustExtractor::new();
        let imports = extractor.extract_imports(src);
        assert!(imports.contains(&"mod:affected".to_string()));
        assert!(imports.contains(&"mod:private_thing".to_string()));
        // Inline `mod intel { ... }` should NOT be extracted (no `;`).
        assert!(!imports.iter().any(|s| s.contains("intel")));
    }

    #[test]
    fn extracts_use_for_external_crates_only() {
        let src = r#"
            use std::collections::HashMap;
            use crate::affected;
            use self::foo;
            use super::bar;
            use gaffer_parsers::JUnitParser;
            use serde_json;
        "#;
        let extractor = RustExtractor::new();
        let imports = extractor.extract_imports(src);
        assert!(imports.contains(&"use:gaffer_parsers".to_string()));
        assert!(imports.contains(&"use:serde_json".to_string()));
        // std/crate/self/super are filtered.
        assert!(!imports.iter().any(|s| s.contains("std")));
        assert!(!imports.iter().any(|s| s.contains("crate")));
        assert!(!imports.iter().any(|s| s.contains("self")));
        assert!(!imports.iter().any(|s| s.contains("super")));
    }

    #[test]
    fn ignores_use_in_comments() {
        let src = r#"
            // use fake_crate::Thing;
            /* use other_fake; */
            use real_crate::Real;
        "#;
        let extractor = RustExtractor::new();
        let imports = extractor.extract_imports(src);
        assert_eq!(imports, vec!["use:real_crate".to_string(), OWN_CRATE.to_string()]);
    }

    #[test]
    fn resolve_mod_from_lib_rs_finds_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("lib.rs"), "pub mod affected;").unwrap();
        std::fs::write(src.join("affected.rs"), "// implementation").unwrap();

        let extractor = RustExtractor::new();
        let resolved = extractor.resolve("mod:affected", &src.join("lib.rs"), dir.path());
        assert!(resolved.is_some());
        assert!(resolved.unwrap().ends_with("affected.rs"));
    }

    #[test]
    fn resolve_mod_finds_dir_form() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let intel = src.join("intel");
        std::fs::create_dir_all(&intel).unwrap();
        std::fs::write(src.join("lib.rs"), "pub mod intel;").unwrap();
        std::fs::write(intel.join("mod.rs"), "// intel root").unwrap();

        let extractor = RustExtractor::new();
        let resolved = extractor.resolve("mod:intel", &src.join("lib.rs"), dir.path());
        let path = resolved.expect("expected to resolve mod:intel");
        let s = path.to_string_lossy();
        assert!(s.ends_with("intel/mod.rs") || s.ends_with("intel\\mod.rs"), "got {}", s);
    }

    #[test]
    fn resolve_use_finds_workspace_crate_lib() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("packages/my-crate");
        let src = pkg.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            pkg.join("Cargo.toml"),
            "[package]\nname = \"my-crate\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(src.join("lib.rs"), "pub fn x() {}").unwrap();

        let extractor = RustExtractor::new();
        // Note: `my-crate` becomes `my_crate` in import paths.
        let resolved = extractor.resolve(
            "use:my_crate",
            // importing_file is irrelevant for use: resolution; just needs to exist
            &src.join("lib.rs"),
            dir.path(),
        );
        assert!(resolved.is_some(), "expected to resolve my_crate to its lib.rs");
        assert!(resolved.unwrap().ends_with("lib.rs"));
    }

    #[test]
    fn parse_crate_name_basic() {
        let toml = r#"
[package]
name = "gaffer-parsers"
version = "0.1.0"

[dependencies]
foo = "1.0"
        "#;
        assert_eq!(parse_crate_name(toml), Some("gaffer-parsers".to_string()));
    }

    #[test]
    fn parse_crate_name_skips_workspace_only() {
        let toml = r#"
[workspace]
members = ["packages/*"]
        "#;
        assert_eq!(parse_crate_name(toml), None);
    }

    #[test]
    fn parse_crate_name_prefers_lib_name() {
        let toml = "[package]\nname = \"core-lib\"\n\n[lib]\nname = \"corelib\"\n";
        assert_eq!(parse_crate_name(toml), Some("corelib".to_string()));
    }

    #[test]
    fn extracts_inline_crate_paths() {
        let src = "fn main() { println!(\"{}\", corelib::text::shout(\"x\")); let v = Vec::<u8>::new(); }";
        let imports = RustExtractor::new().extract_imports(src);
        assert!(imports.contains(&"use:corelib".to_string()), "got {:?}", imports);
        assert!(!imports.iter().any(|s| s.contains("text") || s.contains("Vec")), "got {:?}", imports);
    }

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// `core` (package `core-lib`, lib `corelib`) ← `store` ← `cli`, the GAF-1073 shape.
    #[test]
    fn change_in_dependency_crate_selects_dependant_crates_tests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "Cargo.toml", "[workspace]\nmembers = [\"crates/core\", \"crates/store\", \"crates/cli\"]\n");
        write(root, "crates/core/Cargo.toml", "[package]\nname = \"core-lib\"\n\n[lib]\nname = \"corelib\"\n");
        write(root, "crates/core/src/lib.rs", "pub mod parse;\n");
        write(root, "crates/core/src/parse.rs", "pub fn parse_kv() {}\n");
        write(
            root,
            "crates/store/Cargo.toml",
            "[package]\nname = \"store\"\n\n[dependencies]\ncore-lib = { path = \"../core\" }\n",
        );
        write(
            root,
            "crates/store/src/lib.rs",
            "use corelib::parse::parse_kv;\npub struct Store;\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn loads() {}\n}\n",
        );
        write(root, "crates/store/tests/store_it.rs", "use store::Store;\n#[test]\nfn loads() {}\n");
        write(
            root,
            "crates/cli/Cargo.toml",
            "[package]\nname = \"kvcli\"\n\n[dependencies]\ncore-lib = { path = \"../core\" }\nstore = { path = \"../store\" }\n",
        );
        write(root, "crates/cli/src/main.rs", "fn main() { let _ = store::Store; corelib::parse::parse_kv(); }\n");
        write(root, "crates/cli/tests/cli_it.rs", "#[test]\nfn runs_binary() {}\n");

        let affected = crate::affected::find_affected_tests_with_graph(
            root,
            &["crates/core/src/parse.rs".to_string()],
        );
        let files: Vec<&str> = affected.iter().map(|t| t.test_file.as_str()).collect();
        assert!(files.contains(&"crates/store/tests/store_it.rs"), "got {:?}", files);
        assert!(files.contains(&"crates/cli/tests/cli_it.rs"), "got {:?}", files);
        assert!(files.contains(&"crates/store/src/lib.rs"), "inline tests of a dependant: got {:?}", files);
    }

    #[test]
    fn change_in_a_crate_selects_every_test_of_that_crate_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let tested = "pub fn f() {}\n#[cfg(test)]\nmod tests {}\n";
        write(root, "core/Cargo.toml", "[package]\nname = \"core\"\n");
        write(root, "core/src/lib.rs", "pub mod deep;\n");
        write(root, "core/src/deep/mod.rs", "pub mod a;\npub mod d;\n");
        write(root, "core/src/deep/a.rs", "pub fn base() -> i64 { 1 }\n");
        write(root, "core/src/deep/d.rs", tested);
        write(root, "core/tests/it.rs", "#[test]\nfn it() {}\n");
        write(root, "core/tests/suite/main.rs", "mod helpers;\n");
        write(root, "core/tests/suite/helpers.rs", "pub fn h() {}\n");
        write(root, "core/src/target/x.rs", tested);
        write(root, "core/src/nested/Cargo.toml", "[package]\nname = \"nested\"\n");
        write(root, "core/src/nested/src/lib.rs", tested);
        write(root, "other/Cargo.toml", "[package]\nname = \"other\"\n");
        write(root, "other/src/lib.rs", tested);

        let crates = workspace_crates(root);
        assert_eq!(
            crate_tests(root, &crates, "core/src/deep/a.rs"),
            ["core/src/deep/d.rs", "core/tests/it.rs", "core/tests/suite/main.rs"]
        );
        assert!(crate_tests(root, &crates, "no_crate/x.rs").is_empty());

        let affected = crate::affected::find_affected_tests_with_graph(root, &["core/src/deep/a.rs".to_string()]);
        let d = affected.iter().find(|t| t.test_file == "core/src/deep/d.rs").expect("d.rs selected");
        assert!(d.signals.iter().any(|s| s.strategy == "rust_same_crate"), "got {:?}", d.signals);
    }

    /// GAF-1102: `it` tests at a `[[test]]` path and depends on `core-lib` by path; `app` through a
    /// workspace dependency on `it`, which `core` alone does not reach through any import.
    #[test]
    fn a_change_selects_the_tests_of_every_crate_that_depends_on_it_and_its_test_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.dependencies]\nit-crate = { path = \"crates/it\" }\n");
        write(root, "crates/core/Cargo.toml", "[package]\nname = \"core-lib\"\n");
        write(root, "crates/core/src/math.rs", "pub fn add() {}\n");
        write(root, "crates/it/Cargo.toml", "[package]\nname = \"it-crate\"\n[dependencies]\ncore-lib = { path = \"../core\" }\n[[test]]\nname = \"custom_checks\"\npath = \"checks/main.rs\"\n");
        write(root, "crates/it/src/lib.rs", "pub fn double() {}\n");
        write(root, "crates/it/checks/main.rs", "#[test] fn doubles() {}\n");
        write(root, "crates/app/Cargo.toml", "[package]\nname = \"app\"\n\n[dev-dependencies.mine]\npackage = \"x\"\n\n[target.'cfg(unix)'.dependencies]\nit-crate.workspace = true\n");
        write(root, "crates/app/tests/smoke.rs", "#[test] fn smoke() {}\n");
        write(root, "crates/other/Cargo.toml", "[package]\nname = \"other\"\n[dependencies]\nserde = \"1\"\n");
        write(root, "crates/other/tests/o.rs", "#[test] fn o() {}\n");

        let crates = workspace_crates(root);
        let all = ["crates/app/tests/smoke.rs", "crates/it/checks/main.rs"];
        assert_eq!(crate_tests(root, &crates, "crates/core/src/math.rs"), all);
        assert_eq!(crate_tests(root, &crates, "crates/it/src/extra.rs"), all);
        assert_eq!(crate_tests(root, &crates, "crates/app/src/main.rs"), ["crates/app/tests/smoke.rs"]);
    }

    #[test]
    fn dependency_tables_are_every_kind_and_target_but_not_the_workspace() {
        assert_eq!(dependency_table("[dependencies]"), Some(""));
        assert_eq!(dependency_table("[dev-dependencies.foo]"), Some(".foo"));
        assert_eq!(dependency_table("[target.'cfg(unix)'.build-dependencies]"), Some(""));
        assert_eq!(dependency_table("[workspace.dependencies]"), None);
        assert_eq!(dependency_table("[package]"), None);
        assert_eq!(dependency_table("[[test]]"), None);
        let m = parse_manifest(PathBuf::new(), "[package]\nname = \"a\"\n[dependencies]\n# c = 1\nmine = { package = \"core-lib\", path = \"../c\" }\npackage-utils = \"1\"\nmy-package = \"1.2\"\nb = { path = \"../b\", package = \"real-b\" }\n").unwrap();
        assert_eq!(m.deps, ["core-lib", "package-utils", "my-package", "real-b"]);
    }

    #[test]
    fn detects_inline_tests() {
        assert!(has_inline_tests(
            r#"
            fn x() {}

            #[cfg(test)]
            mod tests {
                use super::*;
                #[test] fn it_works() {}
            }
            "#
        ));
    }

    #[test]
    fn does_not_falsely_detect_inline_tests() {
        assert!(!has_inline_tests(
            r#"
            // #[cfg(test)] in a comment doesn't count
            fn x() {}
            "#
        ));
        assert!(!has_inline_tests("fn x() {}"));
    }
}
