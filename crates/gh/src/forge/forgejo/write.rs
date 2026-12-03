//! The Forgejo provider's writes (FORGE-2, slice 3b) and FORGE-5's `thread resolve`.
//!
//! Forgejo's API has no Git data writes (no commit, tree or ref creation), so a merge into
//! a branch and a gitlink commit cannot be satisfied here. Everything else is one request,
//! with the reads it needs to answer. Errors carry the status and a fixed description,
//! never the reply body or the token.

use serde_json::{Value, json};

use super::findings::{self, Resolved};
use super::transport::{Method, Reply};
use super::{ForgejoForge, MAX_JSON, check_sha, resp, sha_at};
use crate::forge::{
    BranchMerge, BranchMergeOutcome, CommentOutcome, ForgeWrite, GitlinkCommit, IssueRef,
    NewPullRequest, PostedComment, PublishedBranch, ThreadResolution, ThreadResolveOutcome,
};
use crate::{Error, Result, invalid};

/// Forgejo's default work-in-progress prefix: a pull request so titled is a draft.
const DRAFT_PREFIX: &str = "WIP: ";
/// Longest resolution reply taken (Forgejo's comment limit is larger).
const MAX_REPLY: usize = 32 * 1024;

/// A label name that is one safe path segment and never read as a label ID.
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

    /// The ID of label `name` in `repo`, from its complete list.
    async fn label_id(&self, repo: &str, name: &str) -> Result<Option<u64>> {
        let api = self.repo_api(repo)?;
        let labels = self.list("labels", &format!("{api}/labels")).await?;
        let mut found = None;
        for l in &labels {
            let (Some(n), Some(id)) = (
                l.get("name").and_then(Value::as_str),
                l.get("id").and_then(Value::as_u64),
            ) else {
                return Err(resp("labels", "label without a name or id"));
            };
            if n == name && found.replace(id).is_some() {
                return Err(resp("labels", "two labels share a name"));
            }
        }
        Ok(found)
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
                // The comment is made; a reply that does not read is not a failure of it.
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

    /// Post `post_comment`'s comment, or fail when the forge declined it.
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

    /// Another resolve wrote the record first: resolved if it finished, else an error (it is
    /// still replying; nothing was written here).
    async fn lost_race(
        &self,
        store: &dyn findings::FindingStore,
        key: &findings::ThreadKey,
    ) -> Result<ThreadResolveOutcome> {
        match findings::read(store, key).await? {
            Some((record, _)) if record.resolved.is_some() => Ok(ThreadResolveOutcome::Resolved),
            _ => Err(resp(
                "thread resolve",
                "another resolve of this thread is in progress; nothing written",
            )),
        }
    }

    /// The ID of the comment carrying `marker` in conversation `thread`, if one does.
    async fn reply_with(
        &self,
        repo: &str,
        number: u64,
        thread: u64,
        marker: &str,
    ) -> Result<Option<u64>> {
        let conversations = self.conversations(repo, number).await?;
        let Some(c) = conversations.iter().find(|c| c.id == thread) else {
            return Err(resp(
                "thread resolve",
                "the thread is gone from the pull request",
            ));
        };
        Ok(c.comments
            .iter()
            .skip(1)
            .find(|m| {
                m.get("body")
                    .and_then(Value::as_str)
                    .is_some_and(|b| b.contains(marker))
            })
            .and_then(|m| m.get("id").and_then(Value::as_u64)))
    }
}

impl ForgeWrite for ForgejoForge<'_> {
    async fn resolve_thread(
        &self,
        repo: &str,
        r: &ThreadResolution,
    ) -> Result<ThreadResolveOutcome> {
        check_sha("thread resolve", &r.head)?;
        if r.reply.trim().is_empty() || r.reply.len() > MAX_REPLY {
            return Err(invalid("a resolution needs a reply of at most 32 KiB"));
        }
        let Some(store) = self.findings else {
            return Err(Error::Unsupported("resolve_thread".into()));
        };
        let key = self.thread_key(repo, r.number, r.thread);
        // A retry after the resolution was recorded writes nothing, whatever the head is now.
        if let Some((record, _)) = findings::read(store, &key).await?
            && record.resolved.is_some()
        {
            return Ok(ThreadResolveOutcome::AlreadyResolved);
        }
        let pr = self.pr_value(repo, r.number, MAX_JSON).await?;
        let head = sha_at(&pr, "/head/sha")
            .ok_or_else(|| resp("pull request", "no head"))?
            .to_owned();
        if !head.eq_ignore_ascii_case(&r.head) {
            return Ok(ThreadResolveOutcome::HeadMoved { head });
        }
        let conversations = self.conversations(repo, r.number).await?;
        let Some(c) = conversations.iter().find(|c| c.id == r.thread) else {
            return Ok(ThreadResolveOutcome::NoSuchThread);
        };
        let (mut record, mut revision) = findings::ensure_open(store, &key).await?;
        if record.resolved.is_some() {
            return Ok(ThreadResolveOutcome::AlreadyResolved);
        }
        let marker = findings::marker_line(&record);
        let reply = match self.reply_with(repo, r.number, r.thread, &marker).await? {
            Some(id) => id,
            None => {
                // Claim the thread at the revision read: of two resolves that start
                // together, the one whose claim loses posts nothing.
                record.claims += 1;
                revision = match findings::replace(store, &key, &record, revision).await? {
                    Some(rev) => rev,
                    None => return self.lost_race(store, &key).await,
                };
                let mut comment = json!({
                    "path": c.path,
                    "body": format!("{}\n\n{marker}", r.reply.trim_end()),
                });
                if c.signed > 0 {
                    comment["new_position"] = json!(c.signed);
                } else {
                    comment["old_position"] = json!(-c.signed);
                }
                let mut review = json!({ "event": "COMMENT", "body": "", "comments": [comment] });
                if let Some(commit) = sha_at(&c.first, "/original_commit_id")
                    .or_else(|| sha_at(&c.first, "/commit_id"))
                {
                    review["commit_id"] = json!(commit);
                }
                let api = self.repo_api(repo)?;
                let sent = self
                    .send(
                        Method::Post,
                        &format!("{api}/pulls/{}/reviews", r.number),
                        Some(&review),
                    )
                    .await?;
                if !(200..300).contains(&sent.status) {
                    return Err(refused("thread reply", sent.status));
                }
                // The reply is known by its marker on the thread, not by the write's answer.
                self.reply_with(repo, r.number, r.thread, &marker)
                    .await?
                    .ok_or_else(|| resp("thread resolve", "the reply is not on the thread"))?
            }
        };
        record.resolved = Some(Resolved {
            head: head.to_ascii_lowercase(),
            reply,
        });
        match findings::replace(store, &key, &record, revision).await? {
            Some(_) => Ok(ThreadResolveOutcome::Resolved),
            None => self.lost_race(store, &key).await,
        }
    }

    async fn merge_into_branch(
        &self,
        _repo: &str,
        _merge: &BranchMerge,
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
        let api = self.repo_api(repo)?;
        self.list("labels", &format!("{api}/labels"))
            .await?
            .iter()
            .map(|l| {
                l.get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| resp("labels", "label without a name"))
            })
            .collect()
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

    async fn open_pull_request(&self, repo: &str, request: &NewPullRequest) -> Result<u64> {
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
        made.get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n != 0)
            .ok_or_else(|| resp("pull request", "no pull request number"))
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
    ) -> Result<PublishedBranch> {
        Err(Error::Unsupported("publish_gitlink_commit".into()))
    }
}
