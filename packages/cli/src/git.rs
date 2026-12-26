//! Git metadata detection — branch name and commit SHA.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, PoisonError};

use gaffer_core::types::CiContext;
use gaffer_core::upload::CommitMetadata;

/// `git`, without the variables that name a repository: inside a git hook they point at
/// the hook's repo, not at the directory git runs in. `GIT_CONFIG_*` stays, since CI
/// passes `safe.directory` through it.
fn git() -> Command {
    let mut command = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        command.env_remove(key);
    }
    command
}

/// Detect the current git branch. CI env vars take priority.
pub fn detect_branch() -> Option<String> {
    branch_from(|name| std::env::var(name).ok())
}

fn branch_from(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    // GitHub Actions
    if let Some(ref_name) = env("GITHUB_HEAD_REF") {
        if !ref_name.is_empty() {
            return Some(ref_name);
        }
    }
    // A tag push: GITHUB_REF_NAME is the tag and the checkout is detached, so there is no branch.
    if env("GITHUB_REF_TYPE").as_deref() == Some("tag") {
        return None;
    }
    if let Some(ref_name) = env("GITHUB_REF_NAME") {
        if !ref_name.is_empty() {
            return Some(ref_name);
        }
    }

    // GitLab CI: merge request pipelines leave CI_COMMIT_BRANCH unset and check out a detached HEAD.
    if let Some(branch) = env("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME") {
        if !branch.is_empty() {
            return Some(branch);
        }
    }
    if let Some(branch) = env("CI_COMMIT_BRANCH") {
        if !branch.is_empty() {
            return Some(branch);
        }
    }

    // Fallback to local git
    git()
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
    commit_from(|name| std::env::var(name).ok())
}

fn commit_from(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    if let Some(sha) = env("GITHUB_SHA") {
        if !sha.is_empty() {
            return Some(sha);
        }
    }

    if let Some(sha) = env("CI_COMMIT_SHA") {
        if !sha.is_empty() {
            return Some(sha);
        }
    }

    git()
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
    let output = git()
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
    let output = git()
        .args(["-c", "log.showSignature=false", "log", "-1"])
        .arg(format!("--format={}", CommitMetadata::GIT_LOG_FORMAT))
        .arg(sha)
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    CommitMetadata::from_git_log(&String::from_utf8_lossy(&output.stdout))
}

/// The git toplevel holding `project_root`, else `project_root` itself.
pub fn repo_root(project_root: &Path) -> PathBuf {
    git()
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .unwrap_or_else(|| project_root.to_path_buf())
}

/// The local run store (GAF-1058). With `--data-dir`, `<project_root>/.gaffer/data.db`. In a git
/// checkout, `<git common dir>/gaffer/data.db`, one file for every worktree and subdirectory.
/// Elsewhere, `<project_root>/.gaffer/data.db`.
pub fn store_path(project_root: &Path, data_dir_given: bool) -> PathBuf {
    let common_dir = (!data_dir_given).then(|| git_common_dir(project_root)).flatten();
    match common_dir {
        Some(dir) => dir.join("gaffer").join("data.db"),
        None => project_root.join(".gaffer").join("data.db"),
    }
}

/// Where the token of the repository holding `dir` is saved (GAF-1059): next to its run store, so
/// every worktree has it and git never commits it. `None` outside git.
pub fn link_path(dir: &Path) -> Option<PathBuf> {
    Some(git_common_dir(dir)?.join("gaffer").join("config.toml"))
}

/// The files changed against `base`, else the default branch (`origin/HEAD`, else
/// `origin/main`, else `main`): the working tree against the merge-base of the base and
/// HEAD, plus untracked files, relative to `project_root` and only those under it.
/// Returns the ref, and the files or why the base can't be used.
pub fn changed_files(project_root: &Path, base: Option<&str>) -> (String, Result<Vec<String>, String>) {
    changed_files_with(project_root, base, Command::output)
}

/// Runs a command to its end, as `Command::output` does.
pub type Run = fn(&mut Command) -> std::io::Result<Output>;

/// [`changed_files`], with each git command run by `run`.
pub fn changed_files_with(project_root: &Path, base: Option<&str>, run: Run) -> (String, Result<Vec<String>, String>) {
    let base = match base {
        Some(base) => base.to_string(),
        None => ["origin/HEAD", "origin/main"]
            .into_iter()
            .find(|r| commit_of(project_root, r, run).is_some())
            .unwrap_or("main")
            .to_string(),
    };
    let files = diff_against(project_root, &base, run);
    (base, files)
}

fn diff_against(dir: &Path, base: &str, run: Run) -> Result<Vec<String>, String> {
    if git_stdout(dir, &["rev-parse", "--is-inside-work-tree"], run).is_none() {
        return Err(format!("{} is not a git checkout", dir.display()));
    }
    let shallow_hint = || {
        let shallow = git_stdout(dir, &["rev-parse", "--is-shallow-repository"], run).is_some_and(|s| s.trim() == "true");
        if shallow { "; this is a shallow clone: run `git fetch --unshallow` or fetch with a deeper `fetch-depth`" } else { "" }
    };
    let commit = commit_of(dir, base, run).ok_or_else(|| format!("{base} does not resolve to a commit{}", shallow_hint()))?;
    let merge_base = git_stdout(dir, &["merge-base", &commit, "HEAD"], run)
        .ok_or_else(|| format!("{base} and HEAD have no merge-base{}", shallow_hint()))?;
    // `--no-renames` lists a renamed file's old path too, so its deletion is seen.
    let diff = git_stdout(dir, &["diff", "--name-only", "--no-renames", "--relative", "-z", merge_base.trim()], run)
        .ok_or_else(|| format!("git diff against {base} failed"))?;
    let untracked = git_stdout(dir, &["ls-files", "--others", "--exclude-standard", "-z"], run)
        .ok_or_else(|| "git ls-files failed".to_string())?;
    let mut files: Vec<String> = diff.split('\0').chain(untracked.split('\0')).filter(|f| !f.is_empty()).map(str::to_string).collect();
    let untracked: Vec<&str> = untracked.split('\0').collect();
    let generated: Vec<String> = files.iter().filter(|f| untracked.contains(&f.as_str()) && is_generated(f, &files)).cloned().collect();
    files.retain(|f| !generated.contains(f));
    files.sort();
    files.dedup();
    Ok(files)
}

/// Lockfiles and the manifest whose change writes them.
const LOCKFILE_MANIFESTS: &[(&str, &str)] = &[
    ("Cargo.lock", "Cargo.toml"), ("pnpm-lock.yaml", "package.json"), ("package-lock.json", "package.json"),
    ("yarn.lock", "package.json"), ("bun.lock", "package.json"), ("bun.lockb", "package.json"),
    ("go.sum", "go.mod"), ("poetry.lock", "pyproject.toml"), ("uv.lock", "pyproject.toml"),
];

/// An untracked file that is never a reason to run tests: a report a test run wrote, a new
/// `.gitignore`, or a lockfile the tools wrote (`cargo test` in a crate outside the
/// workspace writes its own `Cargo.lock`) beside a manifest that is not among `changed`.
fn is_generated(file: &str, changed: &[String]) -> bool {
    let (dir, name) = file.rsplit_once('/').map_or(("", file), |(d, n)| (d, n));
    let manifest = |m: &str| if dir.is_empty() { m.to_string() } else { format!("{dir}/{m}") };
    crate::discovery::is_report_path(file)
        || name == ".gitignore"
        || LOCKFILE_MANIFESTS.iter().any(|(lock, m)| *lock == name && !changed.contains(&manifest(m)))
}

/// The commit `rev` names in `dir`. A `rev` starting with `-` would reach git as an option.
fn commit_of(dir: &Path, rev: &str, run: Run) -> Option<String> {
    if rev.starts_with('-') {
        return None;
    }
    git_stdout(dir, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")], run).map(|s| s.trim().to_string())
}

/// Stdout of `git <args>` run in `dir`, `None` on failure.
fn git_stdout(dir: &Path, args: &[&str], run: Run) -> Option<String> {
    let output = run(git().arg("-C").arg(dir).args(args)).ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The nearest folder at or above `dir` that holds a `.git`, else `dir`: `repo_root` without a
/// git process, for what runs before the tests start.
pub fn checkout_top(dir: &Path) -> &Path {
    let is_top = |d: &&Path| d.join(".git").is_file() || d.join(".git/HEAD").exists();
    dir.ancestors().find(is_top).unwrap_or(dir)
}

/// Asked once per checkout: a run needs it for the link and for the store, before the tests start.
fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    static KNOWN: Mutex<BTreeMap<PathBuf, Option<PathBuf>>> = Mutex::new(BTreeMap::new());
    let top = checkout_top(dir);
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    known.entry(top.to_path_buf()).or_insert_with(|| read_git_common_dir(top)).clone()
}

fn read_git_common_dir(dir: &Path) -> Option<PathBuf> {
    let output = git()
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    // Relative (".git") from the main checkout, absolute from a linked worktree.
    let common = dir.join(String::from_utf8_lossy(&output.stdout).trim());
    Some(common.canonicalize().unwrap_or(common))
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

/// GitHub events whose `GITHUB_SHA` is the code under test; on others it is the default branch's head.
const GITHUB_EVENTS_ON_CHECKED_OUT_CODE: [&str; 6] =
    ["push", "pull_request", "pull_request_target", "merge_group", "schedule", "workflow_dispatch"];

/// Commit and branch for `gaffer upload`. Each flag wins on its own; in CI a missing one
/// is detected, and outside CI, or on a GitHub event not about the checked-out code, only
/// the flags are sent. On a GitHub pull request run the commit is the PR's head, where
/// GitHub posts statuses: `GITHUB_SHA` is the merge commit. A detected branch the ingest
/// API would reject for length is dropped.
pub fn upload_commit_and_branch(
    ci_provider: Option<&str>,
    commit: Option<String>,
    branch: Option<String>,
) -> (Option<String>, Option<String>) {
    upload_commit_and_branch_from(ci_provider, commit, branch, |name| std::env::var(name).ok())
}

fn upload_commit_and_branch_from(
    ci_provider: Option<&str>,
    commit: Option<String>,
    branch: Option<String>,
    env: impl Fn(&str) -> Option<String>,
) -> (Option<String>, Option<String>) {
    let github_event_untested = ci_provider == Some("github-actions")
        && !env("GITHUB_EVENT_NAME").is_some_and(|name| GITHUB_EVENTS_ON_CHECKED_OUT_CODE.contains(&name.as_str()));
    if ci_provider.is_none() || github_event_untested {
        return (commit, branch);
    }
    let commit = commit
        .or_else(|| {
            let path = env("GITHUB_EVENT_PATH").filter(|_| ci_provider == Some("github-actions"))?;
            github_event_pull_request(&path)?.head?.sha.filter(|sha| !sha.is_empty() && sha.chars().all(|c| c.is_ascii_hexdigit()))
        })
        .or_else(|| commit_from(&env));
    (commit, branch.or_else(|| branch_from(&env).and_then(|b| bounded(b, 256))))
}

#[derive(serde::Deserialize)]
struct GithubPullRequest {
    number: i64,
    head: Option<GithubPullRequestHead>,
}

#[derive(serde::Deserialize)]
struct GithubPullRequestHead {
    sha: Option<String>,
}

/// `pull_request` from the GitHub Actions event payload; None on other events or an unreadable payload.
fn github_event_pull_request(event_path: &str) -> Option<GithubPullRequest> {
    #[derive(serde::Deserialize)]
    struct Event {
        pull_request: Option<GithubPullRequest>,
    }
    let event: Event = serde_json::from_str(&std::fs::read_to_string(event_path).ok()?).ok()?;
    event.pull_request
}

fn github_event_pr_number(event_path: &str) -> Option<i32> {
    i32::try_from(github_event_pull_request(event_path)?.number).ok().filter(|n| *n >= 1)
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
    if let Some(branch) = git()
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
        let result = git()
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

    #[test]
    fn every_worktree_and_subdirectory_of_a_repo_shares_one_store() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir_all(main.join("packages/cli")).unwrap();
        git(&main, &["init", "-q"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&main, &["worktree", "add", "-q", "../wt"]);
        let wt = dir.path().join("wt");

        let shared = main.join(".git").canonicalize().unwrap().join("gaffer").join("data.db");
        assert_eq!(store_path(&main, false), shared);
        assert_eq!(store_path(&main.join("packages/cli"), false), shared);
        assert_eq!(store_path(&wt, false), shared);
    }

    #[test]
    fn data_dir_and_a_dir_outside_git_keep_the_store_in_the_project_root() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        assert_eq!(store_path(repo.path(), true), repo.path().join(".gaffer/data.db"));

        let plain = tempfile::tempdir().unwrap();
        assert_eq!(store_path(plain.path(), false), plain.path().join(".gaffer/data.db"));
    }

    fn write(dir: &Path, file: &str, text: &str) {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A repo on `main` with `app/a.ts`, `app/b.ts` and `lib/c.ts` committed.
    fn repo_on_main(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["-c", "init.defaultBranch=main", "init", "-q"]);
        for f in ["app/a.ts", "app/b.ts", "lib/c.ts"] {
            write(dir, f, "1\n");
        }
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "first"]);
    }

    #[test]
    fn a_base_gives_committed_uncommitted_and_untracked_changes_under_the_project_root() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        repo_on_main(repo);
        git(repo, &["checkout", "-q", "-b", "feature"]);
        write(repo, "app/a.ts", "2\n");
        write(repo, "lib/c.ts", "2\n");
        git(repo, &["commit", "-q", "-am", "committed"]);
        write(repo, "app/b.ts", "2\n");
        write(repo, "app/new.ts", "1\n");
        write(repo, "app/ignored.log", "1\n");
        write(repo, ".gitignore", "*.log\n");

        let (base, files) = changed_files(repo, Some("main"));
        assert_eq!(base, "main");
        assert_eq!(files.unwrap(), ["app/a.ts", "app/b.ts", "app/new.ts", "lib/c.ts"]);
        let (_, files) = changed_files(&repo.join("app"), Some("main"));
        assert_eq!(files.unwrap(), ["a.ts", "b.ts", "new.ts"]);
    }

    /// GAF-1102 AC6: a new `.gitignore`, or a lockfile written beside an unchanged manifest, changes nothing.
    #[test]
    fn untracked_gitignore_and_lockfiles_beside_an_unchanged_manifest_are_not_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        write(repo, "tools/xtask/Cargo.toml", "[package]\n");
        write(repo, "web/package.json", "{}\n");
        repo_on_main(repo);
        write(repo, "tools/xtask/Cargo.lock", "x\n");
        write(repo, "tools/.gitignore", "target\n");
        write(repo, "web/package.json", "{\"a\":1}\n");
        write(repo, "web/pnpm-lock.yaml", "x\n");
        write(repo, "new/Cargo.toml", "[package]\n");
        write(repo, "new/Cargo.lock", "x\n");

        let (_, files) = changed_files(repo, Some("main"));
        assert_eq!(files.unwrap(), ["new/Cargo.lock", "new/Cargo.toml", "web/package.json", "web/pnpm-lock.yaml"]);
    }

    #[test]
    fn without_a_base_the_default_branch_is_origin_head_else_main() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = dir.path().join("upstream");
        repo_on_main(&upstream);
        git(dir.path(), &["clone", "-q", "upstream", "clone"]);
        let clone = dir.path().join("clone");
        git(&clone, &["checkout", "-q", "-b", "feature"]);
        write(&clone, "lib/c.ts", "2\n");
        let (base, files) = changed_files(&clone, None);
        assert_eq!((base.as_str(), files.unwrap()), ("origin/HEAD", vec!["lib/c.ts".to_string()]));

        git(&upstream, &["checkout", "-q", "-b", "feature"]);
        write(&upstream, "app/a.ts", "2\n");
        let (base, files) = changed_files(&upstream, None);
        assert_eq!((base.as_str(), files.unwrap()), ("main", vec!["app/a.ts".to_string()]));
    }

    #[test]
    fn a_missing_ref_or_a_dir_outside_git_says_why_the_base_cannot_be_used() {
        let dir = tempfile::tempdir().unwrap();
        repo_on_main(dir.path());
        let (base, files) = changed_files(dir.path(), Some("nope"));
        assert_eq!((base.as_str(), files.unwrap_err()), ("nope", "nope does not resolve to a commit".to_string()));
        assert!(changed_files(dir.path(), Some("--output=x")).1.is_err());

        let plain = tempfile::tempdir().unwrap();
        let (base, files) = changed_files(plain.path(), None);
        assert_eq!(base, "main");
        assert!(files.unwrap_err().ends_with("is not a git checkout"));
    }

    #[test]
    fn a_shallow_clone_without_the_merge_base_suggests_unshallowing() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = dir.path().join("upstream");
        repo_on_main(&upstream);
        git(&upstream, &["checkout", "-q", "-b", "feature"]);
        write(&upstream, "app/a.ts", "2\n");
        git(&upstream, &["commit", "-q", "-am", "second"]);
        let url = format!("file://{}", upstream.display());
        git(dir.path(), &["clone", "-q", "--depth", "1", "--branch", "feature", &url, "clone"]);
        let clone = dir.path().join("clone");
        git(&clone, &["fetch", "-q", "--depth", "1", "origin", "main:refs/remotes/origin/main"]);

        let (_, files) = changed_files(&clone, Some("origin/main"));
        let why = files.unwrap_err();
        assert!(why.starts_with("origin/main and HEAD have no merge-base"), "{why}");
        assert!(why.contains("git fetch --unshallow"), "{why}");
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

    const MERGE_SHA: &str = "1111111111111111111111111111111111111111";
    const HEAD_SHA: &str = "2222222222222222222222222222222222222222";

    fn upload_ref(
        provider: Option<&str>,
        commit: Option<&str>,
        branch: Option<&str>,
        vars: &[(&str, &str)],
    ) -> (Option<String>, Option<String>) {
        let vars: std::collections::HashMap<String, String> =
            vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        upload_commit_and_branch_from(provider, commit.map(Into::into), branch.map(Into::into), |name| {
            vars.get(name).cloned()
        })
    }

    #[test]
    fn upload_on_a_pull_request_sends_the_head_commit_and_branch() {
        let dir = tempfile::tempdir().unwrap();
        let event = event_file(dir.path(), &format!(r#"{{"pull_request":{{"number":7,"head":{{"sha":"{HEAD_SHA}"}}}}}}"#));
        let vars = [
            ("GITHUB_EVENT_NAME", "pull_request"),
            ("GITHUB_EVENT_PATH", event.as_str()),
            ("GITHUB_SHA", MERGE_SHA),
            ("GITHUB_HEAD_REF", "feature/x"),
            ("GITHUB_REF_NAME", "7/merge"),
        ];
        let (commit, branch) = upload_ref(Some("github-actions"), None, None, &vars);
        assert_eq!(commit.as_deref(), Some(HEAD_SHA));
        assert_eq!(branch.as_deref(), Some("feature/x"));
    }

    #[test]
    fn upload_on_a_push_sends_the_pushed_commit_and_branch() {
        let dir = tempfile::tempdir().unwrap();
        let event = event_file(dir.path(), r#"{"ref":"refs/heads/main"}"#);
        let vars = [
            ("GITHUB_EVENT_NAME", "push"),
            ("GITHUB_EVENT_PATH", event.as_str()),
            ("GITHUB_SHA", MERGE_SHA),
            ("GITHUB_REF_NAME", "main"),
        ];
        let (commit, branch) = upload_ref(Some("github-actions"), None, None, &vars);
        assert_eq!(commit.as_deref(), Some(MERGE_SHA));
        assert_eq!(branch.as_deref(), Some("main"));
    }

    #[test]
    fn upload_on_an_event_not_about_the_checked_out_code_sends_only_the_flags() {
        let on_main = [("GITHUB_SHA", MERGE_SHA), ("GITHUB_REF_NAME", "main")];
        let workflow_run = [on_main[0], on_main[1], ("GITHUB_EVENT_NAME", "workflow_run")];
        assert_eq!(upload_ref(Some("github-actions"), None, None, &workflow_run), (None, None));
        assert_eq!(
            upload_ref(Some("github-actions"), Some("abc"), Some("feat"), &workflow_run),
            (Some("abc".into()), Some("feat".into()))
        );
        assert_eq!(upload_ref(Some("github-actions"), None, None, &on_main), (None, None));
        let empty = [on_main[0], on_main[1], ("GITHUB_EVENT_NAME", "")];
        assert_eq!(upload_ref(Some("github-actions"), None, None, &empty), (None, None));
    }

    #[test]
    fn upload_drops_an_over_long_detected_branch_but_keeps_a_flag() {
        let long = "b".repeat(257);
        let vars = [("GITHUB_EVENT_NAME", "push"), ("GITHUB_SHA", MERGE_SHA), ("GITHUB_REF_NAME", long.as_str())];
        assert_eq!(upload_ref(Some("github-actions"), None, None, &vars), (Some(MERGE_SHA.into()), None));
        assert_eq!(upload_ref(Some("github-actions"), None, Some(&long), &vars).1, Some(long.clone()));
    }

    #[test]
    fn upload_flags_win_over_detection_each_on_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let event = event_file(dir.path(), &format!(r#"{{"pull_request":{{"number":7,"head":{{"sha":"{HEAD_SHA}"}}}}}}"#));
        let vars = [
            ("GITHUB_EVENT_NAME", "pull_request"),
            ("GITHUB_EVENT_PATH", event.as_str()),
            ("GITHUB_SHA", MERGE_SHA),
            ("GITHUB_HEAD_REF", "feature/x"),
        ];
        let (commit, branch) = upload_ref(Some("github-actions"), Some("abc123"), None, &vars);
        assert_eq!((commit.as_deref(), branch.as_deref()), (Some("abc123"), Some("feature/x")));
        let (commit, branch) = upload_ref(Some("github-actions"), None, Some("release"), &vars);
        assert_eq!((commit.as_deref(), branch.as_deref()), (Some(HEAD_SHA), Some("release")));
    }

    fn branch(vars: &[(&str, &str)]) -> Option<String> {
        let vars: std::collections::HashMap<String, String> =
            vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        branch_from(|name| vars.get(name).cloned())
    }

    #[test]
    fn gitlab_merge_request_pipeline_records_the_source_branch() {
        assert_eq!(branch(&[("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME", "feature/x")]).as_deref(), Some("feature/x"));
        let both = [("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME", "feature/x"), ("CI_COMMIT_BRANCH", "main")];
        assert_eq!(branch(&both).as_deref(), Some("feature/x"));
        assert_eq!(branch(&[("CI_COMMIT_BRANCH", "main")]).as_deref(), Some("main"));
    }

    #[test]
    fn github_tag_push_records_no_branch() {
        assert_eq!(branch(&[("GITHUB_REF_NAME", "v1.2.3"), ("GITHUB_REF_TYPE", "tag")]), None);
        assert_eq!(branch(&[("GITHUB_REF_NAME", "main"), ("GITHUB_REF_TYPE", "branch")]).as_deref(), Some("main"));
        assert_eq!(branch(&[("GITHUB_REF_NAME", "main")]).as_deref(), Some("main"));
    }

    #[test]
    fn upload_on_a_tag_push_sends_the_commit_and_no_branch() {
        let vars = [
            ("GITHUB_EVENT_NAME", "push"),
            ("GITHUB_SHA", MERGE_SHA),
            ("GITHUB_HEAD_REF", ""),
            ("GITHUB_REF_NAME", "v1.2.3"),
            ("GITHUB_REF_TYPE", "tag"),
        ];
        assert_eq!(upload_ref(Some("github-actions"), None, None, &vars), (Some(MERGE_SHA.into()), None));
        assert_eq!(upload_ref(Some("github-actions"), None, Some("release"), &vars).1.as_deref(), Some("release"));
    }

    #[test]
    fn upload_outside_ci_sends_only_the_flags() {
        let vars = [("GITHUB_SHA", MERGE_SHA), ("GITHUB_REF_NAME", "main")];
        assert_eq!(upload_ref(None, None, None, &vars), (None, None));
        assert_eq!(upload_ref(None, Some("abc"), None, &vars), (Some("abc".into()), None));
    }

    #[test]
    fn upload_falls_back_to_github_sha_when_the_payload_has_no_usable_head() {
        let dir = tempfile::tempdir().unwrap();
        let malformed = event_file(dir.path(), "not json");
        let not_hex = dir.path().join("not-hex.json");
        std::fs::write(&not_hex, r#"{"pull_request":{"number":7,"head":{"sha":"--output=x"}}}"#).unwrap();
        let no_head = dir.path().join("no-head.json");
        std::fs::write(&no_head, r#"{"pull_request":{"number":7}}"#).unwrap();
        for path in [malformed.as_str(), "/no/such/event.json", &not_hex.to_string_lossy(), &no_head.to_string_lossy()] {
            let vars = [
                ("GITHUB_EVENT_NAME", "pull_request"),
                ("GITHUB_EVENT_PATH", path),
                ("GITHUB_SHA", MERGE_SHA),
                ("GITHUB_HEAD_REF", "feature/x"),
            ];
            let (commit, branch) = upload_ref(Some("github-actions"), None, None, &vars);
            assert_eq!(commit.as_deref(), Some(MERGE_SHA), "{path}");
            assert_eq!(branch.as_deref(), Some("feature/x"), "{path}");
        }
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
