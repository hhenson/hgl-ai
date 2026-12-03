//! The Forgejo provider's writes (FORGE-2, slice 3b) and FORGE-5's thread resolution.
//!
//! Forgejo's API makes no commit, tree or ref, and cannot run a check again: a merge into a
//! branch, a gitlink commit and a rerun of a check run cannot be satisfied here. Everything
//! else is one write, with the reads it needs to answer, the fence checked right before it.
//! Errors carry the status and a fixed description, never the reply body or the token.
//!
//! A review thread is named by its opening comment's link
//! ([`crate::forge::ReviewThreadComment::discussion_url`]). Its resolution is the hub record
//! of [`super::findings`]; a reply on it carries a marker made from that record, so a retry
//! finds its own reply instead of posting another.

use serde_json::{Value, json};

use super::findings::{self, Resolved};
use super::transport::{Method, Reply};
use super::{Conversation, ForgejoForge, MAX_JSON, check_sha, parse_review, resp, sha_at, str_at};
use crate::forge::{
    BranchMerge, BranchMergeOutcome, CommentOutcome, CreatedIssue, ForgeWrite, GitlinkCommit,
    IssueRef, NewIssue, NewPullRequest, OpenedPullRequest, PostedComment, PublishedBranch, Rerun,
    ReviewSubmission, ReviewVerdict, ThreadReply, ThreadResolution,
};
use crate::guard::Guard;
use crate::{Error, Result, invalid};

/// Forgejo's default work-in-progress prefix: a pull request so titled is a draft.
const DRAFT_PREFIX: &str = "WIP: ";
/// Longest reply taken (Forgejo's own limit is larger).
const MAX_REPLY: usize = 32 * 1024;

/// A label name that is one safe path segment.
fn label_name(label: &str) -> Result<&str> {
    if label.is_empty()
        || label.len() > 255
        || label
            .chars()
            .any(|c| c.is_control() || "/?#%\\".contains(c))
        || label == "."
        || label == ".."
    {
        return Err(invalid("invalid label name"));
    }
    Ok(label)
}

/// A head given as input: 40 hex digits, or refused before anything is read or written.
fn input_head(head: &str) -> Result<()> {
    hgl_ai_proto::check_head(head).map_err(|_| invalid("invalid commit ID"))
}

/// The operation key's marker line, which a retry finds again (as the GitHub provider's).
fn key_marker(key: &str) -> Result<String> {
    if key.is_empty()
        || key.len() > 128
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:/-".contains(c))
    {
        return Err(invalid("invalid operation key"));
    }
    Ok(format!("<!-- hgl-ai-key:{key} -->"))
}

/// The error for a write the forge answered with `status`.
fn refused(what: &str, status: u16) -> Error {
    match status {
        401 | 403 => Error::Auth(format!(
            "the forge refused the write credential for {what} (HTTP {status})"
        )),
        429 => Error::RateLimited(format!("forge {what}")),
        _ => resp(what, &format!("HTTP {status}")),
    }
}

fn json_of(what: &str, reply: &Reply) -> Result<Value> {
    serde_json::from_str(&reply.body).map_err(|_| resp(what, "invalid JSON"))
}

impl ForgejoForge<'_> {
    /// One authenticated write. The caller maps the status.
    async fn send(&self, method: Method, relative: &str, body: Option<&Value>) -> Result<Reply> {
        let token = self
            .token
            .as_deref()
            .ok_or_else(|| Error::Auth("no forge write credential for this repository".into()))?;
        self.transport
            .send(method, &self.url(relative), body, token, MAX_JSON)
            .await
    }

    /// A write that must answer one of `ok`; its JSON reply.
    async fn write(
        &self,
        what: &str,
        method: Method,
        relative: &str,
        body: &Value,
        ok: &[u16],
    ) -> Result<Value> {
        let reply = self.send(method, relative, Some(body)).await?;
        if !ok.contains(&reply.status) {
            return Err(refused(what, reply.status));
        }
        json_of(what, &reply)
    }

    /// Every label of `repo`, name to ID, from its complete list.
    async fn label_ids(&self, repo: &str) -> Result<Vec<(String, u64)>> {
        let api = self.repo_api(repo)?;
        let labels = self.list("labels", &format!("{api}/labels")).await?;
        let mut out: Vec<(String, u64)> = Vec::with_capacity(labels.len());
        for l in &labels {
            let (Some(n), Some(id)) = (
                l.get("name").and_then(Value::as_str),
                l.get("id").and_then(Value::as_u64),
            ) else {
                return Err(resp("labels", "label without a name or id"));
            };
            if out.iter().any(|(m, _)| m == n) {
                return Err(resp("labels", "two labels share a name"));
            }
            out.push((n.to_owned(), id));
        }
        Ok(out)
    }

    async fn label_id(&self, repo: &str, name: &str) -> Result<Option<u64>> {
        Ok(self
            .label_ids(repo)
            .await?
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, id)| id))
    }

    async fn comment(&self, repo: &str, number: u64, body: &str) -> Result<CommentOutcome> {
        let api = self.repo_api(repo)?;
        let reply = self
            .send(
                Method::Post,
                &format!("{api}/issues/{number}/comments"),
                Some(&json!({ "body": body })),
            )
            .await
            // A transport that cannot write: this entry cannot be satisfied.
            .map_err(|e| match e {
                Error::Unsupported(_) => Error::Unsupported("post_comment".into()),
                e => e,
            })?;
        match reply.status {
            200 | 201 => {
                // The comment is made; an answer that does not read is not a failure of it.
                let created_at = json_of("comment", &reply)
                    .ok()
                    .and_then(|v| {
                        v.get("created_at")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .filter(|s| !s.is_empty());
                Ok(CommentOutcome::Posted(PostedComment { created_at }))
            }
            // No right to comment, the item is gone, or the conversation is locked.
            403 | 404 | 423 => {
                tracing::warn!(
                    "{repo}#{number}: the forge declined the comment (HTTP {})",
                    reply.status
                );
                Ok(CommentOutcome::Declined)
            }
            status => Err(refused("comment", status)),
        }
    }

    /// `post_comment`'s comment, or an error when the forge declined it.
    pub(super) async fn post_comment_or_fail(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<PostedComment> {
        match self.comment(repo, number, body).await? {
            CommentOutcome::Posted(p) => Ok(p),
            CommentOutcome::Declined => Err(Error::Auth(
                "the forge declined the comment (no right to it, or the item is gone)".into(),
            )),
        }
    }

    /// The first comment's ID of thread link `thread`, which must be one of pull request
    /// `number`'s; anything else is refused before any request.
    fn thread_id(&self, repo: &str, number: u64, thread: &str) -> Result<u64> {
        let pr_url = format!(
            "{}/{}/pulls/{number}/files",
            self.web_base(),
            self.full(repo)
        );
        thread
            .strip_prefix(&pr_url)
            .and_then(|rest| rest.strip_prefix("#issuecomment-"))
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|id| id.parse::<u64>().ok())
            .filter(|id| *id != 0)
            .ok_or_else(|| invalid("not a thread of this pull request"))
    }

    /// The pull request's head now.
    async fn head_now(&self, repo: &str, number: u64) -> Result<String> {
        let pr = self.pr_value(repo, number, MAX_JSON).await?;
        sha_at(&pr, "/head/sha")
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| resp("pull request", "no head"))
    }

    /// The conversation thread `id` opens, if the pull request has one.
    async fn conversation(&self, repo: &str, number: u64, id: u64) -> Result<Option<Conversation>> {
        Ok(self
            .conversations(repo, number)
            .await?
            .into_iter()
            .find(|c| c.id == id))
    }
}

/// The comment in `c` after its first that carries `marker`.
fn carrying<'a>(c: &'a Conversation, marker: &str) -> Option<&'a Value> {
    c.comments.iter().skip(1).find(|m| {
        m.get("body")
            .and_then(Value::as_str)
            .is_some_and(|b| b.contains(marker))
    })
}

impl ForgeWrite for ForgejoForge<'_> {
    async fn merge_into_branch(
        &self,
        _repo: &str,
        _merge: &BranchMerge,
        _fence: &Guard<'_>,
    ) -> Result<BranchMergeOutcome> {
        Err(Error::Unsupported("merge_into_branch".into()))
    }

    async fn post_comment_unless_declined(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<CommentOutcome> {
        self.comment(repo, number, body).await
    }

    async fn add_label(&self, repo: &str, number: u64, label: &str) -> Result<()> {
        let label = label_name(label)?;
        let api = self.repo_api(repo)?;
        let now = self
            .write(
                "labels",
                Method::Post,
                &format!("{api}/issues/{number}/labels"),
                &json!({ "labels": [label] }),
                &[200, 201],
            )
            .await?;
        // Forgejo skips a name the repository does not define; the answer is the issue's labels.
        let has = now.as_array().is_some_and(|list| {
            list.iter()
                .any(|l| l.get("name").and_then(Value::as_str) == Some(label))
        });
        if has {
            Ok(())
        } else {
            Err(invalid(format!(
                "{repo}#{number}: label {label} was not added (not defined in the repository?)"
            )))
        }
    }

    async fn remove_label(&self, repo: &str, number: u64, label: &str) -> Result<()> {
        let label = label_name(label)?;
        let issue = IssueRef::new(self.full(repo), number);
        let Some(labels) = crate::forge::Forge::issue_labels(self, &issue).await? else {
            return Err(resp("labels", "HTTP 404 not found"));
        };
        if !labels.iter().any(|l| l == label) {
            return Ok(());
        }
        // By ID: a label named like a number is never taken for another label's ID.
        let id = self
            .label_id(repo, label)
            .await?
            .ok_or_else(|| resp("labels", "the issue's label is not in the repository"))?;
        let api = self.repo_api(repo)?;
        let reply = self
            .send(
                Method::Delete,
                &format!("{api}/issues/{number}/labels/{id}"),
                None,
            )
            .await?;
        match reply.status {
            200 | 204 => Ok(()),
            status => Err(refused("labels", status)),
        }
    }

    async fn repo_label_names(&self, repo: &str) -> Result<Vec<String>> {
        Ok(self
            .label_ids(repo)
            .await?
            .into_iter()
            .map(|(n, _)| n)
            .collect())
    }

    async fn rename_label(&self, repo: &str, from: &str, to: &str) -> Result<()> {
        let from = label_name(from)?;
        let to = label_name(to)?;
        let id = self
            .label_id(repo, from)
            .await?
            .ok_or_else(|| invalid(format!("{repo}: no label named {from}")))?;
        let api = self.repo_api(repo)?;
        let renamed = self
            .write(
                "labels",
                Method::Patch,
                &format!("{api}/labels/{id}"),
                &json!({ "name": to }),
                &[200],
            )
            .await?;
        if renamed.get("name").and_then(Value::as_str) == Some(to) {
            Ok(())
        } else {
            Err(resp("labels", "the label was not renamed"))
        }
    }

    async fn open_pull_request(
        &self,
        repo: &str,
        request: &NewPullRequest,
    ) -> Result<OpenedPullRequest> {
        let api = self.repo_api(repo)?;
        let title = if request.draft {
            format!("{DRAFT_PREFIX}{}", request.title)
        } else {
            request.title.clone()
        };
        let made = self
            .write(
                "pull request",
                Method::Post,
                &format!("{api}/pulls"),
                &json!({
                    "title": title,
                    "body": request.body,
                    "head": request.branch,
                    "base": request.base,
                }),
                &[201],
            )
            .await?;
        let number = made
            .get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n != 0)
            .ok_or_else(|| resp("pull request", "no pull request number"))?;
        let head = sha_at(&made, "/head/sha")
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| resp("pull request", "no head of 40 hex"))?;
        Ok(OpenedPullRequest { number, head })
    }

    async fn retitle_pull_request(&self, repo: &str, number: u64, title: &str) -> Result<()> {
        let api = self.repo_api(repo)?;
        let current = self.pr_value(repo, number, MAX_JSON).await?;
        // A draft stays a draft: its prefix is kept.
        let draft = current.get("draft").and_then(Value::as_bool) == Some(true)
            || current
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|t| t.starts_with(DRAFT_PREFIX));
        let title = if draft && !title.starts_with(DRAFT_PREFIX) {
            format!("{DRAFT_PREFIX}{title}")
        } else {
            title.to_owned()
        };
        self.write(
            "pull request",
            Method::Patch,
            &format!("{api}/pulls/{number}"),
            &json!({ "title": title }),
            &[200, 201],
        )
        .await?;
        Ok(())
    }

    async fn publish_gitlink_commit(
        &self,
        _repo: &str,
        _commit: &GitlinkCommit,
        _fence: &Guard<'_>,
    ) -> Result<PublishedBranch> {
        Err(Error::Unsupported("publish_gitlink_commit".into()))
    }

    async fn resolve_review_thread(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        fence: &Guard<'_>,
    ) -> Result<ThreadResolution> {
        input_head(expected_head)?;
        let id = self.thread_id(repo, number, thread)?;
        let Some(store) = self.findings else {
            return Err(Error::Unsupported("resolve_review_thread".into()));
        };
        let key = self.thread_key(repo, number, id);
        // A retry after the resolution was recorded writes nothing, whatever the head is now.
        if let Some((record, _)) = findings::read(store, &key).await?
            && record.resolved.is_some()
        {
            return Ok(ThreadResolution::AlreadyResolved);
        }
        let head = self.head_now(repo, number).await?;
        if !head.eq_ignore_ascii_case(expected_head) {
            return Ok(ThreadResolution::HeadMoved { head });
        }
        if self.conversation(repo, number, id).await?.is_none() {
            return Ok(ThreadResolution::NotFound);
        }
        let (mut record, revision) = findings::ensure_open(store, &key).await?;
        if record.resolved.is_some() {
            return Ok(ThreadResolution::AlreadyResolved);
        }
        record.resolved = Some(Resolved { head });
        fence.check("resolving the review thread").await?;
        if findings::replace(store, &key, &record, revision)
            .await?
            .is_some()
        {
            return Ok(ThreadResolution::Resolved);
        }
        // Another writer changed the record first: resolved by it, or an error.
        match findings::read(store, &key).await? {
            Some((r, _)) if r.resolved.is_some() => Ok(ThreadResolution::AlreadyResolved),
            _ => Err(resp(
                "thread resolve",
                "the record changed; not resolved, nothing written",
            )),
        }
    }

    async fn reply_to_review_thread(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        body: &str,
        fence: &Guard<'_>,
    ) -> Result<ThreadReply> {
        input_head(expected_head)?;
        let id = self.thread_id(repo, number, thread)?;
        if body.trim().is_empty() || body.len() > MAX_REPLY {
            return Err(invalid("a reply of 1 byte to 32 KiB"));
        }
        let head = self.head_now(repo, number).await?;
        if !head.eq_ignore_ascii_case(expected_head) {
            return Ok(ThreadReply::HeadMoved { head });
        }
        let Some(c) = self.conversation(repo, number, id).await? else {
            return Ok(ThreadReply::NotFound);
        };
        // With the hub, the reply is once across a restart: it carries a marker only the
        // record knows, found on the thread before any post; a claim at the revision read
        // lets one of two identical replies started together post.
        let marked = match self.findings {
            Some(store) => {
                let key = self.thread_key(repo, number, id);
                let (mut record, revision) = findings::ensure_open(store, &key).await?;
                let marker = findings::reply_marker(&record, body);
                if let Some(made) = carrying(&c, &marker) {
                    return Ok(ThreadReply::Posted(PostedComment {
                        created_at: str_at(made, "/created_at").filter(|s| !s.is_empty()),
                    }));
                }
                record.claims += 1;
                if findings::replace(store, &key, &record, revision)
                    .await?
                    .is_none()
                {
                    return Err(resp(
                        "thread reply",
                        "another reply to this thread is in progress; nothing written",
                    ));
                }
                Some(marker)
            }
            None => None,
        };
        let text = match &marked {
            Some(marker) => format!("{}\n\n{marker}", body.trim_end()),
            None => body.to_owned(),
        };
        // A reply is a comment on the same file and line, so it joins the conversation.
        let mut comment = json!({ "path": c.path, "body": text });
        if c.signed > 0 {
            comment["new_position"] = json!(c.signed);
        } else {
            comment["old_position"] = json!(-c.signed);
        }
        let mut review = json!({ "event": "COMMENT", "body": "", "comments": [comment] });
        if let Some(commit) =
            sha_at(&c.first, "/original_commit_id").or_else(|| sha_at(&c.first, "/commit_id"))
        {
            review["commit_id"] = json!(commit);
        }
        let api = self.repo_api(repo)?;
        fence.check("replying on the review thread").await?;
        let sent = self
            .send(
                Method::Post,
                &format!("{api}/pulls/{number}/reviews"),
                Some(&review),
            )
            .await?;
        if !(200..300).contains(&sent.status) {
            return Err(refused("thread reply", sent.status));
        }
        let Some(marker) = marked else {
            let created_at = json_of("thread reply", &sent)
                .ok()
                .and_then(|v| str_at(&v, "/submitted_at"))
                .filter(|s| !s.is_empty());
            return Ok(ThreadReply::Posted(PostedComment { created_at }));
        };
        // The reply is known by its marker on the thread, not by the write's answer.
        let c = self
            .conversation(repo, number, id)
            .await?
            .ok_or_else(|| resp("thread reply", "the thread is gone"))?;
        let made = carrying(&c, &marker)
            .ok_or_else(|| resp("thread reply", "the reply is not on the thread"))?;
        Ok(ThreadReply::Posted(PostedComment {
            created_at: str_at(made, "/created_at").filter(|s| !s.is_empty()),
        }))
    }

    async fn submit_review(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        verdict: ReviewVerdict,
        body: &str,
        fence: &Guard<'_>,
    ) -> Result<ReviewSubmission> {
        input_head(expected_head)?;
        let head = self.head_now(repo, number).await?;
        if !head.eq_ignore_ascii_case(expected_head) {
            return Ok(ReviewSubmission::HeadMoved { head });
        }
        let event = match verdict {
            ReviewVerdict::Approve => "APPROVED",
            ReviewVerdict::RequestChanges => "REQUEST_CHANGES",
            ReviewVerdict::Comment => "COMMENT",
        };
        let api = self.repo_api(repo)?;
        fence.check("submitting the review").await?;
        let made = self
            .write(
                "review",
                Method::Post,
                &format!("{api}/pulls/{number}/reviews"),
                &json!({ "commit_id": expected_head, "event": event, "body": body }),
                &[200, 201],
            )
            .await?;
        let review = parse_review(&made)?;
        if !review
            .commit
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(expected_head))
        {
            return Err(resp("review", "recorded on another commit"));
        }
        Ok(ReviewSubmission::Submitted(review))
    }

    async fn create_issue(
        &self,
        repo: &str,
        issue: &NewIssue,
        fence: &Guard<'_>,
    ) -> Result<CreatedIssue> {
        let marker = key_marker(&issue.key)?;
        let api = self.repo_api(repo)?;
        // Issues updated since a little before the first attempt: complete, whatever the
        // clocks say about when an attempt made one.
        let since = (issue.first_attempt - chrono::Duration::minutes(10))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let items = self
            .list(
                "issues",
                &format!("{api}/issues?state=all&type=issues&since={since}"),
            )
            .await?;
        for item in &items {
            if item.get("pull_request").is_some_and(|p| !p.is_null()) {
                continue;
            }
            if item["body"].as_str().is_some_and(|b| b.contains(&marker)) {
                let number = item["number"]
                    .as_u64()
                    .filter(|n| *n != 0)
                    .ok_or_else(|| resp("issues", "issue without a number"))?;
                return Ok(CreatedIssue {
                    number,
                    created: false,
                });
            }
        }
        // Forgejo takes label IDs; a name the repository lacks is refused before the write.
        let ids = if issue.labels.is_empty() {
            Vec::new()
        } else {
            let known = self.label_ids(repo).await?;
            issue
                .labels
                .iter()
                .map(|name| {
                    known
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, id)| *id)
                        .ok_or_else(|| invalid(format!("{repo}: no label named {name}")))
                })
                .collect::<Result<Vec<u64>>>()?
        };
        fence.check("creating the issue").await?;
        let made = self
            .write(
                "issue",
                Method::Post,
                &format!("{api}/issues"),
                &json!({
                    "title": issue.title,
                    "body": format!("{}\n\n{marker}\n", issue.body.trim_end()),
                    "labels": ids,
                }),
                &[201],
            )
            .await?;
        let number = made
            .get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n != 0)
            .ok_or_else(|| resp("issue", "no issue number"))?;
        Ok(CreatedIssue {
            number,
            created: true,
        })
    }

    async fn rerun_check(
        &self,
        repo: &str,
        head: &str,
        name: &str,
        _fence: &Guard<'_>,
    ) -> Result<Rerun> {
        check_sha("rerun", head)?;
        let checks = crate::forge::Forge::commit_checks(self, repo, head).await?;
        let Some(check) = checks.iter().find(|c| c.name == name) else {
            return Ok(Rerun::NotFound);
        };
        if check.is_commit_status() {
            return Ok(Rerun::NotRerunnable);
        }
        // Forgejo's API has no request to run a check again.
        Err(Error::Unsupported("rerun_check".into()))
    }
}
