//! Result-oriented forge port for release-back (#820, #839, #847, FORGE-2, FORGE-16).
//!
//! Callers ask only for domain facts ("what merged pull requests correspond to these
//! merge commits?", "what is the Git endpoint for this repository?"). Providers own
//! transport, host routing, pagination, authentication, and API dialect; no capability
//! flags or provider-specific details cross the port boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hgl_ai_config::{ForgeProvider, ResolvedRepo};
use hgl_ai_proto::repo_key;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::git::{GitAuth, GitEndpoint};
use crate::exec::Gh;
use crate::{Error, Result, Settings, invalid, short};

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_API_BYTES: usize = 1 << 20;
const MAX_PAGES: usize = 50;
const PAGE_LIMIT: usize = 50;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Repository-qualified forge issue reference extracted from a PR or commit body (FORGE-11/16).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IssueRef {
    /// Explicit owner qualifier when the reference used `owner/repo#n` (or `owner/repo!n`),
    /// or `None` for bare `#n` and same-forge `repo!n` references.
    pub owner: Option<String>,
    pub repo: String,
    pub number: u64,
}

/// Domain fact: a merged change joined to a first-parent merge commit on the fork.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPullRequest {
    /// Pull request number on the forge, when backed by a forge pull request.
    pub number: Option<u64>,
    /// Forge owner/organization of the repository this pull request belongs to.
    pub owner: Option<String>,
    pub title: String,
    pub body: String,
    pub merge_commit: String,
    /// Fleet seats that authored this pull request (deduplicated, sorted).
    pub author_seats: Vec<String>,
    /// Repository-qualified forge issues closed by this change (deduplicated, sorted).
    pub closes_issues: Vec<IssueRef>,
}

/// Hint passed to the forge port for each first-parent merge commit in `M-prev..M`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeCommitHint {
    pub sha: String,
    pub subject: String,
    pub message: String,
}

/// Result-oriented forge port consumed by release-back.
pub trait ReleaseForgePort: Send + Sync {
    /// Configured Git remote URL and provider-owned authentication for `repo`.
    fn git_endpoint(&self, repo: &str) -> Result<GitEndpoint>;

    /// Look up merged pull requests / changes corresponding to `merges` in `repo`.
    ///
    /// Providers must return complete results for every commit in `merges` (exhausting
    /// pagination and verifying same-origin continuations) or fail closed with an error.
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

pub(super) fn build_http_client() -> Result<reqwest::Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| invalid("cannot initialize forge HTTP client"))
}

/// Validate that a pagination continuation URL stays on the exact same scheme, host, port
/// and API path prefix as `api_base`, with no embedded credentials.
pub(crate) fn check_same_api_base(api_base: &str, candidate: &str) -> Result<String> {
    let base = reqwest::Url::parse(api_base)
        .map_err(|_| invalid("configured forge api_base is not a valid URL"))?;
    let next = reqwest::Url::parse(candidate)
        .map_err(|_| invalid("forge returned an invalid pagination continuation URL"))?;
    if !next.username().is_empty() || next.password().is_some() {
        return Err(invalid(
            "refused pagination continuation URL with embedded credentials",
        ));
    }
    if next.scheme() != base.scheme()
        || next.host_str() != base.host_str()
        || next.port_or_known_default() != base.port_or_known_default()
    {
        return Err(invalid("refused foreign pagination continuation URL"));
    }
    let base_prefix = base.path().trim_end_matches('/');
    let next_path = next.path();
    let prefix_ok = base_prefix.is_empty()
        || next_path == base_prefix
        || next_path
            .strip_prefix(base_prefix)
            .is_some_and(|rest| rest.starts_with('/'));
    if !prefix_ok {
        return Err(invalid(
            "refused pagination continuation URL outside configured API prefix",
        ));
    }
    Ok(next.to_string())
}

/// Split `input` on `delim` only when outside `<...>` angle brackets and `"..."` quoted strings.
fn split_outside_angles_and_quotes(input: &str, delim: char) -> Result<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_angles = false;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if in_angles {
            if ch == '>' {
                in_angles = false;
            }
        } else {
            match ch {
                '<' => in_angles = true,
                '"' => in_quotes = true,
                c if c == delim => {
                    parts.push(&input[start..idx]);
                    start = idx + c.len_utf8();
                }
                _ => {}
            }
        }
    }

    if in_angles || in_quotes || escaped {
        return Err(invalid("malformed Link header"));
    }
    parts.push(&input[start..]);
    Ok(parts)
}

/// Unquote an RFC 8288 parameter value (`"..."` with `\"`/`\\` escapes, or bare token).
fn unquote_link_param(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        if escaped {
            return Err(invalid("malformed Link header parameter"));
        }
        Ok(out)
    } else if trimmed.starts_with('"') || trimmed.ends_with('"') {
        Err(invalid("malformed Link header parameter"))
    } else {
        Ok(trimmed.to_string())
    }
}

/// Extract all `rel="next"` target URLs from a single RFC 8288 `Link` header field.
///
/// Parses `,` link boundaries and `;` parameter boundaries strictly outside `<...>` targets
/// and `"..."` quoted parameter values, so cursors containing commas or quoted parameters
/// containing commas/semicolons are preserved intact.
pub(crate) fn parse_next_links(header: &str) -> Result<Vec<String>> {
    let mut targets = Vec::new();
    for raw_part in split_outside_angles_and_quotes(header, ',')? {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let Some(after_open) = part.strip_prefix('<') else {
            continue;
        };
        let Some(gt_idx) = after_open.find('>') else {
            return Err(invalid("malformed Link header"));
        };
        let target = after_open[..gt_idx].trim();
        let params_str = after_open[gt_idx + 1..].trim();
        let mut is_next = false;
        for raw_param in split_outside_angles_and_quotes(params_str, ';')? {
            let param = raw_param.trim();
            if param.is_empty() {
                continue;
            }
            let Some((k, v)) = param.split_once('=') else {
                continue;
            };
            if k.trim().eq_ignore_ascii_case("rel") {
                let unquoted = unquote_link_param(v)?;
                if unquoted
                    .split_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("next"))
                {
                    is_next = true;
                }
            }
        }
        if is_next {
            if target.is_empty() {
                return Err(invalid("empty pagination continuation URL in Link header"));
            }
            targets.push(target.to_string());
        }
    }
    Ok(targets)
}

/// Inspect all `Link` header fields and validate every `rel="next"` continuation URL.
fn parse_next_link_headers<'a, I>(headers: I, api_base: &str) -> Result<Option<String>>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut next_url: Option<String> = None;
    for header in headers {
        for candidate in parse_next_links(header)? {
            let checked = check_same_api_base(api_base, &candidate)?;
            if let Some(existing) = &next_url {
                if existing != &checked {
                    return Err(invalid(
                        "forge returned conflicting pagination continuation Link headers",
                    ));
                }
            } else {
                next_url = Some(checked);
            }
        }
    }
    Ok(next_url)
}

pub(super) fn extract_next_link_from_headers(
    headers: &reqwest::header::HeaderMap,
    api_base: &str,
) -> Result<Option<String>> {
    let mut values = Vec::new();
    for value in headers.get_all(reqwest::header::LINK) {
        let text = value
            .to_str()
            .map_err(|_| invalid("forge returned non-UTF-8 Link header"))?;
        values.push(text);
    }
    parse_next_link_headers(values, api_base)
}

pub(super) async fn read_bounded_body(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| invalid("failed reading forge API response body"))?
    {
        if out.len().saturating_add(chunk.len()) > MAX_API_BYTES {
            return Err(Error::ResponseTooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Forgejo provider (primary working forge, #820).
pub struct ForgejoProvider {
    client: reqwest::Client,
    api_base: String,
    owner: String,
    clone_url_template: String,
    token: Option<String>,
}

impl ForgejoProvider {
    pub fn new(
        owner: String,
        api_base: String,
        clone_url_template: String,
        token: Option<String>,
    ) -> Result<Self> {
        let trimmed = api_base.trim().trim_end_matches('/').to_string();
        reqwest::Url::parse(&trimmed)
            .map_err(|_| invalid("Forgejo api_base must be a valid HTTP(S) URL"))?;
        Ok(Self {
            client: build_http_client()?,
            api_base: trimmed,
            owner,
            clone_url_template,
            token,
        })
    }

    async fn get_page(&self, url: &str) -> Result<Option<(Value, Option<String>)>> {
        let checked_url = check_same_api_base(&self.api_base, url)?;
        let mut req = self
            .client
            .get(&checked_url)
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
        let next_link = extract_next_link_from_headers(resp.headers(), &self.api_base)?;
        let bytes = read_bounded_body(resp).await?;
        let value = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("invalid JSON response from Forgejo API"))?;
        Ok(Some((value, next_link)))
    }

    async fn fetch_pr_comments(&self, repo: &str, number: u64) -> Result<Vec<String>> {
        let mut bodies = Vec::new();
        let mut page = 1usize;
        let mut next_url = Some(format!(
            "{}/repos/{}/{repo}/issues/{number}/comments?limit={PAGE_LIMIT}&page=1",
            self.api_base, self.owner
        ));

        for _ in 0..MAX_PAGES {
            let Some(url) = next_url.take() else {
                return Ok(bodies);
            };
            let Some((value, link_next)) = self.get_page(&url).await? else {
                return Err(invalid(format!(
                    "Forgejo pull request #{number} comments page not found (HTTP 404)"
                )));
            };
            let Some(items) = value.as_array() else {
                return Err(invalid("invalid Forgejo comments response"));
            };
            for c in items {
                if let Some(body) = c.get("body").and_then(Value::as_str) {
                    bodies.push(body.to_string());
                }
            }
            if let Some(link) = link_next {
                next_url = Some(link);
            } else if items.len() >= PAGE_LIMIT {
                page += 1;
                next_url = Some(format!(
                    "{}/repos/{}/{repo}/issues/{number}/comments?limit={PAGE_LIMIT}&page={page}",
                    self.api_base, self.owner
                ));
            } else {
                return Ok(bodies);
            }
        }

        if next_url.is_some() {
            return Err(invalid(
                "Forgejo comments pagination incomplete: page limit reached",
            ));
        }
        Ok(bodies)
    }

    async fn lookup_pr_by_number(
        &self,
        repo: &str,
        number: u64,
        expected_sha: &str,
    ) -> Result<Option<MergedPullRequest>> {
        let url = format!(
            "{}/repos/{}/{repo}/pulls/{number}",
            self.api_base, self.owner
        );
        let Some((value, _)) = self.get_page(&url).await? else {
            return Ok(None);
        };
        let pr: ForgejoPr = serde_json::from_value(value)
            .map_err(|_| invalid("invalid Forgejo pull request response"))?;
        if pr.merged && pr.merge_commit_sha.as_deref() == Some(expected_sha) {
            let comments = self.fetch_pr_comments(repo, pr.number).await?;
            return Ok(Some(build_merged_pr(
                non_empty_owner(&self.owner),
                repo,
                Some(pr.number),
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
        if wanted.is_empty() {
            return Ok(found);
        }
        let mut page = 1usize;
        let mut next_url = Some(format!(
            "{}/repos/{}/{repo}/pulls?state=closed&sort=recentupdate&limit={PAGE_LIMIT}&page=1",
            self.api_base, self.owner
        ));

        for page_idx in 0..MAX_PAGES {
            let Some(url) = next_url.take() else {
                break;
            };
            let Some((value, link_next)) = self.get_page(&url).await? else {
                if page_idx > 0 {
                    return Err(invalid(
                        "Forgejo closed pull request continuation page not found (HTTP 404)",
                    ));
                }
                return Err(invalid(format!(
                    "Forgejo closed pull request list for {repo} not found (HTTP 404)"
                )));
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
                            non_empty_owner(&self.owner),
                            repo,
                            Some(pr.number),
                            pr.title,
                            pr.body.unwrap_or_default(),
                            sha.to_string(),
                            &comments,
                        ),
                    );
                }
            }
            if found.len() == wanted.len() {
                return Ok(found);
            }
            if let Some(link) = link_next {
                next_url = Some(link);
            } else if items.len() >= PAGE_LIMIT {
                page += 1;
                next_url = Some(format!(
                    "{}/repos/{}/{repo}/pulls?state=closed&sort=recentupdate&limit={PAGE_LIMIT}&page={page}",
                    self.api_base, self.owner
                ));
            } else {
                break;
            }
        }

        if found.len() < wanted.len() && next_url.is_some() {
            return Err(invalid(
                "Forgejo closed pull request scan incomplete: page limit reached",
            ));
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
        let url =
            hgl_ai_config::forge::render_clone_url(&self.clone_url_template, &self.owner, repo);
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
            if merges.is_empty() {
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
            for hint in merges {
                if !out.contains_key(&hint.sha) {
                    return Err(invalid(format!(
                        "Forgejo pull request not found for merge commit {}",
                        short(&hint.sha)
                    )));
                }
            }
            Ok(out)
        })
    }
}

/// Transport behind [`GithubProvider`]: either direct HTTP (`reqwest`) or a `Gh` executor
/// routed explicitly to the configured API host (never hard-coded).
enum GithubTransport<G> {
    Http { client: reqwest::Client },
    Cli { gh: G, hostname: String },
}

/// Preserved GitHub provider (#820) supporting both GitHub and GitHub Enterprise hosts.
pub struct GithubProvider<G: Gh> {
    transport: GithubTransport<G>,
    api_base: String,
    owner: String,
    clone_url_template: String,
    token: Option<String>,
}

/// Derive the `gh --hostname` value from an explicit `api_base` URL.
/// For standard `api.<host>` REST endpoints, uses `<host>`; otherwise uses the URL's host.
fn gh_hostname_from_api_base(api_base: &str) -> Result<String> {
    let parsed = reqwest::Url::parse(api_base)
        .map_err(|_| invalid("GitHub api_base must be a valid HTTP(S) URL"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| invalid("GitHub api_base has no host"))?;
    Ok(host.strip_prefix("api.").unwrap_or(host).to_string())
}

/// Derive an explicit API base URL from `api_base`, or fail closed when a profile
/// needs HTTP transport without a configured `api_base` (#839: no hard-coded hosts).
pub(crate) fn require_github_api_base(api_base: Option<&str>, profile_id: &str) -> Result<String> {
    let base = api_base.ok_or_else(|| {
        invalid(format!(
            "GitHub profile {profile_id:?} requires a configured api_base"
        ))
    })?;
    let trimmed = base.trim().trim_end_matches('/');
    reqwest::Url::parse(trimmed)
        .map_err(|_| invalid("GitHub api_base must be a valid HTTP(S) URL"))?;
    Ok(trimmed.to_string())
}

impl GithubProvider<crate::exec::GhCli> {
    /// Construct a GitHub provider using direct HTTP (`reqwest`) against `api_base`.
    pub fn new_http(
        owner: String,
        api_base: String,
        clone_url_template: String,
        token: Option<String>,
    ) -> Result<Self> {
        let trimmed = api_base.trim().trim_end_matches('/').to_string();
        reqwest::Url::parse(&trimmed)
            .map_err(|_| invalid("GitHub api_base must be a valid HTTP(S) URL"))?;
        Ok(Self {
            transport: GithubTransport::Http {
                client: build_http_client()?,
            },
            api_base: trimmed,
            owner,
            clone_url_template,
            token,
        })
    }
}

impl<G: Gh> GithubProvider<G> {
    /// Construct a GitHub provider backed by a `Gh` executor routed explicitly to `api_base`.
    pub fn new_cli(
        gh: G,
        owner: String,
        api_base: String,
        clone_url_template: String,
        token: Option<String>,
    ) -> Result<Self> {
        let trimmed = api_base.trim().trim_end_matches('/').to_string();
        let hostname = gh_hostname_from_api_base(&trimmed)?;
        Ok(Self {
            transport: GithubTransport::Cli { gh, hostname },
            api_base: trimmed,
            owner,
            clone_url_template,
            token,
        })
    }

    async fn get_page(&self, url: &str) -> Result<Option<(Value, Option<String>)>> {
        let checked_url = check_same_api_base(&self.api_base, url)?;
        match &self.transport {
            GithubTransport::Http { client } => {
                let mut req = client
                    .get(&checked_url)
                    .header(reqwest::header::ACCEPT, "application/vnd.github+json")
                    .header(reqwest::header::USER_AGENT, "hgl-ai");
                if let Some(tok) = &self.token {
                    req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|_| invalid("GitHub API request failed"))?;
                let status = resp.status();
                if status == reqwest::StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    return Err(Error::Auth("GitHub authentication failed".into()));
                }
                if status == reqwest::StatusCode::FORBIDDEN
                    || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                {
                    return Err(Error::RateLimited("GitHub API request refused".into()));
                }
                if !status.is_success() {
                    return Err(invalid(format!(
                        "GitHub API returned HTTP {}",
                        status.as_u16()
                    )));
                }
                let next_link = extract_next_link_from_headers(resp.headers(), &self.api_base)?;
                let bytes = read_bounded_body(resp).await?;
                let value = serde_json::from_slice(&bytes)
                    .map_err(|_| invalid("invalid JSON response from GitHub API"))?;
                Ok(Some((value, next_link)))
            }
            GithubTransport::Cli { gh, hostname } => {
                let args = vec![
                    "api".to_string(),
                    "--method".to_string(),
                    "GET".to_string(),
                    "--hostname".to_string(),
                    hostname.clone(),
                    "--include".to_string(),
                    "--".to_string(),
                    checked_url,
                ];
                let out = gh
                    .exec(args, None)
                    .await
                    .map_err(crate::redacted_gh_error("GitHub API request failed"))?;
                if !out.ok {
                    if out.stderr.contains("404")
                        || out.stdout.starts_with("HTTP/1.1 404")
                        || out.stdout.starts_with("HTTP/2 404")
                    {
                        return Ok(None);
                    }
                    if out.stderr.contains("401") || out.stderr.contains("authentication") {
                        return Err(Error::Auth("GitHub authentication failed".into()));
                    }
                    return Err(invalid("GitHub API request failed"));
                }
                if out.stdout.len() > MAX_API_BYTES {
                    return Err(Error::ResponseTooLarge);
                }
                let (status, link_headers, body) = split_http_include(&out.stdout);
                if status == Some(404) {
                    return Ok(None);
                }
                if status == Some(401) {
                    return Err(Error::Auth("GitHub authentication failed".into()));
                }
                if matches!(status, Some(s) if !(200..300).contains(&s)) {
                    return Err(invalid(format!(
                        "GitHub API returned HTTP {}",
                        status.unwrap_or(0)
                    )));
                }
                let next_link = parse_next_link_headers(link_headers, &self.api_base)?;
                let value = serde_json::from_str(body)
                    .map_err(|_| invalid("invalid JSON response from GitHub API"))?;
                Ok(Some((value, next_link)))
            }
        }
    }

    async fn fetch_pr_comments(&self, repo: &str, number: u64) -> Result<Vec<String>> {
        let mut bodies = Vec::new();
        let mut next_url = Some(format!(
            "{}/repos/{}/{repo}/issues/{number}/comments?per_page={PAGE_LIMIT}",
            self.api_base, self.owner
        ));
        for _ in 0..MAX_PAGES {
            let Some(url) = next_url.take() else {
                return Ok(bodies);
            };
            let Some((value, link_next)) = self.get_page(&url).await? else {
                return Err(invalid(format!(
                    "GitHub pull request #{number} comments page not found (HTTP 404)"
                )));
            };
            let Some(items) = value.as_array() else {
                return Err(invalid("invalid GitHub comments response"));
            };
            for c in items {
                if let Some(body) = c.get("body").and_then(Value::as_str) {
                    bodies.push(body.to_string());
                }
            }
            next_url = link_next;
        }
        if next_url.is_some() {
            return Err(invalid(
                "GitHub comments pagination incomplete: page limit reached",
            ));
        }
        Ok(bodies)
    }

    async fn lookup_pr_for_commit(
        &self,
        repo: &str,
        hint: &MergeCommitHint,
    ) -> Result<Option<MergedPullRequest>> {
        if let Some(num) = extract_pr_number(repo, &hint.subject, &hint.message) {
            let url = format!("{}/repos/{}/{repo}/pulls/{num}", self.api_base, self.owner);
            if let Some((value, _)) = self.get_page(&url).await? {
                let pr: GithubPr = serde_json::from_value(value)
                    .map_err(|_| invalid("invalid GitHub pull request response"))?;
                if pr.merged_at.is_some() && pr.merge_commit_sha.as_deref() == Some(&hint.sha) {
                    let comments = self.fetch_pr_comments(repo, pr.number).await?;
                    return Ok(Some(build_merged_pr(
                        non_empty_owner(&self.owner),
                        repo,
                        Some(pr.number),
                        pr.title,
                        pr.body.unwrap_or_default(),
                        hint.sha.clone(),
                        &comments,
                    )));
                }
            }
        }
        let mut next_url = Some(format!(
            "{}/repos/{}/{repo}/commits/{}/pulls?per_page={PAGE_LIMIT}",
            self.api_base, self.owner, hint.sha
        ));
        for page_idx in 0..MAX_PAGES {
            let Some(url) = next_url.take() else {
                return Ok(None);
            };
            let Some((value, link_next)) = self.get_page(&url).await? else {
                if page_idx > 0 {
                    return Err(invalid(
                        "GitHub commit pull requests continuation page not found (HTTP 404)",
                    ));
                }
                return Ok(None);
            };
            let Some(items) = value.as_array() else {
                return Err(invalid("invalid GitHub commit pull request list response"));
            };
            for item in items {
                let pr: GithubPr = serde_json::from_value(item.clone())
                    .map_err(|_| invalid("invalid GitHub commit pull request item"))?;
                if pr.merged_at.is_some() && pr.merge_commit_sha.as_deref() == Some(&hint.sha) {
                    let comments = self.fetch_pr_comments(repo, pr.number).await?;
                    return Ok(Some(build_merged_pr(
                        non_empty_owner(&self.owner),
                        repo,
                        Some(pr.number),
                        pr.title,
                        pr.body.unwrap_or_default(),
                        hint.sha.clone(),
                        &comments,
                    )));
                }
            }
            next_url = link_next;
        }
        if next_url.is_some() {
            return Err(invalid(
                "GitHub commit pull requests pagination incomplete: page limit reached",
            ));
        }
        Ok(None)
    }
}

/// Split optional `gh api --include` HTTP headers from the JSON body.
fn split_http_include(raw: &str) -> (Option<u16>, Vec<&str>, &str) {
    if !raw.starts_with("HTTP/") {
        return (None, Vec::new(), raw);
    }
    let sep = raw
        .find("\r\n\r\n")
        .map(|i| (i, 4))
        .or_else(|| raw.find("\n\n").map(|i| (i, 2)));
    let Some((idx, len)) = sep else {
        return (None, Vec::new(), raw);
    };
    let head = &raw[..idx];
    let body = &raw[idx + len..];
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    let links = lines
        .filter_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case("link").then(|| v.trim())
        })
        .collect();
    (status, links, body)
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
        let url =
            hgl_ai_config::forge::render_clone_url(&self.clone_url_template, &self.owner, repo);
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
                match self.lookup_pr_for_commit(repo, hint).await? {
                    Some(pr) => {
                        out.insert(hint.sha.clone(), pr);
                    }
                    None => {
                        return Err(invalid(format!(
                            "GitHub pull request not found for merge commit {}",
                            short(&hint.sha)
                        )));
                    }
                }
            }
            Ok(out)
        })
    }
}

/// Explicit pure-Git provider for local bare repositories without a network forge API.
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
            .get(&repo_key(repo))
            .cloned()
            .unwrap_or_else(|| {
                hgl_ai_config::forge::render_clone_url(&self.clone_url_template, &self.owner, repo)
            });
        Ok(GitEndpoint::unauthenticated(url))
    }

    fn merged_pull_requests<'a>(
        &'a self,
        repo: &'a str,
        merges: &'a [MergeCommitHint],
    ) -> BoxFuture<'a, Result<BTreeMap<String, MergedPullRequest>>> {
        Box::pin(async move {
            let mut out = BTreeMap::new();
            for hint in merges {
                let pr_num = extract_pr_number(repo, &hint.subject, &hint.message);
                out.insert(
                    hint.sha.clone(),
                    build_merged_pr(
                        non_empty_owner(&self.owner),
                        repo,
                        pr_num,
                        hint.subject.clone(),
                        hint.message.clone(),
                        hint.sha.clone(),
                        &[],
                    ),
                );
            }
            Ok(out)
        })
    }
}

/// Which side of release-back a [`ProfileRoutingPort`] resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortRole {
    /// Working fork: resolves each repository's own profile in `[forge]`.
    WorkingFork,
    /// Public release destination: resolves `[release] profile` independently.
    PublicRelease,
}

type GhFactory =
    Arc<dyn Fn(Option<&str>) -> std::result::Result<crate::exec::GhCli, Box<Error>> + Send + Sync>;

/// Per-repository routing port backed by `#847`'s named profiles and `[release]`'s
/// isolated per-profile credentials (Finding 4).
///
/// Every call resolves the target repository's own profile, owner, URL, and credential
/// independently — never reusing another repository's host, owner, or token.
pub struct ProfileRoutingPort {
    settings: Settings,
    legacy_token_file: Option<String>,
    role: PortRole,
    gh_factory: Option<GhFactory>,
}

impl ProfileRoutingPort {
    pub fn new(
        settings: Settings,
        legacy_token_file: Option<String>,
        role: PortRole,
        gh_factory: Option<GhFactory>,
    ) -> Self {
        Self {
            settings,
            legacy_token_file,
            role,
            gh_factory,
        }
    }

    fn url_override(&self, repo: &str) -> Option<&str> {
        let key = repo_key(repo);
        let cfg = self.settings.release_config.as_ref()?.repos.get(&key)?;
        match self.role {
            PortRole::WorkingFork => cfg.fork_url.as_deref(),
            PortRole::PublicRelease => cfg.public_url.as_deref(),
        }
    }

    /// The repository this port serves for `repo`: the fork's, or the public side's (#837).
    pub fn resolved_target(&self, repo: &str) -> Result<ResolvedRepo> {
        self.resolve_target(&repo_key(repo))
    }

    fn resolve_target(&self, repo: &str) -> Result<ResolvedRepo> {
        let key = repo_key(repo);
        match self.role {
            PortRole::WorkingFork => {
                if self.settings.forge.is_none() {
                    return Err(invalid(format!(
                        "configure [forge] named profiles (or [release.repos.{key}] fork_url) for the working fork"
                    )));
                }
                if let Some(resolved) = self.settings.forge_repos.get(&key) {
                    return Ok(resolved.clone());
                }
                self.settings
                    .forge
                    .as_ref()
                    .expect("checked is_some above")
                    .resolve_repo(&key)
                    .map_err(invalid)
            }
            PortRole::PublicRelease => {
                if let Some(profile) = &self.settings.release_profile {
                    return Ok(ResolvedRepo {
                        repo: key.clone(),
                        profile_id: profile.profile_id.clone(),
                        provider: profile.provider,
                        owner: profile.owner.clone(),
                        web_base: profile.web_base.clone(),
                        api_base: profile.api_base.clone(),
                        clone_url: profile.clone_url_for(&key),
                        legacy_github: profile.legacy_github,
                    });
                }
                if let Some(profile_id) = self
                    .settings
                    .release_config
                    .as_ref()
                    .and_then(|r| r.profile.as_deref())
                {
                    let forge = self.settings.forge.as_ref().ok_or_else(|| {
                        invalid(format!(
                            "release.profile references {profile_id:?} but [forge] is not configured"
                        ))
                    })?;
                    let profile = forge.resolve_profile(profile_id).map_err(invalid)?;
                    return Ok(ResolvedRepo {
                        repo: key.clone(),
                        profile_id: profile.profile_id.clone(),
                        provider: profile.provider,
                        owner: profile.owner.clone(),
                        web_base: profile.web_base.clone(),
                        api_base: profile.api_base.clone(),
                        clone_url: profile.clone_url_for(&key),
                        legacy_github: profile.legacy_github,
                    });
                }
                // Preserve legacy `[github]` fallback when `release.profile` is omitted.
                let legacy_clone = self
                    .settings
                    .clone_url_template()
                    .replace("{owner}", &self.settings.owner)
                    .replace("{repo}", &key);
                Ok(ResolvedRepo {
                    repo: key,
                    profile_id: "legacy-github".into(),
                    provider: ForgeProvider::Github,
                    owner: self.settings.owner.clone(),
                    web_base: String::new(),
                    api_base: String::new(),
                    clone_url: legacy_clone,
                    legacy_github: true,
                })
            }
        }
    }

    /// The resolved public API target and the fleet App's token for `repo` (slice 4b's check
    /// reads and replies, `release_back::public`). FORGE-10: the release identity's credential
    /// (`[release.credentials]`, used for Git pushes) is never used here, and there is no
    /// fallback to it: without `[release] api_token_file` the call fails closed.
    /// The fleet App's token for `repo`'s public side (`[release] api_token_file`): reads,
    /// a workflow start and publication checks (FORGE-10, FORGE-12; #837). Never the release
    /// identity's or the owner's credential.
    pub fn fleet_app_token(&self, repo: &str) -> Result<String> {
        Ok(self.api_target(repo)?.1)
    }

    pub(crate) fn api_target(&self, repo: &str) -> Result<(ResolvedRepo, String)> {
        let resolved = self.resolve_target(&repo_key(repo))?;
        let file = self
            .settings
            .release_config
            .as_ref()
            .and_then(|r| r.api_token_file.as_deref())
            .ok_or_else(|| {
                Error::Auth(
                    "configure [release] api_token_file (the fleet App's token) for public check reads and replies".into(),
                )
            })?;
        Ok((resolved, read_token_file(file)?))
    }

    fn credential_file_for(&self, resolved: &ResolvedRepo) -> Option<&str> {
        if let Some(path) = self
            .settings
            .release_config
            .as_ref()
            .and_then(|r| r.credentials.get(&resolved.profile_id))
        {
            return Some(path.as_str());
        }
        if resolved.legacy_github {
            return self.legacy_token_file.as_deref();
        }
        None
    }

    fn provider_for(&self, repo: &str) -> Result<Box<dyn ReleaseForgePort>> {
        let key = repo_key(repo);
        let override_url = self.url_override(&key);

        // Always preserve configured API metadata lookup even when `[release.repos.<repo>]`
        // overrides the Git clone URL. Commit-text fallback (`LocalGitProvider`) is strictly
        // limited to local Git fixtures with no configured API.
        let resolved = if self.role == PortRole::WorkingFork && self.settings.forge.is_none() {
            if let Some(url) = override_url {
                if is_local_git_url(url) {
                    return Ok(Box::new(LocalGitProvider::new(
                        self.settings.owner.clone(),
                        url.to_string(),
                        BTreeMap::from([(key, url.to_string())]),
                    )));
                }
                return Err(invalid(format!(
                    "remote clone URL override for {key} requires a configured [forge] API profile"
                )));
            }
            return Err(invalid(format!(
                "configure [forge] named profiles (or [release.repos.{key}] fork_url) for the working fork"
            )));
        } else {
            self.resolve_target(&key)?
        };

        let effective_clone = override_url
            .map(str::to_string)
            .unwrap_or_else(|| resolved.clone_url.clone());

        if resolved.api_base.is_empty() && is_local_git_url(&effective_clone) {
            let mut overrides = BTreeMap::new();
            if let Some(ov) = override_url {
                overrides.insert(key, ov.to_string());
            }
            return Ok(Box::new(LocalGitProvider::new(
                resolved.owner,
                if resolved.clone_url.is_empty() {
                    effective_clone
                } else {
                    resolved.clone_url
                },
                overrides,
            )));
        }

        let token_file = self.credential_file_for(&resolved);
        let token = token_file.map(read_token_file).transpose()?;
        let api_base_opt = (!resolved.api_base.is_empty()).then_some(resolved.api_base.as_str());

        match resolved.provider {
            ForgeProvider::Forgejo => {
                let api_base = api_base_opt.ok_or_else(|| {
                    invalid(format!(
                        "Forgejo profile {:?} requires api_base",
                        resolved.profile_id
                    ))
                })?;
                Ok(Box::new(ForgejoProvider::new(
                    resolved.owner,
                    api_base.to_string(),
                    effective_clone,
                    token,
                )?))
            }
            ForgeProvider::Github => {
                let api_base = require_github_api_base(api_base_opt, &resolved.profile_id)?;
                // Prefer direct HTTP when a private token is configured (works on
                // forge-only hosts without `gh` on PATH and routes to exact `api_base`).
                match (&token, &self.gh_factory) {
                    (None, Some(factory)) => {
                        let gh = factory(token_file).map_err(|e| *e)?;
                        Ok(Box::new(GithubProvider::new_cli(
                            gh,
                            resolved.owner,
                            api_base,
                            effective_clone,
                            token,
                        )?))
                    }
                    _ => Ok(Box::new(GithubProvider::new_http(
                        resolved.owner,
                        api_base,
                        effective_clone,
                        token,
                    )?)),
                }
            }
        }
    }
}

impl ReleaseForgePort for ProfileRoutingPort {
    fn git_endpoint(&self, repo: &str) -> Result<GitEndpoint> {
        let key = repo_key(repo);
        // An explicit URL override on `[release.repos.<repo>]` never inherits another
        // profile's credential (Finding 4).
        if let Some(override_url) = self.url_override(&key) {
            return Ok(GitEndpoint::unauthenticated(override_url.to_string()));
        }
        let resolved = self.resolve_target(&key)?;
        if resolved.clone_url.trim().is_empty() {
            return Err(invalid(format!(
                "forge profile {:?} has no configured clone_url",
                resolved.profile_id
            )));
        }
        let url = resolved.clone_url.clone();
        let auth = if is_local_git_url(&url) {
            GitAuth::None
        } else {
            self.credential_file_for(&resolved)
                .map(read_token_file)
                .transpose()?
                .as_deref()
                .map(basic_git_auth)
                .unwrap_or(GitAuth::None)
        };
        Ok(GitEndpoint { url, auth })
    }

    fn merged_pull_requests<'a>(
        &'a self,
        repo: &'a str,
        merges: &'a [MergeCommitHint],
    ) -> BoxFuture<'a, Result<BTreeMap<String, MergedPullRequest>>> {
        Box::pin(async move {
            let provider = self.provider_for(repo)?;
            provider.merged_pull_requests(repo, merges).await
        })
    }
}

/// Configured pair of per-repository routing ports for release-back.
pub struct ConfiguredProviders {
    pub fork: ProfileRoutingPort,
    pub public: ProfileRoutingPort,
    pub known_owners: Vec<String>,
}

/// Build per-repository fork and public routing ports purely from `[forge]` + `[release]` (#820/#839/#847).
pub fn providers_from_settings(
    settings: &Settings,
    legacy_token_file: Option<String>,
    gh_factory: Option<GhFactory>,
) -> ConfiguredProviders {
    let mut owners = BTreeSet::new();
    if !settings.owner.trim().is_empty() {
        owners.insert(settings.owner.clone());
    }
    for resolved in settings.forge_repos.values() {
        if !resolved.owner.trim().is_empty() {
            owners.insert(resolved.owner.clone());
        }
    }
    if let Some(profile) = &settings.release_profile
        && !profile.owner.trim().is_empty()
    {
        owners.insert(profile.owner.clone());
    }
    if let Some(forge) = &settings.forge {
        for profile in forge.profiles.values() {
            if !profile.owner.trim().is_empty() {
                owners.insert(profile.owner.clone());
            }
        }
        for ov in forge.repos.values() {
            if let Some(owner) = &ov.owner {
                owners.insert(owner.clone());
            }
        }
    }
    ConfiguredProviders {
        fork: ProfileRoutingPort::new(
            settings.clone(),
            legacy_token_file.clone(),
            PortRole::WorkingFork,
            gh_factory.clone(),
        ),
        public: ProfileRoutingPort::new(
            settings.clone(),
            legacy_token_file,
            PortRole::PublicRelease,
            gh_factory,
        ),
        known_owners: owners.into_iter().collect(),
    }
}

fn is_local_git_url(url: &str) -> bool {
    url.starts_with('/')
        || url.starts_with("file://")
        || url.starts_with("./")
        || url.starts_with("../")
}

fn non_empty_owner(owner: &str) -> Option<String> {
    let trimmed = owner.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn build_merged_pr(
    owner: Option<String>,
    repo: &str,
    number: Option<u64>,
    title: String,
    body: String,
    merge_commit: String,
    comments: &[String],
) -> MergedPullRequest {
    let closes_issues = extract_closed_issues(repo, &body);
    let mut seats = BTreeSet::new();
    for text in std::iter::once(body.as_str()).chain(comments.iter().map(String::as_str)) {
        seats.extend(extract_author_seats(text));
    }
    MergedPullRequest {
        number,
        owner,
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

/// Extract owner- and repository-qualified closed forge issue references from a PR or commit body.
///
/// Preserves both the referenced owner (when written as `owner/repo#n` or `owner/repo!n`) and
/// repository so `Fixes beta!77`, `Fixes org/beta#77`, or `Fixes elsewhere/alpha#77` inside
/// an `acme/alpha` PR is never conflated with `acme/alpha#77`.
pub(crate) fn extract_closed_issues(default_repo: &str, text: &str) -> Vec<IssueRef> {
    static CLOSES: OnceLock<Regex> = OnceLock::new();
    let re = CLOSES.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?):?\s+(?:(?P<bang_repo>[a-z0-9_.-]+)!(?P<bang_num>[1-9][0-9]*)|(?P<slash_owner>[a-z0-9_.-]+)/(?P<slash_repo>[a-z0-9_.-]+)[#!](?P<slash_num>[1-9][0-9]*)|#(?P<bare_num>[1-9][0-9]*))\b",
        )
        .expect("valid regex")
    });
    let default_key = repo_key(default_repo);
    let mut set = BTreeSet::new();
    for cap in re.captures_iter(text) {
        if let (Some(r), Some(n)) = (cap.name("bang_repo"), cap.name("bang_num"))
            && let Ok(number) = n.as_str().parse::<u64>()
        {
            set.insert(IssueRef {
                owner: None,
                repo: repo_key(r.as_str()),
                number,
            });
        } else if let (Some(o), Some(r), Some(n)) = (
            cap.name("slash_owner"),
            cap.name("slash_repo"),
            cap.name("slash_num"),
        ) && let Ok(number) = n.as_str().parse::<u64>()
        {
            set.insert(IssueRef {
                owner: Some(o.as_str().to_ascii_lowercase()),
                repo: repo_key(r.as_str()),
                number,
            });
        } else if let Some(n) = cap.name("bare_num")
            && let Ok(number) = n.as_str().parse::<u64>()
        {
            set.insert(IssueRef {
                owner: None,
                repo: default_key.clone(),
                number,
            });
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
