//! `gaffer upload` — direct upload of test reports / artifacts to the Gaffer
//! dashboard. Backs the `gaffer-uploader@v2` GitHub Action via prebuilt
//! binaries (the Action shrinks to a thin install + invoke wrapper).
//!
//! Routing and retry behavior live in `gaffer_core::upload`; this module is
//! only the clap surface, the structured-error renderer, and the tokio
//! runtime entry point.

use std::path::{Path, PathBuf};

use gaffer_core::upload::{self, UploadConfig, UploadError, UploadOutcome};

use crate::{git, oidc};

/// CLI flag bag — kebab-case names mirror the v1 GitHub Action input names
/// 1:1 so the v2 Action wrapper can pass them through without renaming.
pub struct UploadArgs {
    pub paths: Vec<PathBuf>,
    pub token: Option<String>,
    pub api_url: Option<String>,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
    pub test_framework: Option<String>,
    pub test_suite: Option<String>,
    pub timeout_secs: u64,
    pub max_file_size_mb: u64,
    pub debug: bool,
}

/// Run the upload. Returns a process exit code:
/// * `0` — success.
/// * `1` — user error (missing token, file too large, path not found, a 4xx
///   other than 429).
/// * `2` — server error (5xx, 429, network).
/// * `3` — unexpected (panic in a part task, JSON parse, runtime init).
pub fn run(args: UploadArgs) -> i32 {
    let (saved_token, saved_api_url) = crate::config::saved_credentials(Path::new("."));
    let api_url = args
        .api_url
        .or_else(|| std::env::var("GAFFER_API_URL").ok())
        .or(saved_api_url);

    let token = match resolve_token(args.token, saved_token, api_url.as_deref()) {
        Ok(t) => t,
        Err(e) => {
            emit_error(&e);
            return e.exit_code();
        }
    };

    let ci_provider = git::detect_ci_provider();
    let (commit_sha, branch) = git::upload_commit_and_branch(ci_provider.as_deref(), args.commit_sha, args.branch);
    let commit_metadata = commit_sha
        .as_deref()
        .and_then(|sha| git::read_commit_metadata(sha, Path::new(".")));

    let config = UploadConfig {
        token,
        api_url,
        commit_sha,
        commit_metadata,
        branch,
        test_framework: args.test_framework,
        test_suite: args.test_suite,
        ci_provider: ci_provider.clone(),
        ci: git::detect_ci_context(ci_provider.as_deref(), None),
        timeout_secs: args.timeout_secs,
        max_file_size_mb: args.max_file_size_mb,
        // Read here, not in gaffer-core: `env!` expands against the crate
        // being compiled, so gaffer-core reported *its own* version and every
        // upload claimed to come from gaffer-cli/0.1.0 (GAF-255).
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        debug: args.debug,
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let err = UploadError::unexpected(
                "runtime_init",
                format!("Failed to start tokio runtime: {}", e),
            );
            emit_error(&err);
            return err.exit_code();
        }
    };

    match runtime.block_on(upload::run(&args.paths, &config)) {
        Ok(outcome) => {
            emit_success(&outcome, config.debug);
            0
        }
        Err(err) => {
            emit_error(&err);
            err.exit_code()
        }
    }
}

/// Resolve the project token: `--token` flag, then the env var fallbacks,
/// then the token `gaffer login` / `gaffer init` saved, then, when none is set and the runner has GitHub Actions OIDC
/// available (`permissions: id-token: write`), an automatic token exchange.
/// `gaffer test` reaches the same OIDC fallback through `Config::resolve`
/// (config.rs); both paths bottom out in `oidc::try_exchange`.
fn resolve_token(
    flag: Option<String>,
    saved: Option<String>,
    api_url: Option<&str>,
) -> Result<String, UploadError> {
    if let Some(t) = flag.filter(|s| !s.is_empty()) {
        return Ok(t);
    }
    if let Some(t) = crate::config::token_from_env() {
        return Ok(t);
    }
    if let Some(t) = saved.filter(|s| !s.is_empty()) {
        return Ok(t);
    }

    if let Some(result) = oidc::try_exchange(api_url) {
        return match result {
            Ok(token) => {
                oidc::print_auth_success();
                Ok(token)
            }
            Err(e @ oidc::OidcError::Rejected(_)) => Err(UploadError::user("oidc_rejected", e.user_message())),
            Err(e) => Err(UploadError::user("missing_token", e.user_message())),
        };
    }

    Err(UploadError::user(
        "missing_token",
        "Project token not provided. Run `gaffer login`. In CI, set GAFFER_PROJECT_TOKEN, pass --token, \
         or on GitHub Actions grant `permissions: id-token: write` so gaffer can authenticate automatically.",
    ))
}

fn success_json(outcome: &UploadOutcome) -> serde_json::Value {
    serde_json::json!({
        "status": "success",
        "uploadSessionId": outcome.upload_session_id,
        "projectId": outcome.project_id,
        "dashboardUrl": outcome.dashboard_url,
        "filesUploaded": outcome.files_uploaded,
        "bytesUploaded": outcome.bytes_uploaded,
        "elapsedMs": outcome.elapsed_ms,
    })
}

fn emit_success(outcome: &UploadOutcome, debug: bool) {
    println!("{}", success_json(outcome));
    // stderr, so stdout stays the one JSON line the Action wrapper parses.
    if let Some(url) = &outcome.dashboard_url {
        eprintln!("View upload: {url}");
    }
    if debug {
        eprintln!(
            "[gaffer] uploaded {} bytes in {} responses ({:.2}s)",
            outcome.bytes_uploaded,
            outcome.responses.len(),
            (outcome.elapsed_ms as f64) / 1000.0,
        );
    }
}

/// Emit a machine-readable JSON line to stderr (one line, parseable) followed
/// by a human-readable block with problem / cause / fix / IDs. The Action
/// wrapper consumes the JSON line; humans see the block.
fn emit_error(err: &UploadError) {
    let json = error_json(err);
    eprintln!("{}", json);
    let sid = json["uploadSessionId"].as_str();
    let ray = json["cfRayId"].as_str();

    eprintln!();
    eprintln!("Upload failed.");
    eprintln!("  Problem: {}", err);
    eprintln!("  Cause:   {}", classify_cause(err));
    eprintln!("  Fix:     {}", suggested_fix(err));
    // The server states its own limit in the 413 envelope. Printing it turns
    // "too large" into a number the user can act on (GAF-255).
    if let Some(ceiling) = err.ceiling() {
        eprintln!(
            "  Server limit: {:.0} MB per request",
            (ceiling as f64) / (1024.0 * 1024.0),
        );
    }
    if let Some(url) = json["billingUrl"].as_str() {
        eprintln!("  Upgrade: {}", url);
    }
    if let Some(url) = json["claimUrl"].as_str() {
        eprintln!("  Claim:   {}", url);
    }
    if let Some(sid) = sid {
        eprintln!("  Upload session: {}", sid);
    }
    if let Some(ray) = ray {
        eprintln!("  Cloudflare Ray ID: {}", ray);
    }
}

/// The one machine-readable error line the Action wrapper parses.
fn error_json(err: &UploadError) -> serde_json::Value {
    let (kind, status, sid, ray, links) = match err {
        UploadError::UserError { kind, .. } => (*kind, None, None, None, None),
        UploadError::ServerError {
            kind,
            status,
            upload_session_id,
            cf_ray_id,
            quota_links,
            ..
        } => (
            *kind,
            *status,
            upload_session_id.clone(),
            cf_ray_id.clone(),
            quota_links.as_deref(),
        ),
        UploadError::Unexpected { kind, .. } => (*kind, None, None, None, None),
    };

    serde_json::json!({
        "status": "error",
        "kind": kind,
        "exitCode": err.exit_code(),
        "message": err.to_string(),
        "httpStatus": status,
        "uploadSessionId": sid,
        "cfRayId": ray,
        "serverCeilingBytes": err.ceiling(),
        "billingUrl": links.and_then(|l| l.billing_url.as_deref()),
        "claimUrl": links.and_then(|l| l.claim_url.as_deref()),
    })
}

fn classify_cause(err: &UploadError) -> &'static str {
    match err {
        UploadError::UserError { kind, .. } => match *kind {
            "missing_token" => "no project token was supplied",
            "oidc_rejected" => "the dashboard refused the GitHub Actions OIDC token exchange",
            "no_files" => "the path did not resolve to any files",
            "file_too_large" => "a file exceeds the configured per-file limit",
            "path_not_found" => "the path does not exist or is unreadable",
            "path_walk_failed" => "directory walk failed",
            "path_unsupported" => "path is neither a regular file nor a directory",
            "io_error" => "local filesystem error reading the file",
            _ => "client-side validation rejected the request",
        },
        UploadError::ServerError { kind, status, .. } => match *kind {
            "auth_failed" => "the dashboard rejected the project token",
            "quota_exceeded" => "the org's storage quota would be exceeded",
            "file_too_large" => "the dashboard rejected the request body as too large",
            "server_error" => "the dashboard returned a transient error after retries",
            "network" => "network connectivity to the dashboard failed",
            "empty_response" => "the dashboard returned a 2xx with no body — likely a transport hiccup; the upload may have succeeded",
            _ => match status {
                Some(c) if (500u16..600).contains(c) => "server-side failure after retries",
                Some(_) => "the dashboard rejected the request",
                None => "transport-layer failure",
            },
        },
        UploadError::Unexpected { .. } => "an unexpected internal error occurred",
    }
}

fn suggested_fix(err: &UploadError) -> &'static str {
    match err {
        UploadError::UserError { kind, .. } => match *kind {
            "missing_token" => "run `gaffer login`; in CI set GAFFER_PROJECT_TOKEN, pass --token <gfr_…>, or on GitHub Actions grant `permissions: id-token: write` for automatic auth",
            "oidc_rejected" => "follow the dashboard's message above (for an unlinked repository, connect it to a Gaffer project), or set GAFFER_PROJECT_TOKEN",
            "no_files" => "verify the path or glob expands to at least one file",
            "file_too_large" => "raise --max-file-size-mb or split the file",
            "path_not_found" => "double-check the path and CI working directory",
            "io_error" => "verify the file is readable and not in use",
            _ => "review the error message and adjust the invocation",
        },
        UploadError::ServerError { kind, .. } => match *kind {
            "auth_failed" => "regenerate the project token in the project's settings",
            "quota_exceeded" => "upgrade the plan or remove old reports to free space",
            "file_too_large" => "gaffer already re-routes around the server's stated limit; if this persists, upgrade the CLI (https://app.gaffer.sh/install.sh) and rerun with --debug",
            "server_error" => "retry; if it persists, contact support with the Ray ID",
            "network" => "retry from a host with network access to the dashboard",
            "empty_response" => "check the dashboard for the upload session before retrying — the upload may already have landed",
            "request_rejected" => "fix what the server's message names; retrying the same upload will fail the same way",
            "upload_in_progress" => "check the dashboard for the upload session before uploading again — an earlier attempt may still land",
            _ => "retry; if it persists, share the JSON error line with support",
        },
        UploadError::Unexpected { .. } => "rerun with --debug and share the full output with support",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oidc::ENV_MUTEX;

    use crate::config::TOKEN_ENV_VARS as TOKEN_VARS;
    const OIDC_VARS: [&str; 2] = ["ACTIONS_ID_TOKEN_REQUEST_URL", "ACTIONS_ID_TOKEN_REQUEST_TOKEN"];

    fn clear_token_env() {
        for var in TOKEN_VARS.into_iter().chain(OIDC_VARS) {
            std::env::remove_var(var);
        }
    }

    #[test]
    fn success_json_carries_the_dashboard_url() {
        let outcome = UploadOutcome {
            upload_session_id: "upl_1".to_string(),
            project_id: Some("prj_1".to_string()),
            dashboard_url: Some("https://app.gaffer.sh/projects/prj_1/uploads/upl_1".to_string()),
            files_uploaded: 1,
            bytes_uploaded: 10,
            elapsed_ms: 5,
            responses: Vec::new(),
        };

        let json = success_json(&outcome);

        assert_eq!(json["dashboardUrl"], "https://app.gaffer.sh/projects/prj_1/uploads/upl_1");
    }

    #[test]
    fn a_rejected_upload_gives_no_retry_advice_and_exits_as_a_user_error() {
        let msg = "Upload failed (400): No parseable files provided.";
        let err = UploadError::server("request_rejected", msg).with_status(400);

        assert!(!suggested_fix(&err).contains("retry;"));
        assert_eq!(err.to_string(), msg);
        assert_eq!(error_json(&err)["exitCode"], 1);
    }

    #[test]
    fn error_json_carries_the_quota_links_the_server_sent() {
        let billing = "https://dash.test/settings/billing";
        let claim = "https://dash.test/claim/org_1";
        let cases = [
            (Some(billing), Some(claim)),
            (Some(billing), None),
            (None, None),
        ];
        for (billing_url, claim_url) in cases {
            let err = UploadError::ServerError {
                message: "Upload failed (402): Storage limit exceeded.".to_string(),
                kind: "quota_exceeded",
                status: Some(402),
                upload_session_id: None,
                cf_ray_id: None,
                ceiling: None,
                quota_links: billing_url.map(|b| {
                    Box::new(upload::QuotaLinks {
                        billing_url: Some(b.to_string()),
                        claim_url: claim_url.map(str::to_string),
                    })
                }),
            };

            let json = error_json(&err);

            assert_eq!(json["kind"], "quota_exceeded");
            assert_eq!(json["billingUrl"].as_str(), billing_url);
            assert_eq!(json["claimUrl"].as_str(), claim_url);
        }
    }

    #[test]
    fn resolve_token_explicit_flag_wins_over_everything() {
        let _lock = ENV_MUTEX.lock().unwrap();
        clear_token_env();
        std::env::set_var("GAFFER_PROJECT_TOKEN", "env-token");
        std::env::set_var("ACTIONS_ID_TOKEN_REQUEST_URL", "http://example.invalid/token");
        std::env::set_var("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "runner-bearer");

        let result = resolve_token(Some("flag-token".to_string()), Some("saved-token".to_string()), None);

        clear_token_env();
        assert_eq!(result.unwrap(), "flag-token");
    }

    #[test]
    fn resolve_token_env_var_wins_over_oidc() {
        let _lock = ENV_MUTEX.lock().unwrap();
        clear_token_env();
        std::env::set_var("GAFFER_PROJECT_TOKEN", "env-token");
        std::env::set_var("ACTIONS_ID_TOKEN_REQUEST_URL", "http://example.invalid/token");
        std::env::set_var("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "runner-bearer");

        let result = resolve_token(None, Some("saved-token".to_string()), None);

        clear_token_env();
        assert_eq!(result.unwrap(), "env-token");
    }

    #[test]
    fn resolve_token_uses_the_login_token_when_no_env_var_is_set() {
        let _lock = ENV_MUTEX.lock().unwrap();
        clear_token_env();
        let global = tempfile::TempDir::new().unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let original_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        std::env::set_var("XDG_CONFIG_HOME", global.path());

        crate::config::write_global_config(Some("gfr_saved"), Some("https://gaffer.example")).unwrap();
        let (saved_token, saved_api_url) = crate::config::saved_credentials(cwd.path());
        let result = resolve_token(None, saved_token, None);

        match original_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        assert_eq!(result.unwrap(), "gfr_saved");
        assert_eq!(saved_api_url.as_deref(), Some("https://gaffer.example"));
    }

    #[test]
    fn resolve_token_missing_everything_points_at_gaffer_login_then_ci_options() {
        let _lock = ENV_MUTEX.lock().unwrap();
        clear_token_env();

        let err = resolve_token(None, None, None).unwrap_err();

        assert_eq!(err.kind(), "missing_token");
        for text in [err.to_string(), suggested_fix(&err).to_string()] {
            let login = text.find("gaffer login").unwrap_or_else(|| panic!("no gaffer login: {text}"));
            assert!(login < text.find("GAFFER_PROJECT_TOKEN").unwrap(), "{text}");
            assert!(text.contains("--token") && text.contains("id-token: write"), "{text}");
        }
    }

    #[test]
    fn resolve_token_refused_exchange_is_the_server_description() {
        let _lock = ENV_MUTEX.lock().unwrap();
        clear_token_env();
        let description = "No Gaffer project is linked to acme/widgets. Sign up at https://app.gaffer.sh and connect this repository to a project, or set GAFFER_PROJECT_TOKEN.";
        let base = crate::http_mock::mock_sequence(vec![
            ("HTTP/1.1 200 OK", r#"{"value":"fake.jwt"}"#.to_string()),
            ("HTTP/1.1 400 Bad Request", format!(r#"{{"error":"invalid_target","error_description":"{description}"}}"#)),
        ]);
        std::env::set_var(OIDC_VARS[0], format!("{base}/token"));
        std::env::set_var(OIDC_VARS[1], "runner-bearer");

        let err = resolve_token(None, None, Some(&base)).unwrap_err();

        clear_token_env();
        assert_eq!(err.kind(), "oidc_rejected");
        assert_eq!(err.to_string(), description);
        assert!(!classify_cause(&err).contains("no project token"), "{}", classify_cause(&err));
        let fix = suggested_fix(&err);
        assert!(fix.contains("connect it to a Gaffer project") && fix.contains("GAFFER_PROJECT_TOKEN"), "{fix}");
        assert!(!fix.contains("id-token"), "{fix}");
    }
}
