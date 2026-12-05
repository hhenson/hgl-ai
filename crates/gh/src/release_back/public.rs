//! Public-side reads and replies for release-back (§12.6 steps 5 and 7, FORGE-9, FORGE-11; #836).
//!
//! A result-oriented port (FORGE-2): callers ask for the runs seen at a commit, the comments
//! on an item, an item's state, and to post or delete a comment. Providers own transport,
//! pagination and authentication; an entry a provider cannot meet is [`Error::Unsupported`].

use hgl_ai_config::{ForgeProvider, ResolvedRepo};
use serde_json::Value;

use super::checks::{JobResult, WorkflowRun};
use super::port::{
    BoxFuture, MAX_API_BYTES, ProfileRoutingPort, request_failed, require_github_api_base,
};
use crate::forge::http::{
    Flow, Http, Links, Method, Pages, Paging, Reply, Request, Transport, check_same_api_base,
    next_link_checked,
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
    http: Http,
    provider: ForgeProvider,
    api_base: String,
    owner: String,
    token: Option<String>,
}

impl HttpPublicProvider {
    pub fn new(resolved: &ResolvedRepo, token: Option<String>) -> Result<Self> {
        let configured = (!resolved.api_base.is_empty()).then_some(resolved.api_base.as_str());
        let api_base = match resolved.provider {
            ForgeProvider::Github => require_github_api_base(configured, &resolved.profile_id)?,
            ForgeProvider::Forgejo => configured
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
            http: Http::new()?,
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

    /// One request to `url`, checked against the API base first.
    async fn send(&self, method: Method, url: &str, body: Option<&Value>) -> Result<Reply> {
        let url = check_same_api_base(&self.api_base, url)?;
        let accept = match self.provider {
            ForgeProvider::Github => "application/vnd.github+json",
            ForgeProvider::Forgejo => "application/json",
        };
        let authorization = self.token.as_ref().map(|tok| match self.provider {
            ForgeProvider::Github => format!("Bearer {tok}"),
            ForgeProvider::Forgejo => format!("token {tok}"),
        });
        self.http
            .send(Request {
                method,
                url: &url,
                accept,
                authorization: authorization.as_deref(),
                body,
                max: MAX_API_BYTES,
            })
            .await
            .map_err(request_failed(format!(
                "{} API request failed",
                self.name()
            )))
    }

    fn status_error(&self, status: u16) -> Error {
        let name = self.name();
        match status {
            401 => Error::Auth(format!("{name} authentication failed")),
            403 | 429 => Error::RateLimited(format!("{name} API request refused")),
            404 => Error::BoundedReadNotFound,
            s => invalid(format!("{name} API returned HTTP {s}")),
        }
    }

    /// A successful reply, or its status's error.
    fn success(&self, reply: Reply) -> Result<Reply> {
        if (200..300).contains(&reply.status) {
            Ok(reply)
        } else {
            Err(self.status_error(reply.status))
        }
    }

    fn json(&self, reply: &Reply) -> Result<Value> {
        serde_json::from_str(&reply.body)
            .map_err(|_| invalid(format!("invalid JSON from the {} API", self.name())))
    }

    /// GET one object; its JSON. A next link it carries is checked, as on any page.
    async fn get_one(&self, url: &str) -> Result<Value> {
        let reply = self.success(self.send(Method::Get, url, None).await?)?;
        next_link_checked(&reply, &self.api_base)?;
        self.json(&reply)
    }

    /// GET every page of a list. `field` names the array inside an object page, if any.
    async fn get_all(&self, first: String, field: Option<&str>) -> Result<Vec<Value>> {
        let name = self.name();
        let over_cap = || {
            invalid(format!(
                "{name} list exceeds {MAX_PAGES} pages; refusing a partial answer"
            ))
        };
        let mut pages = Pages::new(
            first,
            Paging {
                what: name,
                links: Links::Checked(&self.api_base),
                max_pages: MAX_PAGES,
                // Each page is bounded; the cap bounds their total.
                max_total: MAX_PAGES * MAX_API_BYTES,
                over_cap: Some(&over_cap),
            },
        );
        let mut out = Vec::new();
        while let Some(url) = pages.next_url()? {
            let reply = self.success(self.send(Method::Get, &url, None).await?)?;
            pages.receive(&reply)?;
            let value = self.json(&reply)?;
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
            pages.advance(&reply, Flow::Follow)?;
        }
        Ok(out)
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
            let body = serde_json::json!({ "body": body });
            let reply = self
                .send(
                    Method::Post,
                    &format!("{}/issues/{number}/comments", self.repo_url(repo)),
                    Some(&body),
                )
                .await?;
            self.success(reply).map(|_| ())
        })
    }

    fn delete_comment<'a>(&'a self, repo: &'a str, id: u64) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let reply = self
                .send(
                    Method::Delete,
                    &format!("{}/issues/comments/{id}", self.repo_url(repo)),
                    None,
                )
                .await?;
            if reply.status == 404 {
                return Ok(());
            }
            self.success(reply).map(|_| ())
        })
    }

    fn item_state<'a>(&'a self, repo: &'a str, number: u64) -> BoxFuture<'a, Result<ItemState>> {
        Box::pin(async move {
            let v = self
                .get_one(&format!("{}/issues/{number}", self.repo_url(repo)))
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
