//! Result-oriented forge port for release-back (#820, #839, FORGE-2, FORGE-16).
//!
//! Callers ask only for domain facts ("what merged pull requests correspond to these
//! merge commits?", "what is the Git endpoint for this repository?"). Providers own
//! transport, pagination, authentication, and API dialect; no capability flags or
//! provider-specific details cross the port boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hgl_ai_config::forge::render_clone_url;
use hgl_ai_config::{ForgeEndpoint, ForgeProvider};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::git::{GitAuth, GitEndpoint};
use crate::exec::Gh;
use crate::{Error, Result, Settings, invalid};

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_API_BYTES: usize = 1 << 20;
const MAX_FORGEJO_PAGES: u32 = 10;

/// Domain fact: a merged pull request joined to a first-parent merge commit on the fork.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPullRequest {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub merge_commit: String,
    /// Fleet seats that authored this pull request (deduplicated, sorted).
    pub author_seats: Vec<String>,
    /// Forge issue numbers closed by this pull request (deduplicated, sorted).
    pub closes_issues: Vec<u64>,
}

/// Hint passed to the forge port for each first-parent merge commit in `M-prev..M`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeCommitHint {
    pub sha: String,
    pub subject: String,
    pub message: String,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Result-oriented forge port consumed by release-back.
pub trait ReleaseForgePort: Send + Sync {
    /// Configured Git remote URL and provider-owned authentication for `repo`.
    fn git_endpoint(&self, repo: &str) -> Result<GitEndpoint>;

    /// Look up merged pull requests corresponding to `merges` in `repo`.
    ///
    /// Returns a map keyed by merge commit SHA for commits backed by a pull request.
    fn merged_pull_requests<'a>(
        &'a self,
        repo: &'a str,
        merges: &'a [MergeCommitHint],
    ) -> BoxFuture<'a, Result<BTreeMap<String, MergedPullRequest>>>;
}

/// Read and trim a credential token file without exposing its content on failure.
pub(crate) fn read_token_file(path: &str) -> Result<String> {
    let expanded = hgl_ai_config::expand(path)?;
    let raw = std::fs::read_to_string(&expanded)
        .map_err(|_| Error::Auth("could not read configured forge token file".into()))?;
    let token = raw.trim().to_string();
    if token.is_empty() || token.chars().any(char::is_control) {
        return Err(Error::Auth(
            "configured forge token file is empty or contains invalid characters".into(),
        ));
    }
    Ok(token)
}

fn basic_git_auth(token: &str) -> GitAuth {
    let encoded = STANDARD.encode(format!("x-access-token:{token}"));
    GitAuth::HttpAuthHeader(format!("Basic {encoded}"))
}

/// Forgejo provider (primary working forge, #820).
pub struct ForgejoProvider {
    client: reqwest::Client,
    api_base: Option<String>,
    owner: String,
    clone_url_template: String,
    repo_url_overrides: BTreeMap<String, String>,
    token: Option<String>,
}

impl ForgejoProvider {
    pub fn new(
        owner: String,
        api_base: Option<String>,
        clone_url_template: String,
        repo_url_overrides: BTreeMap<String, String>,
        token: Option<String>,
    ) -> Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| invalid("cannot initialize Forgejo HTTP client"))?;
        Ok(Self {
            client,
            api_base: api_base.map(|s| s.trim_end_matches('/').to_string()),
            owner,
            clone_url_template,
            repo_url_overrides,
            token,
        })
    }

    async fn get_json(&self, path: &str) -> Result<Option<Value>> {
        let Some(base) = &self.api_base else {
            return Ok(None);
        };
        let url = format!("{base}/{}", path.trim_start_matches('/'));
        let mut req = self
            .client
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(tok) = &self.token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("token {tok}"));
        }
        let resp = req
            .send()
            .await
            .map_err(|_| invalid("Forgejo API request failed"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(Error::Auth("Forgejo authentication failed".into()));
        }
        if !status.is_success() {
            return Err(invalid(format!(
                "Forgejo API returned HTTP {}",
                status.as_u16()
            )));
        }
        let bytes = read_bounded_body(resp).await?;
        let value = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("invalid JSON response from Forgejo API"))?;
        Ok(Some(value))
    }

    async fn fetch_pr_comments(&self, repo: &str, number: u64) -> Result<Vec<String>> {
        let path = format!(
            "repos/{}/{repo}/issues/{number}/comments?limit=50",
            self.owner
        );
        let Some(value) = self.get_json(&path).await? else {
            return Ok(Vec::new());
        };
        let Some(items) = value.as_array() else {
            return Ok(Vec::new());
        };
        Ok(items
            .iter()
            .filter_map(|c| c.get("body").and_then(Value::as_str).map(String::from))
            .collect())
    }

    async fn lookup_pr_by_number(
        &self,
        repo: &str,
        number: u64,
        expected_sha: &str,
    ) -> Result<Option<MergedPullRequest>> {
        let path = format!("repos/{}/{repo}/pulls/{number}", self.owner);
        let Some(value) = self.get_json(&path).await? else {
            return Ok(None);
        };
        let pr: ForgejoPr = serde_json::from_value(value)
            .map_err(|_| invalid("invalid Forgejo pull request response"))?;
        if pr.merged && pr.merge_commit_sha.as_deref() == Some(expected_sha) {
            let comments = self.fetch_pr_comments(repo, pr.number).await?;
            return Ok(Some(build_merged_pr(
                pr.number,
                pr.title,
                pr.body.unwrap_or_default(),
                expected_sha.to_string(),
                &comments,
            )));
        }
        Ok(None)
    }

    async fn scan_closed_prs(
        &self,
        repo: &str,
        wanted: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, MergedPullRequest>> {
        let mut found = BTreeMap::new();
        if wanted.is_empty() || self.api_base.is_none() {
            return Ok(found);
        }
        for page in 1..=MAX_FORGEJO_PAGES {
            let path = format!(
                "repos/{}/{repo}/pulls?state=closed&sort=recentupdate&limit=50&page={page}",
                self.owner
            );
            let Some(value) = self.get_json(&path).await? else {
                break;
            };
            let Some(items) = value.as_array() else {
                return Err(invalid("invalid Forgejo pull request list response"));
            };
            if items.is_empty() {
                break;
            }
            for item in items {
                let pr: ForgejoPr = serde_json::from_value(item.clone())
                    .map_err(|_| invalid("invalid Forgejo pull request list item"))?;
                let Some(sha) = pr.merge_commit_sha.as_deref() else {
                    continue;
                };
                if pr.merged && wanted.contains(sha) && !found.contains_key(sha) {
                    let comments = self.fetch_pr_comments(repo, pr.number).await?;
                    found.insert(
                        sha.to_string(),
                        build_merged_pr(
                            pr.number,
                            pr.title,
                            pr.body.unwrap_or_default(),
                            sha.to_string(),
                            &comments,
                        ),
                    );
                }
            }
            if found.len() == wanted.len() || items.len() < 50 {
                break;
            }
        }
        Ok(found)
    }
}

#[derive(Deserialize)]
struct ForgejoPr {
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    merge_commit_sha: Option<String>,
}

impl ReleaseForgePort for ForgejoProvider {
    fn git_endpoint(&self, repo: &str) -> Result<GitEndpoint> {
        let url = self
            .repo_url_overrides
            .get(repo)
            .cloned()
            .unwrap_or_else(|| render_clone_url(&self.clone_url_template, &self.owner, repo));
        let auth = self
            .token
            .as_deref()
            .map(basic_git_auth)
            .unwrap_or(GitAuth::None);
        Ok(GitEndpoint { url, auth })
    }

    fn merged_pull_requests<'a>(
        &'a self,
        repo: &'a str,
        merges: &'a [MergeCommitHint],
    ) -> BoxFuture<'a, Result<BTreeMap<String, MergedPullRequest>>> {
        Box::pin(async move {
            let mut out = BTreeMap::new();
            if merges.is_empty() || self.api_base.is_none() {
                return Ok(out);
            }
            let mut unresolved = BTreeSet::new();
            for hint in merges {
                if let Some(num) = extract_pr_number(repo, &hint.subject, &hint.message)
                    && let Some(pr) = self.lookup_pr_by_number(repo, num, &hint.sha).await?
                {
                    out.insert(hint.sha.clone(), pr);
                    continue;
                }
                unresolved.insert(hint.sha.clone());
            }
            if !unresolved.is_empty() {
                out.extend(self.scan_closed_prs(repo, &unresolved).await?);
            }
            Ok(out)
        })
    }
}

/// Preserved GitHub provider implemented over `crates/gh`'s `Gh` executor (#820).
pub struct GithubProvider<G: Gh> {
    gh: G,
    owner: String,
    clone_url_template: String,
    repo_url_overrides: BTreeMap<String, String>,
    token: Option<String>,
}

impl<G: Gh> GithubProvider<G> {
    pub fn new(
        gh: G,
        owner: String,
        clone_url_template: String,
        repo_url_overrides: BTreeMap<String, String>,
        token: Option<String>,
    ) -> Self {
        Self {
            gh,
            owner,
            clone_url_template,
            repo_url_overrides,
            token,
        }
    }

    async fn read_json(&self, path: &str) -> Result<Option<Value>> {
        match self.gh.read_bounded(path, false, MAX_API_BYTES).await {
            Ok(raw) => serde_json::from_str(&raw)
                .map(Some)
                .map_err(|_| invalid("invalid JSON response from GitHub API")),
            Err(Error::BoundedReadNotFound) => Ok(None),
            Err(e) => Err(crate::redacted_gh_error("GitHub API request failed")(e)),
        }
    }

    async fn fetch_pr_comments(&self, repo: &str, number: u64) -> Result<Vec<String>> {
        let path = format!(
            "repos/{}/{repo}/issues/{number}/comments?per_page=50",
            self.owner
        );
        let Some(value) = self.read_json(&path).await? else {
            return Ok(Vec::new());
        };
        let Some(items) = value.as_array() else {
            return Ok(Vec::new());
        };
        Ok(items
            .iter()
            .filter_map(|c| c.get("body").and_then(Value::as_str).map(String::from))
            .collect())
    }

    async fn lookup_pr_for_commit(
        &self,
        repo: &str,
        hint: &MergeCommitHint,
    ) -> Result<Option<MergedPullRequest>> {
        if let Some(num) = extract_pr_number(repo, &hint.subject, &hint.message) {
            let path = format!("repos/{}/{repo}/pulls/{num}", self.owner);
            if let Some(value) = self.read_json(&path).await? {
                let pr: GithubPr = serde_json::from_value(value)
                    .map_err(|_| invalid("invalid GitHub pull request response"))?;
                if pr.merged_at.is_some() && pr.merge_commit_sha.as_deref() == Some(&hint.sha) {
                    let comments = self.fetch_pr_comments(repo, pr.number).await?;
                    return Ok(Some(build_merged_pr(
                        pr.number,
                        pr.title,
                        pr.body.unwrap_or_default(),
                        hint.sha.clone(),
                        &comments,
                    )));
                }
            }
        }
        let path = format!(
            "repos/{}/{repo}/commits/{}/pulls?per_page=10",
            self.owner, hint.sha
        );
        let Some(value) = self.read_json(&path).await? else {
            return Ok(None);
        };
        let Some(items) = value.as_array() else {
            return Ok(None);
        };
        for item in items {
            let pr: GithubPr = serde_json::from_value(item.clone())
                .map_err(|_| invalid("invalid GitHub commit pull request item"))?;
            if pr.merged_at.is_some() && pr.merge_commit_sha.as_deref() == Some(&hint.sha) {
                let comments = self.fetch_pr_comments(repo, pr.number).await?;
                return Ok(Some(build_merged_pr(
                    pr.number,
                    pr.title,
                    pr.body.unwrap_or_default(),
                    hint.sha.clone(),
                    &comments,
                )));
            }
        }
        Ok(None)
    }
}

#[derive(Deserialize)]
struct GithubPr {
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    merged_at: Option<String>,
    #[serde(default)]
    merge_commit_sha: Option<String>,
}

impl<G: Gh + Send + Sync> ReleaseForgePort for GithubProvider<G> {
    fn git_endpoint(&self, repo: &str) -> Result<GitEndpoint> {
        let url = self
            .repo_url_overrides
            .get(repo)
            .cloned()
            .unwrap_or_else(|| render_clone_url(&self.clone_url_template, &self.owner, repo));
        let auth = self
            .token
            .as_deref()
            .map(basic_git_auth)
            .unwrap_or(GitAuth::None);
        Ok(GitEndpoint { url, auth })
    }

    fn merged_pull_requests<'a>(
        &'a self,
        repo: &'a str,
        merges: &'a [MergeCommitHint],
    ) -> BoxFuture<'a, Result<BTreeMap<String, MergedPullRequest>>> {
        Box::pin(async move {
            let mut out = BTreeMap::new();
            for hint in merges {
                if let Some(pr) = self.lookup_pr_for_commit(repo, hint).await? {
                    out.insert(hint.sha.clone(), pr);
                }
            }
            Ok(out)
        })
    }
}

/// Pure-Git provider for local bare repositories without a network forge API.
pub struct LocalGitProvider {
    owner: String,
    clone_url_template: String,
    repo_url_overrides: BTreeMap<String, String>,
}

impl LocalGitProvider {
    pub fn new(
        owner: String,
        clone_url_template: String,
        repo_url_overrides: BTreeMap<String, String>,
    ) -> Self {
        Self {
            owner,
            clone_url_template,
            repo_url_overrides,
        }
    }
}

impl ReleaseForgePort for LocalGitProvider {
    fn git_endpoint(&self, repo: &str) -> Result<GitEndpoint> {
        let url = self
            .repo_url_overrides
            .get(repo)
            .cloned()
            .unwrap_or_else(|| render_clone_url(&self.clone_url_template, &self.owner, repo));
        Ok(GitEndpoint::unauthenticated(url))
    }

    fn merged_pull_requests<'a>(
        &'a self,
        _repo: &'a str,
        _merges: &'a [MergeCommitHint],
    ) -> BoxFuture<'a, Result<BTreeMap<String, MergedPullRequest>>> {
        Box::pin(async move { Ok(BTreeMap::new()) })
    }
}

/// Configured pair of fork and public forge providers resolved from `[forge]` (and `[github]`).
pub struct ConfiguredProviders {
    pub fork: Box<dyn ReleaseForgePort>,
    pub public: Box<dyn ReleaseForgePort>,
    pub fork_owner: String,
    pub public_owner: String,
}

/// Build fork and public forge providers purely from configuration (#820, #839).
pub fn providers_from_settings(
    settings: &Settings,
    repo: &str,
    gh_factory: impl Fn(Option<&str>) -> std::result::Result<crate::exec::GhCli, Box<Error>>,
) -> Result<ConfiguredProviders> {
    let fork_ep = settings.forge.endpoint_for(repo);
    let fork_owner = fork_ep
        .owner
        .clone()
        .unwrap_or_else(|| settings.owner.clone());
    let mut fork_overrides = BTreeMap::new();
    for (r, cfg) in &settings.forge.release.repos {
        if let Some(url) = &cfg.fork_url {
            fork_overrides.insert(r.clone(), url.clone());
        }
    }
    let fork_clone = fork_ep.clone_url.clone().or_else(|| {
        fork_overrides.get(repo).cloned()
    }).ok_or_else(|| {
        invalid("configure [forge] clone_url (or [forge.release.repos.<repo>] fork_url) for the working fork")
    })?;
    let fork_token = fork_ep
        .token_file
        .as_deref()
        .map(read_token_file)
        .transpose()?;

    let fork: Box<dyn ReleaseForgePort> = match fork_ep.provider {
        Some(ForgeProvider::Forgejo) => Box::new(ForgejoProvider::new(
            fork_owner.clone(),
            fork_ep.api_base.clone(),
            fork_clone,
            fork_overrides,
            fork_token,
        )?),
        Some(ForgeProvider::Github) => {
            if is_local_git_url(&fork_clone) && fork_ep.api_base.is_none() {
                Box::new(LocalGitProvider::new(
                    fork_owner.clone(),
                    fork_clone,
                    fork_overrides,
                ))
            } else {
                let gh = gh_factory(fork_ep.token_file.as_deref()).map_err(|e| *e)?;
                Box::new(GithubProvider::new(
                    gh,
                    fork_owner.clone(),
                    fork_clone,
                    fork_overrides,
                    fork_token,
                ))
            }
        }
        None => {
            if fork_ep.api_base.is_some() {
                // Forgejo first when an API base is configured without an explicit provider.
                Box::new(ForgejoProvider::new(
                    fork_owner.clone(),
                    fork_ep.api_base.clone(),
                    fork_clone,
                    fork_overrides,
                    fork_token,
                )?)
            } else {
                Box::new(LocalGitProvider::new(
                    fork_owner.clone(),
                    fork_clone,
                    fork_overrides,
                ))
            }
        }
    };

    let public_ep: ForgeEndpoint = settings.forge.release.public.clone().unwrap_or_default();
    let public_owner = public_ep
        .owner
        .clone()
        .unwrap_or_else(|| settings.owner.clone());
    let mut public_overrides = BTreeMap::new();
    for (r, cfg) in &settings.forge.release.repos {
        if let Some(url) = &cfg.public_url {
            public_overrides.insert(r.clone(), url.clone());
        }
    }
    let public_clone = public_ep
        .clone_url
        .clone()
        .or_else(|| public_overrides.get(repo).cloned())
        .unwrap_or_else(|| settings.clone_url_template().to_string());
    let public_token = public_ep
        .token_file
        .as_deref()
        .map(read_token_file)
        .transpose()?;

    let public: Box<dyn ReleaseForgePort> = match public_ep.provider {
        Some(ForgeProvider::Forgejo) => Box::new(ForgejoProvider::new(
            public_owner.clone(),
            public_ep.api_base.clone(),
            public_clone,
            public_overrides,
            public_token,
        )?),
        Some(ForgeProvider::Github) if !is_local_git_url(&public_clone) => {
            let gh = gh_factory(public_ep.token_file.as_deref()).map_err(|e| *e)?;
            Box::new(GithubProvider::new(
                gh,
                public_owner.clone(),
                public_clone,
                public_overrides,
                public_token,
            ))
        }
        _ => Box::new(LocalGitProvider::new(
            public_owner.clone(),
            public_clone,
            public_overrides,
        )),
    };

    Ok(ConfiguredProviders {
        fork,
        public,
        fork_owner,
        public_owner,
    })
}

fn is_local_git_url(url: &str) -> bool {
    url.starts_with('/') || url.starts_with("file://") || url.starts_with("./")
}

async fn read_bounded_body(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| invalid("failed reading Forgejo API response body"))?
    {
        if out.len().saturating_add(chunk.len()) > MAX_API_BYTES {
            return Err(Error::ResponseTooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn build_merged_pr(
    number: u64,
    title: String,
    body: String,
    merge_commit: String,
    comments: &[String],
) -> MergedPullRequest {
    let closes_issues = extract_closed_issues(&body);
    let mut seats = BTreeSet::new();
    for text in std::iter::once(body.as_str()).chain(comments.iter().map(String::as_str)) {
        seats.extend(extract_author_seats(text));
    }
    MergedPullRequest {
        number,
        title,
        body,
        merge_commit,
        author_seats: seats.into_iter().collect(),
        closes_issues,
    }
}

/// Extract a PR number from a merge commit subject or body.
pub(crate) fn extract_pr_number(repo: &str, subject: &str, message: &str) -> Option<u64> {
    static MERGE_PR: OnceLock<Regex> = OnceLock::new();
    static PAREN_PR: OnceLock<Regex> = OnceLock::new();
    static TRAIN_PR: OnceLock<Regex> = OnceLock::new();
    let merge_pr = MERGE_PR.get_or_init(|| {
        Regex::new(r"(?i)\bMerge pull request #([1-9][0-9]*)\b").expect("valid regex")
    });
    let train_pr = TRAIN_PR.get_or_init(|| {
        Regex::new(r"(?i)\bTrain merge for #([1-9][0-9]*)\b").expect("valid regex")
    });
    let paren_pr =
        PAREN_PR.get_or_init(|| Regex::new(r"\(#([1-9][0-9]*)\)\s*$").expect("valid regex"));

    for text in [subject, message] {
        if let Some(c) = merge_pr.captures(text)
            && let Ok(n) = c[1].parse::<u64>()
        {
            return Some(n);
        }
        if let Some(c) = train_pr.captures(text)
            && let Ok(n) = c[1].parse::<u64>()
        {
            return Some(n);
        }
        // Check FORGE-11 `<repo>!<n>` reference.
        let bang = format!("{repo}!");
        if let Some(pos) = text.find(&bang) {
            let digits: String = text[pos + bang.len()..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<u64>()
                && n > 0
            {
                return Some(n);
            }
        }
    }
    if let Some(c) = paren_pr.captures(subject)
        && let Ok(n) = c[1].parse::<u64>()
    {
        return Some(n);
    }
    None
}

/// Extract closed forge issue numbers from a PR body or merge commit message.
pub(crate) fn extract_closed_issues(text: &str) -> Vec<u64> {
    static CLOSES: OnceLock<Regex> = OnceLock::new();
    let re = CLOSES.get_or_init(|| {
        Regex::new(r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?):?\s+(?:#|[a-z0-9_.-]+!)([1-9][0-9]*)\b")
            .expect("valid regex")
    });
    let mut set = BTreeSet::new();
    for cap in re.captures_iter(text) {
        if let Ok(n) = cap[1].parse::<u64>() {
            set.insert(n);
        }
    }
    set.into_iter().collect()
}

/// Extract fleet author seats from Ready comments, PR bodies, or `Author-Seat:` trailers.
pub(crate) fn extract_author_seats(text: &str) -> Vec<String> {
    static SEAT_RE: OnceLock<Regex> = OnceLock::new();
    static TRAILER_RE: OnceLock<Regex> = OnceLock::new();
    let seat_re = SEAT_RE.get_or_init(|| {
        Regex::new(r"(?i)\bseat\s+([a-z][a-z0-9_-]{0,31})\b").expect("valid regex")
    });
    let trailer_re = TRAILER_RE.get_or_init(|| {
        Regex::new(r"(?im)^Author-Seat:\s*([a-z][a-z0-9_-]{0,31})\s*$").expect("valid regex")
    });
    let mut seats = BTreeSet::new();
    for re in [seat_re, trailer_re] {
        for cap in re.captures_iter(text) {
            let candidate = cap[1].to_ascii_lowercase();
            if let Ok(seat) = hgl_ai_proto::Seat::new(candidate.clone())
                && !seat.is_reserved()
            {
                seats.insert(candidate);
            }
        }
    }
    seats.into_iter().collect()
}
