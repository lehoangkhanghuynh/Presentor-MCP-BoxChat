use std::{
    env,
    path::Path,
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

const GITHUB_API: &str = "https://api.github.com";
const GITHUB_API_VERSION: &str = "2026-03-10";
static HOOKS_PATH_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// GitHub adapter for approved task branch pushes and draft pull requests.
/// The token is held only by the orchestrator and is never passed to Codex.
pub struct GitHubAdapter {
    client: Client,
    token: String,
}

impl GitHubAdapter {
    pub fn from_env() -> Result<Option<Self>, GitHubError> {
        let Ok(token) = env::var("GITHUB_TOKEN") else {
            return Ok(None);
        };
        if token.trim().is_empty() {
            return Ok(None);
        }

        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "x-github-api-version",
            header::HeaderValue::from_static(GITHUB_API_VERSION),
        );
        let mut authorization = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| GitHubError::InvalidToken)?;
        authorization.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, authorization);
        let client = Client::builder()
            .default_headers(headers)
            .user_agent("Presentor-MCP-BoxChat")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| GitHubError::ClientUnavailable)?;
        Ok(Some(Self { client, token }))
    }

    pub async fn push_and_open_pull_request(
        &self,
        request: &ApprovedPush,
    ) -> Result<String, GitHubError> {
        let (owner, repository) = parse_repository_id(&request.repository_id)?;
        validate_sha(&request.head_sha)?;
        validate_sha(&request.base_sha)?;
        validate_branch(&request.branch)?;

        let worktree = tokio::fs::canonicalize(&request.worktree)
            .await
            .map_err(|_| GitHubError::WorkspaceUnavailable)?;
        if !worktree.is_dir() {
            return Err(GitHubError::WorkspaceUnavailable);
        }
        let api_repo = format!("{owner}/{repository}");
        let repository_info: RepositoryInfo = self
            .client
            .get(format!("{GITHUB_API}/repos/{api_repo}"))
            .send()
            .await
            .map_err(|_| GitHubError::NetworkUnavailable)?
            .error_for_status()
            .map_err(|_| GitHubError::RepositoryUnavailable)?
            .json()
            .await
            .map_err(|_| GitHubError::InvalidResponse)?;

        verify_worktree(
            &worktree,
            &request.repository_id,
            &request.branch,
            &request.head_sha,
            &request.base_sha,
        )
        .await?;
        push_branch(&worktree, &request.branch, &request.head_sha, &self.token).await?;

        let response = self
            .client
            .post(format!("{GITHUB_API}/repos/{api_repo}/pulls"))
            .json(&CreatePullRequest {
                title: &request.title,
                body: &request.body,
                head: &request.branch,
                base: &repository_info.default_branch,
                draft: true,
            })
            .send()
            .await
            .map_err(|_| GitHubError::NetworkUnavailable)?;
        if response.status().is_success() {
            let pull_request: PullRequest = response
                .json()
                .await
                .map_err(|_| GitHubError::InvalidResponse)?;
            return Ok(pull_request.html_url);
        }
        if response.status() == StatusCode::UNPROCESSABLE_ENTITY
            && let Some(url) = self
                .find_existing_pull_request(
                    &api_repo,
                    owner,
                    &request.branch,
                    &repository_info.default_branch,
                )
                .await?
        {
            return Ok(url);
        }
        Err(GitHubError::PullRequestCreationFailed)
    }

    async fn find_existing_pull_request(
        &self,
        api_repo: &str,
        owner: &str,
        branch: &str,
        base: &str,
    ) -> Result<Option<String>, GitHubError> {
        let pull_requests: Vec<PullRequest> = self
            .client
            .get(format!("{GITHUB_API}/repos/{api_repo}/pulls"))
            .query(&[
                ("state", "open"),
                ("head", &format!("{owner}:{branch}")),
                ("base", base),
                ("per_page", "10"),
            ])
            .send()
            .await
            .map_err(|_| GitHubError::NetworkUnavailable)?
            .error_for_status()
            .map_err(|_| GitHubError::PullRequestLookupFailed)?
            .json()
            .await
            .map_err(|_| GitHubError::InvalidResponse)?;
        Ok(pull_requests
            .into_iter()
            .next()
            .map(|pull_request| pull_request.html_url))
    }
}

pub struct ApprovedPush {
    pub repository_id: String,
    pub worktree: std::path::PathBuf,
    pub branch: String,
    pub head_sha: String,
    pub base_sha: String,
    pub title: String,
    pub body: String,
}

#[derive(Deserialize)]
struct RepositoryInfo {
    default_branch: String,
}

#[derive(Serialize)]
struct CreatePullRequest<'a> {
    title: &'a str,
    body: &'a str,
    head: &'a str,
    base: &'a str,
    draft: bool,
}

#[derive(Deserialize)]
struct PullRequest {
    html_url: String,
}

async fn verify_worktree(
    worktree: &Path,
    repository_id: &str,
    branch: &str,
    expected_head: &str,
    expected_base: &str,
) -> Result<(), GitHubError> {
    let remote = git_output(worktree, &["remote", "get-url", "origin"]).await?;
    let push_remote = git_output(worktree, &["remote", "get-url", "--push", "origin"]).await?;
    let expected_https = format!("https://github.com/{repository_id}");
    let remote_matches = |value: &str| {
        let value = value.trim();
        value == expected_https || value == format!("{expected_https}.git")
    };
    if !remote_matches(&remote) || !remote_matches(&push_remote) {
        return Err(GitHubError::RepositoryMismatch);
    }

    let current_branch = git_output(worktree, &["branch", "--show-current"]).await?;
    if current_branch.trim() != branch {
        return Err(GitHubError::BranchMismatch);
    }
    let head = git_output(worktree, &["rev-parse", "HEAD"]).await?;
    if head.trim() != expected_head {
        return Err(GitHubError::CommitChanged);
    }
    let base = git_output(worktree, &["rev-parse", "HEAD^"]).await?;
    if base.trim() != expected_base {
        return Err(GitHubError::CommitChanged);
    }
    let status = git_output(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    )
    .await?;
    if !status.trim().is_empty() {
        return Err(GitHubError::WorktreeNotClean);
    }
    Ok(())
}

async fn push_branch(
    worktree: &Path,
    branch: &str,
    head_sha: &str,
    token: &str,
) -> Result<(), GitHubError> {
    let executable = env::current_exe().map_err(|_| GitHubError::GitUnavailable)?;
    let askpass = format!("\"{}\"", executable.display());
    let hooks_path = env::temp_dir().join(format!(
        "presentor-git-hooks-{}-{}",
        std::process::id(),
        HOOKS_PATH_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    tokio::fs::create_dir(&hooks_path)
        .await
        .map_err(|_| GitHubError::GitUnavailable)?;
    let mut command = Command::new("git");
    command
        .env_clear()
        .args([
            "-c",
            "credential.helper=",
            "-c",
            "http.extraheader=",
            "-c",
            "http.sslVerify=true",
            "-c",
            "push.followTags=false",
            "-c",
            "push.recurseSubmodules=no",
        ])
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks_path.display()))
        .args(["-c", "core.fsmonitor=false"])
        .args(["push", "--no-verify", "--porcelain", "origin"])
        .arg(format!("{head_sha}:refs/heads/{branch}"))
        .current_dir(worktree)
        .env("GIT_ASKPASS", askpass)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("PRESENTOR_GIT_ASKPASS", "1")
        .env("GITHUB_TOKEN", token)
        .stdin(Stdio::null());
    apply_git_environment(&mut command);
    command.env("GITHUB_TOKEN", token);
    let output = match command.output().await {
        Ok(output) => output,
        Err(_) => {
            let _ = tokio::fs::remove_dir(&hooks_path).await;
            return Err(GitHubError::GitUnavailable);
        }
    };
    let _ = tokio::fs::remove_dir(&hooks_path).await;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitHubError::PushFailed)
    }
}

async fn git_output(worktree: &Path, args: &[&str]) -> Result<String, GitHubError> {
    let mut command = Command::new("git");
    command
        .env_clear()
        .args(["-c", "core.fsmonitor=false"])
        .current_dir(worktree)
        .args(args)
        .stdin(Stdio::null());
    apply_git_environment(&mut command);
    let output = command
        .output()
        .await
        .map_err(|_| GitHubError::GitUnavailable)?;
    if !output.status.success() {
        return Err(GitHubError::GitInspectionFailed);
    }
    String::from_utf8(output.stdout).map_err(|_| GitHubError::GitInspectionFailed)
}

fn apply_git_environment(command: &mut Command) {
    for name in [
        "PATH",
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "HOME",
        "LANG",
    ] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
}

pub fn askpass_response(prompt: &str, token: &str) -> String {
    let prompt = prompt.to_ascii_lowercase();
    if prompt.contains("username") {
        "x-access-token".to_owned()
    } else if prompt.contains("password") {
        token.to_owned()
    } else {
        String::new()
    }
}

fn parse_repository_id(repository_id: &str) -> Result<(&str, &str), GitHubError> {
    let Some((owner, repository)) = repository_id.split_once('/') else {
        return Err(GitHubError::InvalidRepository);
    };
    if owner.is_empty()
        || repository.is_empty()
        || repository.contains('/')
        || ![owner, repository].into_iter().all(|part| {
            part.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
                && !part.starts_with('.')
                && !part.ends_with('.')
        })
    {
        return Err(GitHubError::InvalidRepository);
    }
    Ok((owner, repository))
}

fn validate_sha(sha: &str) -> Result<(), GitHubError> {
    if (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(GitHubError::InvalidCommit)
    }
}

fn validate_branch(branch: &str) -> Result<(), GitHubError> {
    if branch.starts_with("agent/")
        && branch.len() <= 200
        && branch
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.'))
        && !branch.contains("..")
    {
        Ok(())
    } else {
        Err(GitHubError::InvalidBranch)
    }
}

#[derive(Debug)]
pub enum GitHubError {
    InvalidToken,
    ClientUnavailable,
    NetworkUnavailable,
    InvalidResponse,
    RepositoryUnavailable,
    InvalidRepository,
    RepositoryMismatch,
    WorkspaceUnavailable,
    GitUnavailable,
    GitInspectionFailed,
    BranchMismatch,
    CommitChanged,
    WorktreeNotClean,
    InvalidCommit,
    InvalidBranch,
    PushFailed,
    PullRequestCreationFailed,
    PullRequestLookupFailed,
}

impl std::fmt::Display for GitHubError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidToken => "GITHUB_TOKEN must be a valid non-empty token",
            Self::ClientUnavailable => "GitHub HTTP client could not be initialized",
            Self::NetworkUnavailable => "GitHub API request failed",
            Self::InvalidResponse => "GitHub API returned an invalid response",
            Self::RepositoryUnavailable => "GitHub repository is unavailable to this token",
            Self::InvalidRepository => "repository ID must use owner/repository format",
            Self::RepositoryMismatch => {
                "task worktree origin does not match the approved repository"
            }
            Self::WorkspaceUnavailable => "task worktree is unavailable",
            Self::GitUnavailable => "Git executable is unavailable",
            Self::GitInspectionFailed => "task worktree could not be verified",
            Self::BranchMismatch => "task branch does not match the approved branch",
            Self::CommitChanged => "task commit changed after push approval was requested",
            Self::WorktreeNotClean => "task worktree contains uncommitted or untracked files",
            Self::InvalidCommit => "commit ID is invalid",
            Self::InvalidBranch => "task branch name is invalid",
            Self::PushFailed => "GitHub rejected the task branch push",
            Self::PullRequestCreationFailed => "GitHub could not create the pull request",
            Self::PullRequestLookupFailed => "GitHub could not find the existing pull request",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for GitHubError {}
