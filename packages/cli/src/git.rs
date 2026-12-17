//! Git metadata detection — branch name and commit SHA.

use std::path::{Path, PathBuf};
use std::process::Command;

use gaffer_core::types::CiContext;
use gaffer_core::upload::CommitMetadata;

/// Detect the current git branch. CI env vars take priority.
pub fn detect_branch() -> Option<String> {
    // GitHub Actions
    if let Ok(ref_name) = std::env::var("GITHUB_HEAD_REF") {
        if !ref_name.is_empty() {
            return Some(ref_name);
        }
    }
    if let Ok(ref_name) = std::env::var("GITHUB_REF_NAME") {
        if !ref_name.is_empty() {
            return Some(ref_name);
        }
    }

    // GitLab CI
    if let Ok(branch) = std::env::var("CI_COMMIT_BRANCH") {
        if !branch.is_empty() {
            return Some(branch);
        }
    }

    // Fallback to local git
    Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                let branch = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !branch.is_empty() && branch != "HEAD" {
                    Some(branch)
                } else {
                    None
                }
            } else {
                None
            }
        })
}

/// Detect the current git commit SHA. CI env vars take priority.
pub fn detect_commit() -> Option<String> {
    if let Ok(sha) = std::env::var("GITHUB_SHA") {
        if !sha.is_empty() {
            return Some(sha);
        }
    }

    if let Ok(sha) = std::env::var("CI_COMMIT_SHA") {
        if !sha.is_empty() {
            return Some(sha);
        }
    }

    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                let sha = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !sha.is_empty() {
                    Some(sha)
                } else {
                    None
                }
            } else {
                None
            }
        })
}

/// Whether tracked files have uncommitted changes. None when git can't tell (no repo).
/// Untracked files are ignored: report and coverage output lands in the checkout on
/// every run and would mark every run dirty.
// shortcut: a new untracked source file between runs goes unseen; count untracked non-ignored files if that bites.
pub fn detect_dirty() -> Option<bool> {
    let output = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .ok()?;
    output.status.success().then(|| !output.stdout.trim_ascii().is_empty())
}

/// Read author, committer and message for `sha` from the checkout at `dir`.
/// `None` when there is no git, no checkout, or the commit isn't in it (a
/// shallow clone): the upload then goes ahead without them.
pub fn read_commit_metadata(sha: &str, dir: &Path) -> Option<CommitMetadata> {
    // `sha` comes from a flag and lands in argv, so a value like
    // `--output=x` must not reach git as an option.
    if sha.is_empty() || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let output = Command::new("git")
        .args(["-c", "log.showSignature=false", "log", "-1"])
        .arg(format!("--format={}", CommitMetadata::GIT_LOG_FORMAT))
        .arg(sha)
        .current_dir(dir)
        // Inside a git hook these point at the hook's repo, not at `dir`.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    CommitMetadata::from_git_log(&String::from_utf8_lossy(&output.stdout))
}

/// The git toplevel holding `project_root`, else `project_root` itself.
pub fn repo_root(project_root: &Path) -> PathBuf {
    std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .unwrap_or_else(|| project_root.to_path_buf())
}

/// Detect the CI provider from environment variables.
pub fn detect_ci_provider() -> Option<String> {
    if std::env::var("GITHUB_ACTIONS").is_ok() {
        return Some("github-actions".to_string());
    }
    if std::env::var("GITLAB_CI").is_ok() {
        return Some("gitlab".to_string());
    }
    if std::env::var("CIRCLECI").is_ok() {
        return Some("circleci".to_string());
    }
    if std::env::var("JENKINS_URL").is_ok() {
        return Some("jenkins".to_string());
    }
    if std::env::var("BUILDKITE").is_ok() {
        return Some("buildkite".to_string());
    }
    if std::env::var("TRAVIS").is_ok() {
        return Some("travis".to_string());
    }
    if std::env::var("TF_BUILD").is_ok() {
        return Some("azure-devops".to_string());
    }
    if std::env::var("BITBUCKET_PIPELINE_UUID").is_ok() {
        return Some("bitbucket".to_string());
    }
    if std::env::var("WOODPECKER").is_ok() {
        return Some("woodpecker".to_string());
    }
    None
}

/// Pull request, CI run and attempt from the CI environment, for the providers whose
/// variables we know; none of them outside CI. Shard is `shard_flag`, else
/// `GAFFER_SHARD`: set by hand, so it is kept outside CI too.
pub fn detect_ci_context(ci_provider: Option<&str>, shard_flag: Option<String>) -> CiContext {
    ci_context_from(ci_provider, shard_flag, |name| std::env::var(name).ok())
}

/// The ingest API caps integers at i32 and rejects 0; a value outside that is dropped.
fn positive_i32(value: &str) -> Option<i32> {
    value.parse().ok().filter(|n| *n >= 1)
}

/// The ingest API caps these strings by length; a longer or empty value is dropped.
pub fn bounded(value: String, max_len: usize) -> Option<String> {
    (!value.is_empty() && value.len() <= max_len).then_some(value)
}

/// `pull_request.number` from the GitHub Actions event payload, else the number in a
/// `refs/pull/<n>/merge` ref. The payload comes first: on `pull_request_target` the
/// ref is the base branch. None on push events or an unreadable payload.
fn github_pr_number(event_path: Option<String>, git_ref: Option<String>) -> Option<i32> {
    event_path
        .and_then(|path| github_event_pr_number(&path))
        .or_else(|| git_ref?.strip_prefix("refs/pull/")?.strip_suffix("/merge").and_then(positive_i32))
}

fn github_event_pr_number(event_path: &str) -> Option<i32> {
    #[derive(serde::Deserialize)]
    struct Event {
        pull_request: Option<PullRequest>,
    }
    #[derive(serde::Deserialize)]
    struct PullRequest {
        number: i64,
    }
    let event: Event = serde_json::from_str(&std::fs::read_to_string(event_path).ok()?).ok()?;
    i32::try_from(event.pull_request?.number).ok().filter(|n| *n >= 1)
}

fn ci_context_from(
    ci_provider: Option<&str>,
    shard_flag: Option<String>,
    env: impl Fn(&str) -> Option<String>,
) -> CiContext {
    let shard = shard_flag.or_else(|| env("GAFFER_SHARD")).and_then(|s| bounded(s, 32));
    let (pr_number, run_id, attempt) = match ci_provider {
        Some("github-actions") => (
            github_pr_number(env("GITHUB_EVENT_PATH"), env("GITHUB_REF")),
            env("GITHUB_RUN_ID"),
            env("GITHUB_RUN_ATTEMPT"),
        ),
        Some("gitlab") => (
            env("CI_MERGE_REQUEST_IID").and_then(|iid| positive_i32(&iid)),
            env("CI_PIPELINE_ID"),
            None,
        ),
        // CIRCLE_PULL_REQUEST is the PR's URL, ending in its number.
        Some("circleci") => (
            env("CIRCLE_PULL_REQUEST").and_then(|url| url.rsplit('/').next().and_then(positive_i32)),
            env("CIRCLE_WORKFLOW_ID"),
            None,
        ),
        _ => (None, None, None),
    };
    CiContext {
        pr_number,
        ci_run_id: run_id.and_then(|id| bounded(id, 128)),
        ci_run_attempt: attempt.and_then(|a| positive_i32(&a)),
        // Set by the Gaffer log action, so only read inside CI.
        ci_job_key: ci_provider.and_then(|_| env("GAFFER_CI_JOB_KEY")).and_then(|key| bounded(key, 128)),
        shard,
    }
}

/// Detect the default branch name for the repository.
/// Tries `git symbolic-ref refs/remotes/origin/HEAD`, then falls back to
/// checking if "main" or "master" branches exist locally.
pub fn detect_default_branch() -> Option<String> {
    // Try git symbolic-ref first (requires `git remote set-head origin --auto` to have run)
    if let Some(branch) = Command::new("git")
        .args(["symbolic-ref", "refs/remotes/origin/HEAD"])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                let refpath = String::from_utf8_lossy(&o.stdout).trim().to_string();
                // Strip "refs/remotes/origin/" prefix
                refpath.strip_prefix("refs/remotes/origin/").map(|s| s.to_string())
            } else {
                None
            }
        })
    {
        return Some(branch);
    }

    // Fallback: check if "main" or "master" exist as local branches
    for candidate in &["main", "master"] {
        let result = Command::new("git")
            .args(["rev-parse", "--verify", &format!("refs/heads/{}", candidate)])
            .output();
        if result.is_ok_and(|o| o.status.success()) {
            return Some(candidate.to_string());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs git in `dir` and only there. A pre-commit hook exports `GIT_DIR` and
    /// friends, and inheriting them once made `git init` here rewrite the real
    /// repo's `core.worktree`.
    fn git(dir: &Path, args: &[&str]) -> String {
        let inherited = std::env::vars().map(|(key, _)| key);
        let mut command = Command::new("git");
        for key in inherited.filter(|key| key.starts_with("GIT_")) {
            command.env_remove(key);
        }
        let out = command
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Ada")
            .env("GIT_AUTHOR_EMAIL", "ada@example.com")
            .env("GIT_COMMITTER_NAME", "Grace")
            .env("GIT_COMMITTER_EMAIL", "grace@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn ci(provider: Option<&str>, vars: &[(&str, &str)]) -> CiContext {
        let vars: std::collections::HashMap<String, String> =
            vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        ci_context_from(provider, None, |name| vars.get(name).cloned())
    }

    fn event_file(dir: &Path, json: &str) -> String {
        let path = dir.join("event.json");
        std::fs::write(&path, json).unwrap();
        path.to_string_lossy().to_string()
    }

    #[test]
    fn github_actions_reads_run_attempt_and_the_event_pr_number() {
        let dir = tempfile::tempdir().unwrap();
        let event = event_file(dir.path(), r#"{"pull_request":{"number":42}}"#);
        let context = ci(
            Some("github-actions"),
            &[
                ("GITHUB_RUN_ID", "9001"),
                ("GITHUB_RUN_ATTEMPT", "2"),
                ("GITHUB_EVENT_PATH", &event),
                // pull_request_target: the ref is the base branch, the payload wins.
                ("GITHUB_REF", "refs/heads/main"),
                ("GAFFER_SHARD", "2/4"),
                ("GAFFER_CI_JOB_KEY", "job-7"),
            ],
        );
        assert_eq!(
            context,
            CiContext {
                pr_number: Some(42),
                ci_run_id: Some("9001".into()),
                ci_run_attempt: Some(2),
                ci_job_key: Some("job-7".into()),
                shard: Some("2/4".into()),
            }
        );
    }

    #[test]
    fn ci_job_key_is_left_out_when_unset_or_empty() {
        assert_eq!(ci(Some("github-actions"), &[("GITHUB_RUN_ID", "9001")]).ci_job_key, None);
        assert_eq!(ci(Some("github-actions"), &[("GAFFER_CI_JOB_KEY", "")]).ci_job_key, None);
    }

    #[test]
    fn github_actions_falls_back_to_the_pull_ref() {
        let vars = [("GITHUB_EVENT_PATH", "/no/such/event.json"), ("GITHUB_REF", "refs/pull/17/merge")];
        assert_eq!(ci(Some("github-actions"), &vars).pr_number, Some(17));
    }

    #[test]
    fn github_actions_push_has_no_pr_number() {
        let dir = tempfile::tempdir().unwrap();
        let event = event_file(dir.path(), r#"{"ref":"refs/heads/main"}"#);
        let vars = [("GITHUB_EVENT_PATH", event.as_str()), ("GITHUB_REF", "refs/heads/main")];
        assert_eq!(ci(Some("github-actions"), &vars).pr_number, None);
    }

    #[test]
    fn github_actions_malformed_values_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let event = event_file(dir.path(), "not json");
        let long_id = "1".repeat(129);
        let context = ci(
            Some("github-actions"),
            &[
                ("GITHUB_RUN_ID", &long_id),
                ("GITHUB_RUN_ATTEMPT", "0"),
                ("GITHUB_EVENT_PATH", &event),
                ("GITHUB_REF", "refs/pull/abc/merge"),
                ("GAFFER_SHARD", "a-shard-name-longer-than-32-chars"),
            ],
        );
        assert_eq!(context, CiContext::default());
        let huge = event_file(dir.path(), r#"{"pull_request":{"number":2147483648}}"#);
        assert_eq!(ci(Some("github-actions"), &[("GITHUB_EVENT_PATH", &huge)]).pr_number, None);
        assert_eq!(ci(Some("github-actions"), &[("GITHUB_RUN_ATTEMPT", "2147483648")]).ci_run_attempt, None);
        assert_eq!(ci(Some("github-actions"), &[("GITHUB_RUN_ID", "")]).ci_run_id, None);
    }

    #[test]
    fn gitlab_reads_pipeline_and_merge_request() {
        let context = ci(Some("gitlab"), &[("CI_PIPELINE_ID", "555"), ("CI_MERGE_REQUEST_IID", "12")]);
        assert_eq!(context.ci_run_id.as_deref(), Some("555"));
        assert_eq!(context.pr_number, Some(12));
        assert_eq!(context.ci_run_attempt, None);
        // Not a merge request pipeline, or a malformed iid.
        assert_eq!(ci(Some("gitlab"), &[("CI_PIPELINE_ID", "555")]).pr_number, None);
        assert_eq!(ci(Some("gitlab"), &[("CI_MERGE_REQUEST_IID", "-3")]).pr_number, None);
    }

    #[test]
    fn circleci_reads_workflow_and_the_pr_url_number() {
        let context = ci(
            Some("circleci"),
            &[
                ("CIRCLE_WORKFLOW_ID", "5a1b0c3e-0000-4000-8000-000000000000"),
                ("CIRCLE_PULL_REQUEST", "https://github.com/acme/app/pull/88"),
            ],
        );
        assert_eq!(context.ci_run_id.as_deref(), Some("5a1b0c3e-0000-4000-8000-000000000000"));
        assert_eq!(context.pr_number, Some(88));
        assert_eq!(ci(Some("circleci"), &[]).pr_number, None);
        let malformed = [("CIRCLE_PULL_REQUEST", "https://github.com/acme/app/pull/")];
        assert_eq!(ci(Some("circleci"), &malformed).pr_number, None);
    }

    #[test]
    fn outside_ci_only_a_hand_set_shard_is_sent() {
        let vars = [("GITHUB_RUN_ID", "9001"), ("CI_PIPELINE_ID", "555"), ("CIRCLE_PULL_REQUEST", "x/pull/1")];
        assert_eq!(ci(None, &vars), CiContext::default());
        // Another recognised provider whose variables we do not map yet.
        assert_eq!(ci(Some("buildkite"), &vars), CiContext::default());
        let flagged = ci_context_from(None, Some("1/3".into()), |_| Some("2/3".into()));
        assert_eq!(flagged, CiContext { shard: Some("1/3".into()), ..CiContext::default() });
    }

    #[test]
    fn reads_the_named_commit_from_a_checkout() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(
            dir.path(),
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "fix: a thing",
                "-m",
                "the body",
            ],
        );
        let sha = git(dir.path(), &["rev-parse", "HEAD"]);

        let commit = read_commit_metadata(&sha, dir.path()).unwrap();

        assert_eq!(commit.author_name, "Ada");
        assert_eq!(commit.committer_name, "Grace");
        assert!(!commit.author_date.is_empty());
        assert!(!commit.committer_date.is_empty());
        assert_eq!(commit.message, "fix: a thing\nthe body");
    }

    #[test]
    fn outside_a_checkout_there_is_nothing_to_read() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_commit_metadata("abc123", dir.path()), None);
    }

    #[test]
    fn a_commit_the_checkout_lacks_reads_as_nothing() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "first"]);
        assert_eq!(
            read_commit_metadata(&"a".repeat(40), dir.path()),
            None
        );
    }

    #[test]
    fn a_sha_that_is_not_hex_never_reaches_git() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "first"]);
        let target = dir.path().join("written");
        let flag = format!("--output={}", target.display());

        assert_eq!(read_commit_metadata(&flag, dir.path()), None);
        assert_eq!(read_commit_metadata("HEAD", dir.path()), None);
        assert_eq!(read_commit_metadata("", dir.path()), None);
        assert!(!target.exists());
    }
}
