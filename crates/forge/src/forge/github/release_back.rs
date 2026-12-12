//! GitHub's answers behind the release-back port (§13 step 2, hgl-ai#948; #820, #836):
//! [`GithubProvider`] serves the working side and [`GithubPublicProvider`] the public side
//! (FORGE-9, FORGE-10, FORGE-11), over HTTP or the [`Gh`] runner, routed explicitly to the
//! configured API host (never hard-coded, #839).

use std::collections::BTreeMap;

use hgl_ai_config::ResolvedRepo;
use serde::Deserialize;
use serde_json::Value;

use super::super::git::{GitAuth, GitEndpoint};
use super::super::http::{
    Flow, Http, Method, Pages, Reply, Request, Transport, check_same_api_base, next_link_checked,
};
use super::super::release_back::{
    AuthStyle, BoxFuture, ItemState, JobResult, MAX_API_BYTES, MergeCommitHint, MergedPullRequest,
    PAGE, PAGE_LIMIT, PublicComment, PublicHttp, ReleaseForgePort, ReleasePublicPort, WorkflowRun,
    basic_git_auth, build_merged_pr, extract_pr_number, json_body, non_empty_owner, paging,
    parse_comment, request_failed, str_field,
};
use crate::exec::Gh;
use crate::{Error, Result, invalid, redacted_gh_error, short};

/// Transport behind [`GithubProvider`]: either direct HTTP (`reqwest`) or a `Gh` executor
/// routed explicitly to the configured API host (never hard-coded).
enum GithubTransport<G> {
    Http { http: Http },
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
            transport: GithubTransport::Http { http: Http::new()? },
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

    /// One `GET` of `url`, checked against the API base first, over HTTP or `gh api
    /// --include`. A runner's failure that names HTTP 404 is a 404 reply.
    async fn fetch(&self, url: &str) -> Result<Reply> {
        let checked_url = check_same_api_base(&self.api_base, url)?;
        match &self.transport {
            GithubTransport::Http { http } => {
                let authorization = self.token.as_ref().map(|tok| format!("Bearer {tok}"));
                http.send(Request::get(
                    &checked_url,
                    "application/vnd.github+json",
                    authorization.as_deref(),
                    MAX_API_BYTES,
                ))
                .await
                .map_err(request_failed("GitHub API request failed"))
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
                    .map_err(redacted_gh_error("GitHub API request failed"))?;
                if !out.ok {
                    if out.stderr.contains("404")
                        || out.stdout.starts_with("HTTP/1.1 404")
                        || out.stdout.starts_with("HTTP/2 404")
                    {
                        return Ok(Reply::new(404, ""));
                    }
                    if out.stderr.contains("401") || out.stderr.contains("authentication") {
                        return Err(Error::Auth("GitHub authentication failed".into()));
                    }
                    return Err(invalid("GitHub API request failed"));
                }
                if out.stdout.len() > MAX_API_BYTES {
                    return Err(Error::ResponseTooLarge);
                }
                Ok(Reply::from_included(&out.stdout))
            }
        }
    }

    /// A reply's status: `Ok(true)` a success, `Ok(false)` HTTP 404, an error otherwise.
    fn found(&self, reply: &Reply) -> Result<bool> {
        let cli = matches!(self.transport, GithubTransport::Cli { .. });
        match reply.status {
            404 => Ok(false),
            401 => Err(Error::Auth("GitHub authentication failed".into())),
            403 | 429 if !cli => Err(Error::RateLimited("GitHub API request refused".into())),
            s if !(200..300).contains(&s) => Err(invalid(format!("GitHub API returned HTTP {s}"))),
            _ => Ok(true),
        }
    }

    async fn get_page(&self, url: &str) -> Result<Option<(Value, Option<String>)>> {
        let reply = self.fetch(url).await?;
        if !self.found(&reply)? {
            return Ok(None);
        }
        let next_link = next_link_checked(&reply, &self.api_base)?;
        let value = json_body(&reply, "invalid JSON response from GitHub API")?;
        Ok(Some((value, next_link)))
    }

    async fn release_blocked(&self, repo: &str) -> Result<bool> {
        let url = format!(
            "{}/repos/{}/{repo}/issues?state=open&labels=release-blocker&per_page=1",
            self.api_base, self.owner
        );
        let (items, next) = self
            .get_page(&url)
            .await?
            .ok_or_else(|| invalid("missing GitHub release blockers"))?;
        let items = items
            .as_array()
            .ok_or_else(|| invalid("invalid GitHub release blockers"))?;
        Ok(!items.is_empty() || next.is_some())
    }

    async fn pull_identity(&self, repo: &str, number: u64) -> Result<crate::forge::PullIdentity> {
        let url = format!(
            "{}/repos/{}/{repo}/pulls/{number}",
            self.api_base, self.owner
        );
        let (raw, _) = self
            .get_page(&url)
            .await?
            .ok_or_else(|| invalid("missing GitHub version PR"))?;
        super::reads::parse_pull_identity(&raw, number)
    }

    async fn fetch_pr_comments(&self, repo: &str, number: u64) -> Result<Vec<String>> {
        let mut bodies = Vec::new();
        let over_cap = || invalid("GitHub comments pagination incomplete: page limit reached");
        let mut pages = Pages::new(
            format!(
                "{}/repos/{}/{repo}/issues/{number}/comments?per_page={PAGE_LIMIT}",
                self.api_base, self.owner
            ),
            paging("GitHub comments", &self.api_base, &over_cap),
        );
        while let Some(url) = pages.next_url()? {
            let reply = self.fetch(&url).await?;
            if !self.found(&reply)? {
                return Err(invalid(format!(
                    "GitHub pull request #{number} comments page not found (HTTP 404)"
                )));
            }
            pages.receive(&reply)?;
            let value = json_body(&reply, "invalid JSON response from GitHub API")?;
            let Some(items) = value.as_array() else {
                return Err(invalid("invalid GitHub comments response"));
            };
            for c in items {
                if let Some(body) = c.get("body").and_then(Value::as_str) {
                    bodies.push(body.to_string());
                }
            }
            pages.advance(&reply, Flow::Follow)?;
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
        let over_cap =
            || invalid("GitHub commit pull requests pagination incomplete: page limit reached");
        let mut pages = Pages::new(
            format!(
                "{}/repos/{}/{repo}/commits/{}/pulls?per_page={PAGE_LIMIT}",
                self.api_base, self.owner, hint.sha
            ),
            paging("GitHub commit pull requests", &self.api_base, &over_cap),
        );
        while let Some(url) = pages.next_url()? {
            let reply = self.fetch(&url).await?;
            if !self.found(&reply)? {
                if pages.number() > 1 {
                    return Err(invalid(
                        "GitHub commit pull requests continuation page not found (HTTP 404)",
                    ));
                }
                return Ok(None);
            }
            pages.receive(&reply)?;
            let value = json_body(&reply, "invalid JSON response from GitHub API")?;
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
            pages.advance(&reply, Flow::Follow)?;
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
    fn check_version_blockers<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.release_blocked(repo).await? {
                return Err(invalid(
                    "open release-blocker issue or PR; land or resolve it before release",
                ));
            }
            Ok(())
        })
    }

    fn closed_version_pull<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
        branch: &'a str,
        head: &'a str,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let found = self.pull_identity(repo, number).await?;
            Ok(super::super::release_back::verified_closed_pull(
                found,
                &format!("{}/{repo}", self.owner),
                number,
                branch,
                head,
            ))
        })
    }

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

/// The public side's GitHub answer: REST reads and replies over GitHub's dialect, with the
/// fleet App's token (FORGE-9, FORGE-10, FORGE-11).
pub struct GithubPublicProvider {
    http: PublicHttp,
}

impl GithubPublicProvider {
    pub fn new(resolved: &ResolvedRepo, token: Option<String>) -> Result<Self> {
        let configured = (!resolved.api_base.is_empty()).then_some(resolved.api_base.as_str());
        let api_base = require_github_api_base(configured, &resolved.profile_id)?;
        Ok(Self {
            http: PublicHttp::new(
                api_base,
                resolved.owner.clone(),
                "GitHub",
                "application/vnd.github+json",
                AuthStyle::Bearer,
                token,
            )?,
        })
    }
}

impl ReleasePublicPort for GithubPublicProvider {
    fn runs_at<'a>(
        &'a self,
        repo: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Vec<WorkflowRun>>> {
        Box::pin(async move {
            hgl_ai_proto::check_head(commit)?;
            let runs = self
                .http
                .get_all(
                    format!(
                        "{}/actions/runs?head_sha={commit}&per_page={PAGE}",
                        self.http.repo_url(repo)
                    ),
                    Some("workflow_runs"),
                )
                .await?;
            let mut out = Vec::new();
            for run in runs {
                let id = run
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid("workflow run without an id"))?;
                let jobs = self
                    .http
                    .get_all(
                        format!(
                            "{}/actions/runs/{id}/jobs?per_page={PAGE}",
                            self.http.repo_url(repo)
                        ),
                        Some("jobs"),
                    )
                    .await?;
                out.push(WorkflowRun {
                    id,
                    workflow_path: str_field(&run, "path"),
                    event: str_field(&run, "event"),
                    head_branch: str_field(&run, "head_branch"),
                    head_sha: str_field(&run, "head_sha"),
                    jobs: jobs
                        .iter()
                        .map(|j| JobResult {
                            name: str_field(j, "name"),
                            status: str_field(j, "status"),
                            conclusion: j
                                .get("conclusion")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        })
                        .collect(),
                });
            }
            Ok(out)
        })
    }

    fn comments<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<Vec<PublicComment>>> {
        Box::pin(async move {
            let items = self
                .http
                .get_all(
                    format!(
                        "{}/issues/{number}/comments?per_page={PAGE}",
                        self.http.repo_url(repo)
                    ),
                    None,
                )
                .await?;
            items.iter().map(parse_comment).collect()
        })
    }

    fn post_comment<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let body = serde_json::json!({ "body": body });
            let reply = self
                .http
                .send(
                    Method::Post,
                    &format!("{}/issues/{number}/comments", self.http.repo_url(repo)),
                    Some(&body),
                )
                .await?;
            self.http.success(reply).map(|_| ())
        })
    }

    fn delete_comment<'a>(&'a self, repo: &'a str, id: u64) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let reply = self
                .http
                .send(
                    Method::Delete,
                    &format!("{}/issues/comments/{id}", self.http.repo_url(repo)),
                    None,
                )
                .await?;
            if reply.status == 404 {
                return Ok(());
            }
            self.http.success(reply).map(|_| ())
        })
    }

    fn item_state<'a>(&'a self, repo: &'a str, number: u64) -> BoxFuture<'a, Result<ItemState>> {
        Box::pin(async move {
            let v = self
                .http
                .get_one(&format!("{}/issues/{number}", self.http.repo_url(repo)))
                .await?;
            Ok(ItemState {
                open: str_field(&v, "state") == "open",
                closed_at: v
                    .get("closed_at")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::release_back::providers_from_settings;
    use hgl_ai_config::{Config, Forge, ForgeProfile, ForgeProvider, ReleaseConfig};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn named_working_profile_checks_versions_with_its_own_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let token = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(token.path(), "working-token").unwrap();
        let mut cfg = Config::new("fixture");
        cfg.github.repos = vec!["alpha".into()];
        cfg.forge = Some(Forge {
            default_profile: Some("working".into()),
            profiles: BTreeMap::from([(
                "working".into(),
                ForgeProfile {
                    provider: ForgeProvider::Github,
                    owner: "team".into(),
                    web_base: host.clone(),
                    api_base: format!("{host}/api/v3"),
                    clone_url: format!("{host}/{{owner}}/{{repo}}.git"),
                },
            )]),
            ..Default::default()
        });
        cfg.release = Some(ReleaseConfig {
            credentials: BTreeMap::from([("working".into(), token.path().display().to_string())]),
            ..Default::default()
        });
        let settings = crate::Settings::from_config(&cfg).unwrap();
        let fork = providers_from_settings(&settings, None, None).fork;
        let head = "a".repeat(40);
        let pull = serde_json::json!({
            "number": 7, "state":"closed", "merged":false, "merge_commit_sha":null,
            "draft":false, "mergeable":null, "mergeable_state":"unknown",
            "head":{"sha":head,"ref":"bump","repo":{"full_name":"team/alpha"}},
            "base":{"ref":"main","repo":{"full_name":"team/alpha"}}
        })
        .to_string();
        let server = tokio::spawn(async move {
            let issues = "issues?state=open&labels=release-blocker&per_page=1";
            for (path, body) in [(issues, "[]"), (issues, "[{}]"), ("pulls/7", pull.as_str())] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut lines = BufReader::new(&mut stream).lines();
                assert_eq!(
                    lines.next_line().await.unwrap().unwrap(),
                    format!("GET /api/v3/repos/team/alpha/{path} HTTP/1.1")
                );
                let mut authenticated = false;
                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.is_empty() {
                        break;
                    }
                    authenticated |=
                        line.eq_ignore_ascii_case("authorization: Bearer working-token");
                }
                assert!(authenticated);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        fork.check_version_blockers("alpha").await.unwrap();
        let err = fork.check_version_blockers("alpha").await.unwrap_err();
        assert!(err.to_string().contains("release-blocker"), "{err}");
        assert!(
            fork.closed_version_pull("alpha", 7, "bump", &head)
                .await
                .unwrap()
        );
        server.await.unwrap();
    }
}
