//! Forgejo's answers behind the release-back port (§13 step 2, hgl-ai#948; #820, #836):
//! [`ForgejoProvider`] serves the working side and [`ForgejoPublicProvider`] the public side
//! (FORGE-9, FORGE-10, FORGE-11). The primary working forge.

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_config::ResolvedRepo;
use serde::Deserialize;
use serde_json::Value;

use super::super::git::{GitAuth, GitEndpoint};
use super::super::http::{
    self, Flow, Http, Method, Pages, Reply, Request, Transport, check_same_api_base,
    next_link_checked,
};
use super::super::release_back::{
    AuthStyle, BoxFuture, ItemState, MAX_API_BYTES, MergeCommitHint, MergedPullRequest, PAGE,
    PAGE_LIMIT, PublicComment, PublicHttp, ReleaseForgePort, ReleasePublicPort, WorkflowRun,
    basic_git_auth, build_merged_pr, extract_pr_number, json_body, non_empty_owner, paging,
    parse_comment, request_failed, str_field,
};
use crate::{Error, Result, invalid, short};

/// Forgejo provider (primary working forge, #820).
pub struct ForgejoProvider {
    http: Http,
    api_base: String,
    owner: String,
    clone_url_template: String,
    token: Option<String>,
    version_profile: Option<(ResolvedRepo, String)>,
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
            http: Http::new()?,
            api_base: trimmed,
            owner,
            clone_url_template,
            token,
            version_profile: None,
        })
    }

    pub(in crate::forge) fn with_profile(
        mut self,
        target: ResolvedRepo,
        file: Option<&str>,
    ) -> Self {
        self.version_profile = file.map(|file| (target, file.to_owned()));
        self
    }

    fn version_fork(&self) -> Result<super::ForgejoForge<'static>> {
        let (target, file) = self
            .version_profile
            .as_ref()
            .ok_or_else(|| Error::Auth("missing working release credential".into()))?;
        let credential = super::super::RoleCredential {
            token_file: Some(hgl_ai_config::expand(file)?),
            ..Default::default()
        };
        super::super::forgejo_provider(
            super::super::ResolvedRepo::from_config(target.clone()),
            credential,
        )
    }

    /// One `GET` of `url`, checked against the API base first.
    async fn fetch(&self, url: &str) -> Result<Reply> {
        let checked_url = check_same_api_base(&self.api_base, url)?;
        let authorization = self.token.as_ref().map(|tok| format!("token {tok}"));
        self.http
            .send(Request::get(
                &checked_url,
                http::JSON,
                authorization.as_deref(),
                MAX_API_BYTES,
            ))
            .await
            .map_err(request_failed("Forgejo API request failed"))
    }

    /// A reply's status: `Ok(true)` a success, `Ok(false)` HTTP 404, an error otherwise.
    fn found(reply: &Reply) -> Result<bool> {
        match reply.status {
            404 => Ok(false),
            401 | 403 => Err(Error::Auth("Forgejo authentication failed".into())),
            s if !(200..300).contains(&s) => Err(invalid(format!("Forgejo API returned HTTP {s}"))),
            _ => Ok(true),
        }
    }

    async fn get_page(&self, url: &str) -> Result<Option<(Value, Option<String>)>> {
        let reply = self.fetch(url).await?;
        if !Self::found(&reply)? {
            return Ok(None);
        }
        let next_link = next_link_checked(&reply, &self.api_base)?;
        let value = json_body(&reply, "invalid JSON response from Forgejo API")?;
        Ok(Some((value, next_link)))
    }

    async fn fetch_pr_comments(&self, repo: &str, number: u64) -> Result<Vec<String>> {
        let mut bodies = Vec::new();
        let over_cap = || invalid("Forgejo comments pagination incomplete: page limit reached");
        let mut pages = Pages::new(
            format!(
                "{}/repos/{}/{repo}/issues/{number}/comments?limit={PAGE_LIMIT}&page=1",
                self.api_base, self.owner
            ),
            paging("Forgejo comments", &self.api_base, &over_cap),
        );
        while let Some(url) = pages.next_url()? {
            let reply = self.fetch(&url).await?;
            if !Self::found(&reply)? {
                return Err(invalid(format!(
                    "Forgejo pull request #{number} comments page not found (HTTP 404)"
                )));
            }
            pages.receive(&reply)?;
            let value = json_body(&reply, "invalid JSON response from Forgejo API")?;
            let Some(items) = value.as_array() else {
                return Err(invalid("invalid Forgejo comments response"));
            };
            for c in items {
                if let Some(body) = c.get("body").and_then(Value::as_str) {
                    bodies.push(body.to_string());
                }
            }
            // Without a next link, a full page is followed by the next page number, counted
            // over every page fetched, linked or not.
            let flow = if items.len() >= PAGE_LIMIT {
                Flow::FollowOr(format!(
                    "{}/repos/{}/{repo}/issues/{number}/comments?limit={PAGE_LIMIT}&page={}",
                    self.api_base,
                    self.owner,
                    pages.number() + 1
                ))
            } else {
                Flow::Follow
            };
            pages.advance(&reply, flow)?;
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
        let over_cap =
            || invalid("Forgejo closed pull request scan incomplete: page limit reached");
        let mut pages = Pages::new(
            format!(
                "{}/repos/{}/{repo}/pulls?state=closed&sort=recentupdate&limit={PAGE_LIMIT}&page=1",
                self.api_base, self.owner
            ),
            paging("Forgejo closed pull requests", &self.api_base, &over_cap),
        );
        while let Some(url) = pages.next_url()? {
            let reply = self.fetch(&url).await?;
            if !Self::found(&reply)? {
                if pages.number() > 1 {
                    return Err(invalid(
                        "Forgejo closed pull request continuation page not found (HTTP 404)",
                    ));
                }
                return Err(invalid(format!(
                    "Forgejo closed pull request list for {repo} not found (HTTP 404)"
                )));
            }
            pages.receive(&reply)?;
            let value = json_body(&reply, "invalid JSON response from Forgejo API")?;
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
            // Without a next link, a full page is followed by the next page number, counted
            // over every page fetched, linked or not.
            let flow = if items.len() >= PAGE_LIMIT {
                Flow::FollowOr(format!(
                    "{}/repos/{}/{repo}/pulls?state=closed&sort=recentupdate&limit={PAGE_LIMIT}&page={}",
                    self.api_base,
                    self.owner,
                    pages.number() + 1
                ))
            } else {
                Flow::Follow
            };
            pages.advance(&reply, flow)?;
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
    fn check_version_blockers<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.version_fork()?.release_blocked(repo).await? {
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
            use crate::forge::Forge;
            let found = self.version_fork()?.pull_identity(repo, number).await?;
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

/// The public side's Forgejo answer: REST reads and replies over Forgejo's dialect, with the
/// fleet App's token (FORGE-9, FORGE-10, FORGE-11). It cannot report the jobs of a run at a
/// commit (FORGE-9).
pub struct ForgejoPublicProvider {
    http: PublicHttp,
}

impl ForgejoPublicProvider {
    pub fn new(resolved: &ResolvedRepo, token: Option<String>) -> Result<Self> {
        let configured = (!resolved.api_base.is_empty()).then_some(resolved.api_base.as_str());
        let api_base = configured
            .map(|b| b.trim().trim_end_matches('/').to_string())
            .ok_or_else(|| {
                invalid(format!(
                    "Forgejo profile {:?} requires api_base",
                    resolved.profile_id
                ))
            })?;
        Ok(Self {
            http: PublicHttp::new(
                api_base,
                resolved.owner.clone(),
                "Forgejo",
                "application/json",
                AuthStyle::ForgejoToken,
                token,
            )?,
        })
    }
}

impl ReleasePublicPort for ForgejoPublicProvider {
    fn runs_at<'a>(
        &'a self,
        _repo: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Vec<WorkflowRun>>> {
        Box::pin(async move {
            hgl_ai_proto::check_head(commit)?;
            Err(Error::Unsupported(
                "cannot satisfy: the Forgejo provider does not report the jobs of a run at a commit (FORGE-9)"
                    .into(),
            ))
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
