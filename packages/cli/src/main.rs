//! Gaffer CLI — wraps test commands and parses artifacts for storage and analysis.
//!
//! Usage:
//!   gaffer test -- pnpm test
//!   gaffer test --config path/to/config.toml -- pnpm test
//!   gaffer sync
//!   gaffer login
//!   gaffer init
//!   gaffer config list

mod commands;
mod config;
mod discovery;
mod framework;
mod git;
#[cfg(test)]
mod http_mock;
mod oidc;
mod output;

use std::path::PathBuf;
use std::process;

use clap::{Parser, Subcommand, ValueEnum};

use config::Config;

#[derive(Clone, ValueEnum)]
pub enum OutputFormat {
    Human,
    Json,
}

/// What types of failures should cause a non-zero exit code.
#[derive(Clone, ValueEnum)]
pub enum FailOn {
    /// Exit non-zero only for new failures (not pre-existing or flaky)
    New,
}

/// Policy for what `gaffer test --affected` does when the selection is mode `none`:
/// nothing changed that a test depends on, and no signal was unavailable. An empty
/// selection while signals were unavailable is not `none`: it runs everything.
#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub enum OnEmpty {
    /// Exit 0.
    Auto,
    /// Exit 0.
    Skip,
    /// Exit non-zero.
    Fail,
}

#[derive(Parser)]
#[command(name = "gaffer", about = "Test analytics and intelligence", version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run a test command and analyze results
    Test {
        /// Authentication token (overrides GAFFER_PROJECT_TOKEN env var and config files).
        /// On GitHub Actions with no token configured, falls back to exchanging
        /// the runner's OIDC identity token (grant `permissions: id-token: write`).
        #[arg(long)]
        token: Option<String>,

        /// API URL for cloud sync (overrides GAFFER_API_URL env var)
        #[arg(long)]
        api_url: Option<String>,

        /// Path to a config file (overrides walk-up discovery)
        #[arg(long)]
        config: Option<PathBuf>,

        /// Report file path(s) to parse (can be specified multiple times)
        #[arg(long = "report", short = 'r')]
        reports: Vec<String>,

        /// Keep the run store in `<dir>/.gaffer/data.db` (default: the git repository's shared store)
        #[arg(long)]
        data_dir: Option<PathBuf>,

        /// Output format: human (colored stderr) or json (stdout)
        #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
        format: OutputFormat,

        /// Show full error messages and context files for failed tests
        #[arg(long)]
        show_errors: bool,

        /// Compare against the latest run on a branch (e.g. --compare=main)
        #[arg(long)]
        compare: Option<String>,

        /// Override exit code based on failure classification
        #[arg(long, value_enum)]
        fail_on: Option<FailOn>,

        /// This run's shard, such as `2/4`, sent with the upload. Defaults to
        /// `GAFFER_SHARD`, then to the shard a Playwright JSON report records.
        #[arg(long)]
        shard: Option<String>,

        /// Derive the wrapped command from `affected-tests`, for the files
        /// changed against `--base` (default: the default branch) or given
        /// with `--files`. Collapses the canonical agentic
        /// loop into one invocation: gaffer runs the affected-tests
        /// strategy stack, scopes the runner to just those test files,
        /// and parses results as usual. When it can't be sure (a lockfile,
        /// manifest or config changed, a file was deleted, too many matches,
        /// or nothing found while signals were unavailable) it runs
        /// everything: the trailing `-- <cmd>` when given, else every runner.
        #[arg(long)]
        affected: bool,

        /// Changed source files. Only meaningful with `--affected`. Wins over `--base`.
        #[arg(long = "files", num_args = 1.., requires = "affected")]
        files: Vec<String>,

        /// With `--affected`, select from the files changed since the merge-base
        /// of this ref and HEAD, uncommitted and untracked ones included.
        /// Default: `origin/HEAD`, else `origin/main`, else `main`.
        #[arg(long = "base", requires = "affected")]
        base: Option<String>,

        /// With `--affected`, print the selection as `gaffer affected-tests`
        /// does (per `--format`) and exit 0 without running anything.
        #[arg(long = "dry-run", requires = "affected")]
        dry_run: bool,

        /// With `--affected`, disable the static import-graph strategy and
        /// fall back to naming + directory proximity heuristics only. Same
        /// semantics as `gaffer affected-tests --no-graph`.
        #[arg(long = "no-graph", requires = "affected")]
        no_graph: bool,

        /// Ignored: the import graph is no longer cached. Accepted so older scripts keep working.
        #[arg(long = "no-cache", requires = "affected", hide = true)]
        no_cache: bool,

        /// What to do when `--affected` has nothing to run (only ignored
        /// files changed, or no test is affected and every signal was
        /// available): `auto` (default) and `skip` exit 0, `fail` exits
        /// non-zero.
        /// Only meaningful with `--affected`.
        #[arg(long = "on-empty", value_enum, default_value_t = OnEmpty::Auto, requires = "affected")]
        on_empty: OnEmpty,

        /// The test command to run (everything after --). Optional when
        /// `--affected` is set, where it is the command that runs everything.
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// Upload test reports or artifacts directly to the Gaffer dashboard.
    ///
    /// Sends files in multipart POSTs of up to 40 MiB each, and any file over
    /// 40 MiB through R2 multipart upload (8-way concurrent part PUTs,
    /// automatic retry on 5xx/network), all into one upload session.
    ///
    /// Limits: per-file ceiling is 5 GB (raise --max-file-size-mb to 5000).
    /// Multipart elevation above 40 MiB is automatic — no extra flag needed.
    ///
    /// Auth: on GitHub Actions with no --token / GAFFER_PROJECT_TOKEN configured,
    /// falls back to exchanging the runner's OIDC identity token for a project
    /// token (grant `permissions: id-token: write` to the job).
    ///
    /// Examples:
    ///   gaffer upload ./test-results --token gfr_...
    ///   gaffer upload report.xml playwright-trace.zip --commit-sha $GITHUB_SHA --branch main
    ///   gaffer upload large-trace.zip --max-file-size-mb 5000 --debug
    Upload {
        /// File or directory paths to upload (one or more).
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Project token (gfr_…). Falls back to GAFFER_PROJECT_TOKEN, then GAFFER_UPLOAD_TOKEN,
        /// then GAFFER_TOKEN, then (on GitHub Actions) an automatic OIDC token exchange.
        #[arg(long)]
        token: Option<String>,

        /// Custom dashboard URL (e.g. https://preview.gaffer.sh). Falls back to GAFFER_API_URL.
        #[arg(long)]
        api_url: Option<String>,

        /// Git commit SHA recorded as a tag on the upload session. In CI, defaults to the
        /// detected commit (on a GitHub pull request, its head commit).
        #[arg(long)]
        commit_sha: Option<String>,

        /// Git branch recorded as a tag on the upload session. In CI, defaults to the detected branch.
        #[arg(long)]
        branch: Option<String>,

        /// Test framework name (e.g. playwright, jest, vitest).
        #[arg(long)]
        test_framework: Option<String>,

        /// Optional test suite label.
        #[arg(long)]
        test_suite: Option<String>,

        /// Per-request HTTP timeout in seconds (default: 300).
        #[arg(long, default_value_t = 300)]
        timeout: u64,

        /// Per-file size limit in MB (default: 100; platform max: 5000 / 5 GB). Files above this are rejected up front.
        #[arg(long, default_value_t = 100)]
        max_file_size_mb: u64,

        /// Print per-part throughput, session creation timing, and total wall time.
        #[arg(long)]
        debug: bool,
    },

    /// Force sync pending uploads to the Gaffer dashboard
    Sync {
        /// Authentication token (overrides GAFFER_PROJECT_TOKEN env var and config files)
        #[arg(long)]
        token: Option<String>,

        /// API URL for cloud sync (overrides GAFFER_API_URL env var)
        #[arg(long)]
        api_url: Option<String>,

        /// Path to a config file (overrides walk-up discovery)
        #[arg(long)]
        config: Option<PathBuf>,

        /// Keep the run store in `<dir>/.gaffer/data.db` (default: the git repository's shared store)
        #[arg(long)]
        data_dir: Option<PathBuf>,

        /// Give uploads that ran out of retries a fresh set, then sync (see `gaffer doctor`)
        #[arg(long, conflicts_with = "purge_exhausted")]
        retry_exhausted: bool,

        /// Drop uploads that ran out of retries without sending them; local runs are kept
        #[arg(long)]
        purge_exhausted: bool,
    },

    /// Link this repository to a Gaffer project, so its runs upload there.
    ///
    /// Run it once per repository; its worktrees share the link. Outside a git
    /// checkout it links the current folder.
    /// Runs the RFC 8628 device authorization flow: prints a short code, opens
    /// the browser, and waits for you to approve. Requires a deployment that
    /// serves `/oauth/device_authorization`; on older ones use `gaffer init`,
    /// which falls back to the previous flow.
    Login {
        /// API URL for cloud sync
        #[arg(long)]
        api_url: Option<String>,

        /// OAuth scope to request. `upload` mints a project-scoped gfr_ token
        /// (you pick the project in the browser); `read` mints an
        /// account-scoped gaf_ API key, saves it in the global config and
        /// links nothing.
        #[arg(long, default_value = commands::login::UPLOAD_SCOPE)]
        scope: String,
    },

    /// Interactive setup — detect framework, configure reporters, authenticate
    Init {
        /// API URL for cloud sync
        #[arg(long)]
        api_url: Option<String>,

        /// Removed (GAF-1059); kept so the error names the command to run.
        #[arg(long, hide = true)]
        global: bool,
    },

    /// Find test files affected by source file changes
    AffectedTests {
        /// Source files that changed (can be specified multiple times). Wins over `--base`.
        #[arg(long = "files", num_args = 1..)]
        files: Vec<String>,

        /// Select from the files changed since the merge-base of this ref and
        /// HEAD, uncommitted and untracked ones included. Default:
        /// `origin/HEAD`, else `origin/main`, else `main`.
        #[arg(long = "base")]
        base: Option<String>,

        /// Directory for local data storage (default: current directory)
        #[arg(long)]
        data_dir: Option<PathBuf>,

        /// Output format: json (default, machine-readable to stdout) or human.
        /// Use --pretty for the human-readable form without spelling out the enum.
        #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
        format: OutputFormat,

        /// Human-readable output to stderr instead of JSON. Equivalent to
        /// `--format human`; pass one or the other, not both.
        #[arg(long, conflicts_with = "format")]
        pretty: bool,

        /// Disable the static import-graph reverse-reachability strategy.
        /// By default the graph runs: each call walks the project and builds
        /// the graph in memory.
        /// `--no-graph` falls back to naming + directory proximity heuristics
        /// only — faster on huge codebases where the graph build is
        /// dominant, at the cost of missing indirect dependencies.
        #[arg(long = "no-graph")]
        no_graph: bool,

        /// Ignored: the import graph is no longer cached. Accepted so older scripts keep working.
        #[arg(long, hide = true)]
        no_cache: bool,

        /// Print only the commands to stdout as one shell string (no JSON
        /// wrapping), for reading or `eval`. Exit 1 if there is no command.
        /// To run them, use `gaffer test --affected`.
        #[arg(long = "print-cmd")]
        print_cmd: bool,
    },

    /// Diagnose common setup issues
    Doctor {
        /// Authentication token (overrides GAFFER_PROJECT_TOKEN env var and config files)
        #[arg(long)]
        token: Option<String>,

        /// API URL for cloud sync (overrides GAFFER_API_URL env var)
        #[arg(long)]
        api_url: Option<String>,

        /// Path to a config file (overrides walk-up discovery)
        #[arg(long)]
        config: Option<PathBuf>,

        /// Keep the run store in `<dir>/.gaffer/data.db` (default: the git repository's shared store)
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },

    /// Query local test intelligence (health, flaky tests, durations, history)
    Query {
        /// Keep the run store in `<dir>/.gaffer/data.db` (default: the git repository's shared store)
        #[arg(long)]
        data_dir: Option<PathBuf>,

        /// Human-readable output (default: JSON). Accepted before or after the subcommand.
        #[arg(long, global = true)]
        pretty: bool,

        #[command(subcommand)]
        command: QueryCommand,
    },

    /// Show resolved configuration and sources
    Config {
        /// Path to a config file (overrides walk-up discovery)
        #[arg(long)]
        config: Option<PathBuf>,

        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Subcommand)]
enum QueryCommand {
    /// Health score and trend
    Health,

    /// Flaky tests ranked by composite score
    Flaky,

    /// Top N slowest tests by duration
    Slowest {
        /// Number of tests to show
        #[arg(long, default_value_t = 10)]
        limit: u32,
    },

    /// Recent test runs with counts
    Runs {
        /// Number of runs to show
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },

    /// Pass/fail history for a specific test
    History {
        /// Part of the test's name, or of `file > name`. `%` and `_` are not wildcards
        test: String,

        /// Number of entries to show
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },

    /// How often `gaffer test --affected` would have skipped a test that failed
    Selection,

    /// Search failures by error/name pattern
    Failures {
        /// Error or test name pattern to search for
        pattern: String,

        /// Number of results to show
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Show resolved configuration with sources
    List,
}

/// Exit quietly, as a SIGPIPE would, when the reader of stdout has gone (`gaffer … | head -1`):
/// Rust ignores SIGPIPE, so `println!` panics on the closed pipe instead (GAF-1103).
fn exit_quietly_on_closed_stdout() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info.payload().downcast_ref::<String>().map_or("", String::as_str);
        if message.starts_with("failed printing to stdout") && message.contains("Broken pipe") {
            process::exit(141);
        }
        default(info);
    }));
}

fn main() {
    exit_quietly_on_closed_stdout();
    let cli = Cli::parse();

    match cli.command {
        Commands::Test {
            token,
            api_url,
            config,
            reports,
            data_dir,
            format,
            show_errors,
            compare,
            fail_on,
            shard,
            affected,
            files,
            base,
            dry_run,
            no_graph,
            no_cache: _,
            on_empty,
            command,
        } => {
            let project_root = resolve_data_dir(data_dir.as_ref());
            let mut config = Config::resolve(
                token.as_deref(),
                api_url.as_deref(),
                &reports,
                &project_root,
                &resolve_data_dir(None),
                config.as_deref(),
            );
            config.db_path = git::store_path(&config.project_root, data_dir.is_some());

            // Resolve the wrapped command. With `--affected`, derive it from affected-tests,
            // working from the git toplevel; otherwise require a trailing `-- <cmd>`.
            let affected_root = affected.then(|| git::repo_root(&project_root));
            let mut picked: Option<Vec<String>> = Some(Vec::new());
            let resolved_commands = if let Some(root) = &affected_root {
                let start = std::env::current_dir().unwrap_or_else(|_| project_root.clone());
                let changes = commands::affected_tests::changes(root, &start, files, base.as_deref());
                let result = commands::affected_tests::compute(
                    root,
                    &changes,
                    /* graph */ !no_graph,
                    &command,
                );
                if dry_run {
                    if let Err(e) = commands::affected_tests::print(&result, &format) {
                        eprintln!("[gaffer] Error: {:#}", e);
                        process::exit(1);
                    }
                    process::exit(0);
                }
                eprintln!("[gaffer] --affected: {}", commands::affected_tests::mode_line(&result));
                if result.selection.mode == gaffer_core::types::SelectionMode::None {
                    process::exit(if on_empty == OnEmpty::Fail { 1 } else { 0 });
                }
                if result.commands.is_empty() {
                    eprintln!("[gaffer] --affected: no test runner found to run everything; pass the full test command after `--`, e.g. gaffer test --affected -- npm test");
                    process::exit(1);
                }
                if result.selection.mode == gaffer_core::types::SelectionMode::All {
                    for c in &result.commands {
                        eprintln!("[gaffer] --affected will run in {}: {}", c.cwd, c.run_command);
                    }
                }
                // The list is cut at a cap, so then nothing is known not to be picked.
                let whole = result.selection.total == result.affected.len();
                picked = whole.then(|| result.affected.into_iter().map(|t| t.test_file).chain(changes.files).collect());
                result.commands
            } else {
                if command.is_empty() {
                    eprintln!(
                        "[gaffer] No command provided. Usage: gaffer test -- <command>\n\
                         (or: gaffer test --affected)"
                    );
                    process::exit(1);
                }
                vec![gaffer_core::types::AffectedCommand {
                    cwd: ".".to_string(),
                    framework: String::new(),
                    run_command: command.join(" "),
                    argv: command,
                }]
            };

            match commands::test::run(&config, &resolved_commands, affected_root.as_deref(), picked.as_deref(), &reports, &format, show_errors, compare.as_deref(), fail_on.as_ref(), shard) {
                Ok(exit_code) => process::exit(exit_code),
                Err(e) => {
                    eprintln!("[gaffer] Error: {:#}", e);
                    // 127, as a shell exits for a command it cannot find.
                    process::exit(if commands::test::is_command_not_found(&e) { 127 } else { 1 });
                }
            }
        }
        Commands::Upload {
            paths,
            token,
            api_url,
            commit_sha,
            branch,
            test_framework,
            test_suite,
            timeout,
            max_file_size_mb,
            debug,
        } => {
            let code = commands::upload::run(commands::upload::UploadArgs {
                paths,
                token,
                api_url,
                commit_sha,
                branch,
                test_framework,
                test_suite,
                timeout_secs: timeout,
                max_file_size_mb,
                debug,
            });
            process::exit(code);
        }
        Commands::Sync {
            token,
            api_url,
            config,
            data_dir,
            retry_exhausted,
            purge_exhausted,
        } => {
            let project_root = resolve_data_dir(data_dir.as_ref());
            let mut config = Config::resolve(
                token.as_deref(),
                api_url.as_deref(),
                &[],
                &project_root,
                &resolve_data_dir(None),
                config.as_deref(),
            );
            config.db_path = git::store_path(&config.project_root, data_dir.is_some());
            if let Err(e) = commands::sync::run(&config, retry_exhausted, purge_exhausted) {
                eprintln!("[gaffer] Error: {:#}", e);
                process::exit(1);
            }
        }
        Commands::AffectedTests {
            files,
            base,
            data_dir,
            format,
            pretty,
            no_graph,
            no_cache: _,
            print_cmd,
        } => {
            let project_root = resolve_data_dir(data_dir.as_ref());
            let effective_format = if pretty { OutputFormat::Human } else { format };
            let root = git::repo_root(&project_root);
            let start = std::env::current_dir().unwrap_or_else(|_| project_root.clone());
            let changes = commands::affected_tests::changes(&root, &start, files, base.as_deref());
            match commands::affected_tests::run(
                &root,
                &changes,
                &effective_format,
                /* graph */ !no_graph,
                print_cmd,
            ) {
                Ok(code) => process::exit(code),
                Err(e) => {
                    eprintln!("[gaffer] Error: {:#}", e);
                    process::exit(1);
                }
            }
        }
        Commands::Doctor {
            token,
            api_url,
            config,
            data_dir,
        } => {
            let project_root = resolve_data_dir(data_dir.as_ref());
            let mut config = Config::resolve(
                token.as_deref(),
                api_url.as_deref(),
                &[],
                &project_root,
                &resolve_data_dir(None),
                config.as_deref(),
            );
            config.db_path = git::store_path(&config.project_root, data_dir.is_some());
            if let Err(e) = commands::doctor::run(&config) {
                eprintln!("[gaffer] Error: {:#}", e);
                process::exit(1);
            }
        }
        Commands::Login { api_url, scope } => {
            if let Err(e) = commands::login::run(api_url.as_deref(), &scope) {
                eprintln!("[gaffer] Error: {:#}", e);
                process::exit(1);
            }
        }
        Commands::Init { api_url, global } => {
            if global {
                eprintln!("[gaffer] Error: `gaffer init --global` was removed: each repository is linked to its own project. Run `gaffer login` once in the repository.");
                process::exit(1);
            }
            let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            if let Err(e) = commands::init::run(&project_root, api_url.as_deref()) {
                eprintln!("[gaffer] Error: {:#}", e);
                process::exit(1);
            }
        }
        Commands::Query {
            data_dir,
            pretty,
            command,
        } => {
            let project_root = resolve_data_dir(data_dir.as_ref());
            let db_path = git::store_path(&project_root, data_dir.is_some());
            if let Err(e) = commands::query::run(&project_root, &db_path, command, pretty) {
                eprintln!("[gaffer] Error: {:#}", e);
                process::exit(1);
            }
        }
        Commands::Config { config, command } => {
            let project_root = resolve_data_dir(None);
            let mut config = Config::resolve(None, None, &[], &project_root, &project_root, config.as_deref());
            config.db_path = git::store_path(&config.project_root, false);
            if let Err(e) = commands::config::run(&config, command) {
                eprintln!("[gaffer] Error: {:#}", e);
                process::exit(1);
            }
        }
    }
}

/// Resolve the data directory: `--data-dir` if provided, otherwise the current working
/// directory. The store goes in `<dir>/.gaffer/data.db` only with `--data-dir` (`git::store_path`).
fn resolve_data_dir(data_dir: Option<&PathBuf>) -> PathBuf {
    let path = match data_dir {
        Some(dir) => {
            if dir.is_absolute() {
                dir.clone()
            } else {
                match std::env::current_dir() {
                    Ok(cwd) => cwd.join(dir),
                    Err(e) => {
                        eprintln!("[gaffer] Warning: could not determine current directory: {}", e);
                        return dir.clone();
                    }
                }
            }
        }
        None => match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(e) => {
                eprintln!("[gaffer] Warning: could not determine current directory: {}", e);
                return PathBuf::from(".");
            }
        },
    };
    // Canonicalize to clean up trailing /. and symlinks
    path.canonicalize().unwrap_or(path)
}
