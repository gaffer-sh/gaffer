//! TypeScript / JavaScript import extractor (regex-based, v0.1).
//!
//! Handles the common static import forms:
//!   import X from 'path'
//!   import { X } from 'path'
//!   import * as X from 'path'
//!   import 'path'                  (side-effect)
//!   import('path')                 (dynamic)
//!   require('path')                (CommonJS)
//!   export ... from 'path'         (re-export)
//!   vi.mock('path') / vi.doMock / jest.mock / vi.importActual / vi.importMock
//!
//! Resolution rules (intra-project only):
//!   - Relative specifiers (./ ../) resolve against the importing file's dir
//!   - Specifiers without an extension try .ts/.tsx/.js/.jsx/.mjs in order,
//!     plus /index.ts variants for directory imports, then .vue
//!   - Nuxt aliases, only inside a Nuxt app (nearest ancestor with a
//!     `nuxt.config.{ts,js,mjs}`): `~~/` and `@@/` resolve to that root,
//!     `~/` and `@/` to its `app/` dir (Nuxt 4 srcDir) or the root
//!   - Bare specifiers naming a `package.json` in the repo (`@scope/pkg`,
//!     `@scope/pkg/sub`) resolve to that package's source entry or subpath
//!   - `paths` and `baseUrl` of the nearest `tsconfig.json` (else `jsconfig.json`), of the files
//!     it `extends` by path, and of its `references` in the same or a hidden folder
//!   - Packages (`react`) give no edge. Any other specifier, such as an alias set only in the
//!     Vite config, gives an edge to `UNRESOLVED_ALIAS`

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;

use super::{ImportExtractor, UNRESOLVED_ALIAS};

/// Resolution candidates tried in order for an extension-less import.
/// Must stay in sync with `extensions()` below — anything we walk is also
/// something `./foo` should be allowed to resolve to. `.vue` is tried last,
/// after a directory index: Nuxt resolves it, plain Vite does not.
const RESOLVE_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];

const NUXT_CONFIGS: &[&str] = &["nuxt.config.ts", "nuxt.config.js", "nuxt.config.mjs"];

/// Folders of a Nuxt app whose files Nuxt imports with no `import` statement: `composables/` and
/// `utils/` in the root or its `app/` dir (Nuxt 4 srcDir), and the server's `utils/`.
const NUXT_AUTO_IMPORT_DIRS: &[&str] = &["composables", "utils", "app/composables", "app/utils", "server/utils"];

const SCRIPT_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "vue"];

/// Node modules that can be imported without the `node:` prefix.
const NODE_BUILTINS: &[&str] = &[
    "assert", "async_hooks", "buffer", "child_process", "cluster", "console", "constants", "crypto", "dgram",
    "diagnostics_channel", "dns", "domain", "events", "fs", "http", "http2", "https", "inspector", "module", "net",
    "os", "path", "perf_hooks", "process", "punycode", "querystring", "readline", "repl", "stream", "string_decoder",
    "sys", "timers", "tls", "trace_events", "tty", "url", "util", "v8", "vm", "wasi", "worker_threads", "zlib",
    "assert/strict", "dns/promises", "fs/promises", "inspector/promises", "path/posix", "path/win32", "readline/promises",
    "stream/consumers", "stream/promises", "stream/web", "timers/promises", "util/types",
];

/// The files [`read_folder_config`] reads.
const CONFIG_FILES: &[&str] = &["package.json", "tsconfig.json", "jsconfig.json"];

const DEPENDENCY_FIELDS: &[&str] = &["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"];

pub struct TypeScriptExtractor {
    /// Directory → its Nuxt root (`None` when not inside a Nuxt app).
    nuxt_roots: Mutex<HashMap<PathBuf, Option<PathBuf>>>,
    /// Workspace package name → its directory, built on the first bare specifier.
    package_index: OnceLock<PackageIndex>,
    /// Directory → what the config files above it declare.
    folder_configs: Mutex<HashMap<PathBuf, Arc<FolderConfig>>>,
}

/// What a file's own folder and the ones above it declare about bare specifiers.
#[derive(Default)]
struct FolderConfig {
    /// tsconfig `paths`: pattern → its targets, as absolute paths that keep the `*`.
    aliases: Vec<(String, Vec<PathBuf>)>,
    base_urls: Vec<PathBuf>,
    /// Dependencies of every `package.json` up to the project root.
    dependencies: HashSet<String>,
}

/// Package name (from `package.json`) → the package's directory.
type PackageIndex = HashMap<String, PathBuf>;

impl TypeScriptExtractor {
    pub fn new() -> Self {
        Self {
            nuxt_roots: Mutex::new(HashMap::new()),
            package_index: OnceLock::new(),
            folder_configs: Mutex::new(HashMap::new()),
        }
    }

    /// Nearest ancestor of `dir`, inside `project_root`, holding a nuxt.config.
    fn nuxt_root(&self, dir: &Path, project_root: &Path) -> Option<PathBuf> {
        let mut cache = self.nuxt_roots.lock().ok()?;
        if let Some(hit) = cache.get(dir) {
            return hit.clone();
        }
        let found = dir
            .ancestors()
            .take_while(|d| d.starts_with(project_root))
            .find(|d| NUXT_CONFIGS.iter().any(|c| d.join(c).is_file()))
            .map(Path::to_path_buf);
        cache.insert(dir.to_path_buf(), found.clone());
        found
    }

    /// Expand a Nuxt alias (`~~/`, `@@/`, `~/`, `@/`) to a path, if the importer is in a Nuxt app.
    fn expand_nuxt_alias(
        &self,
        specifier: &str,
        importing_file: &Path,
        project_root: &Path,
    ) -> Option<PathBuf> {
        let strip = |a: &str, b: &str| specifier.strip_prefix(a).or_else(|| specifier.strip_prefix(b));
        let (rest, src_dir) = match strip("~~/", "@@/") {
            Some(r) => (r, false),
            None => (strip("~/", "@/")?, true),
        };
        let root = self.nuxt_root(importing_file.parent()?, project_root)?;
        let app = root.join("app");
        let base = if src_dir && app.is_dir() { app } else { root };
        Some(base.join(rest))
    }

    fn folder_config(&self, dir: &Path, project_root: &Path) -> Arc<FolderConfig> {
        // A folder with no config file shares its parent's.
        let declares = |d: &&Path| CONFIG_FILES.iter().any(|f| d.join(f).is_file());
        let Ok(mut cache) = self.folder_configs.lock() else { return Arc::default() };
        if let Some(hit) = cache.get(dir) {
            return hit.clone();
        }
        let owner = dir.ancestors().take_while(|d| d.starts_with(project_root)).find(declares).unwrap_or(project_root);
        let config = cache.get(owner).cloned().unwrap_or_else(|| Arc::new(read_folder_config(owner, project_root)));
        cache.insert(owner.to_path_buf(), config.clone());
        cache.insert(dir.to_path_buf(), config.clone());
        config
    }

    /// Every project file a bare specifier may name. All of them, because the configs can disagree
    /// and an extra edge only selects an extra test.
    fn resolve_bare(&self, specifier: &str, importing_file: &Path, project_root: &Path) -> Vec<PathBuf> {
        let Some(dir) = importing_file.parent() else { return Vec::new() };
        let config = self.folder_config(dir, project_root);
        let nuxt = self.expand_nuxt_alias(specifier, importing_file, project_root);
        let aliased = config.aliases.iter().flat_map(|(pattern, targets)| expand_alias(specifier, pattern, targets));
        let from_base_url = config.base_urls.iter().map(|base| base.join(specifier));
        let index = self.package_index.get_or_init(|| build_package_index(project_root));
        nuxt.into_iter()
            .chain(aliased)
            .chain(from_base_url)
            .filter_map(|raw| try_resolve_path(&raw, project_root))
            .chain(resolve_workspace_package(specifier, index, project_root))
            .collect()
    }

    /// True when `specifier` names a package, a Node module or a scheme (`node:fs`, `virtual:x`), not an alias.
    fn is_package(&self, specifier: &str, importing_file: &Path, project_root: &Path) -> bool {
        let name_parts = if specifier.starts_with('@') { 2 } else { 1 };
        let name = specifier.split('/').take(name_parts).collect::<Vec<_>>().join("/");
        let Some(dir) = importing_file.parent() else { return false };
        specifier.contains(':')
            || NODE_BUILTINS.contains(&specifier)
            || self.folder_config(dir, project_root).dependencies.contains(&name)
            || self.package_index.get_or_init(|| build_package_index(project_root)).contains_key(&name)
            || dir.ancestors().take_while(|d| d.starts_with(project_root)).any(|d| d.join("node_modules").join(&name).is_dir())
    }
}

/// `targets` with the part of `specifier` that the `*` of `pattern` matches filled in; none when it does not match.
fn expand_alias(specifier: &str, pattern: &str, targets: &[PathBuf]) -> Vec<PathBuf> {
    let (prefix, suffix) = pattern.split_once('*').unwrap_or((pattern, ""));
    let Some(rest) = specifier.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(suffix)) else {
        return Vec::new();
    };
    if !pattern.contains('*') && !rest.is_empty() {
        return Vec::new();
    }
    targets.iter().map(|t| PathBuf::from(t.to_string_lossy().replace('*', rest))).collect()
}

fn read_folder_config(dir: &Path, project_root: &Path) -> FolderConfig {
    let mut config = FolderConfig::default();
    let folders = || dir.ancestors().take_while(|d| d.starts_with(project_root));
    for manifest in folders().filter(|d| d.join("package.json").is_file()).filter_map(read_manifest) {
        for field in DEPENDENCY_FIELDS {
            config.dependencies.extend(manifest[field].as_object().into_iter().flat_map(|deps| deps.keys().cloned()));
        }
    }
    let Some(entry) = folders().flat_map(|d| [d.join("tsconfig.json"), d.join("jsconfig.json")]).find(|f| f.is_file()) else {
        return config;
    };
    let files = read_tsconfigs(&entry);
    let own_base = |dir: &Path, json: &serde_json::Value| json["compilerOptions"]["baseUrl"].as_str().map(|b| dir.join(b));
    config.base_urls = files.iter().filter_map(|(dir, json)| own_base(dir, json)).collect();
    for (dir, json) in &files {
        let mut bases = config.base_urls.clone();
        if own_base(dir, json).is_none() {
            bases.push(dir.clone());
        }
        for (pattern, targets) in json["compilerOptions"]["paths"].as_object().into_iter().flatten() {
            let targets = targets.as_array().into_iter().flatten().filter_map(|t| t.as_str());
            let paths = targets.flat_map(|t| bases.iter().map(move |base| base.join(t))).collect();
            let alias = (pattern.clone(), paths);
            if !config.aliases.contains(&alias) {
                config.aliases.push(alias);
            }
        }
    }
    config
}

/// `entry` with every file it `extends` by path and its `references`, each with its folder. A reference
/// to another folder is another project's config, unless that folder is hidden (`./.nuxt/tsconfig.app.json`).
fn read_tsconfigs(entry: &Path) -> Vec<(PathBuf, serde_json::Value)> {
    let mut queue: Vec<PathBuf> = entry.canonicalize().into_iter().collect();
    let mut files: Vec<(PathBuf, serde_json::Value)> = Vec::new();
    let mut next = 0;
    while let Some(path) = queue.get(next).cloned() {
        next += 1;
        let Some(dir) = path.parent() else { continue };
        let Some(json) = std::fs::read_to_string(&path).ok().and_then(|text| parse_jsonc(&text)) else {
            eprintln!("[gaffer] graph: could not read {}, so its path aliases are unknown", path.display());
            continue;
        };
        let extends = &json["extends"];
        let extends = extends.as_str().into_iter().chain(extends.as_array().into_iter().flatten().filter_map(|e| e.as_str()));
        let mut found: Vec<PathBuf> = extends
            .filter(|e| e.starts_with('.') || e.starts_with('/'))
            .flat_map(|e| [dir.join(e), dir.join(format!("{e}.json"))])
            .collect();
        if next == 1 {
            let references = json["references"].as_array().into_iter().flatten().filter_map(|r| r["path"].as_str());
            found.extend(references.map(|r| dir.join(r)).filter(|r| {
                let hidden = |d: &Path| d.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.'));
                r.parent().is_some_and(|d| d == dir || hidden(d))
            }));
        }
        for file in found.into_iter().filter(|f| f.is_file()).filter_map(|f| f.canonicalize().ok()) {
            if !queue.contains(&file) {
                queue.push(file);
            }
        }
        files.push((dir.to_path_buf(), json));
    }
    files
}

/// JSON with `//` and `/* */` comments and trailing commas, as a tsconfig may hold.
fn parse_jsonc(text: &str) -> Option<serde_json::Value> {
    static COMMENT: OnceLock<Regex> = OnceLock::new();
    static TRAILING_COMMA: OnceLock<Regex> = OnceLock::new();
    // The first branch takes whole strings, so `"@/*"` starts no comment.
    let comment = COMMENT.get_or_init(|| {
        Regex::new(r#"(?s)("(?:[^"\\]|\\.)*")|//[^\n]*|/\*.*?\*/"#).expect("comment regex compiles")
    });
    let comma = TRAILING_COMMA
        .get_or_init(|| Regex::new(r#"(?s)("(?:[^"\\]|\\.)*")|,(\s*[}\]])"#).expect("trailing comma regex compiles"));
    let text = comment.replace_all(text.trim_start_matches('\u{feff}'), "$1");
    serde_json::from_str(&comma.replace_all(&text, "$1$2")).ok()
}

/// True when `path` has an extension this extractor handles.
pub fn is_script(path: &str) -> bool {
    Path::new(path).extension().and_then(|e| e.to_str()).is_some_and(|e| SCRIPT_EXTENSIONS.contains(&e))
}

/// True when `file` (absolute, inside `project_root`) is in a folder its Nuxt app auto-imports from.
pub fn is_nuxt_auto_import(file: &Path, project_root: &Path) -> bool {
    let root = file.parent().and_then(|dir| TypeScriptExtractor::new().nuxt_root(dir, project_root));
    root.and_then(|root| file.strip_prefix(root).ok())
        .is_some_and(|rel| NUXT_AUTO_IMPORT_DIRS.iter().any(|dir| rel.starts_with(dir)))
}

/// The text of every `<script>` block of a `.vue` file. The rest is left out because a `/*` in
/// the template (`accept="image/*"`) would hide the imports after it from the extractor.
pub(super) fn vue_scripts(source: &str) -> String {
    let blocks = source.split("<script").skip(1);
    blocks.filter_map(|block| block.split("</script").next()).collect::<Vec<_>>().join("\n")
}

impl Default for TypeScriptExtractor {
    fn default() -> Self {
        Self::new()
    }
}

fn import_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Captures the path from each shape. `[^'"`]+` matches the specifier
        // up to the closing quote (no support for template-literal imports).
        Regex::new(
            r#"(?x)
            (?:
              # import ... from 'path' / export ... from 'path'
              \b(?:import|export)\b [^'"`;]*? \bfrom\s*['"`]([^'"`]+)['"`]
            |
              # bare side-effect import: import 'path'
              \bimport\s*['"`]([^'"`]+)['"`]
            |
              # dynamic import('path')
              \bimport\s*\(\s*['"`]([^'"`]+)['"`]\s*\)
            |
              # CommonJS require('path')
              \brequire\s*\(\s*['"`]([^'"`]+)['"`]\s*\)
            |
              # test-runner module mocks: vi.mock('path'), vi.importActual<T>('path')
              \b(?:vi|jest)\.(?:mock|doMock|importActual|importMock)\s*(?:<[^>]*>)?\s*\(\s*['"`]([^'"`]+)['"`]
            )
            "#,
        )
        .expect("static import regex compiles")
    })
}

impl ImportExtractor for TypeScriptExtractor {
    fn extensions(&self) -> &'static [&'static str] {
        SCRIPT_EXTENSIONS
    }

    fn extract_imports(&self, source: &str) -> Vec<String> {
        // Strip line + block comments to avoid false positives from import
        // statements buried in commented-out code or JSDoc examples.
        let cleaned = strip_comments(source);

        let mut specifiers = Vec::new();
        for caps in import_regex().captures_iter(&cleaned) {
            // Each alternation produces a capture group; one of them is set.
            for i in 1..=5 {
                if let Some(m) = caps.get(i) {
                    specifiers.push(m.as_str().to_string());
                    break;
                }
            }
        }
        specifiers
    }

    fn resolve(&self, specifier: &str, importing_file: &Path, project_root: &Path) -> Option<PathBuf> {
        let is_relative = specifier.starts_with("./") || specifier.starts_with("../");
        let is_absolute = specifier.starts_with('/');
        if !is_relative && !is_absolute {
            return self.resolve_bare(specifier, importing_file, project_root).into_iter().next();
        }

        let base = if is_absolute {
            project_root.to_path_buf()
        } else {
            importing_file.parent()?.to_path_buf()
        };
        let raw = base.join(specifier.trim_start_matches('/'));

        try_resolve_path(&raw, project_root)
    }

    fn resolve_many(&self, specifier: &str, importing_file: &Path, project_root: &Path) -> Vec<PathBuf> {
        if specifier.starts_with(['.', '/']) {
            return self.resolve(specifier, importing_file, project_root).into_iter().collect();
        }
        let mut targets = self.resolve_bare(specifier, importing_file, project_root);
        if targets.is_empty() && !self.is_package(specifier, importing_file, project_root) {
            targets.push(PathBuf::from(UNRESOLVED_ALIAS));
        }
        targets
    }
}

/// Try a path with each candidate extension, falling back to `path/index.<ext>`.
fn try_resolve_path(raw: &Path, project_root: &Path) -> Option<PathBuf> {
    // Exact match (specifier already has a recognized extension).
    if raw.exists() && raw.is_file() {
        return canonicalize_within(raw, project_root);
    }

    // `./user.service` is `user.service.ts`; `./foo.js` is `foo.ts` in an ES module project.
    let appended = |ext: &str| PathBuf::from(format!("{}.{ext}", raw.display()));
    let added = RESOLVE_EXTENSIONS.iter().map(|ext| appended(ext));
    let replaced = RESOLVE_EXTENSIONS.iter().map(|ext| raw.with_extension(ext));
    if let Some(file) = added.chain(replaced).find(|f| f.is_file()) {
        return canonicalize_within(&file, project_root);
    }

    // Try as a directory: <raw>/index.<ext>.
    if raw.is_dir() {
        for ext in RESOLVE_EXTENSIONS {
            let idx = raw.join(format!("index.{}", ext));
            if idx.exists() && idx.is_file() {
                return canonicalize_within(&idx, project_root);
            }
        }
    }

    let vue = [appended("vue"), raw.with_extension("vue")].into_iter().find(|f| f.is_file())?;
    canonicalize_within(&vue, project_root)
}

/// Every `package.json` with a `name` under `project_root`, skipping the walker's directories.
fn build_package_index(project_root: &Path) -> PackageIndex {
    let mut index = PackageIndex::new();
    for entry in super::walker::walk(project_root) {
        if !entry.file_type().is_file() || entry.file_name() != "package.json" {
            continue;
        }
        let Some(dir) = entry.path().parent() else { continue };
        if let Some(name) = read_manifest(dir).as_ref().and_then(|m| m["name"].as_str()) {
            index.entry(name.to_string()).or_insert_with(|| dir.to_path_buf());
        }
    }
    index
}

fn read_manifest(dir: &Path) -> Option<serde_json::Value> {
    let path = dir.join("package.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| eprintln!("[gaffer] graph: could not read {}: {}", path.display(), e))
        .ok()?;
    serde_json::from_str(&text).ok()
}

/// Resolve a bare specifier naming a package in this repository to a source file.
/// The longest matching package name wins; what follows it is the subpath.
fn resolve_workspace_package(specifier: &str, index: &PackageIndex, project_root: &Path) -> Option<PathBuf> {
    let (name, dir) = index
        .iter()
        .filter(|(name, _)| {
            specifier
                .strip_prefix(name.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
        .max_by_key(|(name, _)| name.len())?;
    let subpath = specifier[name.len()..].trim_start_matches('/');
    let candidates: Vec<String> = if subpath.is_empty() {
        package_entry_candidates(dir)
    } else {
        vec![format!("src/{subpath}"), subpath.to_string()]
    };
    candidates
        .iter()
        .find_map(|c| try_resolve_path(&dir.join(c), project_root))
}

/// Entry candidates in order: `source`, `src/index`, `index`, `exports["."]`, `module`, `main`.
fn package_entry_candidates(dir: &Path) -> Vec<String> {
    let manifest = read_manifest(dir).unwrap_or_default();
    let dot = &manifest["exports"]["."];
    let exports = manifest["exports"]
        .as_str()
        .or_else(|| dot.as_str())
        .or_else(|| dot["import"].as_str())
        .or_else(|| dot["default"].as_str());
    let fields = [
        manifest["source"].as_str(),
        Some("src/index"),
        Some("index"),
        exports,
        manifest["module"].as_str(),
        manifest["main"].as_str(),
    ];
    fields.into_iter().flatten().map(str::to_string).collect()
}

/// Return the path made relative to `project_root` if it lives inside the tree.
/// Falls back to canonicalized absolute path otherwise (resolves `..` segments).
fn canonicalize_within(path: &Path, project_root: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    let root = project_root.canonicalize().ok()?;
    canonical
        .strip_prefix(&root)
        .ok()
        .map(|p| p.to_path_buf())
        .or(Some(canonical))
}

/// Strip `// ...` line comments and `/* ... */` block comments.
/// Naive — does not respect string literals, but good enough that an import
/// inside a string won't be missed (false-positive direction is safe).
fn strip_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            // Line comment until \n.
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            // Block comment until */.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_named_imports() {
        let src = r#"import { foo, bar } from './utils';"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./utils".to_string()]);
    }

    #[test]
    fn extracts_default_import() {
        let src = r#"import React from 'react';"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["react".to_string()]);
    }

    #[test]
    fn extracts_namespace_import() {
        let src = r#"import * as utils from './utils';"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./utils".to_string()]);
    }

    #[test]
    fn extracts_side_effect_import() {
        let src = r#"import './polyfills';"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./polyfills".to_string()]);
    }

    #[test]
    fn extracts_dynamic_import() {
        let src = r#"const mod = await import('./lazy');"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./lazy".to_string()]);
    }

    #[test]
    fn extracts_require() {
        let src = r#"const fs = require('fs');"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["fs".to_string()]);
    }

    #[test]
    fn extracts_re_export() {
        let src = r#"export { foo } from './foo';"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./foo".to_string()]);
    }

    #[test]
    fn extracts_import_type() {
        // `import type` is the dominant pattern in Vue/Nuxt projects — the
        // regex must treat it just like a normal import. Lock that in.
        let src = r#"import type { User } from './types';"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./types".to_string()]);
    }

    #[test]
    fn extracts_inline_type_specifier() {
        let src = r#"import { type User, getUser } from './users';"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./users".to_string()]);
    }

    #[test]
    fn extracts_export_type_from() {
        let src = r#"export type { User } from './types';"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./types".to_string()]);
    }

    #[test]
    fn extracts_export_star_from() {
        let src = r#"export * from './module';"#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./module".to_string()]);
    }

    #[test]
    fn extracts_multi_line_import() {
        // Imports broken across lines are common in formatted code.
        let src = "import {\n  Foo,\n  Bar,\n} from './shared';";
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./shared".to_string()]);
    }

    #[test]
    fn an_extensionless_import_resolves_to_a_vue_file_only_after_a_directory_index() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("Tabs")).unwrap();
        for f in ["Tabs.vue", "Tabs/index.ts", "Card.vue"] {
            std::fs::write(dir.path().join(f), "").unwrap();
        }
        let from = dir.path().join("a.spec.ts");
        let extractor = TypeScriptExtractor::new();
        assert_eq!(extractor.resolve("./Tabs", &from, dir.path()), Some(PathBuf::from("Tabs/index.ts")));
        assert_eq!(extractor.resolve("./Card", &from, dir.path()), Some(PathBuf::from("Card.vue")));
    }

    #[test]
    fn a_dot_in_the_file_name_is_not_an_extension() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["user.ts", "user.service.ts", "Card.base.vue", "money.ts"] {
            std::fs::write(dir.path().join(f), "").unwrap();
        }
        let from = dir.path().join("a.spec.ts");
        let extractor = TypeScriptExtractor::new();
        for (import, file) in [("./user.service", "user.service.ts"), ("./Card.base", "Card.base.vue"), ("./money.js", "money.ts")] {
            assert_eq!(extractor.resolve(import, &from, dir.path()), Some(PathBuf::from(file)), "{import}");
        }
    }

    #[test]
    fn only_a_specifier_that_names_no_package_is_an_unresolved_alias() {
        let dir = workspace_fixture();
        let spec = dir.path().join("apps/web/tests/a.spec.ts");
        std::fs::write(dir.path().join("package.json"), r#"{"devDependencies":{"vitest":"^3","@vue/test-utils":"^2"}}"#).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/hoisted")).unwrap();
        let extractor = TypeScriptExtractor::new();
        for package in ["vitest/config", "@vue/test-utils", "hoisted", "fs/promises", "node:fs", "virtual:icons", "@acme/shared/styles.css"] {
            assert!(extractor.resolve_many(package, &spec, dir.path()).is_empty(), "{package}");
        }
        for alias in ["@/money", "~/money", "#money", "@components/Price", "src/money", "util/money"] {
            assert_eq!(extractor.resolve_many(alias, &spec, dir.path()), [PathBuf::from(UNRESOLVED_ALIAS)], "{alias}");
        }
    }

    #[test]
    fn resolves_cts_and_mts_extensions() {
        // CommonJS-typed and ES-module-typed TypeScript files must resolve
        // when imported without an extension — otherwise edges into them
        // silently disappear.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("foo.ts"), "").unwrap();
        std::fs::write(src.join("commonjs.cts"), "").unwrap();
        std::fs::write(src.join("modular.mts"), "").unwrap();

        let extractor = TypeScriptExtractor::new();
        let from = src.join("foo.ts");
        let cjs = extractor.resolve("./commonjs", &from, dir.path());
        assert!(cjs.is_some_and(|p| p.ends_with("commonjs.cts")));
        let mjs = extractor.resolve("./modular", &from, dir.path());
        assert!(mjs.is_some_and(|p| p.ends_with("modular.mts")));
    }

    #[test]
    fn extracts_multiple_imports_in_one_file() {
        let src = r#"
            import { a } from './a';
            import b from '../b';
            import * as c from 'c';
            export { d } from './d';
        "#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports.len(), 4);
        assert!(imports.contains(&"./a".to_string()));
        assert!(imports.contains(&"../b".to_string()));
        assert!(imports.contains(&"c".to_string()));
        assert!(imports.contains(&"./d".to_string()));
    }

    #[test]
    fn ignores_imports_in_line_comments() {
        let src = r#"
            // import { fake } from './fake';
            import { real } from './real';
        "#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./real".to_string()]);
    }

    #[test]
    fn ignores_imports_in_block_comments() {
        let src = r#"
            /* import { fake } from './fake'; */
            import { real } from './real';
        "#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        assert_eq!(imports, vec!["./real".to_string()]);
    }

    #[test]
    fn resolve_returns_none_for_bare_specifier() {
        let extractor = TypeScriptExtractor::new();
        let result = extractor.resolve(
            "react",
            Path::new("/project/src/foo.ts"),
            Path::new("/project"),
        );
        assert_eq!(result, None);
    }

    #[test]
    fn resolve_finds_relative_with_extension() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("foo.ts"), "").unwrap();
        std::fs::write(src.join("bar.ts"), "").unwrap();

        let extractor = TypeScriptExtractor::new();
        let resolved = extractor.resolve(
            "./bar",
            &src.join("foo.ts"),
            dir.path(),
        );
        assert!(resolved.is_some(), "should resolve ./bar to bar.ts");
        let p = resolved.unwrap();
        assert!(p.ends_with("bar.ts"), "got {:?}", p);
    }

    #[test]
    fn resolve_finds_index_in_directory() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let utils = src.join("utils");
        std::fs::create_dir_all(&utils).unwrap();
        std::fs::write(src.join("foo.ts"), "").unwrap();
        std::fs::write(utils.join("index.ts"), "").unwrap();

        let extractor = TypeScriptExtractor::new();
        let resolved = extractor.resolve(
            "./utils",
            &src.join("foo.ts"),
            dir.path(),
        );
        assert!(resolved.is_some(), "should resolve ./utils to utils/index.ts");
        let p = resolved.unwrap();
        assert!(p.ends_with("index.ts"), "got {:?}", p);
    }

    /// Nuxt app nested under the project root, as in a monorepo:
    /// `web/nuxt.config.ts`, `web/server/utils/auth.ts`, `web/tests/unit/foo.spec.ts`.
    fn nuxt_fixture(with_app_dir: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(web.join("server/utils")).unwrap();
        std::fs::create_dir_all(web.join("tests/unit")).unwrap();
        std::fs::write(web.join("nuxt.config.ts"), "export default {}").unwrap();
        std::fs::write(web.join("server/utils/auth.ts"), "").unwrap();
        std::fs::write(web.join("tests/unit/foo.spec.ts"), "").unwrap();
        let composables = if with_app_dir { web.join("app/composables") } else { web.join("composables") };
        std::fs::create_dir_all(&composables).unwrap();
        std::fs::write(composables.join("useThing.ts"), "").unwrap();
        dir
    }

    #[test]
    fn extracts_vi_and_jest_mock_literals() {
        let src = r#"
            vi.mock('~~/server/utils/auth', () => ({}))
            vi.doMock("./do-mock")
            jest.mock('../jest-mock')
            const real = await vi.importActual<typeof import('./actual')>('./actual')
            const fake = await vi.importMock('./imported-mock')
        "#;
        let imports = TypeScriptExtractor::new().extract_imports(src);
        for want in ["~~/server/utils/auth", "./do-mock", "../jest-mock", "./actual", "./imported-mock"] {
            assert!(imports.contains(&want.to_string()), "missing {want}, got {imports:?}");
        }
    }

    #[test]
    fn resolves_nuxt_root_aliases() {
        let dir = nuxt_fixture(false);
        let spec = dir.path().join("web/tests/unit/foo.spec.ts");
        let extractor = TypeScriptExtractor::new();
        for alias in ["~~/server/utils/auth", "@@/server/utils/auth"] {
            let resolved = extractor.resolve(alias, &spec, dir.path());
            assert_eq!(resolved, Some(PathBuf::from("web/server/utils/auth.ts")), "{alias}");
        }
    }

    #[test]
    fn resolves_src_dir_alias_to_app_dir_when_present() {
        let dir = nuxt_fixture(true);
        let spec = dir.path().join("web/tests/unit/foo.spec.ts");
        let extractor = TypeScriptExtractor::new();
        for alias in ["~/composables/useThing", "@/composables/useThing"] {
            let resolved = extractor.resolve(alias, &spec, dir.path());
            assert_eq!(resolved, Some(PathBuf::from("web/app/composables/useThing.ts")), "{alias}");
        }
    }

    #[test]
    fn resolves_src_dir_alias_to_root_without_app_dir() {
        let dir = nuxt_fixture(false);
        let spec = dir.path().join("web/tests/unit/foo.spec.ts");
        let resolved = TypeScriptExtractor::new().resolve("~/composables/useThing", &spec, dir.path());
        assert_eq!(resolved, Some(PathBuf::from("web/composables/useThing.ts")));
    }

    #[test]
    fn aliases_stay_unresolved_without_nuxt_config() {
        let dir = nuxt_fixture(true);
        std::fs::remove_file(dir.path().join("web/nuxt.config.ts")).unwrap();
        let spec = dir.path().join("web/tests/unit/foo.spec.ts");
        let extractor = TypeScriptExtractor::new();
        assert_eq!(extractor.resolve("~~/server/utils/auth", &spec, dir.path()), None);
        assert_eq!(extractor.resolve("~/composables/useThing", &spec, dir.path()), None);
    }

    #[test]
    fn graph_links_specs_through_alias_import_and_vi_mock() {
        let dir = nuxt_fixture(false);
        let unit = dir.path().join("web/tests/unit");
        std::fs::write(unit.join("login.spec.ts"), "import { login } from '~~/server/utils/auth'\n").unwrap();
        std::fs::write(unit.join("session.spec.ts"), "vi.mock('~~/server/utils/auth', () => ({}))\n").unwrap();

        let (graph, _) = super::super::build_graph(dir.path());
        let importers = graph.reverse_reachable(Path::new("web/server/utils/auth.ts"), 1);
        assert!(importers.contains(Path::new("web/tests/unit/login.spec.ts")), "{importers:?}");
        assert!(importers.contains(Path::new("web/tests/unit/session.spec.ts")), "{importers:?}");
    }

    /// Two workspace packages: `app` imports `@acme/shared`, whose manifest
    /// points at a built `dist/` file, as a real workspace package does.
    fn workspace_fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("packages/shared");
        std::fs::create_dir_all(shared.join("src/constants")).unwrap();
        std::fs::write(
            shared.join("package.json"),
            r#"{"name":"@acme/shared","exports":{".":{"import":"./dist/index.js"}}}"#,
        )
        .unwrap();
        std::fs::write(shared.join("src/index.ts"), "export * from './constants'\n").unwrap();
        std::fs::write(shared.join("src/constants/index.ts"), "").unwrap();
        let app = dir.path().join("apps/web/tests");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(dir.path().join("apps/web/package.json"), r#"{"name":"web"}"#).unwrap();
        std::fs::write(app.join("a.spec.ts"), "import { x } from '@acme/shared'\n").unwrap();
        dir
    }

    #[test]
    fn resolves_workspace_package_to_its_source_entry() {
        let dir = workspace_fixture();
        let spec = dir.path().join("apps/web/tests/a.spec.ts");
        let resolved = TypeScriptExtractor::new().resolve("@acme/shared", &spec, dir.path());
        assert_eq!(resolved, Some(PathBuf::from("packages/shared/src/index.ts")));
    }

    #[test]
    fn resolves_workspace_package_subpath() {
        let dir = workspace_fixture();
        let spec = dir.path().join("apps/web/tests/a.spec.ts");
        let resolved = TypeScriptExtractor::new().resolve("@acme/shared/constants", &spec, dir.path());
        assert_eq!(resolved, Some(PathBuf::from("packages/shared/src/constants/index.ts")));
    }

    #[test]
    fn resolves_workspace_package_through_manifest_fields() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib");
        std::fs::create_dir_all(lib.join("out")).unwrap();
        std::fs::write(lib.join("package.json"), r#"{"name":"lib","main":"out/main.js"}"#).unwrap();
        std::fs::write(lib.join("out/main.js"), "").unwrap();
        let from = dir.path().join("x.ts");
        let resolved = TypeScriptExtractor::new().resolve("lib", &from, dir.path());
        assert_eq!(resolved, Some(PathBuf::from("lib/out/main.js")));
    }

    #[test]
    fn package_outside_the_repo_and_name_prefixes_give_no_edge() {
        let dir = workspace_fixture();
        let spec = dir.path().join("apps/web/tests/a.spec.ts");
        let extractor = TypeScriptExtractor::new();
        assert_eq!(extractor.resolve("react", &spec, dir.path()), None);
        assert_eq!(extractor.resolve("@acme/shared-extra", &spec, dir.path()), None);
        assert_eq!(extractor.resolve("@acme/shared/missing", &spec, dir.path()), None);
    }

    #[test]
    fn graph_links_spec_to_workspace_package_files() {
        let dir = workspace_fixture();
        let (graph, _) = super::super::build_graph(dir.path());
        let importers = graph.reverse_reachable(Path::new("packages/shared/src/constants/index.ts"), 3);
        assert!(importers.contains(Path::new("apps/web/tests/a.spec.ts")), "{importers:?}");
    }
}
