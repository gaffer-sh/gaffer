//! Gaffer CLI — wraps test commands and parses artifacts for storage and analysis.
//!
//! Usage:
//!   gaffer test -- pnpm test
//!   gaffer test --config path/to/config.toml -- pnpm test
//!   gaffer sync
//!   gaffer login
//!   gaffer init [--global]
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

/// Policy for what `gaffer test --affected` does when no affected tests are found.
///
/// The safe default `Auto` only treats a confirmed-empty result (all signals
/// available, all returned nothing) as success. When some signals were
/// unavailable — i.e. we don't actually know whether tests are affected, only
/// that the strategies we could run found nothing — `Auto` exits non-zero so
/// CI doesn't silently green-light a degraded run. `Skip` and `Fail` are the
/// explicit overrides for callers that have made an informed decision either
/// way.
#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub enum OnEmpty {
    /// Exit 0 only when all signals were available; exit non-zero when some
    /// signals were unavailable (degraded mode). Right balance for both
    /// iterative dev and CI.
    Auto,
    /// Always exit 0 on empty, even if signals were unavailable. Right when
    /// the caller has explicitly decided silent-skip is correct.
    Skip,
    /// Always exit non-zero on empty. Forces the caller to decide whether to
    /// escalate to a broader run.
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

        /// Directory for local data storage (default: current directory)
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

        /// Derive the wrapped command from `affected-tests`. Use with
        /// `--files <changed-files>`. Collapses the canonical agentic
        /// loop into one invocation: gaffer runs the affected-tests
        /// strategy stack, scopes the runner to just those test files,
        /// and parses results as usual. The trailing `-- <cmd>` is
        /// ignored when `--affected` is set.
        #[arg(long)]
        affected: bool,

        /// Changed source files. Only meaningful with `--affected`.
        #[arg(long = "files", num_args = 1.., requires = "affected")]
        files: Vec<String>,

        /// With `--affected`, disable the static import-graph strategy and
        /// fall back to naming + directory proximity heuristics only. Same
        /// semantics as `gaffer affected-tests --no-graph`.
        #[arg(long = "no-graph", requires = "affected")]
        no_graph: bool,

        /// With `--affected`, force an in-memory graph build instead of
        /// using the SQLite cache. Same semantics as
        /// `gaffer affected-tests --no-cache`.
        #[arg(long = "no-cache", requires = "affected")]
        no_cache: bool,

        /// What to do when `--affected` finds no affected tests:
        /// `auto` (default — exit 0 if all signals were available, exit
        /// non-zero if some were unavailable so callers don't silently
        /// green-light a degraded run),
        /// `skip` (always exit 0),
        /// `fail` (always exit non-zero).
        /// Only meaningful with `--affected`.
        #[arg(long = "on-empty", value_enum, default_value_t = OnEmpty::Auto, requires = "affected")]
        on_empty: OnEmpty,

        /// The test command to run (everything after --). Optional when
        /// `--affected` is set; required otherwise.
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

        /// Directory for local data storage (default: current directory)
        #[arg(long)]
        data_dir: Option<PathBuf>,

        /// Give uploads that ran out of retries a fresh set, then sync (see `gaffer doctor`)
        #[arg(long, conflicts_with = "purge_exhausted")]
        retry_exhausted: bool,

        /// Drop uploads that ran out of retries without sending them; local runs are kept
        #[arg(long)]
        purge_exhausted: bool,
    },

    /// Authenticate this machine and store the credential in the global config.
    ///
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
        /// account-scoped gaf_ API key.
        #[arg(long, default_value = commands::login::UPLOAD_SCOPE)]
        scope: String,
    },

    /// Interactive setup — detect framework, configure reporters, authenticate
    Init {
        /// API URL for cloud sync
        #[arg(long)]
        api_url: Option<String>,

        /// Set up global authentication (writes to ~/.config/gaffer/)
        #[arg(long)]
        global: bool,
    },

    /// Find test files affected by source file changes
    AffectedTests {
        /// Source files that changed (can be specified multiple times)
        #[arg(long = "files", required = true, num_args = 1..)]
        files: Vec<String>,

        /// Directory for local data storage (default: current directory)
        #[arg(long)]
        data_dir: Option<PathBuf>,

        /// Output format: json (default, machine-readable to stdout) or human.
        /// Use --pretty for the human-readable form without spelling out the enum.
        #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
        format: OutputFormat,

        /// Human-readable output to stderr instead of JSON. Equivalent to
        /// `--format human`.
        #[arg(long, conflicts_with = "format")]
        pretty: bool,

        /// Disable the static import-graph reverse-reachability strategy.
        /// By default the graph runs: first call walks the project and
        /// caches at `<project>/.gaffer/graph.db`; subsequent calls
        /// incrementally update only files whose mtime has changed.
        /// `--no-graph` falls back to naming + directory proximity heuristics
        /// only — faster on huge codebases where the graph build is
        /// dominant, at the cost of missing indirect dependencies.
        #[arg(long = "no-graph")]
        no_graph: bool,

        /// Force an in-memory graph build instead of using the SQLite
        /// cache. Useful for ephemeral CI runs and read-only filesystems.
        /// Cache failures already fall back to in-memory automatically;
        /// this flag silences the fallback warning.
        #[arg(long)]
        no_cache: bool,

        /// Print only the bare `run_command` string to stdout (no JSON
        /// wrapping). Exit 1 if no command is available so
        /// `gaffer test -- $(gaffer affected-tests ... --print-cmd)`
        /// fails fast on the empty case instead of running gaffer-test
        /// with no wrapped command.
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

        /// Directory for local data storage (default: current directory)
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },

    /// Query local test intelligence (health, flaky tests, durations, history)
    Query {
        /// Directory for local data storage (default: current directory)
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
        /// Test name pattern to search for
        test: String,

        /// Number of entries to show
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },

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

fn main() {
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
            no_graph,
            no_cache,
            on_empty,
            command,
        } => {
            let project_root = resolve_data_dir(data_dir.as_ref());
            let config = Config::resolve(
                token.as_deref(),
                api_url.as_deref(),
                &reports,
                &project_root,
                config.as_deref(),
            );

            // Resolve the wrapped command. With `--affected`, derive it from affected-tests;
            // otherwise require a trailing `-- <cmd>`.
            let resolved_command = if affected {
                if files.is_empty() {
                    eprintln!("[gaffer] --affected requires --files <path> [<path>...]");
                    process::exit(1);
                }
                let (result, argv) = commands::affected_tests::compute_with_argv(
                    &project_root,
                    &files,
                    /* graph */ !no_graph,
                    no_cache,
                );
                match argv {
                    Some(argv) => {
                        let cmd = result.run_command.as_deref().unwrap_or("");
                        if result.truncated {
                            eprintln!(
                                "[gaffer] --affected found {} affected test files, more than {}; running the whole suite: {}",
                                result.total_matches,
                                commands::affected_tests::RESULT_CAP,
                                cmd
                            );
                        } else {
                            eprintln!(
                                "[gaffer] --affected selected {} test file(s); running: {}",
                                result.total_matches, cmd
                            );
                        }
                        argv
                    }
                    None => {
                        let degraded = !result.signals.unavailable.is_empty();
                        if degraded {
                            eprintln!(
                                "[gaffer] --affected: no affected tests, but signals were unavailable ({}). \
                                 Consider escalating scope.",
                                result.signals.unavailable.join(", ")
                            );
                        } else {
                            eprintln!("[gaffer] --affected: no affected tests for the given files.");
                        }
                        let should_fail = match on_empty {
                            OnEmpty::Auto => degraded,
                            OnEmpty::Skip => false,
                            OnEmpty::Fail => true,
                        };
                        process::exit(if should_fail { 1 } else { 0 });
                    }
                }
            } else {
                if command.is_empty() {
                    eprintln!(
                        "[gaffer] No command provided. Usage: gaffer test -- <command>\n\
                         (or: gaffer test --affected --files <changed-files>)"
                    );
                    process::exit(1);
                }
                command
            };

            match commands::test::run(&config, &resolved_command, &reports, &format, show_errors, compare.as_deref(), fail_on.as_ref(), shard) {
                Ok(exit_code) => process::exit(exit_code),
                Err(e) => {
                    eprintln!("[gaffer] Error: {:#}", e);
                    process::exit(1);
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
            let config = Config::resolve(
                token.as_deref(),
                api_url.as_deref(),
                &[],
                &project_root,
                config.as_deref(),
            );
            if let Err(e) = commands::sync::run(&config, retry_exhausted, purge_exhausted) {
                eprintln!("[gaffer] Error: {:#}", e);
                process::exit(1);
            }
        }
        Commands::AffectedTests {
            files,
            data_dir,
            format,
            pretty,
            no_graph,
            no_cache,
            print_cmd,
        } => {
            let project_root = resolve_data_dir(data_dir.as_ref());
            let effective_format = if pretty { OutputFormat::Human } else { format };
            match commands::affected_tests::run(
                &project_root,
                &files,
                &effective_format,
                /* graph */ !no_graph,
                no_cache,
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
            let config = Config::resolve(
                token.as_deref(),
                api_url.as_deref(),
                &[],
                &project_root,
                config.as_deref(),
            );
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
                if let Err(e) = commands::init::run_global(api_url.as_deref()) {
                    eprintln!("[gaffer] Error: {:#}", e);
                    process::exit(1);
                }
            } else {
                let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                if let Err(e) = commands::init::run(&project_root, api_url.as_deref()) {
                    eprintln!("[gaffer] Error: {:#}", e);
                    process::exit(1);
                }
            }
        }
        Commands::Query {
            data_dir,
            pretty,
            command,
        } => {
            let project_root = resolve_data_dir(data_dir.as_ref());
            if let Err(e) = commands::query::run(&project_root, command, pretty) {
                eprintln!("[gaffer] Error: {:#}", e);
                process::exit(1);
            }
        }
        Commands::Config { config, command } => {
            let project_root = resolve_data_dir(None);
            let config = Config::resolve(None, None, &[], &project_root, config.as_deref());
            if let Err(e) = commands::config::run(&config, command) {
                eprintln!("[gaffer] Error: {:#}", e);
                process::exit(1);
            }
        }
    }
}

/// Resolve the data directory (where `.gaffer/data.db` lives).
/// Uses `--data-dir` if provided, otherwise the current working directory.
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
