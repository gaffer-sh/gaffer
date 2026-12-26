//! Configuration resolution with per-field merging across multiple sources.
//!
//! ```text
//! LOCAL CONFIG (walk up from the start folder, stop at the first folder that has either file):
//!   1. `<dir>/.gaffer/config.toml`   not committed
//!   2. `<dir>/gaffer.toml`           committed settings
//!
//! REPOSITORY LINK (the token `gaffer login` saves, one per repository, for all its worktrees):
//!   <git common dir>/gaffer/config.toml
//!
//! GLOBAL CONFIG:
//!   $XDG_CONFIG_HOME/gaffer/config.toml, else ~/.config/gaffer/config.toml
//!
//! PER-FIELD MERGE:
//!   token:    CLI > env > --config > local > link > GitHub Actions OIDC
//!   api_url:  CLI > env > --config > the file a saved token is in > default
//!             with no saved token: CLI > env > --config > local > link > global > default
//!   patterns: CLI > --config > local > defaults
//! ```
//!
//! A saved token goes only to the `api_url` in its own file, or to the default server: no other
//! file may send it elsewhere, since `gaffer.toml` arrives with a branch.
//!
//! The global config's token is never used: it belongs to one project, and would take the runs
//! of every folder on the machine (GAF-1059). A local config above the repository comes after
//! the link. The directory containing the local config becomes the project root, else CWD.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::{git, oidc};

/// Why a run stays local and the command that changes that.
pub const NOT_LINKED: &str = "this folder is not linked to a Gaffer project. Run `gaffer login` here once to link it.";

/// Where a config value came from, in priority order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    CliFlag,
    EnvVar,
    ExplicitConfig,
    /// A local config or the repository link: the file the value is in.
    LocalConfig(PathBuf),
    GlobalConfig,
    /// Token only: no explicit token was configured anywhere, so it was
    /// obtained by exchanging the GitHub Actions runner's OIDC identity
    /// token (see `oidc::try_exchange`).
    Oidc,
    Default,
}

impl std::fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigSource::CliFlag => write!(f, "CLI flag"),
            ConfigSource::EnvVar => write!(f, "env var"),
            ConfigSource::ExplicitConfig => write!(f, "explicit config"),
            ConfigSource::LocalConfig(path) => write!(f, "{}", path.display()),
            ConfigSource::GlobalConfig => write!(f, "global config"),
            ConfigSource::Oidc => write!(f, "GitHub Actions OIDC"),
            ConfigSource::Default => write!(f, "default"),
        }
    }
}

/// Tracks which source provided each resolved config value.
#[derive(Debug)]
pub struct ConfigSources {
    pub token: ConfigSource,
    pub api_url: ConfigSource,
    pub report_patterns: ConfigSource,
    /// The `--config` file, else the local config files and repository link that were found.
    pub local_config_paths: Vec<PathBuf>,
    /// Path to the global config file, if one exists.
    pub global_config_path: Option<PathBuf>,
    /// All directories checked during local walk-up (for `config list`).
    pub checked_paths: Vec<(PathBuf, bool)>,
}

#[derive(Debug)]
pub struct Config {
    pub token: Option<String>,
    pub api_url: Option<String>,
    pub project_root: PathBuf,
    /// The local run store, from `git::store_path`. `main` sets it after `resolve`.
    pub db_path: PathBuf,
    pub report_patterns: Vec<String>,
    pub sources: ConfigSources,
    /// Why the GitHub Actions OIDC exchange failed, when it was tried (no
    /// token configured) and refused. Commands print it in place of their
    /// generic "no token" message.
    pub oidc_error: Option<String>,
}

#[derive(Deserialize, Default)]
struct TomlConfig {
    project: Option<TomlProject>,
    test: Option<TomlTest>,
}

impl TomlConfig {
    fn token(&self) -> Option<String> {
        self.project.as_ref()?.token.clone()
    }

    fn api_url(&self) -> Option<String> {
        self.project.as_ref()?.api_url.clone()
    }
}

#[derive(Deserialize, Default)]
struct TomlProject {
    token: Option<String>,
    api_url: Option<String>,
}

#[derive(Deserialize, Default)]
struct TomlTest {
    report_patterns: Option<Vec<String>>,
}

/// Default glob patterns for auto-discovering report files.
pub const DEFAULT_REPORT_PATTERNS: &[&str] = &[
    "**/.gaffer/reports/**/*.xml",
    "**/.gaffer/reports/**/*.json",
    "**/junit*.xml",
    "**/test-results/**/*.xml",
    "**/test-reports/**/*.xml",
    "**/target/nextest/**/*.xml",
    "**/target/surefire-reports/TEST-*.xml",
    "**/TestResults/*.trx",
    // The file names the onboarding wizard's `--outputFile` uses; Jest and Vitest have no default.
    "**/jest-results.json",
    "**/vitest-results.json",
    "**/ctrf/**/*.json",
    "**/ctrf-report.json",
    "**/coverage/lcov.info",
    "**/lcov.info",
];

/// Return the global config directory, respecting XDG Base Directory spec.
///
/// Checks `$XDG_CONFIG_HOME/gaffer/` first, then falls back to `$HOME/.config/gaffer/`.
/// Returns `None` if neither environment variable is set.
pub fn global_config_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("gaffer"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home).join(".config").join("gaffer"));
        }
    }
    None
}

/// Return the full path to the global config file, if the directory can be determined.
pub fn global_config_path() -> Option<PathBuf> {
    global_config_dir().map(|d| d.join("config.toml"))
}

impl Config {
    /// Resolve configuration from all sources with per-field merging, in the order the module
    /// doc gives.
    ///
    /// When `explicit_config` is provided, it takes priority over local walk-up and `project_root`
    /// is `start_dir`. `run_dir` is the folder whose repository link counts: `start_dir`, unless
    /// `--data-dir` moved that.
    pub fn resolve(
        cli_token: Option<&str>,
        cli_api_url: Option<&str>,
        cli_reports: &[String],
        start_dir: &Path,
        run_dir: &Path,
        explicit_config: Option<&Path>,
    ) -> Self {
        let explicit = explicit_config.and_then(load_explicit_config);
        let explicit_project = explicit.as_ref().and_then(|c| c.project.as_ref());
        let saved = Saved::load(start_dir, run_dir);

        let project_root = match &saved.local_root {
            Some(root) if explicit_config.is_none() => root.clone(),
            _ => start_dir.to_path_buf(),
        };

        // `gaffer upload` reaches the same OIDC fallback through its own
        // `resolve_token` (commands/upload.rs); both bottom out in
        // `oidc::try_exchange`, so `gaffer test`/`sync`/`doctor` (all of
        // which resolve their token through here) get identical behavior.
        let (token, token_source) = resolve_field(
            cli_token.map(|s| s.to_string()),
            token_from_env,
            explicit_project.and_then(|p| p.token.clone()),
            saved.token(),
        );
        // Before the OIDC exchange, so a custom endpoint is used as its origin.
        let (api_url, api_url_source) = resolve_field(
            cli_api_url.map(|s| s.to_string()),
            || std::env::var("GAFFER_API_URL").ok(),
            explicit_project.and_then(|p| p.api_url.clone()),
            saved.api_url(&token_source),
        );
        let mut oidc_error = None;
        let (token, token_source) = if token.is_none() {
            match oidc::try_exchange(api_url.as_deref()) {
                Some(Ok(exchanged)) => {
                    oidc::print_auth_success();
                    (Some(exchanged), ConfigSource::Oidc)
                }
                Some(Err(e)) => {
                    oidc_error = Some(e.user_message());
                    (token, token_source)
                }
                None => (token, token_source),
            }
        } else {
            (token, token_source)
        };

        // Report patterns: CLI > explicit > local > defaults (global never provides patterns)
        let (report_patterns, patterns_source) = if !cli_reports.is_empty() {
            (cli_reports.to_vec(), ConfigSource::CliFlag)
        } else if let Some(patterns) = explicit.as_ref().and_then(|c| c.test.as_ref().and_then(|t| t.report_patterns.clone())) {
            (patterns, ConfigSource::ExplicitConfig)
        } else if let Some(patterns) = saved.report_patterns() {
            patterns
        } else {
            (DEFAULT_REPORT_PATTERNS.iter().map(|s| s.to_string()).collect(), ConfigSource::Default)
        };

        let local_config_paths = match explicit_config {
            Some(path) => vec![path.to_path_buf()],
            None => saved.files.iter().map(|(_, path)| path.clone()).collect(),
        };
        let global_path = global_config_path().filter(|p| p.exists());

        Config {
            token,
            api_url,
            db_path: project_root.join(".gaffer").join("data.db"),
            project_root,
            report_patterns,
            sources: ConfigSources {
                token: token_source,
                api_url: api_url_source,
                report_patterns: patterns_source,
                local_config_paths,
                global_config_path: global_path,
                checked_paths: saved.checked_paths,
            },
            oidc_error,
        }
    }
}

/// Resolve a single field: CLI flag > env var > explicit config > saved.
///
/// Returns the resolved value and which source provided it.
fn resolve_field(
    cli_value: Option<String>,
    env_fn: impl FnOnce() -> Option<String>,
    explicit: Option<String>,
    saved: Option<(String, ConfigSource)>,
) -> (Option<String>, ConfigSource) {
    if let Some(v) = cli_value {
        return (Some(v), ConfigSource::CliFlag);
    }
    if let Some(v) = env_fn() {
        return (Some(v), ConfigSource::EnvVar);
    }
    if let Some(v) = explicit {
        return (Some(v), ConfigSource::ExplicitConfig);
    }
    if let Some((v, source)) = saved {
        return (Some(v), source);
    }
    (None, ConfigSource::Default)
}

/// Where and why a config file did not parse. Never print the `toml` error itself: it quotes the
/// file, which holds the token.
fn parse_error(content: &str, e: &toml::de::Error) -> String {
    let before = e.span().and_then(|s| content.get(..s.start)).unwrap_or_default();
    let line = before.matches('\n').count() + 1;
    let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
    // Only fixed text goes out, so a message that quotes the file in a new way stays hidden.
    let why = match e.message() {
        m if m.contains("duplicate key") => "duplicate key".to_string(),
        m => match m.rsplit_once(", expected ") {
            Some((_, expected)) => format!("wrong type, expected {expected}"),
            None => "not valid TOML".to_string(),
        },
    };
    format!("line {line}, column {column}: {why}")
}

/// Load a config file from an explicit path (--config flag).
fn load_explicit_config(path: &Path) -> Option<TomlConfig> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "[gaffer] Error: could not read config file {}: {}",
                path.display(),
                e
            );
            return None;
        }
    };
    match toml::from_str(&content) {
        Ok(config) => Some(config),
        Err(e) => {
            eprintln!(
                "[gaffer] Error: failed to parse config file {}, {}",
                path.display(),
                parse_error(&content, &e)
            );
            None
        }
    }
}

/// The local config files of one folder, `.gaffer/config.toml` first, and that folder.
type LocalConfig = (Vec<(TomlConfig, PathBuf)>, PathBuf);

/// Walk up from `start_dir` to the first folder with a `.gaffer/config.toml` or `gaffer.toml`.
/// Returns its files, and every path probed with whether it existed: `gaffer config` shows those.
fn find_local_config(start_dir: &Path) -> (Option<LocalConfig>, Vec<(PathBuf, bool)>) {
    let mut dir = start_dir.to_path_buf();
    let mut checked = Vec::new();

    loop {
        let mut files = Vec::new();
        for filename in [".gaffer/config.toml", "gaffer.toml"] {
            let path = dir.join(filename);
            let config = load_config(&path, "");
            checked.push((path.clone(), config.is_some()));
            let Some(config) = config else { continue };
            if filename == "gaffer.toml" && config.token().is_some() {
                eprintln!(
                    "[gaffer] Warning: {} holds a token and may be committed. Run `gaffer login` to save one outside it, then delete the token from this file.",
                    path.display()
                );
            }
            files.push((config, path));
        }
        if !files.is_empty() {
            return (Some((files, dir)), checked);
        }
        if !dir.pop() {
            return (None, checked);
        }
    }
}

/// The config at `path`: `None` when there is no file or it cannot be read, empty when it does
/// not parse. Both print a warning, which calls the file `<kind>config`.
fn load_config(path: &Path, kind: &str) -> Option<TomlConfig> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("[gaffer] Warning: could not read {kind}config {}: {e}", path.display());
            return None;
        }
    };
    Some(toml::from_str(&content).unwrap_or_else(|e| {
        eprintln!("[gaffer] Warning: failed to parse {kind}config {}, {}", path.display(), parse_error(&content, &e));
        TomlConfig::default()
    }))
}

fn load_global_config() -> Option<TomlConfig> {
    load_config(&global_config_path()?, "global ")
}

/// What is saved for one project: its local config files, its repository link and the global `api_url`.
struct Saved {
    /// In the order they win.
    files: Vec<(TomlConfig, PathBuf)>,
    /// The folder the local config files are in.
    local_root: Option<PathBuf>,
    global_api_url: Option<String>,
    checked_paths: Vec<(PathBuf, bool)>,
}

impl Saved {
    fn load(start_dir: &Path, run_dir: &Path) -> Self {
        let (local, checked_paths) = find_local_config(start_dir);
        let (mut files, local_root) = local.map_or((Vec::new(), None), |(files, root)| (files, Some(root)));
        if let Some(path) = git::link_path(run_dir) {
            if let Some(link) = load_config(&path, "") {
                // The nearest wins, and a config above the repository is further than its link.
                let above = local_root.as_ref().is_some_and(|root| canonical(run_dir).starts_with(canonical(root)) && !in_repo(root, run_dir));
                files.insert(if above { 0 } else { files.len() }, (link, path));
            }
        }
        Saved { files, local_root, global_api_url: load_global_config().and_then(|c| c.api_url()), checked_paths }
    }

    fn first<T>(&self, field: impl Fn(&TomlConfig) -> Option<T>) -> Option<(T, ConfigSource)> {
        self.files.iter().find_map(|(config, path)| Some((field(config)?, ConfigSource::LocalConfig(path.clone()))))
    }

    fn token(&self) -> Option<(String, ConfigSource)> {
        self.first(TomlConfig::token)
    }

    /// The saved server for a token from `token`. One from a file goes only to the server in that
    /// file, else to the default one, so no other file can send it elsewhere.
    fn api_url(&self, token: &ConfigSource) -> Option<(String, ConfigSource)> {
        match token {
            ConfigSource::ExplicitConfig => None,
            ConfigSource::LocalConfig(file) => {
                let (config, _) = self.files.iter().find(|(_, path)| path == file)?;
                Some((config.api_url()?, token.clone()))
            }
            _ => self.first(TomlConfig::api_url).or_else(|| Some((self.global_api_url.clone()?, ConfigSource::GlobalConfig))),
        }
    }

    fn report_patterns(&self) -> Option<(Vec<String>, ConfigSource)> {
        self.first(|c| c.test.as_ref()?.report_patterns.clone())
    }
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Whether `dir` is the top of its git checkout. Outside git every folder is its own top.
pub fn is_repo_root(dir: &Path) -> bool {
    canonical(&git::repo_root(dir)) == canonical(dir)
}

/// Whether `dir` is in the git checkout that holds `run_dir`.
fn in_repo(dir: &Path, run_dir: &Path) -> bool {
    canonical(dir).starts_with(canonical(git::checkout_top(run_dir)))
}

/// `(token, api_url)` saved for the project at `start_dir`, as in `Config::resolve`. `gaffer upload`
/// resolves its flags, env and OIDC itself and only needs these layers. With `token_given` the
/// caller has a token already, and the `api_url` is the one for that.
pub fn saved_credentials(start_dir: &Path, token_given: bool) -> (Option<String>, Option<String>) {
    let saved = Saved::load(start_dir, start_dir);
    let (token, source) = saved.token().filter(|_| !token_given).unzip();
    let api_url = saved.api_url(&source.unwrap_or(ConfigSource::Default));
    (token, api_url.map(|(url, _)| url))
}

/// Save a new token and the server it came from, always both, so the token goes to no other server.
/// `path` is `Link::path` for `dir`. One in the config at the top of the repository goes in the
/// repository link as well, for the other worktrees.
pub fn save_token(path: &Path, dir: &Path, token: &str, api_url: &str) -> std::io::Result<()> {
    save(path, Some(token), Some(api_url), None)?;
    match (local_folder(path), git::link_path(dir)) {
        (Some(folder), Some(link)) if is_repo_root(folder) => save(&link, Some(token), Some(api_url), None),
        _ => Ok(()),
    }
}

/// Where a login saves the token for the project at `dir`, and what is saved for it now.
pub struct Link {
    pub path: PathBuf,
    /// The server for a new login, which is not always the one the current token goes to.
    pub api_url: Option<String>,
    pub linked: bool,
}

/// The token goes where it takes effect: next to one already in this repository's local config,
/// else in the repository link; outside git, in `dir`. A global config that cannot be used
/// only warns here: check `saved_global_api_url` before a login, so it starts on the right server.
pub fn link(dir: &Path) -> Link {
    let saved = Saved::load(dir, dir);
    let token = saved.token();
    let local = |root: &Path| root.join(".gaffer").join("config.toml");
    let path = match (git::link_path(dir), &saved.local_root, &token) {
        (None, ..) => local(dir),
        (Some(link), Some(root), Some((_, ConfigSource::LocalConfig(file)))) if *file != link && in_repo(root, dir) => local(root),
        (Some(link), ..) => link,
    };
    let api_url = token.as_ref().and_then(|(_, source)| saved.api_url(source)).or_else(|| saved.api_url(&ConfigSource::Default));
    Link { path, api_url: api_url.map(|(url, _)| url), linked: token.is_some() }
}

/// The folder that the `.gaffer/config.toml` at `path` covers; `None` for a repository link.
pub fn local_folder(path: &Path) -> Option<&Path> {
    path.parent().filter(|dir| dir.ends_with(".gaffer"))?.parent()
}

/// Refuses a login in `dir`, to be saved at `path`, that would link the home folder: every folder
/// below it would then upload to one project.
pub fn check_link(path: &Path, dir: &Path) -> std::io::Result<()> {
    let folder = canonical(&local_folder(path).map_or_else(|| git::repo_root(dir), Path::to_path_buf));
    match std::env::var_os("HOME").map(|home| canonical(Path::new(&home))) {
        Some(home) if home.starts_with(&folder) && folder != canonical(dir) => Err(std::io::Error::other(format!(
            "{} is not a project folder, and git counts {} as part of it. In your project's folder, run `git init` and log in again, or run `gaffer init` to link only that folder.",
            folder.display(),
            dir.display()
        ))),
        Some(home) if home.starts_with(&folder) => Err(std::io::Error::other(format!(
            "{} is not a project folder. A login links one project: run it in that project's folder.",
            folder.display()
        ))),
        _ => Ok(()),
    }
}

/// The config file at `path` as raw TOML, so keys gaffer does not know survive a rewrite.
/// `None` when there is no file; an error, which never quotes the file, when it cannot be used.
fn read_table(path: &Path) -> std::io::Result<Option<toml::Table>> {
    let fail = |kind, why: String| std::io::Error::new(kind, format!("{} was left as it is: {why}", path.display()));
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(fail(e.kind(), format!("could not read it: {e}"))),
    };
    toml::from_str::<TomlConfig>(&content)
        .and_then(|_| toml::from_str(&content))
        .map(Some)
        .map_err(|e| fail(std::io::ErrorKind::InvalidData, format!("could not parse it, {}", parse_error(&content, &e))))
}

/// `(token, api_url)` in the one config file at `path`. Setup reads it before a login starts, so
/// a file it could not save to stops the command first.
pub fn saved_project(path: &Path) -> std::io::Result<(Option<String>, Option<String>)> {
    let table = read_table(path)?.unwrap_or_default();
    let field = |key: &str| Some(table.get("project")?.get(key)?.as_str()?.to_string());
    Ok((field("token"), field("api_url")))
}

/// The global config's own `api_url`, for a login that will save its token next to it.
pub fn saved_global_api_url() -> std::io::Result<Option<String>> {
    global_config_path().map_or(Ok(None), |path| saved_project(&path).map(|(_, api_url)| api_url))
}

/// Set the given `[project]` keys in the config file at `path` and keep everything else in it.
/// `report_patterns` only goes into a file that did not exist.
/// A file with a token gets restrictive permissions (0o600) on Unix.
pub fn save(path: &Path, token: Option<&str>, api_url: Option<&str>, report_patterns: Option<&[String]>) -> std::io::Result<()> {
    let existing = read_table(path)?;
    let mut table = existing.clone().unwrap_or_default();
    for (key, value) in [("token", token), ("api_url", api_url)] {
        let Some(value) = value else { continue };
        if let Some(project) = table.entry("project").or_insert_with(|| toml::Table::new().into()).as_table_mut() {
            project.insert(key.to_string(), value.into());
        }
    }
    if let (None, Some(patterns)) = (&existing, report_patterns) {
        table.insert("test".to_string(), toml::Table::from_iter([("report_patterns".to_string(), patterns.to_vec().into())]).into());
    }
    // An unchanged file is not rewritten.
    // shortcut: a changed file loses its comments and key order, use toml_edit if users miss them.
    if existing.as_ref() != Some(&table) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, toml::to_string_pretty(&table).map_err(std::io::Error::other)?)?;
    }
    if table.get("project").is_some_and(|p| p.get("token").is_some()) {
        set_restrictive_permissions(path);
    }
    Ok(())
}

/// Set file permissions to 0o600 (owner read/write only) on Unix.
/// Warns on failure since config files may contain tokens.
fn set_restrictive_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        if let Err(e) = std::fs::set_permissions(path, perms) {
            eprintln!(
                "[gaffer] Warning: could not set restrictive permissions on {}: {}",
                path.display(),
                e
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Env vars that carry the project token, in lookup order. Every command reads
/// the same list. GAFFER_PROJECT_TOKEN is canonical; the other two are older
/// names kept so existing CI keeps working.
pub const TOKEN_ENV_VARS: [&str; 3] = ["GAFFER_PROJECT_TOKEN", "GAFFER_UPLOAD_TOKEN", "GAFFER_TOKEN"];

/// The first non-empty token from `TOKEN_ENV_VARS`.
pub fn token_from_env() -> Option<String> {
    TOKEN_ENV_VARS
        .iter()
        .find_map(|var| std::env::var(var).ok().filter(|t| !t.is_empty()))
}

/// Mask a token for display, showing only a prefix and suffix.
/// Tokens shorter than 12 chars are fully masked to avoid leaking overlapping characters.
pub fn mask_token(token: &str) -> String {
    if token.len() < 12 {
        return "****".to_string();
    }
    format!("{}***{}", &token[..4], &token[token.len() - 4..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // Tests that modify env vars must be serialized to avoid race conditions.
    // Any test here that calls `Config::resolve` with no token configured
    // reaches `oidc::try_exchange`, which reads process-wide env vars the
    // oidc/upload test suites also mutate, so this reuses their mutex
    // rather than defining a separate one that wouldn't serialize against it.
    use crate::oidc::ENV_MUTEX;

    // --- global_config_dir tests ---

    #[test]
    fn global_config_dir_uses_xdg_when_set() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let xdg_path = tmp.path().to_str().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", xdg_path);
        let result = global_config_dir();
        std::env::remove_var("XDG_CONFIG_HOME");

        assert_eq!(result, Some(tmp.path().join("gaffer")));
    }

    #[test]
    fn global_config_dir_ignores_empty_xdg() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let original_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        std::env::set_var("XDG_CONFIG_HOME", "");
        let result = global_config_dir();
        // Restore
        match original_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        // Should fall back to HOME-based path (if HOME is set)
        assert!(result.is_none() || result.unwrap().to_string_lossy().contains(".config/gaffer"));
    }

    // --- find_local_config tests ---

    #[test]
    fn find_local_config_finds_gaffer_dir_config() {
        let tmp = TempDir::new().unwrap();
        let gaffer_dir = tmp.path().join(".gaffer");
        fs::create_dir_all(&gaffer_dir).unwrap();
        fs::write(
            gaffer_dir.join("config.toml"),
            "[project]\ntoken = \"test_token\"\n",
        )
        .unwrap();

        let (result, checked) = find_local_config(tmp.path());
        assert!(result.is_some());
        let (files, root) = result.unwrap();
        assert_eq!(files[0].0.token().unwrap(), "test_token");
        assert_eq!(root, tmp.path());
        assert!(checked.iter().any(|(_, found)| *found));
    }

    #[test]
    fn find_local_config_finds_gaffer_toml() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("gaffer.toml"),
            "[project]\ntoken = \"flat_token\"\n",
        )
        .unwrap();

        let (result, _) = find_local_config(tmp.path());
        assert!(result.is_some());
        assert_eq!(result.unwrap().0[0].0.token().unwrap(), "flat_token");
    }

    #[test]
    fn find_local_config_walks_up() {
        let tmp = TempDir::new().unwrap();
        let gaffer_dir = tmp.path().join(".gaffer");
        fs::create_dir_all(&gaffer_dir).unwrap();
        fs::write(
            gaffer_dir.join("config.toml"),
            "[project]\ntoken = \"parent_token\"\n",
        )
        .unwrap();

        // Create a child directory and search from there
        let child = tmp.path().join("subdir");
        fs::create_dir_all(&child).unwrap();

        let (result, _) = find_local_config(&child);
        assert!(result.is_some());
        let (files, root) = result.unwrap();
        assert_eq!(files[0].0.token().unwrap(), "parent_token");
        assert_eq!(root, tmp.path());
    }

    #[test]
    fn find_local_config_returns_none_when_nothing_found() {
        let tmp = TempDir::new().unwrap();
        let (result, checked) = find_local_config(tmp.path());
        assert!(result.is_none());
        // Should have checked at least the tmp dir
        assert!(!checked.is_empty());
        assert!(checked.iter().all(|(_, found)| !found));
    }

    // --- Config::resolve per-field merging tests ---

    #[test]
    fn resolve_cli_flag_wins_over_all() {
        let tmp = TempDir::new().unwrap();
        let gaffer_dir = tmp.path().join(".gaffer");
        fs::create_dir_all(&gaffer_dir).unwrap();
        fs::write(
            gaffer_dir.join("config.toml"),
            "[project]\ntoken = \"local_token\"\n",
        )
        .unwrap();

        let config = Config::resolve(
            Some("cli_token"),
            None,
            &[],
            tmp.path(),
            tmp.path(),
            None,
        );
        assert_eq!(config.token.as_deref(), Some("cli_token"));
        assert_eq!(config.sources.token, ConfigSource::CliFlag);
    }

    #[test]
    fn resolve_defaults_when_no_config() {
        let _lock = ENV_MUTEX.lock().unwrap();
        // Clear the OIDC env vars too. A real GitHub Actions runner sets
        // these ambiently, and if present they'd send this test down the
        // OIDC exchange path (a real network call) instead of the "no
        // token" default this test is asserting.
        let original_request_url = std::env::var("ACTIONS_ID_TOKEN_REQUEST_URL").ok();
        let original_request_token = std::env::var("ACTIONS_ID_TOKEN_REQUEST_TOKEN").ok();
        std::env::remove_var("ACTIONS_ID_TOKEN_REQUEST_URL");
        std::env::remove_var("ACTIONS_ID_TOKEN_REQUEST_TOKEN");

        let tmp = TempDir::new().unwrap();
        // Ensure no global config interferes
        let original_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let empty_dir = TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", empty_dir.path());

        let config = Config::resolve(None, None, &[], tmp.path(), tmp.path(), None);

        match original_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match original_request_url {
            Some(v) => std::env::set_var("ACTIONS_ID_TOKEN_REQUEST_URL", v),
            None => std::env::remove_var("ACTIONS_ID_TOKEN_REQUEST_URL"),
        }
        match original_request_token {
            Some(v) => std::env::set_var("ACTIONS_ID_TOKEN_REQUEST_TOKEN", v),
            None => std::env::remove_var("ACTIONS_ID_TOKEN_REQUEST_TOKEN"),
        }

        assert!(config.token.is_none());
        assert_eq!(config.sources.token, ConfigSource::Default);
        assert_eq!(config.report_patterns.len(), DEFAULT_REPORT_PATTERNS.len());
        assert_eq!(config.sources.report_patterns, ConfigSource::Default);
    }

    #[test]
    fn resolve_project_root_from_local_config() {
        // No token anywhere in this config, so resolution reaches the OIDC
        // fallback; serialize against oidc/upload's env var mutation.
        let _lock = ENV_MUTEX.lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let gaffer_dir = tmp.path().join(".gaffer");
        fs::create_dir_all(&gaffer_dir).unwrap();
        fs::write(gaffer_dir.join("config.toml"), "[project]\n").unwrap();

        let child = tmp.path().join("deep").join("nested");
        fs::create_dir_all(&child).unwrap();

        let config = Config::resolve(None, None, &[], &child, &child, None);
        assert_eq!(config.project_root, tmp.path());
    }

    #[test]
    fn resolve_keeps_a_refused_oidc_exchange_for_the_command_to_report() {
        let _lock = ENV_MUTEX.lock().unwrap();
        for var in TOKEN_ENV_VARS {
            std::env::remove_var(var);
        }
        let original_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let empty_dir = TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", empty_dir.path());
        let base = crate::http_mock::mock_sequence(vec![
            ("HTTP/1.1 200 OK", r#"{"value":"fake.jwt"}"#.to_string()),
            ("HTTP/1.1 400 Bad Request", r#"{"error":"invalid_target","error_description":"No Gaffer project is linked to acme/widgets."}"#.to_string()),
        ]);
        std::env::set_var("ACTIONS_ID_TOKEN_REQUEST_URL", format!("{base}/token"));
        std::env::set_var("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "runner-bearer");

        let tmp = TempDir::new().unwrap();
        let config = Config::resolve(None, Some(&base), &[], tmp.path(), tmp.path(), None);

        std::env::remove_var("ACTIONS_ID_TOKEN_REQUEST_URL");
        std::env::remove_var("ACTIONS_ID_TOKEN_REQUEST_TOKEN");
        match original_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }

        assert!(config.token.is_none());
        assert_eq!(config.oidc_error.as_deref(), Some("No Gaffer project is linked to acme/widgets."));
    }

    #[test]
    fn resolve_project_root_is_cwd_when_no_local() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let original_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let empty_dir = TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", empty_dir.path());

        let config = Config::resolve(None, None, &[], tmp.path(), tmp.path(), None);

        match original_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }

        assert_eq!(config.project_root, tmp.path());
    }

    // --- save tests ---

    /// GAF-1137: connecting again replaces the token and nothing else.
    #[test]
    fn a_new_token_replaces_only_the_token() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("new/config.toml");
        let body = |token: &str| {
            format!("[project]\ntoken = \"{token}\"\napi_url = \"https://saved.example\"\nteam = \"core\"\n\n[test]\nreport_patterns = [\"mine.xml\"]\n\n[other]\nkey = 1\n")
        };
        save(&path, Some("first"), Some("https://api"), None).unwrap();
        assert_eq!(saved_project(&path).unwrap(), (Some("first".to_string()), Some("https://api".to_string())));
        fs::write(&path, body("old")).unwrap();

        save(&path, Some("new"), None, Some(&["default.xml".to_string()])).unwrap();

        let expected: toml::Table = body("new").parse().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap().parse::<toml::Table>().unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn only_a_file_with_a_token_gets_restrictive_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let mode = |name: &str, token: Option<&str>| {
            let path = tmp.path().join(name);
            fs::write(&path, "").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            save(&path, token, Some("https://api"), None).unwrap();
            fs::metadata(&path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!((mode("secret.toml", Some("secret")), mode("gaffer.toml", None)), (0o600, 0o644));
    }

    // --- Saved tests ---

    /// Files as `Saved::load` orders them, from `(name, body)`.
    fn saved(files: &[(&str, &str)]) -> Saved {
        let files = files.iter().map(|(name, body)| (toml::from_str(body).unwrap(), PathBuf::from(name))).collect();
        Saved { files, local_root: None, global_api_url: Some("https://global".to_string()), checked_paths: Vec::new() }
    }

    #[test]
    fn two_local_files_are_merged_per_field() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join(".gaffer")).unwrap();
        fs::write(tmp.path().join(".gaffer/config.toml"), "[project]\ntoken = \"dir\"\n").unwrap();
        fs::write(tmp.path().join("gaffer.toml"), "[project]\ntoken = \"flat\"\n[test]\nreport_patterns = [\"mine.xml\"]\n").unwrap();

        let saved = Saved::load(tmp.path(), tmp.path());

        assert_eq!(saved.token(), Some(("dir".to_string(), ConfigSource::LocalConfig(tmp.path().join(".gaffer/config.toml")))));
        assert_eq!(saved.report_patterns(), Some((vec!["mine.xml".to_string()], ConfigSource::LocalConfig(tmp.path().join("gaffer.toml")))));
    }

    #[test]
    fn a_saved_token_goes_only_to_the_api_url_in_its_own_file() {
        let settings = ("gaffer.toml", "[project]\napi_url = \"https://settings\"\n");
        let link = ("link", "[project]\ntoken = \"b\"\napi_url = \"https://link\"\n");
        let token_only = ("package", "[project]\ntoken = \"a\"\n");
        for (files, expected) in [
            (vec![settings, link], Some("https://link")),
            (vec![token_only, settings, link], None),
            (vec![settings, token_only], None),
            (vec![settings], Some("https://settings")),
            (vec![], Some("https://global")),
        ] {
            let saved = saved(&files);
            let source = saved.token().map_or(ConfigSource::Default, |(_, source)| source);
            assert_eq!(saved.api_url(&source).map(|(url, _)| url).as_deref(), expected, "{files:?}");
        }
        let explicit = saved(&[settings, link]).api_url(&ConfigSource::ExplicitConfig);
        assert_eq!(explicit, None, "a token in the --config file");
    }

    // --- mask_token tests ---

    #[test]
    fn mask_token_shows_prefix_and_suffix() {
        assert_eq!(mask_token("gfr_abcdef123456"), "gfr_***3456");
    }

    #[test]
    fn mask_token_short_token() {
        assert_eq!(mask_token("abc"), "****");
        // Tokens under 12 chars are fully masked to avoid leaking overlapping chars
        assert_eq!(mask_token("abcdefg"), "****");
        assert_eq!(mask_token("abcdefghijk"), "****");
    }

    #[test]
    fn resolve_reads_every_token_env_var_in_upload_order() {
        let _lock = ENV_MUTEX.lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let original_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        std::env::set_var("XDG_CONFIG_HOME", tmp.path());
        let clear = || {
            for var in TOKEN_ENV_VARS {
                std::env::remove_var(var);
            }
        };
        clear();

        // Set the vars lowest-priority first: each new one must take over.
        let mut resolved = Vec::new();
        for var in TOKEN_ENV_VARS.iter().rev() {
            std::env::set_var(var, format!("tok-{var}"));
            resolved.push((*var, Config::resolve(None, None, &[], tmp.path(), tmp.path(), None)));
        }
        clear();
        match original_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }

        for (var, config) in &resolved {
            assert_eq!(config.token, Some(format!("tok-{var}")));
            assert_eq!(config.sources.token, ConfigSource::EnvVar);
        }
    }
}
