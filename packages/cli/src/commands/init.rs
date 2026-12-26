//! `gaffer init` — interactive setup: framework detection, reporter guidance, auth, config generation.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use colored::Colorize;
use dialoguer::Confirm;

use crate::commands::affected_tests;
use crate::commands::login::{self, DeviceFlowError};
use crate::config;
use crate::framework::{self, CiContext, CiJob, Framework, PatchResult};

const DEFAULT_API_URL: &str = "https://app.gaffer.sh";
const SESSION_POLL_INTERVAL: Duration = Duration::from_secs(2);
const SESSION_TIMEOUT: Duration = Duration::from_secs(300); // 5 minutes

/// Monorepo marker files to check in parent directories.
const MONOREPO_MARKERS: &[&str] = &[
    "pnpm-workspace.yaml",
    "turbo.json",
    "nx.json",
    "lerna.json",
];

pub fn run(project_root: &Path, api_url: Option<&str>) -> Result<()> {
    // Settings go in the file teammates get, unless an older `gaffer init` wrote the other one.
    let settings_path = match project_root.join(".gaffer/config.toml") {
        old if old.exists() => old,
        _ => project_root.join("gaffer.toml"),
    };
    let (settings_token, _) = config::saved_project(&settings_path)?;
    // A server saved next to a token is where that token goes, so only a new login changes it.
    let settings_api_url = api_url.filter(|_| settings_token.is_none());
    // At the top of the repository `gaffer init` links all of it, below only its own folder.
    let mut link = config::link(project_root);
    if !config::is_repo_root(project_root) {
        link.path = project_root.join(".gaffer/config.toml");
    }
    config::saved_project(&link.path)?;
    let api_base = api_url.or(link.api_url.as_deref()).unwrap_or(DEFAULT_API_URL);

    println!();

    // 1. Framework detection, in subfolders when the root has none
    let runners = framework::detect_runners(project_root);
    if runners.is_empty() {
        println!(
            "  {} No test framework detected. Using default report patterns.",
            "Note:".bold()
        );
    } else {
        for (runner, folders) in &runners {
            println!("  {} {}", "Detected:".bold(), framework::runner_label(runner, folders));
        }
    }

    // 2. Reporter setup guidance (for each detected runner)
    for (runner, folders) in &runners {
        show_reporter_status(project_root, runner, folders);
        if let Some(line) = folders_line(folders) {
            println!("{line}");
        }
    }
    let frameworks: Vec<Framework> = runners
        .into_iter()
        .filter_map(|(fw, folders)| folders.is_empty().then_some(fw))
        .collect();

    println!();

    // 2b. Monorepo detection — show guidance if in a monorepo
    if is_in_monorepo(project_root) {
        println!(
            "  {} Monorepo detected. This config applies to tests run from",
            "Note:".bold()
        );
        println!("  this directory and every folder below it.");
        println!();
    }

    // 3. Cloud auth (optional; skipped as a no when stdin is not a terminal)
    let interactive = std::io::stdin().is_terminal();
    let token = if ask_cloud_connect(interactive, prompt_cloud_connect)? {
        config::saved_global_api_url()?;
        config::check_link(&link.path, project_root)?;
        match authenticate(api_base) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!(
                    "  {} Authentication failed: {}",
                    "Error:".red().bold(),
                    e
                );
                let continue_local = Confirm::new()
                    .with_prompt("  Continue in local-only mode? (no cloud sync)")
                    .default(false)
                    .interact()
                    .context("Failed to read input")?;
                if continue_local {
                    None
                } else {
                    anyhow::bail!("Authentication failed. Please check your network and try again.");
                }
            }
        }
    } else {
        None
    };

    // 4. Update .gitignore (before writing config, since config may contain a token)
    ensure_gitignore(project_root);

    // 5. Write the settings, then the token to the file git does not commit
    let patterns: Vec<String> = crate::config::DEFAULT_REPORT_PATTERNS.iter().map(|s| s.to_string()).collect();
    let written = match settings_path.exists() {
        false => "Created:",
        true if settings_api_url.is_some() => "Updated:",
        true => "Kept:",
    };
    config::save(&settings_path, None, settings_api_url, Some(&patterns))
        .with_context(|| format!("Failed to write {}", settings_path.display()))?;
    println!("  {} {}", written.green().bold(), settings_path.display());
    if let Some(token) = &token {
        config::save_token(&link.path, project_root, token, api_base)
            .with_context(|| format!("Failed to write {}", link.path.display()))?;
        println!("  {} {}", "Linked:".green().bold(), link.path.display());
    }
    let mut linked = token.is_some() || link.linked;
    // A new `gaffer.toml` hides a config in a folder above, and a token in it.
    if written == "Created:" || api_url.is_some() {
        let (saved_token, server) = config::saved_credentials(project_root, false);
        linked = saved_token.is_some();
        let server = server.as_deref().unwrap_or(DEFAULT_API_URL);
        if let Some(url) = api_url.filter(|url| linked && url.trim_end_matches('/') != server.trim_end_matches('/')) {
            println!("  {} The saved token still goes to {server}. To connect to {url}, run: gaffer login --api-url {url}", "Note:".bold());
        }
    }

    // 6. GitHub Actions upload workflow (only when the repo has .github/workflows)
    workflow_step(project_root, &frameworks)?;

    // 7. Done
    println!();
    if linked {
        println!(
            "  {} Run: {} to capture and sync test results.",
            "Done!".green().bold(),
            "gaffer test -- <your test command>".bold()
        );
    } else {
        println!(
            "  {} Run: {} to capture test results locally.",
            "Done!".green().bold(),
            "gaffer test -- <your test command>".bold()
        );
        if interactive {
            println!(
                "  To enable cloud sync later, run {} again.",
                "gaffer init".bold()
            );
        } else {
            println!(
                "  Skipped connecting to Gaffer Cloud: no terminal to ask in. To connect later, run {}.",
                "gaffer login".bold()
            );
        }
    }
    println!();

    Ok(())
}

/// Check if the project is inside a monorepo by looking for workspace marker files
/// in the current directory or parent directories.
fn is_in_monorepo(project_root: &Path) -> bool {
    let mut dir = project_root.to_path_buf();

    loop {
        // Check simple marker files
        for marker in MONOREPO_MARKERS {
            if dir.join(marker).exists() {
                return true;
            }
        }

        // Check package.json for "workspaces" field
        let pkg_json = dir.join("package.json");
        if pkg_json.exists() {
            if let Ok(content) = std::fs::read_to_string(&pkg_json) {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                    if json.get("workspaces").is_some() {
                        return true;
                    }
                }
            }
        }

        // Check Cargo.toml for [workspace] section
        let cargo_toml = dir.join("Cargo.toml");
        if cargo_toml.exists() {
            if let Ok(content) = std::fs::read_to_string(&cargo_toml) {
                if content.contains("[workspace]") {
                    return true;
                }
            }
        }

        // Check go.work
        if dir.join("go.work").exists() {
            return true;
        }

        if !dir.pop() {
            break;
        }
    }

    false
}

fn show_reporter_status(project_root: &Path, runner: &Framework, folders: &[String]) {
    let status = match runner {
        Framework::CargoTest => PatchResult::Instructions(framework::cargo_test_setup(
            project_root,
            folders,
            affected_tests::succeeds(&["cargo", "nextest", "--version"]),
        )),
        _ => framework::check_reporter(runner),
    };
    match status {
        PatchResult::AlreadyConfigured { file, format } => {
            println!(
                "  {} {} — {} reporter already configured",
                "Ready:".green().bold(),
                file.strip_prefix(project_root).unwrap_or(&file).display(),
                format
            );
        }
        PatchResult::Instructions(instructions) => {
            println!();
            println!("{}", instructions);
        }
    }
}

/// For a runner found only in subfolders, where its setup and commands apply: not here, where
/// a command such as `gotestsum -- ./...` finds no module.
fn folders_line(folders: &[String]) -> Option<String> {
    (!folders.is_empty()).then(|| format!("  {} {} (set up and run the commands above from each of these)", "Folders:".bold(), folders.join(", ")))
}

/// With no terminal on stdin there is nobody to answer, so the cloud step is a no.
fn ask_cloud_connect(interactive: bool, prompt: impl FnOnce() -> Result<bool>) -> Result<bool> {
    if interactive { prompt() } else { Ok(false) }
}

fn prompt_cloud_connect() -> Result<bool> {
    let connect = Confirm::new()
        .with_prompt("  Connect to Gaffer Cloud? (enables team sync, dashboard, notifications)")
        .default(true)
        .interact()
        .context("Failed to read input")?;
    Ok(connect)
}

/// Authenticate for `gaffer init`.
///
/// The RFC 8628 device flow (GAF-245) is the standard path. A deployment that
/// predates it has no `/oauth/device_authorization`, and answers 404; that is
/// the only condition that falls back to the older `/api/v1/cli/*` endpoints,
/// so a genuine auth failure is still reported rather than silently retried
/// against a second flow.
fn authenticate(api_base: &str) -> Result<String> {
    match login::authenticate(api_base, login::UPLOAD_SCOPE) {
        Ok(credential) => {
            println!("  {} Authenticated!", "Done:".green().bold());
            Ok(credential.access_token)
        }
        Err(DeviceFlowError::Unsupported) => {
            println!(
                "  {} This deployment predates the device login flow. Using the legacy setup flow.",
                "Note:".bold()
            );
            authenticate_legacy(api_base)
        }
        Err(DeviceFlowError::Failed(e)) => Err(e),
    }
}

/// Pre-GAF-245 browser flow, kept for deployments without the device endpoint.
fn authenticate_legacy(api_base: &str) -> Result<String> {
    // 1. Create session
    let setup_url = format!("{}/api/v1/cli/setup", api_base);
    let response = ureq::post(&setup_url)
        .send_empty()
        .context("Failed to create CLI session")?;
    let session: serde_json::Value =
        serde_json::from_reader(response.into_body().as_reader()).context("Invalid session response")?;

    let code = session["code"]
        .as_str()
        .context("Missing session code")?
        .to_string();
    let browser_url = session["url"]
        .as_str()
        .context("Missing session URL")?
        .to_string();

    // 2. Show verify code (last 6 chars — must match the dashboard's CLI-setup page)
    let verify_code = if code.len() >= 6 {
        &code[code.len() - 6..]
    } else {
        &code
    };
    println!();
    println!("  {} {}", "Verify code:".bold(), verify_code);
    println!("  Opening browser to authenticate...");

    // 3. Open browser
    if let Err(e) = open::that(&browser_url) {
        eprintln!(
            "  {} Could not open browser: {}\n  Open this URL manually: {}",
            "Warning:".yellow().bold(),
            e,
            browser_url
        );
    }

    // 4. Poll for token
    let poll_url = format!("{}/api/v1/cli/token?code={}", api_base, code);
    let start = std::time::Instant::now();
    let mut consecutive_errors: u32 = 0;
    const MAX_CONSECUTIVE_ERRORS: u32 = 5;

    println!("  Waiting for authentication...");

    loop {
        if start.elapsed() > SESSION_TIMEOUT {
            anyhow::bail!(
                "Authentication timed out. You can copy your token from {}/settings and set GAFFER_PROJECT_TOKEN.",
                api_base
            );
        }

        thread::sleep(SESSION_POLL_INTERVAL);

        match poll_session_once(&poll_url) {
            SessionPoll::Ready(token) => {
                println!("  {} Authenticated!", "Done:".green().bold());
                return Ok(token);
            }
            SessionPoll::Pending => consecutive_errors = 0,
            SessionPoll::RateLimited => thread::sleep(Duration::from_secs(5)),
            SessionPoll::Terminal(detail) => anyhow::bail!("{detail}"),
            SessionPoll::Transient(detail) => {
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                    anyhow::bail!(
                        "Gave up after {} consecutive failures: {}. Check your network and try again.",
                        consecutive_errors, detail
                    );
                }
            }
        }
    }
}

/// One poll of the legacy session endpoint, before it becomes a loop decision.
/// Mirrors `login::PollOutcome`: a status the CLI does not know ends the wait.
#[derive(Debug, PartialEq)]
enum SessionPoll {
    Ready(String),
    Pending,
    RateLimited,
    Terminal(String),
    Transient(String),
}

fn poll_session_once(poll_url: &str) -> SessionPoll {
    let body: serde_json::Value = match ureq::get(poll_url).call() {
        Ok(resp) => match serde_json::from_reader(resp.into_body().as_reader()) {
            Ok(v) => v,
            Err(e) => return SessionPoll::Transient(format!("unexpected response from server: {e}")),
        },
        Err(ureq::Error::StatusCode(404)) => {
            return SessionPoll::Terminal(
                "Session expired or not found. Please re-run `gaffer init`.".to_string(),
            )
        }
        Err(ureq::Error::StatusCode(429)) => return SessionPoll::RateLimited,
        Err(ureq::Error::StatusCode(status)) => return SessionPoll::Transient(format!("HTTP {status}")),
        Err(e) => return SessionPoll::Transient(e.to_string()),
    };

    match (body["status"].as_str(), body["token"].as_str()) {
        (Some("ready"), Some(token)) => SessionPoll::Ready(token.to_string()),
        (Some("pending"), _) => SessionPoll::Pending,
        (Some("ready"), None) => {
            SessionPoll::Terminal("The server reported the session ready but sent no token.".to_string())
        }
        (status, _) => SessionPoll::Terminal(format!(
            "Unexpected session status {}. Please re-run `gaffer init`.",
            status.map_or_else(|| "(none)".to_string(), |s| format!("\"{s}\""))
        )),
    }
}

/// What the GitHub Actions step of `gaffer init` did.
#[derive(Debug, PartialEq)]
enum WorkflowOutcome {
    NoWorkflowsDir,
    AlreadyPresent(PathBuf),
    Written(PathBuf),
    Printed,
}

/// The upload workflow, matching the dashboard wizard's (`githubActionWorkflow` in
/// apps/dashboard/app/utils/onboarding-snippets.ts). `subdir` is the project's path
/// inside the repo when init runs below the git root.
fn render_workflow(job: Option<CiJob>, subdir: Option<&str>) -> String {
    let (setup, test_step, report) = match job {
        Some(job) => (job.setup, format!("        run: {}\n", job.test_command), job.report_path),
        None => (String::new(), "        # TODO: replace with your test command\n        run: <your test command>\n".to_string(), ".gaffer/reports/"),
    };
    let (defaults, report_path) = match subdir {
        Some(dir) => (format!("    defaults:\n      run:\n        working-directory: {dir}\n"), format!("{dir}/{report}")),
        None => (String::new(), report.to_string()),
    };
    format!(
        "# Add GAFFER_PROJECT_TOKEN as a repository secret first:\n\
         # Settings → Secrets and variables → Actions → New repository secret\n\
         \n\
         name: Upload Test Reports\n\
         \n\
         on: [push, pull_request]\n\
         \n\
         jobs:\n\
         \x20 test:\n\
         \x20   runs-on: ubuntu-latest\n\
         {defaults}\
         \x20   steps:\n\
         \x20     - uses: actions/checkout@v4\n\
         \n\
         {setup}\
         \x20     - name: Run tests\n\
         {test_step}\
         \n\
         \x20     # if: always() so a failing test run still uploads its report\n\
         \x20     - name: Upload to Gaffer\n\
         \x20       uses: gaffer-sh/gaffer-uploader@v2\n\
         \x20       if: always()\n\
         \x20       env:\n\
         \x20         GAFFER_SETUP: init\n\
         \x20       with:\n\
         \x20         gaffer_upload_token: ${{{{ secrets.GAFFER_PROJECT_TOKEN }}}}\n\
         \x20         report_path: {report_path}\n\
         \x20         commit_sha: ${{{{ github.sha }}}}\n\
         \x20         branch: ${{{{ github.head_ref || github.ref_name }}}}\n"
    )
}

/// Write `.github/workflows/gaffer.yml` under `repo_root` if the user agrees and no
/// workflow there uploads to Gaffer yet. Never edits or overwrites a file.
fn offer_workflow(repo_root: &Path, yaml: &str, confirm: impl FnOnce() -> Result<bool>) -> Result<WorkflowOutcome> {
    let dir = repo_root.join(".github/workflows");
    if !dir.is_dir() {
        return Ok(WorkflowOutcome::NoWorkflowsDir);
    }
    let target = dir.join("gaffer.yml");
    if target.exists() {
        return Ok(WorkflowOutcome::AlreadyPresent(target));
    }
    if let Some(existing) = find_gaffer_step(&dir) {
        return Ok(WorkflowOutcome::AlreadyPresent(existing));
    }
    if !confirm()? {
        return Ok(WorkflowOutcome::Printed);
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .with_context(|| format!("Failed to create {}", target.display()))?;
    file.write_all(yaml.as_bytes())
        .with_context(|| format!("Failed to write {}", target.display()))?;
    Ok(WorkflowOutcome::Written(target))
}

fn find_gaffer_step(dir: &Path) -> Option<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("yml" | "yaml")))
        .collect();
    files.sort();
    files.into_iter().find(|p| {
        std::fs::read_to_string(p).is_ok_and(|c| {
            c.contains("gaffer-sh/gaffer-uploader") || c.contains("gaffer upload") || c.contains("gaffer test")
        })
    })
}

fn workflow_step(project_root: &Path, frameworks: &[Framework]) -> Result<()> {
    let root = crate::git::repo_root(project_root);
    let subdir = std::fs::canonicalize(project_root)
        .ok()
        .and_then(|p| Some(p.strip_prefix(std::fs::canonicalize(&root).ok()?).ok()?.to_path_buf()))
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(|rel| rel.to_string_lossy().replace('\\', "/"));
    let ctx = CiContext::detect(project_root, &root);
    let yaml = render_workflow(frameworks.first().and_then(|fw| framework::ci_job(fw, &ctx)), subdir.as_deref());
    let outcome = offer_workflow(&root, &yaml, || {
        if !std::io::stdin().is_terminal() {
            return Ok(false);
        }
        Confirm::new()
            .with_prompt("  Write a GitHub Actions workflow that uploads test reports to Gaffer? (.github/workflows/gaffer.yml)")
            .default(true)
            .interact()
            .context("Failed to read input")
    })?;
    match outcome {
        WorkflowOutcome::NoWorkflowsDir => {}
        WorkflowOutcome::AlreadyPresent(path) => println!(
            "  {} A Gaffer upload step already exists in {}",
            "Note:".bold(),
            path.display()
        ),
        WorkflowOutcome::Written(path) => {
            println!("  {} {}", "Created:".green().bold(), path.display());
            println!("  Add the GAFFER_PROJECT_TOKEN repository secret, then push.");
        }
        WorkflowOutcome::Printed => {
            println!("  To upload from GitHub Actions, add this as .github/workflows/gaffer.yml:");
            println!();
            println!("{yaml}");
        }
    }
    Ok(())
}

/// Append `.gaffer/` to `.gitignore` unless it is already there; create the file when there is none.
pub fn ensure_gitignore(project_root: &Path) {
    let gitignore_path = project_root.join(".gitignore");
    let content = match std::fs::read_to_string(&gitignore_path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            eprintln!(
                "  {} Could not read .gitignore: {}\n  Please manually add '.gaffer/' to your .gitignore.",
                "Warning:".yellow().bold(),
                e
            );
            return;
        }
    };

    // Check if .gaffer/ is already ignored
    if content.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == ".gaffer/" || trimmed == ".gaffer" || trimmed == "/.gaffer/" || trimmed == "/.gaffer"
    }) {
        return;
    }

    // Append .gaffer/ to .gitignore
    let mut new_content = content;
    if !new_content.is_empty() && !new_content.ends_with('\n') {
        new_content.push('\n');
    }
    new_content.push_str(".gaffer/\n");

    match std::fs::write(&gitignore_path, new_content) {
        Ok(()) => println!("  {} .gaffer/ to .gitignore", "Added:".green().bold()),
        Err(e) => eprintln!(
            "  {} Could not update .gitignore: {}",
            "Warning:".yellow().bold(),
            e
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framework::{NodeInstall, PackageManager};
    use crate::http_mock::mock_once;

    fn poll(status_line: &'static str, body: &str) -> SessionPoll {
        let base = mock_once(status_line, body.to_string());
        poll_session_once(&format!("{base}/api/v1/cli/token?code=abc"))
    }

    #[test]
    fn ready_with_a_token_is_ready() {
        assert_eq!(
            poll("HTTP/1.1 200 OK", r#"{"status":"ready","token":"gfr_1"}"#),
            SessionPoll::Ready("gfr_1".to_string())
        );
    }

    #[test]
    fn pending_keeps_polling() {
        assert_eq!(poll("HTTP/1.1 200 OK", r#"{"status":"pending"}"#), SessionPoll::Pending);
    }

    #[test]
    fn an_unknown_status_ends_the_wait() {
        let outcome = poll("HTTP/1.1 200 OK", r#"{"status":"expired"}"#);
        assert!(matches!(&outcome, SessionPoll::Terminal(d) if d.contains("\"expired\"")), "{outcome:?}");
    }

    #[test]
    fn ready_without_a_token_ends_the_wait() {
        assert!(matches!(poll("HTTP/1.1 200 OK", r#"{"status":"ready"}"#), SessionPoll::Terminal(_)));
    }

    #[test]
    fn a_missing_session_ends_the_wait() {
        assert!(matches!(poll("HTTP/1.1 404 Not Found", "{}"), SessionPoll::Terminal(_)));
    }

    #[test]
    fn rate_limits_and_server_errors_are_retried() {
        assert_eq!(poll("HTTP/1.1 429 Too Many Requests", "{}"), SessionPoll::RateLimited);
        assert!(matches!(poll("HTTP/1.1 503 Service Unavailable", "{}"), SessionPoll::Transient(_)));
        assert!(matches!(poll("HTTP/1.1 200 OK", "not json"), SessionPoll::Transient(_)));
    }
    #[test]
    fn the_cloud_question_is_asked_only_with_a_terminal() {
        assert!(!ask_cloud_connect(false, || panic!("must not prompt without a terminal")).unwrap());
        assert!(ask_cloud_connect(true, || Ok(true)).unwrap());
        assert!(!ask_cloud_connect(true, || Ok(false)).unwrap());
    }

    fn workflows_dir(root: &Path) -> PathBuf {
        let dir = root.join(".github/workflows");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ctx(manager: PackageManager) -> CiContext {
        CiContext { node: NodeInstall { manager, at_repo_root: false }, nextest_junit: false, rspec_junit: false }
    }

    fn render(fw: &Framework, ctx: &CiContext, subdir: Option<&str>) -> String {
        render_workflow(framework::ci_job(fw, ctx), subdir)
    }

    fn vitest() -> Framework {
        Framework::Vitest(PathBuf::from("vitest.config.ts"))
    }

    #[test]
    fn writes_gaffer_yml_when_no_upload_step_exists() {
        let root = tempfile::tempdir().unwrap();
        let dir = workflows_dir(root.path());
        std::fs::write(dir.join("ci.yml"), "name: CI\non: push\n").unwrap();
        let yaml = render(&vitest(), &ctx(PackageManager::Npm), None);

        let outcome = offer_workflow(root.path(), &yaml, || Ok(true)).unwrap();

        assert_eq!(outcome, WorkflowOutcome::Written(dir.join("gaffer.yml")));
        let written = std::fs::read_to_string(dir.join("gaffer.yml")).unwrap();
        assert_eq!(written, yaml);
        assert!(written.contains("report_path: .gaffer/reports/vitest-results.json"), "{written}");
        assert!(written.contains("gaffer_upload_token: ${{ secrets.GAFFER_PROJECT_TOKEN }}"), "{written}");
        assert!(written.contains("uses: gaffer-sh/gaffer-uploader@v2"), "{written}");
        assert!(written.contains("GAFFER_SETUP: init"), "{written}");
        assert!(
            written.contains("run: mkdir -p .gaffer/reports && npx vitest run --reporter=json --outputFile=.gaffer/reports/vitest-results.json"),
            "{written}"
        );
    }

    #[test]
    fn declining_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let dir = workflows_dir(root.path());
        let outcome = offer_workflow(root.path(), "yaml", || Ok(false)).unwrap();
        assert_eq!(outcome, WorkflowOutcome::Printed);
        assert!(!dir.join("gaffer.yml").exists());
    }

    #[test]
    fn an_existing_gaffer_yml_is_left_untouched() {
        let root = tempfile::tempdir().unwrap();
        let dir = workflows_dir(root.path());
        std::fs::write(dir.join("gaffer.yml"), "mine\n").unwrap();
        let outcome = offer_workflow(root.path(), "yaml", || panic!("must not prompt")).unwrap();
        assert_eq!(outcome, WorkflowOutcome::AlreadyPresent(dir.join("gaffer.yml")));
        assert_eq!(std::fs::read(dir.join("gaffer.yml")).unwrap(), b"mine\n");
    }

    #[test]
    fn another_workflow_with_a_gaffer_step_blocks_the_write() {
        for body in ["- uses: gaffer-sh/gaffer-uploader@v2\n", "- run: gaffer upload report.xml\n", "- run: gaffer test -- pytest\n"] {
            let root = tempfile::tempdir().unwrap();
            let dir = workflows_dir(root.path());
            std::fs::write(dir.join("ci.yaml"), body).unwrap();
            let outcome = offer_workflow(root.path(), "yaml", || panic!("must not prompt")).unwrap();
            assert_eq!(outcome, WorkflowOutcome::AlreadyPresent(dir.join("ci.yaml")), "{body}");
            assert_eq!(std::fs::read_to_string(dir.join("ci.yaml")).unwrap(), body);
            assert!(!dir.join("gaffer.yml").exists());
        }
    }

    #[test]
    fn no_workflows_dir_does_nothing() {
        let root = tempfile::tempdir().unwrap();
        let outcome = offer_workflow(root.path(), "yaml", || panic!("must not prompt")).unwrap();
        assert_eq!(outcome, WorkflowOutcome::NoWorkflowsDir);
        assert!(!root.path().join(".github").exists());
    }

    #[test]
    fn no_framework_leaves_a_todo_command() {
        let yaml = render_workflow(None, None);
        assert!(yaml.contains("# TODO"), "{yaml}");
        assert!(yaml.contains("run: <your test command>"), "{yaml}");
        assert!(yaml.contains("report_path: .gaffer/reports/"), "{yaml}");
    }

    #[test]
    fn a_subdirectory_project_runs_there_and_uploads_from_there() {
        let yaml = render(&vitest(), &ctx(PackageManager::Npm), Some("web"));
        assert!(yaml.contains("working-directory: web"), "{yaml}");
        assert!(yaml.contains("report_path: web/.gaffer/reports/vitest-results.json"), "{yaml}");
    }
    #[test]
    fn pytest_and_playwright_write_their_report_from_the_command_line() {
        let pytest = render(
            &Framework::Pytest(crate::framework::PytestConfig::PytestIni(PathBuf::from("pytest.ini"))),
            &ctx(PackageManager::Npm),
            None,
        );
        assert!(pytest.contains("run: mkdir -p .gaffer/reports && pytest --junitxml=.gaffer/reports/junit.xml\n"), "{pytest}");
        assert!(pytest.contains("report_path: .gaffer/reports/junit.xml\n"), "{pytest}");

        let playwright = render(&Framework::Playwright(PathBuf::from("playwright.config.ts")), &ctx(PackageManager::Npm), None);
        assert!(
            playwright.contains(
                "run: mkdir -p .gaffer/reports && npx playwright install --with-deps && PLAYWRIGHT_JSON_OUTPUT_NAME=.gaffer/reports/playwright-results.json npx playwright test --reporter=json\n"
            ),
            "{playwright}"
        );
        assert!(playwright.contains("report_path: .gaffer/reports/playwright-results.json\n"), "{playwright}");
    }
    #[test]
    fn the_node_install_step_follows_the_lockfile() {
        for (lockfile, install, run) in [
            ("pnpm-lock.yaml", "pnpm install --frozen-lockfile", "pnpm exec vitest run"),
            ("yarn.lock", "yarn install --frozen-lockfile", "yarn vitest run"),
            ("package-lock.json", "npm ci", "npx vitest run"),
            ("", "npm install", "npx vitest run"),
        ] {
            let root = tempfile::tempdir().unwrap();
            if !lockfile.is_empty() {
                std::fs::write(root.path().join(lockfile), "").unwrap();
            }
            let yaml = render(&vitest(), &CiContext::detect(root.path(), root.path()), None);
            assert!(yaml.contains(&format!("      - run: {install}\n\n")), "{lockfile}: {yaml}");
            assert!(yaml.contains(&format!("run: mkdir -p .gaffer/reports && {run} --reporter=json")), "{lockfile}: {yaml}");
            assert_eq!(yaml.contains("pnpm/action-setup@v4"), lockfile == "pnpm-lock.yaml", "{lockfile}: {yaml}");
            assert!(!yaml.contains("working-directory"), "{lockfile}: {yaml}");
        }
    }

    #[test]
    fn pnpm_setup_takes_the_version_from_package_manager_when_the_root_pins_one() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("pnpm-lock.yaml"), "").unwrap();
        let unpinned = render(&vitest(), &CiContext::detect(root.path(), root.path()), None);
        assert!(unpinned.contains("pnpm/action-setup@v4\n        with:\n          version: latest\n"), "{unpinned}");

        std::fs::write(root.path().join("package.json"), r#"{"packageManager": "pnpm@9.15.0"}"#).unwrap();
        let pinned = render(&vitest(), &CiContext::detect(root.path(), root.path()), None);
        assert!(pinned.contains("      - uses: pnpm/action-setup@v4\n\n"), "{pinned}");
    }

    #[test]
    fn a_subdirectory_with_the_lockfile_at_the_root_installs_at_the_root() {
        let root = tempfile::tempdir().unwrap();
        let web = root.path().join("web");
        std::fs::create_dir(&web).unwrap();
        std::fs::write(root.path().join("pnpm-lock.yaml"), "").unwrap();
        let ctx = CiContext::detect(&web, root.path());
        assert!(ctx.node.at_repo_root);
        let yaml = render(&vitest(), &ctx, Some("web"));
        assert!(yaml.contains("      - run: pnpm install --frozen-lockfile\n        working-directory: .\n"), "{yaml}");
        assert!(yaml.contains("        working-directory: web\n"), "{yaml}");

        std::fs::write(web.join("pnpm-lock.yaml"), "").unwrap();
        assert!(!CiContext::detect(&web, root.path()).node.at_repo_root);
    }

    #[test]
    fn cargo_uses_nextest_only_with_a_ci_junit_profile() {
        let root = tempfile::tempdir().unwrap();
        let without = render(&Framework::CargoTest, &CiContext::detect(root.path(), root.path()), None);
        assert!(without.contains("run: <your test command>"), "{without}");
        assert!(without.contains("report_path: .gaffer/reports/\n"), "{without}");

        std::fs::create_dir(root.path().join(".config")).unwrap();
        std::fs::write(root.path().join(".config/nextest.toml"), "[profile.ci.junit]\npath = \"junit.xml\"\n").unwrap();
        let with = render(&Framework::CargoTest, &CiContext::detect(root.path(), root.path()), None);
        assert!(with.contains("cargo nextest run --profile ci"), "{with}");
        assert!(with.contains("report_path: target/nextest/ci/junit.xml\n"), "{with}");
    }
    #[test]
    fn a_runner_in_subfolders_names_them_and_one_at_the_root_names_none() {
        let line = folders_line(&["svc/a".to_string(), "svc/b".to_string()]).unwrap();
        assert!(line.ends_with(" svc/a, svc/b (set up and run the commands above from each of these)"), "{line}");
        assert_eq!(folders_line(&[]), None);
    }

    #[test]
    fn dotnet_ci_writes_trx_where_the_upload_looks() {
        let yaml = render(&Framework::DotNet(PathBuf::from("A.Tests.csproj")), &ctx(PackageManager::Npm), None);
        assert!(yaml.contains("run: mkdir -p .gaffer/reports && dotnet test --logger trx --results-directory .gaffer/reports\n"), "{yaml}");
        assert!(yaml.contains("report_path: .gaffer/reports/\n"), "{yaml}");
    }

    #[test]
    fn rspec_writes_junit_only_with_the_formatter_in_the_bundle() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Gemfile"), "gem 'rspec'\n").unwrap();
        let without = render(&Framework::Rspec, &CiContext::detect(root.path(), root.path()), None);
        assert!(without.contains("run: <your test command>"), "{without}");
        assert!(!without.contains("mkdir"), "{without}");

        std::fs::write(root.path().join("Gemfile.lock"), "    rspec_junit_formatter (0.6.0)\n").unwrap();
        let with = render(&Framework::Rspec, &CiContext::detect(root.path(), root.path()), None);
        assert!(
            with.contains(
                "run: mkdir -p .gaffer/reports && bundle install && bundle exec rspec --format progress --format RspecJunitFormatter --out .gaffer/reports/junit.xml\n"
            ),
            "{with}"
        );
        assert!(with.contains("report_path: .gaffer/reports/junit.xml\n"), "{with}");
    }

    #[test]
    fn gitignore_is_created_when_missing_and_appended_once() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".gitignore");
        ensure_gitignore(root.path());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), ".gaffer/\n");
        std::fs::write(&path, "node_modules").unwrap();
        ensure_gitignore(root.path());
        ensure_gitignore(root.path());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "node_modules\n.gaffer/\n");
    }
}
