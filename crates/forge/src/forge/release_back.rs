//! Release-back's forge port (FORGE-2, FORGE-9, FORGE-10, FORGE-11, FORGE-16; #820, #836,
//! #839, #847): the result-oriented traits and types, the per-repository routing port and
//! the shared HTTP glue of the public side. The GitHub answers live in
//! [`github::release_back`](super::github::release_back) and the Forgejo answers in
//! [`forgejo::release_back`](super::forgejo::release_back) (§13 step 2, hgl-ai#948);
//! `release_back::port` and `release_back::public` re-export what moved.
//!
//! Callers ask only for domain facts ("what merged pull requests correspond to these
//! merge commits?", "what is the Git endpoint for this repository?"). Providers own
//! transport, host routing, pagination, authentication, and API dialect; no capability
//! flags or provider-specific details cross the port boundary. The auth header and media
//! type are the provider's (CRATE-2).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hgl_ai_config::{ForgeProvider, ResolvedRepo};
use hgl_ai_proto::repo_key;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::exec::GhCli;
use crate::forge::forgejo::release_back::{ForgejoProvider, ForgejoPublicProvider};
use crate::forge::git::{GitAuth, GitEndpoint};
use crate::forge::github::release_back::{
    GithubProvider, GithubPublicProvider, require_github_api_base,
};
use crate::forge::http::{
    Flow, Http, Links, Method, Pages, Paging, Reply, Request, Transport, check_same_api_base,
    next_link_checked,
};
use crate::{Error, Result, Settings, invalid};

/// One job of a hosted workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobResult {
    pub name: String,
    /// `queued`, `in_progress`, `completed`, ...
    pub status: String,
    /// Set once `status` is `completed`: `success`, `failure`, `skipped`, `cancelled`, ...
    pub conclusion: Option<String>,
}

/// One hosted workflow run seen at the candidate's commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    /// Path of the workflow file, for example `.github/workflows/ci.yml`.
    pub workflow_path: String,
    /// The event that started the run (`push`, `workflow_dispatch`, ...).
    pub event: String,
    /// The branch the run was started for.
    pub head_branch: String,
    pub head_sha: String,
    pub jobs: Vec<JobResult>,
}

/// Largest reply body read for one page or object.
pub(crate) const MAX_API_BYTES: usize = 1 << 20;
const MAX_PAGES: usize = 50;
pub(crate) const PAGE_LIMIT: usize = 50;

/// Per-page item count of the public-side reads.
pub(crate) const PAGE: usize = 100;
/// Longest comment body read back (PC-4); longer bodies are cut, never echoed whole.
pub(crate) const MAX_COMMENT_BYTES: usize = 64 * 1024;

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

    /// Version promotion requires a complete blocker read on the working forge.
    fn check_version_blockers<'a>(&'a self, _repo: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Err(Error::Unsupported("working release blockers".into())) })
    }

    /// Only a verified closed, unmerged version PR releases a pending reservation.
    /// Missing evidence leaves it reserved.
    fn closed_version_pull<'a>(
        &'a self,
        _repo: &'a str,
        _number: u64,
        _branch: &'a str,
        _head: &'a str,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async { Ok(false) })
    }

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

/// Read and trim a credential token file without exposing its content on failure.
pub fn read_token_file(path: &str) -> Result<String> {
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

pub fn basic_git_auth(token: &str) -> GitAuth {
    let encoded = STANDARD.encode(format!("x-access-token:{token}"));
    GitAuth::HttpAuthHeader(format!("Basic {encoded}"))
}

/// A transport failure as `msg`, the one bound kept: an over-large reply stays
/// [`Error::ResponseTooLarge`]. The failure's own text is not carried.
pub(crate) fn request_failed(msg: impl Into<String>) -> impl FnOnce(Error) -> Error {
    let msg = msg.into();
    move |e| match e {
        Error::ResponseTooLarge => e,
        _ => invalid(msg),
    }
}

/// The bounds of one of release-back's paged reads; `over_cap` is its page-cap error.
pub(crate) fn paging<'a>(
    what: &'a str,
    api_base: &'a str,
    over_cap: &'a (dyn Fn() -> Error + Send + Sync),
) -> Paging<'a> {
    Paging {
        what,
        links: Links::Checked(api_base),
        max_pages: MAX_PAGES,
        // Each page is bounded; the cap bounds their total.
        max_total: MAX_PAGES * MAX_API_BYTES,
        over_cap: Some(over_cap),
    }
}

/// A JSON body, or `msg`.
pub(crate) fn json_body(reply: &Reply, msg: &str) -> Result<Value> {
    serde_json::from_str(&reply.body).map_err(|_| invalid(msg))
}

/// How the public side sends its token (CRATE-2: the auth header is the provider's).
#[derive(Clone, Copy)]
pub(crate) enum AuthStyle {
    Bearer,
    ForgejoToken,
}

/// Shared HTTP glue of the public-side answers: checked requests against one API base,
/// status errors, JSON and the paged reads. Each provider's answer owns its name, media
/// type and auth header.
pub(crate) struct PublicHttp {
    http: Http,
    api_base: String,
    owner: String,
    token: Option<String>,
    name: &'static str,
    accept: &'static str,
    style: AuthStyle,
}

impl PublicHttp {
    pub(crate) fn new(
        api_base: String,
        owner: String,
        name: &'static str,
        accept: &'static str,
        style: AuthStyle,
        token: Option<String>,
    ) -> Result<Self> {
        reqwest::Url::parse(&api_base).map_err(|_| invalid("api_base must be a valid URL"))?;
        Ok(Self {
            http: Http::new()?,
            api_base,
            owner,
            token,
            name,
            accept,
            style,
        })
    }

    pub(crate) fn repo_url(&self, repo: &str) -> String {
        format!("{}/repos/{}/{repo}", self.api_base, self.owner)
    }

    /// One request to `url`, checked against the API base first.
    pub(crate) async fn send(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Reply> {
        let url = check_same_api_base(&self.api_base, url)?;
        let authorization = self.token.as_ref().map(|tok| match self.style {
            AuthStyle::Bearer => format!("Bearer {tok}"),
            AuthStyle::ForgejoToken => format!("token {tok}"),
        });
        self.http
            .send(Request {
                method,
                url: &url,
                accept: self.accept,
                authorization: authorization.as_deref(),
                body,
                max: MAX_API_BYTES,
            })
            .await
            .map_err(request_failed(format!("{} API request failed", self.name)))
    }

    pub(crate) fn status_error(&self, status: u16) -> Error {
        let name = self.name;
        match status {
            401 => Error::Auth(format!("{name} authentication failed")),
            403 | 429 => Error::RateLimited(format!("{name} API request refused")),
            404 => Error::BoundedReadNotFound,
            s => invalid(format!("{name} API returned HTTP {s}")),
        }
    }

    /// A successful reply, or its status's error.
    pub(crate) fn success(&self, reply: Reply) -> Result<Reply> {
        if (200..300).contains(&reply.status) {
            Ok(reply)
        } else {
            Err(self.status_error(reply.status))
        }
    }

    pub(crate) fn json(&self, reply: &Reply) -> Result<Value> {
        serde_json::from_str(&reply.body)
            .map_err(|_| invalid(format!("invalid JSON from the {} API", self.name)))
    }

    /// GET one object; its JSON. A next link it carries is checked, as on any page.
    pub(crate) async fn get_one(&self, url: &str) -> Result<Value> {
        let reply = self.success(self.send(Method::Get, url, None).await?)?;
        next_link_checked(&reply, &self.api_base)?;
        self.json(&reply)
    }

    /// GET every page of a list. `field` names the array inside an object page, if any.
    pub(crate) async fn get_all(&self, first: String, field: Option<&str>) -> Result<Vec<Value>> {
        let name = self.name;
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
                    self.name
                )));
            };
            out.extend(items);
            pages.advance(&reply, Flow::Follow)?;
        }
        Ok(out)
    }
}

pub(crate) fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

pub(crate) fn parse_comment(v: &Value) -> Result<PublicComment> {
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

type GhFactory = Arc<dyn Fn(Option<&str>) -> std::result::Result<GhCli, Box<Error>> + Send + Sync>;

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

enum VersionFork {
    Github(Box<GithubProvider<GhCli>>),
    Forgejo(Box<super::forgejo::ForgejoForge<'static>>),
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

    /// Resolve API identity from the profile first, including legacy profiles
    /// that derive it from clone_url. Only Git uses the destination override.
    pub fn version_target(&self, repo: &str) -> Result<super::ResolvedRepo> {
        let mut target = super::ResolvedRepo::from_config(self.resolved_target(repo)?);
        if let Some(url) = self.url_override(repo) {
            target.clone_url = url.to_owned();
        }
        Ok(target)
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
    pub fn api_target(&self, repo: &str) -> Result<(ResolvedRepo, String)> {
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

    /// Owner-invoked publication has its own single-repository grant.
    pub fn publication_token(&self, repo: &str) -> Result<String> {
        let file = self
            .settings
            .release_config
            .as_ref()
            .and_then(|r| r.repos.get(&repo_key(repo)))
            .and_then(|r| r.publication_token_file.as_deref())
            .ok_or_else(|| {
                Error::Auth(
                    "configure the fleet App publication_token_file for this release repository"
                        .into(),
                )
            })?;
        super::github::read_role_token(&hgl_ai_config::expand(file)?)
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

    /// Read working metadata using the release service's fork credential.
    /// Never fall back to an ambient login or the public App.
    fn version_fork(&self, repo: &str) -> Result<VersionFork> {
        if self.role != PortRole::WorkingFork {
            return Err(invalid("version gate requires the working forge"));
        }
        let target = self.resolved_target(repo)?;
        let file = self
            .credential_file_for(&target)
            .ok_or_else(|| Error::Auth("missing working release credential".into()))?;
        let target = super::ResolvedRepo::from_config(target);
        match target.provider {
            ForgeProvider::Github => Ok(VersionFork::Github(Box::new(GithubProvider::new_http(
                target.owner,
                target.api_base,
                target.clone_url,
                Some(read_token_file(file)?),
            )?))),
            ForgeProvider::Forgejo => {
                let credential = super::RoleCredential {
                    token_file: Some(hgl_ai_config::expand(file)?),
                    ..Default::default()
                };
                Ok(VersionFork::Forgejo(Box::new(super::forgejo_provider(
                    target, credential,
                )?)))
            }
        }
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

    fn public_provider(&self, repo: &str) -> Result<Box<dyn ReleasePublicPort>> {
        let (resolved, token) = self.api_target(repo)?;
        Ok(match resolved.provider {
            ForgeProvider::Forgejo => Box::new(ForgejoPublicProvider::new(&resolved, Some(token))?),
            ForgeProvider::Github => Box::new(GithubPublicProvider::new(&resolved, Some(token))?),
        })
    }
}

impl ReleaseForgePort for ProfileRoutingPort {
    fn check_version_blockers<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let blocked = match self.version_fork(repo)? {
                VersionFork::Github(fork) => fork.release_blocked(repo).await?,
                VersionFork::Forgejo(fork) => fork.release_blocked(repo).await?,
            };
            if blocked {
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
        use super::Forge;
        Box::pin(async move {
            let full = self.version_target(repo)?.full_name();
            let found = match self.version_fork(repo)? {
                VersionFork::Github(fork) => fork.pull_identity(repo, number).await?,
                VersionFork::Forgejo(fork) => fork.pull_identity(repo, number).await?,
            };
            let pr = found.pr;
            Ok(pr.state == "closed"
                && !pr.merged
                && pr.number == number
                && pr.branch == branch
                && pr.head == head
                && pr.base == "main"
                && pr.head_is_on(&full)
                && found
                    .base_repo
                    .is_some_and(|b| b.eq_ignore_ascii_case(&full)))
        })
    }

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

pub(crate) fn non_empty_owner(owner: &str) -> Option<String> {
    let trimmed = owner.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub(crate) fn build_merged_pr(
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
pub fn extract_pr_number(repo: &str, subject: &str, message: &str) -> Option<u64> {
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
pub fn extract_closed_issues(default_repo: &str, text: &str) -> Vec<IssueRef> {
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
pub fn extract_author_seats(text: &str) -> Vec<String> {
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
