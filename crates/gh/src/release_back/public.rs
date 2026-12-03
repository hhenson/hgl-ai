//! Public-side reads and replies for release-back (§12.6 steps 5 and 7, FORGE-9, FORGE-11; #836).
//!
//! A result-oriented port (FORGE-2): callers ask for the runs seen at a commit, the comments
//! on an item, an item's state, and to post or delete a comment. Providers own transport,
//! pagination and authentication; an entry a provider cannot meet is [`Error::Unsupported`].

use hgl_ai_config::{ForgeProvider, ResolvedForge};
use serde_json::Value;

use super::checks::{JobResult, WorkflowRun};
use super::port::{
    BoxFuture, ProfileRoutingPort, build_http_client, check_same_api_base,
    extract_next_link_from_headers, read_bounded_body, require_github_api_base,
};
use crate::{Error, Result, invalid};

/// Longest comment body read back (PC-4); longer bodies are cut, never echoed whole.
const MAX_COMMENT_BYTES: usize = 64 * 1024;
const PAGE: usize = 100;
const MAX_PAGES: usize = 50;

/// A comment on a public issue or pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicComment {
    pub id: u64,
    pub author: String,
    /// RFC 3339 creation time as the provider reports it.
    pub created_at: String,
    pub body: String,
}

/// Whether a public item is open, and when it closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemState {
    pub open: bool,
    pub closed_at: Option<String>,
}

/// Public-side port used by promotion and replies.
pub trait ReleasePublicPort: Send + Sync {
    /// Every workflow run at `commit`, with its jobs. Complete or an error, never a part.
    fn runs_at<'a>(
        &'a self,
        repo: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Vec<WorkflowRun>>>;

    /// Every comment on item `number`. Complete or an error, never a part.
    fn comments<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<Vec<PublicComment>>>;

    fn post_comment<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<()>>;

    /// Delete comment `id`; one already gone is not an error.
    fn delete_comment<'a>(&'a self, repo: &'a str, id: u64) -> BoxFuture<'a, Result<()>>;

    fn item_state<'a>(&'a self, repo: &'a str, number: u64) -> BoxFuture<'a, Result<ItemState>>;
}

/// REST provider for the public side, GitHub or Forgejo dialect.
pub struct HttpPublicProvider {
    client: reqwest::Client,
    provider: ForgeProvider,
    api_base: String,
    owner: String,
    token: Option<String>,
}

impl HttpPublicProvider {
    pub fn new(resolved: &ResolvedForge, token: Option<String>) -> Result<Self> {
        let api_base = match resolved.provider {
            ForgeProvider::Github => {
                require_github_api_base(resolved.api_base.as_deref(), &resolved.profile_id)?
            }
            ForgeProvider::Forgejo => resolved
                .api_base
                .as_deref()
                .map(|b| b.trim().trim_end_matches('/').to_string())
                .ok_or_else(|| {
                    invalid(format!(
                        "Forgejo profile {:?} requires api_base",
                        resolved.profile_id
                    ))
                })?,
        };
        reqwest::Url::parse(&api_base).map_err(|_| invalid("api_base must be a valid URL"))?;
        Ok(Self {
            client: build_http_client()?,
            provider: resolved.provider,
            api_base,
            owner: resolved.owner.clone(),
            token,
        })
    }

    fn name(&self) -> &'static str {
        match self.provider {
            ForgeProvider::Github => "GitHub",
            ForgeProvider::Forgejo => "Forgejo",
        }
    }

    fn repo_url(&self, repo: &str) -> String {
        format!("{}/repos/{}/{repo}", self.api_base, self.owner)
    }

    fn request(&self, method: reqwest::Method, url: &str) -> Result<reqwest::RequestBuilder> {
        let url = check_same_api_base(&self.api_base, url)?;
        let accept = match self.provider {
            ForgeProvider::Github => "application/vnd.github+json",
            ForgeProvider::Forgejo => "application/json",
        };
        let mut req = self
            .client
            .request(method, &url)
            .header(reqwest::header::ACCEPT, accept)
            .header(reqwest::header::USER_AGENT, "hgl-ai");
        if let Some(tok) = &self.token {
            let value = match self.provider {
                ForgeProvider::Github => format!("Bearer {tok}"),
                ForgeProvider::Forgejo => format!("token {tok}"),
            };
            req = req.header(reqwest::header::AUTHORIZATION, value);
        }
        Ok(req)
    }

    fn status_error(&self, status: reqwest::StatusCode) -> Error {
        let name = self.name();
        match status {
            reqwest::StatusCode::UNAUTHORIZED => {
                Error::Auth(format!("{name} authentication failed"))
            }
            reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS => {
                Error::RateLimited(format!("{name} API request refused"))
            }
            reqwest::StatusCode::NOT_FOUND => Error::BoundedReadNotFound,
            s => invalid(format!("{name} API returned HTTP {}", s.as_u16())),
        }
    }

    /// GET one page; returns the JSON and the next page, if any.
    async fn get_page(&self, url: &str) -> Result<(Value, Option<String>)> {
        let resp = self
            .request(reqwest::Method::GET, url)?
            .send()
            .await
            .map_err(|_| invalid(format!("{} API request failed", self.name())))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(self.status_error(status));
        }
        let next = extract_next_link_from_headers(resp.headers(), &self.api_base)?;
        let bytes = read_bounded_body(resp).await?;
        let value = serde_json::from_slice(&bytes)
            .map_err(|_| invalid(format!("invalid JSON from the {} API", self.name())))?;
        Ok((value, next))
    }

    /// GET every page of a list. `field` names the array inside an object page, if any.
    async fn get_all(&self, first: String, field: Option<&str>) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut next = Some(first);
        let mut pages = 0usize;
        while let Some(url) = next.take() {
            pages += 1;
            if pages > MAX_PAGES {
                return Err(invalid(format!(
                    "{} list exceeds {MAX_PAGES} pages; refusing a partial answer",
                    self.name()
                )));
            }
            let (value, link) = self.get_page(&url).await?;
            let items = match field {
                Some(f) => value.get(f).cloned().unwrap_or(Value::Null),
                None => value,
            };
            let Value::Array(items) = items else {
                return Err(invalid(format!(
                    "unexpected list shape from the {} API",
                    self.name()
                )));
            };
            out.extend(items);
            next = link;
        }
        Ok(out)
    }

    async fn send_write(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<reqwest::StatusCode> {
        let mut req = self.request(method, url)?;
        if let Some(b) = body {
            let bytes =
                serde_json::to_vec(&b).map_err(|_| invalid("cannot encode a request body"))?;
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| invalid(format!("{} API request failed", self.name())))?;
        let status = resp.status();
        let _ = read_bounded_body(resp).await;
        Ok(status)
    }
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn parse_comment(v: &Value) -> Result<PublicComment> {
    let id = v
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("comment without an id"))?;
    let author = v
        .get("user")
        .map(|u| str_field(u, "login"))
        .unwrap_or_default();
    let mut body = str_field(v, "body");
    if body.len() > MAX_COMMENT_BYTES {
        let mut cut = MAX_COMMENT_BYTES;
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
    }
    Ok(PublicComment {
        id,
        author,
        created_at: str_field(v, "created_at"),
        body,
    })
}

impl ReleasePublicPort for HttpPublicProvider {
    fn runs_at<'a>(
        &'a self,
        repo: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Vec<WorkflowRun>>> {
        Box::pin(async move {
            hgl_ai_proto::check_head(commit)?;
            if self.provider != ForgeProvider::Github {
                return Err(Error::Unsupported(format!(
                    "cannot satisfy: the {} provider does not report the jobs of a run at a commit (FORGE-9)",
                    self.name()
                )));
            }
            let runs = self
                .get_all(
                    format!(
                        "{}/actions/runs?head_sha={commit}&per_page={PAGE}",
                        self.repo_url(repo)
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
                    .get_all(
                        format!(
                            "{}/actions/runs/{id}/jobs?per_page={PAGE}",
                            self.repo_url(repo)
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
                .get_all(
                    format!(
                        "{}/issues/{number}/comments?per_page={PAGE}",
                        self.repo_url(repo)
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
            let status = self
                .send_write(
                    reqwest::Method::POST,
                    &format!("{}/issues/{number}/comments", self.repo_url(repo)),
                    Some(serde_json::json!({ "body": body })),
                )
                .await?;
            if status.is_success() {
                Ok(())
            } else {
                Err(self.status_error(status))
            }
        })
    }

    fn delete_comment<'a>(&'a self, repo: &'a str, id: u64) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let status = self
                .send_write(
                    reqwest::Method::DELETE,
                    &format!("{}/issues/comments/{id}", self.repo_url(repo)),
                    None,
                )
                .await?;
            if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
                Ok(())
            } else {
                Err(self.status_error(status))
            }
        })
    }

    fn item_state<'a>(&'a self, repo: &'a str, number: u64) -> BoxFuture<'a, Result<ItemState>> {
        Box::pin(async move {
            let (v, _) = self
                .get_page(&format!("{}/issues/{number}", self.repo_url(repo)))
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

impl ProfileRoutingPort {
    fn public_provider(&self, repo: &str) -> Result<HttpPublicProvider> {
        let (resolved, token) = self.api_target(repo)?;
        HttpPublicProvider::new(&resolved, Some(token))
    }
}

impl ReleasePublicPort for ProfileRoutingPort {
    fn runs_at<'a>(
        &'a self,
        repo: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Vec<WorkflowRun>>> {
        Box::pin(async move { self.public_provider(repo)?.runs_at(repo, commit).await })
    }

    fn comments<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<Vec<PublicComment>>> {
        Box::pin(async move { self.public_provider(repo)?.comments(repo, number).await })
    }

    fn post_comment<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.public_provider(repo)?
                .post_comment(repo, number, body)
                .await
        })
    }

    fn delete_comment<'a>(&'a self, repo: &'a str, id: u64) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.public_provider(repo)?.delete_comment(repo, id).await })
    }

    fn item_state<'a>(&'a self, repo: &'a str, number: u64) -> BoxFuture<'a, Result<ItemState>> {
        Box::pin(async move { self.public_provider(repo)?.item_state(repo, number).await })
    }
}

#[cfg(test)]
#[path = "public_tests.rs"]
mod tests;
