use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{TimeZone, Utc};
use git2::{Cred, FetchOptions, RemoteCallbacks, Repository};
use reqwest::Client;
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::config::ServiceConfig;
use crate::error::GitError;
use crate::model::{
    ChangelogData, Commit, GitHost, GitInput, GitRepo, InputName, Owner, RepoName, UpdateStatus,
};

/// Service for git operations - uses APIs where possible, falls back to git2
#[derive(Clone)]
pub struct GitService {
    cache_dir: PathBuf,
    cancel_token: CancellationToken,
    /// Semaphore to limit concurrent operations
    semaphore: Arc<Semaphore>,
    /// HTTP client for API requests
    client: Client,
    /// GitHub token for API authentication (optional)
    github_token: Option<String>,
    timeouts: crate::config::Timeouts,
    /// One lock per cache directory, so concurrent clones/fetches of the same
    /// repository take turns instead of colliding.
    repo_locks: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
}

impl GitService {
    /// Create a new GitService
    pub fn new(cancel_token: CancellationToken) -> Self {
        Self::new_with_config(cancel_token, ServiceConfig::default())
    }

    pub fn new_with_config(cancel_token: CancellationToken, config: ServiceConfig) -> Self {
        let cache_dir = get_cache_dir();
        let timeouts = config.timeouts.clone();
        let client = Client::builder()
            .timeout(timeouts.http_request)
            .user_agent("melt/0.1.0")
            .build()
            .unwrap_or_default();

        let github_token = std::env::var("GITHUB_TOKEN")
            .or_else(|_| std::env::var("GH_TOKEN"))
            .ok()
            .or_else(Self::github_token_from_gh);

        Self {
            cache_dir,
            cancel_token,
            semaphore: Arc::new(Semaphore::new(config.git_concurrency)),
            client,
            github_token,
            timeouts,
            repo_locks: Arc::default(),
        }
    }

    /// A copy of this service whose operations stop when `cancel_token` is cancelled.
    pub fn with_cancel_token(&self, cancel_token: CancellationToken) -> Self {
        Self {
            cancel_token,
            ..self.clone()
        }
    }

    /// The lock guarding the cache directory at `path`.
    fn repo_lock(&self, path: &Path) -> Arc<Mutex<()>> {
        let mut locks = self
            .repo_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.entry(path.to_path_buf()).or_default().clone()
    }

    /// Try to get a GitHub token from the `gh` CLI.
    fn github_token_from_gh() -> Option<String> {
        let output = std::process::Command::new("gh")
            .args(["auth", "token"])
            .output()
            .ok()?;

        if !output.status.success() {
            return None;
        }

        let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if token.is_empty() {
            None
        } else {
            debug!("Using GitHub token from gh CLI");
            Some(token)
        }
    }

    /// Check for updates on multiple inputs
    pub async fn check_updates<F>(
        &self,
        inputs: &[GitInput],
        mut on_status: F,
    ) -> Result<(), GitError>
    where
        F: FnMut(InputName, UpdateStatus) + Send,
    {
        debug!(git_inputs = inputs.len(), "Checking for updates");

        for input in inputs {
            on_status(input.input_name().clone(), UpdateStatus::Checking);
        }

        let mut join_set = JoinSet::new();

        for input in inputs {
            if self.cancel_token.is_cancelled() {
                break;
            }

            let input = input.clone();
            let service = self.clone();
            let semaphore = self.semaphore.clone();

            join_set.spawn(async move {
                let name = input.input_name().clone();
                let _permit = match semaphore.acquire_owned().await {
                    Ok(permit) => permit,
                    Err(_) => {
                        return (
                            name,
                            UpdateStatus::Error("Failed to acquire semaphore".to_string()),
                        );
                    }
                };

                let status = match service.check_input_updates(&input).await {
                    Ok(0) => UpdateStatus::UpToDate,
                    Ok(count) => {
                        debug!(input = %name, behind = count, "Updates available");
                        UpdateStatus::Behind(count)
                    }
                    Err(e) => {
                        warn!(input = %name, error = %e, "Failed to check input");
                        UpdateStatus::Error(e.to_string())
                    }
                };

                (name, status)
            });
        }

        loop {
            tokio::select! {
                _ = self.cancel_token.cancelled() => {
                    join_set.abort_all();
                    break;
                }
                next = join_set.join_next() => {
                    match next {
                        Some(Ok((name, status))) => on_status(name, status),
                        Some(Err(e)) if e.is_cancelled() => {}
                        Some(Err(e)) => warn!(error = %e, "Update check task failed"),
                        None => break,
                    }
                }
            }
        }

        Ok(())
    }

    async fn check_input_updates(&self, input: &GitInput) -> Result<usize, GitError> {
        match input.repo() {
            GitRepo::GitHub { owner, repo } => self.check_github_updates(input, owner, repo).await,
            GitRepo::GitLab { host, owner, repo } => {
                self.check_gitlab_updates(input, host, owner, repo).await
            }
            GitRepo::SourceHut { .. }
            | GitRepo::Codeberg { .. }
            | GitRepo::Gitea { .. }
            | GitRepo::Generic { .. } => self.check_git_updates(input).await,
        }
    }

    async fn check_github_updates(
        &self,
        input: &GitInput,
        owner: &Owner,
        repo: &RepoName,
    ) -> Result<usize, GitError> {
        let branch = input.reference().unwrap_or("HEAD");
        let url = format!(
            "https://api.github.com/repos/{}/{}/compare/{}...{}",
            owner,
            repo,
            input.rev(),
            branch
        );

        let mut req = self.client.get(&url);
        if let Some(token) = &self.github_token {
            req = req.header("Authorization", format!("Bearer {}", token));
        }

        let resp = req
            .send()
            .await
            .map_err(|e| GitError::NetworkError(e.to_string()))?;

        let status = resp.status();

        if status.as_u16() == 403 || status.as_u16() == 429 {
            let remaining = resp
                .headers()
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);

            if remaining == 0 {
                warn!(input = %input.name(), "GitHub API rate limit exceeded");
                return Err(GitError::NetworkError(
                    "GitHub API rate limit exceeded. Set GITHUB_TOKEN for higher limits."
                        .to_string(),
                ));
            }
        }

        if !status.is_success() {
            return self.check_git_updates(input).await;
        }

        #[derive(Deserialize)]
        struct CompareResponse {
            ahead_by: usize,
        }

        let data: CompareResponse = resp
            .json()
            .await
            .map_err(|e| GitError::NetworkError(e.to_string()))?;

        Ok(data.ahead_by)
    }

    async fn check_gitlab_updates(
        &self,
        input: &GitInput,
        host: &GitHost,
        owner: &Owner,
        repo: &RepoName,
    ) -> Result<usize, GitError> {
        let branch = input.reference().unwrap_or("HEAD");
        let project = format!("{}/{}", owner, repo);
        let encoded_project = urlencoding(&project);

        let url = format!(
            "https://{}/api/v4/projects/{}/repository/compare?from={}&to={}",
            host,
            encoded_project,
            input.rev(),
            branch
        );

        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| GitError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return self.check_git_updates(input).await;
        }

        #[derive(Deserialize)]
        struct CompareResponse {
            commits: Vec<serde_json::Value>,
        }

        let data: CompareResponse = resp
            .json()
            .await
            .map_err(|e| GitError::NetworkError(e.to_string()))?;

        Ok(data.commits.len())
    }

    async fn check_git_updates(&self, input: &GitInput) -> Result<usize, GitError> {
        let clone_url = ensure_clone_url(input)?;
        let cache_path = self.cache_path(&clone_url);
        let repo_lock = self.repo_lock(&cache_path);
        let reference = input.reference().map(ToOwned::to_owned);
        let rev = input.rev().to_string();
        let cancel = self.cancel_token.clone();

        debug!(input = %input.name(), "Using git2 fallback");

        let result = tokio::time::timeout(
            self.timeouts.git_update_check,
            tokio::task::spawn_blocking(move || {
                let _guard = repo_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if cancel.is_cancelled() {
                    return Err(GitError::CloneFailed("Cancelled".to_string()));
                }

                let repo = ensure_repo(&cache_path, &clone_url, reference.as_deref(), &cancel)?;
                let commits = get_commits_since(&repo, &rev, reference.as_deref())?;
                Ok(commits.len())
            }),
        )
        .await;

        match result {
            Ok(Ok(Ok(count))) => Ok(count),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(e)) => Err(GitError::CloneFailed(format!("Task failed: {}", e))),
            Err(_) => Err(GitError::NetworkError(
                "Timeout checking updates".to_string(),
            )),
        }
    }

    pub async fn get_changelog(&self, input: &GitInput) -> Result<ChangelogData, GitError> {
        debug!(input = %input.name(), repo = ?input.repo(), "Loading changelog");

        match input.repo() {
            GitRepo::GitHub { owner, repo } => self.get_github_changelog(input, owner, repo).await,
            GitRepo::GitLab { host, owner, repo } => {
                self.get_gitlab_changelog(input, host, owner, repo).await
            }
            GitRepo::SourceHut { .. }
            | GitRepo::Codeberg { .. }
            | GitRepo::Gitea { .. }
            | GitRepo::Generic { .. } => self.get_git_changelog(input).await,
        }
    }

    /// Get changelog via GitHub API
    async fn get_github_changelog(
        &self,
        input: &GitInput,
        owner: &Owner,
        repo: &RepoName,
    ) -> Result<ChangelogData, GitError> {
        let branch = input.reference().unwrap_or("HEAD");

        // Get commits from branch
        let url = format!(
            "https://api.github.com/repos/{}/{}/commits?sha={}&per_page=100",
            owner, repo, branch
        );

        let mut req = self.client.get(&url);
        if let Some(token) = &self.github_token {
            req = req.header("Authorization", format!("Bearer {}", token));
        }

        let resp = req
            .send()
            .await
            .map_err(|e| GitError::NetworkError(e.to_string()))?;

        let status = resp.status();

        // Check for rate limiting
        if status.as_u16() == 403 || status.as_u16() == 429 {
            let remaining = resp
                .headers()
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);

            if remaining == 0 {
                return Err(GitError::NetworkError(
                    "GitHub API rate limit exceeded. Set GITHUB_TOKEN for higher limits."
                        .to_string(),
                ));
            }
        }

        if !status.is_success() {
            return self.get_git_changelog(input).await;
        }

        #[derive(Deserialize)]
        struct GitHubAuthor {
            name: Option<String>,
            date: Option<String>,
        }

        #[derive(Deserialize)]
        struct GitHubCommitData {
            message: String,
            author: Option<GitHubAuthor>,
        }

        #[derive(Deserialize)]
        struct GitHubCommit {
            sha: String,
            commit: GitHubCommitData,
        }

        let commits: Vec<GitHubCommit> = resp
            .json()
            .await
            .map_err(|e| GitError::NetworkError(e.to_string()))?;

        let mut result_commits = Vec::new();
        let mut locked_idx = None;

        for (idx, c) in commits.iter().enumerate() {
            if c.sha.starts_with(input.rev()) || c.sha == input.rev() {
                locked_idx = Some(idx);
            }

            let date = c
                .commit
                .author
                .as_ref()
                .and_then(|a| a.date.as_ref())
                .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(Utc::now);

            let author = c
                .commit
                .author
                .as_ref()
                .and_then(|a| a.name.clone())
                .unwrap_or_else(|| "Unknown".to_string());

            let message = c.commit.message.lines().next().unwrap_or("").to_string();

            result_commits.push(Commit {
                sha: c.sha.clone(),
                message,
                author,
                date,
            });
        }

        ChangelogData::new(result_commits, locked_idx)
            .map_err(|e| GitError::CloneFailed(format!("Invalid changelog data: {:?}", e)))
    }

    /// Get changelog via GitLab API
    async fn get_gitlab_changelog(
        &self,
        input: &GitInput,
        host: &GitHost,
        owner: &Owner,
        repo: &RepoName,
    ) -> Result<ChangelogData, GitError> {
        let branch = input.reference().unwrap_or("HEAD");

        let project = format!("{}/{}", owner, repo);
        let encoded_project = urlencoding(&project);

        let url = format!(
            "https://{}/api/v4/projects/{}/repository/commits?ref_name={}&per_page=100",
            host, encoded_project, branch
        );

        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| GitError::NetworkError(e.to_string()))?;

        if !resp.status().is_success() {
            return self.get_git_changelog(input).await;
        }

        #[derive(Deserialize)]
        struct GitLabCommit {
            id: String,
            title: String,
            author_name: String,
            created_at: String,
        }

        let commits: Vec<GitLabCommit> = resp
            .json()
            .await
            .map_err(|e| GitError::NetworkError(e.to_string()))?;

        let mut result_commits = Vec::new();
        let mut locked_idx = None;

        for (idx, c) in commits.iter().enumerate() {
            if c.id.starts_with(input.rev()) || c.id == input.rev() {
                locked_idx = Some(idx);
            }

            let date = chrono::DateTime::parse_from_rfc3339(&c.created_at)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());

            result_commits.push(Commit {
                sha: c.id.clone(),
                message: c.title.clone(),
                author: c.author_name.clone(),
                date,
            });
        }

        ChangelogData::new(result_commits, locked_idx)
            .map_err(|e| GitError::CloneFailed(format!("Invalid changelog data: {:?}", e)))
    }

    async fn get_git_changelog(&self, input: &GitInput) -> Result<ChangelogData, GitError> {
        let clone_url = ensure_clone_url(input)?;
        let cache_path = self.cache_path(&clone_url);
        let repo_lock = self.repo_lock(&cache_path);
        let reference = input.reference().map(ToOwned::to_owned);
        let rev = input.rev().to_string();
        let cancel = self.cancel_token.clone();

        let result = tokio::time::timeout(
            self.timeouts.git_changelog,
            tokio::task::spawn_blocking(move || {
                let _guard = repo_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if cancel.is_cancelled() {
                    return Err(GitError::CloneFailed("Cancelled".to_string()));
                }

                let repo = ensure_repo(&cache_path, &clone_url, reference.as_deref(), &cancel)?;

                let commits_ahead = get_commits_since(&repo, &rev, reference.as_deref())?;
                let commits_from_locked = get_commits_from(&repo, &rev, 50)?;

                let mut all_commits = commits_ahead;
                let locked_idx = if !commits_from_locked.is_empty() {
                    let idx = all_commits.len();
                    all_commits.extend(commits_from_locked);
                    Some(idx)
                } else {
                    None
                };

                ChangelogData::new(all_commits, locked_idx)
                    .map_err(|e| GitError::CloneFailed(format!("Invalid changelog data: {:?}", e)))
            }),
        )
        .await;

        match result {
            Ok(Ok(Ok(data))) => Ok(data),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(e)) => Err(GitError::CloneFailed(format!("Task failed: {}", e))),
            Err(_) => Err(GitError::NetworkError(
                "Timeout loading changelog".to_string(),
            )),
        }
    }

    /// Get the cache path for a URL
    fn cache_path(&self, url: &str) -> PathBuf {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        url.hash(&mut hasher);
        let hash = hasher.finish();

        let safe_name: String = url
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .take(32)
            .collect();

        self.cache_dir.join(format!("{}_{:x}", safe_name, hash))
    }
}

/// Simple URL encoding for project paths
fn urlencoding(s: &str) -> String {
    s.replace('/', "%2F")
}

/// Get the XDG cache directory for melt
fn get_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("melt")
        .join("git")
}

/// Get the clone URL for a git input
fn get_clone_url(input: &GitInput) -> Option<String> {
    input.clone_url().ok().map(|url| url.into_string())
}

fn ensure_clone_url(input: &GitInput) -> Result<String, GitError> {
    get_clone_url(input).ok_or_else(|| {
        GitError::CloneFailed(format!("Missing clone URL for input '{}'", input.name()))
    })
}

/// Create git fetch options with SSH agent authentication
fn create_fetch_options<'a>(cancel: &CancellationToken) -> FetchOptions<'a> {
    let cancel_for_progress = cancel.clone();

    let mut callbacks = RemoteCallbacks::new();

    callbacks.credentials(|_url, username_from_url, allowed_types| {
        if allowed_types.contains(git2::CredentialType::SSH_KEY) {
            let username = username_from_url.unwrap_or("git");
            Cred::ssh_key_from_agent(username)
        } else if allowed_types.contains(git2::CredentialType::DEFAULT) {
            Cred::default()
        } else {
            Err(git2::Error::from_str("No supported credential type"))
        }
    });

    callbacks.transfer_progress(move |_stats| !cancel_for_progress.is_cancelled());

    let mut fetch_options = FetchOptions::new();
    fetch_options.remote_callbacks(callbacks);
    fetch_options
}

fn ensure_repo(
    cache_path: &Path,
    url: &str,
    reference: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Repository, GitError> {
    if cancel.is_cancelled() {
        return Err(GitError::CloneFailed("Cancelled".to_string()));
    }

    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| GitError::CacheError(e.to_string()))?;
    }

    if cache_path.exists() {
        let repo = Repository::open_bare(cache_path)?;
        fetch_repo(&repo, cancel)?;
        Ok(repo)
    } else {
        clone_repo(cache_path, url, reference, cancel)
    }
}

fn clone_repo(
    cache_path: &Path,
    url: &str,
    reference: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Repository, GitError> {
    debug!(url = %url, "Cloning repository");

    let mut builder = git2::build::RepoBuilder::new();
    builder.bare(true);
    builder.fetch_options(create_fetch_options(cancel));

    if let Some(r) = reference {
        builder.branch(r);
    }

    builder.clone(url, cache_path).map_err(GitError::from)
}

fn fetch_repo(repo: &Repository, cancel: &CancellationToken) -> Result<(), GitError> {
    let mut remote = repo.find_remote("origin")?;
    let refspecs: Vec<String> = remote
        .refspecs()
        .filter_map(|r| r.str().map(String::from))
        .collect();
    let refspec_strs: Vec<&str> = refspecs.iter().map(|s| s.as_str()).collect();

    let mut fetch_options = create_fetch_options(cancel);
    remote.fetch(&refspec_strs, Some(&mut fetch_options), None)?;
    Ok(())
}

/// Get commits since a given revision
fn get_commits_since(
    repo: &Repository,
    base_rev: &str,
    head_ref: Option<&str>,
) -> Result<Vec<Commit>, GitError> {
    let head_ref = head_ref.unwrap_or("HEAD");

    let head_oid = resolve_ref(repo, head_ref)?;

    let base_oid = match repo.revparse_single(base_rev) {
        Ok(obj) => obj.id(),
        Err(_) => return Ok(Vec::new()),
    };

    if head_oid == base_oid {
        return Ok(Vec::new());
    }

    let mut revwalk = repo.revwalk()?;
    revwalk.push(head_oid)?;
    let _ = revwalk.hide(base_oid);

    let mut commits = Vec::new();
    for oid_result in revwalk.take(500) {
        let oid = oid_result?;
        if let Ok(commit) = repo.find_commit(oid) {
            commits.push(commit_to_model(&commit));
        }
    }

    Ok(commits)
}

/// Get commits starting from a revision going back
fn get_commits_from(repo: &Repository, rev: &str, limit: usize) -> Result<Vec<Commit>, GitError> {
    let oid = match repo.revparse_single(rev) {
        Ok(obj) => obj.id(),
        Err(_) => return Ok(Vec::new()),
    };

    let mut revwalk = repo.revwalk()?;
    revwalk.push(oid)?;

    let mut commits = Vec::new();
    for oid_result in revwalk.take(limit) {
        let oid = oid_result?;
        if let Ok(commit) = repo.find_commit(oid) {
            commits.push(commit_to_model(&commit));
        }
    }

    Ok(commits)
}

/// Resolve a reference to an OID
fn resolve_ref(repo: &Repository, refname: &str) -> Result<git2::Oid, GitError> {
    if let Ok(reference) = repo.find_reference(&format!("refs/remotes/origin/{}", refname)) {
        if let Some(oid) = reference.target() {
            return Ok(oid);
        }
    }

    if let Ok(reference) = repo.find_reference(&format!("refs/heads/{}", refname)) {
        if let Some(oid) = reference.target() {
            return Ok(oid);
        }
    }

    if refname == "HEAD" {
        if let Ok(head) = repo.head() {
            if let Some(oid) = head.target() {
                return Ok(oid);
            }
        }

        for candidate in ["main", "master"] {
            if let Ok(reference) =
                repo.find_reference(&format!("refs/remotes/origin/{}", candidate))
            {
                if let Some(oid) = reference.target() {
                    return Ok(oid);
                }
            }

            if let Ok(reference) = repo.find_reference(&format!("refs/heads/{}", candidate)) {
                if let Some(oid) = reference.target() {
                    return Ok(oid);
                }
            }
        }

        if let Ok(references) = repo.references() {
            let mut single_remote = None;
            let mut remote_count = 0usize;

            for reference in references.flatten() {
                if let Some(name) = reference.name() {
                    if name.starts_with("refs/remotes/origin/") && !name.ends_with("/HEAD") {
                        remote_count += 1;
                        if remote_count == 1 {
                            single_remote = Some(name.to_string());
                        } else {
                            single_remote = None;
                            break;
                        }
                    }
                }
            }

            if remote_count == 1 {
                if let Some(reference_name) = single_remote {
                    if let Ok(reference) = repo.find_reference(&reference_name) {
                        if let Some(oid) = reference.target() {
                            return Ok(oid);
                        }
                    }
                }
            }
        }
    }

    if let Ok(obj) = repo.revparse_single(refname) {
        return Ok(obj.id());
    }

    Err(GitError::RevisionNotFound(refname.to_string()))
}

/// Convert a git2 commit to our Commit model
fn commit_to_model(commit: &git2::Commit) -> Commit {
    let sha = commit.id().to_string();
    let message = commit.summary().unwrap_or("").to_string();
    let author = commit.author().name().unwrap_or("Unknown").to_string();
    let time = commit.time();
    let date = Utc
        .timestamp_opt(time.seconds(), 0)
        .single()
        .unwrap_or_else(Utc::now);

    Commit {
        sha,
        message,
        author,
        date,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CloneUrl, GitRef, GitRepo, GitRev, InputName, Owner, RepoName};

    #[test]
    fn test_cache_path() {
        let cancel = CancellationToken::new();
        let service = GitService::new(cancel);

        let path1 = service.cache_path("https://github.com/NixOS/nixpkgs.git");
        let path2 = service.cache_path("https://github.com/NixOS/nixpkgs.git");
        let path3 = service.cache_path("https://github.com/other/repo.git");

        assert_eq!(path1, path2);
        assert_ne!(path1, path3);
    }

    fn git_input(repo: GitRepo, url: &str) -> GitInput {
        GitInput::new(
            InputName::new("nixpkgs").unwrap(),
            repo,
            Some(GitRef::new("nixos-unstable").unwrap()),
            GitRev::new("abc1234").unwrap(),
            0,
            url.to_string(),
        )
    }

    #[test]
    fn test_get_clone_url() {
        let input = git_input(
            GitRepo::github(
                Owner::new("NixOS").unwrap(),
                RepoName::new("nixpkgs").unwrap(),
            ),
            "github:NixOS/nixpkgs",
        );

        assert_eq!(
            get_clone_url(&input),
            Some("https://github.com/NixOS/nixpkgs.git".to_string())
        );
    }

    #[test]
    fn test_get_clone_url_generic_uses_input_url() {
        let input = git_input(
            GitRepo::generic(CloneUrl::new("https://git.savannah.gnu.org/git/emacs.git").unwrap()),
            "https://git.savannah.gnu.org/git/emacs.git",
        );

        assert_eq!(
            get_clone_url(&input),
            Some("https://git.savannah.gnu.org/git/emacs.git".to_string())
        );
    }

    #[test]
    fn test_get_clone_url_generic_strips_git_prefix() {
        let input = git_input(
            GitRepo::generic(CloneUrl::new("https://codeberg.org/forgejo/forgejo").unwrap()),
            "git+https://codeberg.org/forgejo/forgejo",
        );

        assert_eq!(
            get_clone_url(&input),
            Some("https://codeberg.org/forgejo/forgejo".to_string())
        );
    }

    #[test]
    fn test_urlencoding() {
        assert_eq!(urlencoding("owner/repo"), "owner%2Frepo");
        assert_eq!(urlencoding("simple"), "simple");
    }
}

#[cfg(test)]
mod tear_cache_race {
    use super::*;
    use crate::model::{CloneUrl, GitRef, GitRev};
    use tear_pbt::prelude::*;

    /// A local origin repo on branch `main` with `1 + ahead` commits; returns the first commit's sha.
    fn origin(dir: &Path, ahead: usize) -> String {
        let repo = Repository::init(dir).unwrap();
        let sig = git2::Signature::now("t", "t@example.invalid").unwrap();
        let mut parent: Option<git2::Oid> = None;
        let mut first = None;
        for i in 0..=ahead {
            let mut idx = repo.index().unwrap();
            std::fs::write(dir.join("f"), i.to_string()).unwrap();
            idx.add_path(Path::new("f")).unwrap();
            let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
            let parents: Vec<git2::Commit> = parent
                .iter()
                .map(|o| repo.find_commit(*o).unwrap())
                .collect();
            let refs: Vec<&git2::Commit> = parents.iter().collect();
            let oid = repo
                .commit(
                    Some("refs/heads/main"),
                    &sig,
                    &sig,
                    &format!("c{i}"),
                    &tree,
                    &refs,
                )
                .unwrap();
            first.get_or_insert(oid);
            parent = Some(oid);
        }
        repo.set_head("refs/heads/main").unwrap();
        first.unwrap().to_string()
    }

    /// Several inputs backed by the same repository (e.g. two branches of one
    /// repo, or a history view opened while checks run) share one cache dir.
    /// Each must still get a correct answer.
    #[tear_pbt::test]
    fn same_repo_checks_share_cache_safely() {
        property(
            (
                gen::usize_range(1..=4),
                gen::usize_range(0..=3),
                gen::bool(),
            ),
            |cx, (k, ahead, with_changelog)| {
                cx.collect(if k == 1 && !with_changelog {
                    "single"
                } else {
                    "concurrent"
                });
                let tmp = tempfile::tempdir().unwrap();
                let origin_dir = tmp.path().join("origin");
                std::fs::create_dir_all(&origin_dir).unwrap();
                let base = origin(&origin_dir, ahead);
                let url = format!("file://{}", origin_dir.display());

                let mut svc = GitService::new(CancellationToken::new());
                svc.cache_dir = tmp.path().join("cache");
                let inputs: Vec<GitInput> = (0..k)
                    .map(|i| {
                        GitInput::new(
                            InputName::new(format!("in{i}")).unwrap(),
                            GitRepo::generic(CloneUrl::new(url.clone()).unwrap()),
                            Some(GitRef::new("main").unwrap()),
                            GitRev::new(base.clone()).unwrap(),
                            0,
                            url.clone(),
                        )
                    })
                    .collect();

                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .enable_all()
                    .build()
                    .unwrap();
                let (statuses, changelog) = rt.block_on(async {
                    let mut statuses = Vec::new();
                    let checks = svc.check_updates(&inputs, |n, s| {
                        if !matches!(s, UpdateStatus::Checking) {
                            statuses.push((n, s));
                        }
                    });
                    if with_changelog {
                        let (_, cl) = tokio::join!(checks, svc.get_changelog(&inputs[0]));
                        (statuses, Some(cl))
                    } else {
                        let _ = checks.await;
                        (statuses, None)
                    }
                });

                for (n, s) in &statuses {
                    let ok = match s {
                        UpdateStatus::UpToDate => ahead == 0,
                        UpdateStatus::Behind(c) => *c == ahead,
                        _ => false,
                    };
                    prop_assert!(
                        ok,
                        "check-correct: {} got {:?}, expected {} behind",
                        n,
                        s,
                        ahead
                    );
                }
                if let Some(cl) = changelog {
                    prop_assert!(cl.is_ok(), "changelog-ok: {:?}", cl.err());
                }
            },
        )
        .example((1, 0, true))
        .example((2, 0, false))
        .runs(60)
        .check();
    }
}
