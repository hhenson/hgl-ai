//! The Forgejo answers to slice 2b's per-repository reads (#830, #832 PR 2): each is
//! complete or an error, from Forgejo's REST API.

use serde_json::Value;

use super::{ForgejoForge, MAX_JSON, check_sha, parse_pr, resp, sha_at, str_at};
use crate::forge::github;
use crate::forge::{
    BranchPull, BranchPulls, CheckRun, CheckSummary, Checks, Comment, CommentRecord, Conversation,
    Forge, HeadCommit, InlineComment, IssueSummary, MergedPull, OpenPull, OpenPullEvidence,
    PullIdentity, RepoFile, Review,
};
use crate::{Result, invalid};

/// Largest single issue or pull request read.
const ITEM_MAX: usize = 1 << 20;

impl ForgejoForge<'_> {
    /// The commit `sha` with how it was made, or `None` when it does not exist. Forgejo's API
    /// makes no merge into a branch, so the train's merges there are made by Git and never
    /// carry the instance's signature: `signed_by_forge` is `None`, and the train does not
    /// take any head for its own merge (fails closed). Recognising them is #919's provider
    /// record (architect ruling on #832, comment 31218).
    pub(super) async fn read_head_commit(
        &self,
        repo: &str,
        sha: &str,
    ) -> Result<Option<HeadCommit>> {
        check_sha("commit", sha)?;
        let api = self.repo_api(repo)?;
        let Some(c) = self
            .get_opt(
                "commit",
                &format!("{api}/git/commits/{sha}?stat=false&verification=true&files=false"),
                MAX_JSON,
            )
            .await?
        else {
            return Ok(None);
        };
        if sha_at(&c, "/sha") != Some(sha) {
            return Err(resp("git/commits", "reply names a different commit"));
        }
        let parents = super::parse_parents("git/commits", &c)?;
        Ok(Some(HeadCommit {
            sha: sha.to_owned(),
            headline: str_at(&c, "/commit/message")
                .map(|m| m.lines().next().unwrap_or("").to_owned()),
            author: str_at(&c, "/author/login").filter(|l| !l.is_empty()),
            signature_valid: c
                .pointer("/commit/verification/verified")
                .and_then(Value::as_bool),
            signed_by_forge: None,
            parent_count: Some(parents.len() as u64),
            first_parent: parents.first().cloned(),
        }))
    }

    pub(super) async fn read_issue(&self, repo: &str, number: u64) -> Result<Option<IssueSummary>> {
        let api = self.repo_api(repo)?;
        let what = "issue";
        let Some(v) = self
            .get_opt(what, &format!("{api}/issues/{number}"), ITEM_MAX)
            .await?
        else {
            return Ok(None);
        };
        if v.get("number").and_then(Value::as_u64) != Some(number) {
            return Err(invalid("an issue read answered for another number"));
        }
        let state = v["state"]
            .as_str()
            .filter(|s| matches!(*s, "open" | "closed"))
            .ok_or_else(|| invalid("invalid issue response"))?;
        Ok(Some(IssueSummary {
            number,
            title: v["title"].as_str().map(String::from),
            state: state.to_owned(),
            is_pull_request: !matches!(v.get("pull_request"), None | Some(Value::Null)),
            labels: super::labels_of(what, &v)?,
            body: v["body"].as_str().map(String::from),
            author: str_at(&v, "/user/login"),
            created_at: v["created_at"].as_str().map(String::from),
        }))
    }

    /// Positive evidence for a branch that advanced after landing. Forgejo 15 may
    /// return any one PR for the pair, so this cannot replace the ancestry check.
    pub async fn merged_pr(&self, repo: &str, base: &str, branch: &str) -> Result<bool> {
        let segment = |name: &str| {
            hgl_ai_proto::check_branch(name).map_err(|_| invalid("invalid PR branch"))?;
            Ok::<String, crate::Error>(
                url::form_urlencoded::byte_serialize(name.as_bytes()).collect(),
            )
        };
        let path = format!(
            "{}/pulls/{}/{}",
            self.repo_api(repo)?,
            segment(base)?,
            segment(branch)?
        );
        let Some(pull) = self.get_opt("branch PR", &path, ITEM_MAX).await? else {
            return Ok(false);
        };
        let slug = self.full(repo);
        if pull["head"]["ref"] != branch
            || pull["base"]["ref"] != base
            || ["head", "base"].iter().any(|side| {
                !pull[*side]["repo"]["full_name"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&slug))
            })
        {
            return Err(invalid("branch PR identity mismatch"));
        }
        match (pull["state"].as_str(), pull["merged"].as_bool()) {
            (Some("closed"), Some(merged)) => Ok(merged),
            (Some("open"), Some(false)) => Ok(false),
            _ => Err(invalid("invalid branch PR state")),
        }
    }

    /// This repository's pull requests on `branch` in the asked state: Forgejo cannot
    /// filter by head branch, so the whole list for the state is read and filtered.
    pub(super) async fn read_branch_pulls(
        &self,
        repo: &str,
        branch: &str,
        which: BranchPulls,
    ) -> Result<Vec<BranchPull>> {
        let api = self.repo_api(repo)?;
        let slug = self.full(repo);
        let state = match which {
            BranchPulls::Open => "open",
            BranchPulls::Merged => "closed",
            BranchPulls::Any => "all",
        };
        let what = "pull requests by branch";
        let list = self
            .list(what, &format!("{api}/pulls?state={state}"))
            .await
            .map_err(|_| invalid("PR lookup failed"))?;
        let mut found = Vec::new();
        for pull in &list {
            if which == BranchPulls::Merged {
                match pull.get("merged") {
                    Some(Value::Bool(true)) => {}
                    Some(Value::Bool(false)) => continue,
                    _ => return Err(invalid("invalid PR response")),
                }
            }
            let field = |path| {
                pull.pointer(path)
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("invalid PR response"))
            };
            if field("/head/ref")? != branch {
                continue;
            }
            let head_repo = match pull.pointer("/head/repo") {
                Some(Value::Null) | None => continue,
                Some(r) => r["full_name"]
                    .as_str()
                    .ok_or_else(|| invalid("invalid PR response"))?,
            };
            if !head_repo.eq_ignore_ascii_case(&slug) {
                continue;
            }
            let head = field("/head/sha")?;
            hgl_ai_proto::check_head(head).map_err(|_| invalid("invalid PR response"))?;
            found.push(BranchPull {
                number: pull["number"]
                    .as_u64()
                    .ok_or_else(|| invalid("invalid PR response"))?,
                head: head.to_owned(),
                branch: branch.to_owned(),
                head_repo: Some(head_repo.to_owned()),
                base: pull["base"]["ref"].as_str().map(String::from),
                body: pull["body"].as_str().unwrap_or("").to_owned(),
            });
        }
        Ok(found)
    }

    /// Forgejo associates no pull request with a commit it holds: the merged ones whose
    /// final head is `sha`, from every closed pull request.
    pub(super) async fn read_merged_pulls_holding(
        &self,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<MergedPull>> {
        hgl_ai_proto::check_head(sha).map_err(|_| invalid("invalid commit id"))?;
        let api = self.repo_api(repo)?;
        let list = self
            .list("closed pull requests", &format!("{api}/pulls?state=closed"))
            .await?;
        let bad = || invalid("a closed pull request row without its identity");
        let mut found = Vec::new();
        for pull in &list {
            match pull.get("merged") {
                Some(Value::Bool(true)) => {}
                Some(Value::Bool(false)) => continue,
                _ => return Err(bad()),
            }
            let head = sha_at(pull, "/head/sha").ok_or_else(bad)?;
            if !head.eq_ignore_ascii_case(sha) {
                continue;
            }
            found.push(MergedPull {
                number: pull["number"]
                    .as_u64()
                    .filter(|n| *n != 0)
                    .ok_or_else(bad)?,
                head: head.to_owned(),
            });
        }
        Ok(found)
    }

    pub(super) async fn read_open_pulls(&self, repo: &str) -> Result<Vec<OpenPull>> {
        let api = self.repo_api(repo)?;
        let list = self
            .list("open pull requests", &format!("{api}/pulls?state=open"))
            .await?;
        list.iter()
            .map(|pr| {
                let bad = || invalid("an open pull request row without its identity");
                let source = pr["head"].get("repo").ok_or_else(bad)?;
                let head_repo = match source {
                    Value::Null => None,
                    repo => Some(repo["full_name"].as_str().ok_or_else(bad)?.to_owned()),
                };
                let head = sha_at(pr, "/head/sha").ok_or_else(bad)?;
                if pr["state"] != "open" {
                    return Err(bad());
                }
                Ok(OpenPull {
                    author: pr["user"]["login"].as_str().map(str::to_owned),
                    number: pr["number"].as_u64().filter(|n| *n != 0).ok_or_else(bad)?,
                    head: head.to_owned(),
                    branch: pr["head"]["ref"]
                        .as_str()
                        .filter(|b| !b.is_empty())
                        .ok_or_else(bad)?
                        .to_owned(),
                    head_repo,
                    draft: pr["draft"].as_bool().ok_or_else(bad)?,
                })
            })
            .collect()
    }

    pub(super) async fn read_comment_records(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Vec<CommentRecord>> {
        let api = self.repo_api(repo)?;
        let list = self
            .list("issue comments", &format!("{api}/issues/{number}/comments"))
            .await?;
        list.iter()
            .map(|v| {
                let id = v["id"]
                    .as_u64()
                    .ok_or_else(|| invalid("missing comment id"))?;
                if !v["body"].is_string() {
                    return Err(invalid("incomplete comment"));
                }
                Ok(CommentRecord {
                    id,
                    comment: Comment::from_rest(v),
                })
            })
            .collect()
    }

    pub(super) async fn read_pull_identity(&self, repo: &str, number: u64) -> Result<PullIdentity> {
        let raw = self.pr_value(repo, number, ITEM_MAX).await?;
        let pr = parse_pr(&raw)?;
        if pr.number != number {
            return Err(invalid("a pull request read answered for another number"));
        }
        Ok(PullIdentity {
            pr,
            author: raw["user"]["login"].as_str().map(String::from),
            body: raw["body"].as_str().unwrap_or_default().to_owned(),
            base_repo: raw["base"]["repo"]["full_name"].as_str().map(String::from),
        })
    }

    pub(super) async fn read_gitlink(
        &self,
        repo: &str,
        path: &str,
        rev: &str,
    ) -> Result<Option<String>> {
        let query = crate::forge::contents_query(path, rev)?;
        let api = self.repo_api(repo)?;
        match self
            .get_opt("submodule", &format!("{api}/{query}"), ITEM_MAX)
            .await?
        {
            None => Ok(None),
            Some(v) => crate::forge::github::gitlink_of(&v),
        }
    }

    /// The file at `path` in `rev` (#926): Forgejo's contents API answers as GitHub's does.
    pub(super) async fn read_file(
        &self,
        repo: &str,
        path: &str,
        rev: &str,
    ) -> Result<Option<RepoFile>> {
        let query = crate::forge::contents_query(path, rev)?;
        let api = self.repo_api(repo)?;
        match self
            .get_opt("file", &format!("{api}/{query}"), github::FILE_MAX)
            .await?
        {
            None => Ok(None),
            Some(v) => github::repo_file_of(&v, path).map(Some),
        }
    }

    /// The pull request's review comments (#926), each conversation's opening comment first:
    /// Forgejo names no comment a reply, so a later comment of a conversation is one.
    pub(super) async fn read_inline_comments(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Vec<InlineComment>> {
        let mut out = Vec::new();
        for c in self.conversations(repo, number).await? {
            for (i, comment) in c.comments.iter().enumerate() {
                out.push(InlineComment {
                    author: str_at(comment, "/user/login").unwrap_or_default(),
                    created_at: str_at(comment, "/created_at"),
                    reply: i > 0,
                    commit: sha_at(comment, "/original_commit_id")
                        .or_else(|| sha_at(comment, "/commit_id"))
                        .map(str::to_owned),
                    path: Some(c.path.clone()),
                    line: u64::try_from(c.signed).ok().filter(|line| *line > 0),
                });
            }
        }
        Ok(out)
    }

    /// The login of this provider's own credential: the principal its writes are made as
    /// (FORGE-2, one writer identity; [`crate::forge::ForgeWrite::writer_login`]).
    pub(super) async fn read_account(&self) -> Result<String> {
        let v = self.get("account", "user", ITEM_MAX).await?;
        v["login"]
            .as_str()
            .filter(|login| !login.is_empty())
            .map(String::from)
            .ok_or_else(|| invalid("invalid account response"))
    }

    /// Every open pull request with the evidence a round or the train judges it on, each
    /// read complete: its comments, reviews, review threads (every one unresolved until
    /// FORGE-5's record, slice 3b), labels, head commit and the checks at its head.
    pub(super) async fn read_open_pull_evidence(
        &self,
        repo: &str,
    ) -> Result<Vec<OpenPullEvidence>> {
        let api = self.repo_api(repo)?;
        let list = self
            .list("open pull requests", &format!("{api}/pulls?state=open"))
            .await?;
        let mut out = Vec::with_capacity(list.len());
        for pr in &list {
            let bad = || invalid("an open pull request row without its identity");
            let number = pr["number"].as_u64().filter(|n| *n != 0).ok_or_else(bad)?;
            if pr["state"] != "open" {
                return Err(bad());
            }
            let head = sha_at(pr, "/head/sha").ok_or_else(bad)?.to_owned();
            let text = |path: &str| {
                pr.pointer(path)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(bad)
            };
            let branch = text("/head/ref")?;
            let base = text("/base/ref")?;
            let base_repo = text("/base/repo/full_name")?;
            let cross_repository = pr
                .pointer("/head/repo/full_name")
                .and_then(Value::as_str)
                .is_none_or(|h| !h.eq_ignore_ascii_case(&base_repo));
            let labels = super::labels_of("open pull requests", pr)?;
            let read = self
                .read_comment_records(repo, number)
                .await?
                .into_iter()
                .map(|r| r.comment)
                .collect();
            let reviews = self
                .list("reviews", &format!("{api}/pulls/{number}/reviews"))
                .await?
                .iter()
                .map(review_of)
                .collect();
            let unresolved_threads = self
                .review_threads(repo, number)
                .await?
                .iter()
                .filter(|t| !t.resolved)
                .count() as u64;
            let head_commit = self.read_head_commit(repo, &head).await?;
            let checks = check_summary(&self.commit_checks(repo, &head).await?);
            out.push(OpenPullEvidence {
                author: pr["user"]["login"].as_str().map(str::to_owned),
                number,
                draft: pr["draft"].as_bool().ok_or_else(bad)?,
                head,
                branch,
                cross_repository,
                base,
                url: pr["html_url"].as_str().unwrap_or_default().to_owned(),
                labels,
                labels_complete: true,
                unresolved_threads,
                conversation: Conversation { read, gap: None },
                reviews,
                head_commit,
                checks,
                lines: pr["additions"].as_u64().zip(pr["deletions"].as_u64()),
            });
        }
        Ok(out)
    }
}

/// A Forgejo review in the vocabulary the review-bot and Ready logic read.
fn review_of(v: &Value) -> Review {
    let state = if v["dismissed"].as_bool() == Some(true) {
        "DISMISSED"
    } else {
        match v["state"].as_str().unwrap_or("") {
            "REQUEST_CHANGES" => "CHANGES_REQUESTED",
            "COMMENT" => "COMMENTED",
            other => other,
        }
    };
    Review {
        author: v["user"]["login"].as_str().unwrap_or("").to_owned(),
        commit: v["commit_id"].as_str().map(String::from),
        state: state.to_owned(),
        url: v["html_url"].as_str().map(String::from),
    }
}

/// The checks at a head from its latest statuses: none means no checks; any failure fails,
/// all passed passes, otherwise pending.
fn check_summary(checks: &[CheckRun]) -> Option<CheckSummary> {
    if checks.is_empty() {
        return None;
    }
    let passed = checks.iter().filter(|c| c.passed()).count() as u64;
    let state = if checks.iter().any(CheckRun::failed) {
        Checks::Fail
    } else if passed == checks.len() as u64 {
        Checks::Pass
    } else {
        Checks::Pending
    };
    Some(CheckSummary {
        state,
        counts: Some((passed, checks.len() as u64)),
    })
}
