//! `gaffer doctor` — diagnose common setup issues.
//!
//! Checks: config, database, token, report discovery, pending uploads,
//! framework detection, version.

use std::time::SystemTime;

use anyhow::Result;
use colored::Colorize;
use gaffer_core::types::{ExhaustedUpload, GafferConfig};
use gaffer_core::GafferCore;

use crate::config::{Config, NOT_LINKED};
use crate::discovery;
use crate::framework;
use crate::git;

fn pass(label: &str, detail: &str) {
    println!("  {}  {}  {}", "OK".green().bold(), label, detail.dimmed());
}

fn warn(label: &str, detail: &str) {
    println!("  {} {}  {}", "WARN".yellow().bold(), label, detail);
}

fn fail(label: &str, detail: &str) {
    println!("  {} {}  {}", "FAIL".red().bold(), label, detail);
}

fn info(label: &str, detail: &str) {
    println!("  {}  {}  {}", "INFO".dimmed(), label, detail.dimmed());
}

pub fn run(config: &Config) -> Result<()> {
    println!("{}", "gaffer doctor".bold());
    println!();

    // 1. Config
    check_config(config);

    // 2. Database
    check_database(config);

    // 3. Token
    check_token(config);

    // 4. Report discovery
    check_reports(config);

    // 5. Pending uploads
    check_pending(config);

    // 6. Frameworks
    check_frameworks(config);

    // 7. Version
    check_version();

    println!();
    Ok(())
}

fn check_config(config: &Config) {
    // Show config layers
    for path in &config.sources.local_config_paths {
        pass("Local config", &format!("{}", path.display()));
    }
    if config.sources.local_config_paths.is_empty() {
        info("Local config", "Not found (walked up from project root)");
    }

    match &config.sources.global_config_path {
        Some(path) => pass("Global config", &format!("{}", path.display())),
        None => {
            let hint = crate::config::global_config_path()
                .map(|p| format!("{} (not found)", p.display()))
                .unwrap_or_else(|| "Cannot determine home directory".to_string());
            info("Global config", &hint);
        }
    }

    // The root `gaffer test` and `--affected` work from: the repository's, else the project's.
    info("Root", &format!("{}", git::repo_root(&config.project_root).display()));

    // Check for orphaned .gaffer/ directories (data.db but no config.toml)
    let gaffer_dir = config.project_root.join(".gaffer");
    if gaffer_dir.join("data.db").exists() && !gaffer_dir.join("config.toml").exists() && !config.project_root.join("gaffer.toml").exists() {
        warn(
            "Orphaned dir",
            &format!(
                "{} has data.db but no config.toml — run `gaffer init` here or delete it",
                gaffer_dir.display()
            ),
        );
    }
}

fn check_database(config: &Config) {
    let db_path = &config.db_path;
    if !db_path.exists() {
        warn("Database", &format!("No database at {}. Run `gaffer test` to create one.", db_path.display()));
        return;
    }

    let core = GafferCore::open(GafferConfig {
        token: None,
        api_url: None,
        project_root: config.project_root.to_string_lossy().to_string(),
    }, db_path);

    match core {
        Ok(core) => {
            match core.query_runs(1) {
                Ok(runs) => {
                    let size = std::fs::metadata(db_path)
                        .map(|m| format!("{}KB", m.len() / 1024))
                        .unwrap_or_else(|_| "?".to_string());
                    let run_count = if runs.is_empty() { "no runs" } else { "has data" };
                    pass("Database", &format!("{} ({}), {}", db_path.display(), size, run_count));
                }
                Err(e) => {
                    fail("Database", &format!("Could not query: {}", e));
                }
            }
        }
        Err(e) => {
            fail("Database", &format!("Could not open: {}", e));
        }
    }
}

fn check_token(config: &Config) {
    match &config.token {
        None => match &config.oidc_error {
            Some(reason) => fail("Token", reason),
            None => warn("Token", &format!("Not configured: {NOT_LINKED}")),
        },
        Some(token) => {
            let masked = format!("{} from {}", crate::config::mask_token(token), config.sources.token);

            let base_url = config.api_url.as_deref().unwrap_or("https://app.gaffer.sh").trim_end_matches('/');
            let url = format!("{}/api/v1/user/projects", base_url);

            let http_config = ureq::config::Config::builder()
                .timeout_global(Some(std::time::Duration::from_secs(5)))
                .build();
            let agent = ureq::Agent::new_with_config(http_config);

            match agent.get(&url).header("X-API-Key", token).call() {
                Ok(response) => {
                    let status = response.status().as_u16();
                    if (200..300).contains(&status) {
                        pass("Token", &format!("{} (valid, API reachable)", masked));
                    } else {
                        fail("Token", &format!("{} (HTTP {})", masked, status));
                    }
                }
                Err(e) => {
                    let err_str = e.to_string();
                    if err_str.contains("timed out") || err_str.contains("timeout") {
                        warn("Token", &format!("{} (API timeout — skipped)", masked));
                    } else {
                        fail("Token", &format!("{} ({})", masked, err_str));
                    }
                }
            }
        }
    }
}

fn check_reports(config: &Config) {
    let count = discovery::discover_reports(
        &git::repo_root(&config.project_root),
        &config.report_patterns,
        SystemTime::UNIX_EPOCH, // find all matching files, not just fresh ones
    ).len();

    if count > 0 {
        pass("Reports", &format!("{} files match current patterns", count));
    } else {
        warn("Reports", "No report files found matching configured patterns");
    }
}

fn check_pending(config: &Config) {
    let core = GafferCore::open(GafferConfig {
        token: config.token.clone(),
        api_url: config.api_url.clone(),
        project_root: config.project_root.to_string_lossy().to_string(),
    }, &config.db_path);

    // An open error was already reported by the database check.
    let Ok(core) = core else { return };
    match core.exhausted_uploads() {
        Ok(exhausted) if exhausted.is_empty() => pass("Sync", "No uploads stuck after failed retries"),
        Ok(exhausted) => {
            for line in exhausted_upload_lines(&exhausted) {
                warn("Sync", &line);
            }
        }
        Err(e) => fail("Sync", &format!("Could not read pending uploads: {}", e)),
    }
}

/// One line per upload sync gave up on, then the commands that clear them.
fn exhausted_upload_lines(exhausted: &[ExhaustedUpload]) -> Vec<String> {
    let mut lines = vec![format!(
        "{} stopped retrying after repeated failures:",
        if exhausted.len() == 1 { "1 upload".to_string() } else { format!("{} uploads", exhausted.len()) }
    )];
    for upload in exhausted {
        lines.push(format!(
            "  run {} ({} attempts): {}",
            upload.run_id,
            upload.attempts,
            upload.last_error.as_deref().unwrap_or("no error recorded")
        ));
    }
    lines.push("Run `gaffer sync --retry-exhausted` to send them again, or `gaffer sync --purge-exhausted` to drop them.".to_string());
    lines
}

fn check_frameworks(config: &Config) {
    let runners = framework::detect_runners(&git::repo_root(&config.project_root));
    if runners.is_empty() {
        info("Frameworks", "None detected");
    } else {
        let names: Vec<String> = runners.iter().map(|(r, folders)| framework::runner_label(r, folders)).collect();
        pass("Frameworks", &names.join("; "));
    }
}

fn check_version() {
    let version = env!("CARGO_PKG_VERSION");
    pass("Version", &format!("gaffer {}", version));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_uploads_are_listed_with_their_last_error_and_the_fix() {
        let lines = exhausted_upload_lines(&[
            ExhaustedUpload { run_id: "run-1".into(), attempts: 5, last_error: Some("HTTP 500 (0.2s): boom".into()) },
            ExhaustedUpload { run_id: "run-2".into(), attempts: 5, last_error: None },
        ]);

        assert_eq!(lines[0], "2 uploads stopped retrying after repeated failures:");
        assert_eq!(lines[1], "  run run-1 (5 attempts): HTTP 500 (0.2s): boom");
        assert_eq!(lines[2], "  run run-2 (5 attempts): no error recorded");
        assert!(lines[3].contains("--retry-exhausted") && lines[3].contains("--purge-exhausted"));
    }
}
