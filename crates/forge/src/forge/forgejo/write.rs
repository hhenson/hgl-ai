//! The Forgejo provider's writes (FORGE-2, slice 3b) and FORGE-5's thread resolution.
//!
//! Forgejo's API makes no commit, tree or ref, and cannot run a check again. Through the API
//! alone, `merge_into_branch`, `finish_branch_merge` and `publish_gitlink_commit` are not met
//! yet: they return cannot satisfy until #919 meets them by Git. `rerun_check` of a check run
//! stays unmet (FORGE-5, FORGE-9). Everything else is one write, with the reads it needs to
//! answer, the fence checked right before it.
//! Errors carry the status and a fixed description, never the reply body or the token.
//!
//! A review thread is named by its [`crate::forge::ReviewThread::id`] (its starter comment's
//! ID, stable across reads); what a read saw is [`crate::forge::ReviewThread::seen`];
//! another pull request's thread is not found. Its resolution is the hub record of
//! [`super::findings`], bound to the head asked for on both sides of the closure. A reply is
//! claimed in that record by one owner, posted on the head asked for, and carries a marker
//! made from the record, so a retry finds it instead of posting another.

use hgl_ai_proto::review_thread::{MAX_REPLY, REPLY_MARKER_BYTES};
use serde_json::{Value, json};

use super::findings::{self, Coverage, Disposition, Read, Resolved};
use super::{
    Claimed, Conversation, DRAFT_PREFIX, ForgejoForge, MAX_JSON, check_sha, parse_review, resp,
    reviewed_at, sha_at, str_at,
};
use crate::forge::Fence;
use crate::forge::http::{Method, Reply, Request};
use crate::forge::{
    BranchMerge, BranchMergeOutcome, CommentOutcome, CreatedIssue, ForgeWrite, GitlinkCommit,
    IssueRef, NewIssue, NewPullRequest, OpenedPullRequest, PostedComment, PublishedBranch, Rerun,
    ReviewSubmission, ReviewVerdict, ThreadReply, ThreadResolution,
};
use crate::{Error, Result, invalid};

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
pub(super) fn refused(what: &str, status: u16) -> Error {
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
    pub(super) async fn send(
        &self,
        method: Method,
        relative: &str,
        body: Option<&Value>,
    ) -> Result<Reply> {
        let token = self
            .token
            .as_deref()
            .ok_or_else(|| Error::Auth("no forge write credential for this repository".into()))?;
        self.send_as(token, method, relative, body).await
    }

    pub(super) async fn send_as(
        &self,
        token: &str,
        method: Method,
        relative: &str,
        body: Option<&Value>,
    ) -> Result<Reply> {
        let authorization = format!("token {token}");
        self.transport
            .send(Request::write(
                method,
                &self.url(relative),
                body,
                Some(&authorization),
                MAX_JSON,
            ))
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

    /// The ID of the label `name` names, matched ignoring ASCII case as `labels::migrate`
    /// folds it. Two labels that differ only in case are ambiguous: refused, not guessed at.
    async fn label_id(&self, repo: &str, name: &str) -> Result<Option<u64>> {
        let mut found = None;
        for (n, id) in self.label_ids(repo).await? {
            if !n.eq_ignore_ascii_case(name) {
                continue;
            }
            if found.is_some() {
                return Err(invalid(format!(
                    "{repo}: more than one label matches {name} ignoring case"
                )));
            }
            found = Some(id);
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
            401 | 403 | 404 | 423 => {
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

    /// The pull request's head now.
    pub(super) async fn head_now(&self, repo: &str, number: u64) -> Result<String> {
        let pr = self.pr_value(repo, number, MAX_JSON).await?;
        sha_at(&pr, "/head/sha")
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| resp("pull request", "no head"))
    }

    /// Confirm the head after a thread write. Forgejo cannot make the write and this read
    /// atomic, so a move is an error that says the write was made.
    async fn check_thread_head_after(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        operation: &'static str,
    ) -> Result<()> {
        let head = self.head_now(repo, number).await?;
        if !head.eq_ignore_ascii_case(expected_head) {
            return Err(Error::ThreadWriteHeadMoved { operation, head });
        }
        Ok(())
    }

    /// The conversation a thread ID names on pull request `number`, if it has one, and the
    /// version the ID was read at (the newest comment then, other than this provider's own
    /// replies), if it names one. Another pull request's thread is not found.
    async fn conversation(
        &self,
        repo: &str,
        number: u64,
        thread: &str,
    ) -> Result<Option<(Conversation, Option<u64>)>> {
        let Some((id, version)) = thread_id(thread) else {
            return Ok(None);
        };
        Ok(self
            .conversations(repo, number)
            .await?
            .into_iter()
            .find(|c| c.id == id)
            .map(|c| (c, version)))
    }

    /// Record that this reply is on the thread: the record's pending claim for it is cleared
    /// and the comment is remembered as the provider's own (so it opens nothing). Retried on
    /// another writer's change, up to a bound.
    async fn settle(
        &self,
        store: &dyn findings::FindingStore,
        key: &findings::ThreadKey,
        head: &str,
        digest: &str,
        conversation: &Conversation,
        reply: u64,
    ) -> Result<u64> {
        for _ in 0..3 {
            let Some((mut record, revision)) = findings::read(store, key).await? else {
                return Err(Error::FindingChanged("reply settlement"));
            };
            let ours = record
                .pending
                .as_ref()
                .is_some_and(|p| p.head == head && p.reply == digest);
            if !ours {
                if !record.replies.contains(&reply) {
                    return Err(Error::FindingChanged("reply ownership"));
                }
                // A settled ID proves an earlier POST. It cannot lend a
                // competing writer's live claim revision to this closure.
                let Some(p) = &record.pending else {
                    return Ok(revision);
                };
                if self.now().saturating_sub(p.at) <= findings::CLAIM_TTL {
                    return Err(Error::FindingChanged("pending reply claim"));
                }
                // Retire an abandoned claim by CAS. Preserve its reply if
                // it was posted but its acknowledgement was lost. Without the
                // login, or with an unverifiable reply, the claim is kept.
                if conversation.writer_unread {
                    return Err(login_unreadable());
                }
                match conversation.claimed(Some(&record)) {
                    Claimed::Reply(made) => {
                        record.add_reply(made["id"].as_u64().expect("validated comment id"));
                    }
                    Claimed::Unverified => {
                        return Err(Error::FindingChanged("pending reply claim"));
                    }
                    Claimed::None => {}
                }
            }
            record.pending = None;
            record.add_reply(reply);
            if let Some(rev) = findings::replace(store, key, &record, revision).await? {
                return Ok(rev);
            }
        }
        Err(Error::FindingChanged("reply settlement"))
    }

    /// Resolve thread `thread` at `expected_head`, covering it as far as `seen` (the version
    /// the caller read) when given: a thread that holds a later comment than `seen`, other
    /// than the provider's own reply, is refused with nothing written.
    async fn resolve_at(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        seen: Option<Read>,
        fence: &Fence<'_>,
    ) -> Result<ThreadResolution> {
        input_head(expected_head)?;
        let Some(store) = self.findings else {
            return Err(Error::Unsupported("resolve_review_thread".into()));
        };
        let Some((c, _)) = self.conversation(repo, number, thread).await? else {
            return Ok(ThreadResolution::NotFound);
        };
        let key = self.thread_key(repo, number, c.id);
        // One snapshot of the record decides both: first whether the caller's read is older
        // than the thread (a question came after what it authorized: refused, even when what
        // it read is already resolved), then whether this is a retry of a confirmed
        // resolution at the requested head (nothing written).
        let snapshot = findings::read(store, &key).await?;
        let read = snapshot.as_ref().map(|(record, _)| record);
        let own = c.own_replies(read);
        let target = c.newest_other(&own);
        let current = c.read(read, &own);
        let receipt = seen.as_ref().and_then(|s| s.receipt.as_ref());
        let disposition = receipt.map(|(d, _)| d);
        if seen.as_ref().is_some_and(|v| v.version != current.version) {
            return Err(Error::FindingChanged("conversation check"));
        }
        if !c.has_disposition(disposition) {
            return Err(Error::FindingChanged("disposition check"));
        }
        let mut head = self.head_now(repo, number).await?;
        if !head.eq_ignore_ascii_case(expected_head) {
            return Ok(ThreadResolution::HeadMoved { head });
        }
        // Keep the revision used for the conversation check through the closing CAS.
        let (mut record, revision) = match snapshot {
            Some(found) => found,
            None => {
                let found = findings::ensure_open(store, &key).await?;
                // Another resolver may have published while we opened the record.
                if found.0.resolved.is_some() {
                    head = self.head_now(repo, number).await?;
                    if !head.eq_ignore_ascii_case(expected_head) {
                        return Ok(ThreadResolution::HeadMoved { head });
                    }
                }
                found
            }
        };
        let opened_after = match record.coverage_at(target, Some(&head), &c, &own) {
            Coverage::Resolved => {
                if disposition.is_some()
                    && record
                        .publication
                        .as_ref()
                        .and_then(|p| p.disposition.as_ref())
                        != disposition
                {
                    return Err(Error::FindingChanged("concurrent disposition"));
                }
                return Ok(ThreadResolution::AlreadyResolved);
            }
            Coverage::Open { after } => after,
        };
        if seen
            .as_ref()
            .is_some_and(|s| s.publication != current.publication)
            || receipt.is_some_and(|(_, rev)| *rev != revision)
        {
            return Err(Error::FindingChanged("reply settlement"));
        }
        // Keep the proposal invisible throughout verification. An interruption
        // can leave only a proposal: another resolver must do its own checks.
        record.closing = Some(Resolved {
            head: expected_head.to_ascii_lowercase(),
            covered: target,
        });
        fence.check("resolving the review thread").await?;
        let head = self.head_now(repo, number).await?;
        if !head.eq_ignore_ascii_case(expected_head) {
            return Ok(ThreadResolution::HeadMoved { head });
        }
        let Some(closing) = findings::replace(store, &key, &record, revision).await? else {
            return Err(Error::FindingChanged("closure"));
        };
        if let Err(e) = self
            .check_thread_head_after(repo, number, expected_head, "resolve_review_thread")
            .await
        {
            if matches!(e, Error::ThreadWriteHeadMoved { .. }) {
                record.closing = None;
                let _ = findings::replace(store, &key, &record, closing).await;
            }
            return Err(e);
        }
        if !matches!(findings::read(store, &key).await?, Some((_, rev)) if rev == closing) {
            return Err(Error::FindingChanged("closure confirmation"));
        }

        // The hub revision cannot fence a new comment or a push. Verify the
        // proposal before publishing, then sample both again for the result.
        let verify = async |record: &findings::FindingRecord| {
            let check = self.conversation(repo, number, thread).await;
            self.check_thread_head_after(repo, number, expected_head, "resolve_review_thread")
                .await?;
            let (now, _) = check?.ok_or(Error::FindingChanged("conversation verification"))?;
            let read = now.read(Some(record), &now.own_replies(Some(record)));
            if read.version != current.version || !now.has_disposition(disposition) {
                return Err(Error::FindingChanged("conversation verification"));
            }
            Ok(read.publication)
        };
        // The previous disposition determined which questions this caller
        // could close. An edit or deletion can reopen an earlier question
        // without changing the non-provider comments or the hub revision.
        if verify(&record).await? != current.publication {
            return Err(Error::FindingChanged("prior disposition"));
        }
        record.publication = Some(findings::Publication {
            attempt: findings::nonce(),
            opened_after,
            version: current.version.clone(),
            disposition: disposition.cloned(),
        });
        record.resolved = record.closing.take();
        fence.check("confirming the thread's resolution").await?;
        // Publication is irreversible. Readers apply the verified head and
        // coverage themselves, even if this process stops during the CAS.
        let write = findings::replace(store, &key, &record, closing).await;
        if matches!(write, Ok(None)) {
            return Err(Error::FindingChanged("closure verification"));
        }
        let checked = verify(&record).await;
        let observed = findings::read(store, &key).await;
        checked?;
        // Never identify another resolver's identical disposition as our
        // write. The publication nonce survives a dropped acknowledgement.
        let published = match (write, observed?) {
            (Ok(Some(rev)), Some((_, current))) => rev == current,
            (Err(_), Some((stored, rev))) if rev != closing && stored == record => true,
            (Err(e), Some((_, rev))) if rev == closing => return Err(e),
            _ => false,
        };
        if !published {
            return Err(Error::FindingChanged("closure verification"));
        }
        Ok(ThreadResolution::Resolved)
    }

    /// Post `text` on the thread at `head`. No wait between the caller's last check and the
    /// request: the caller checks the fence, the claim and its age right before this.
    async fn post_reply(
        &self,
        repo: &str,
        number: u64,
        head: &str,
        c: &Conversation,
        text: &str,
    ) -> Result<Reply> {
        // A reply is a comment on the same file and line, so it joins the conversation, made
        // on the head asked for: never on another commit.
        let mut comment = json!({ "path": c.path, "body": text });
        if c.signed > 0 {
            comment["new_position"] = json!(c.signed);
        } else {
            comment["old_position"] = json!(-c.signed);
        }
        let review = json!({
            "event": "COMMENT", "body": "", "commit_id": head, "comments": [comment],
        });
        let api = self.repo_api(repo)?;
        let token = self
            .token
            .as_deref()
            .ok_or_else(|| Error::Auth("no forge write credential for this repository".into()))?;
        let path = format!("{api}/pulls/{number}/reviews");
        let sent = if self.findings.is_some() {
            // The marker supplies the comment and timestamp. Once Forgejo
            // acknowledges the POST, a broken body cannot undo that effect.
            self.transport
                .send_status(Request::write(
                    Method::Post,
                    &self.url(&path),
                    Some(&review),
                    Some(&format!("token {token}")),
                    MAX_JSON,
                ))
                .await
                .map(|status| Reply::new(status, ""))
        } else {
            self.send_as(token, Method::Post, &path, Some(&review))
                .await
        }
        .map_err(|_| Error::ThreadReplyIndeterminate)?;
        match sent.status {
            200..=299 | 400..=499 => Ok(sent),
            _ => Err(Error::ThreadReplyIndeterminate),
        }
    }
}

/// A thread ID as Forgejo's provider gives it: the starter comment's ID. `None` otherwise.
fn thread_id(thread: &str) -> Option<(u64, Option<u64>)> {
    (!thread.is_empty() && thread.len() <= 20 && thread.bytes().all(|b| b.is_ascii_digit()))
        .then(|| thread.parse::<u64>().ok())
        .flatten()
        .filter(|n| *n != 0)
        .map(|n| (n, None))
}

fn login_unreadable() -> Error {
    resp(
        "thread reply",
        "the writer's login is unreadable; nothing written",
    )
}

/// A marker alone cannot vouch for a disposition whose text was edited. Only one of this
/// provider's own replies (settled, or its pending claim's verified reply) is this reply,
/// and only under a review made on `head`. One of them with this text under a review on
/// another commit is refused: it neither settles nor closes at `head`, and nothing is
/// posted over it (hgl-ai#1017).
fn exact_reply<'a>(
    c: &'a Conversation,
    text: &str,
    record: &findings::FindingRecord,
    head: &str,
) -> Result<Option<&'a Value>> {
    let own = c.own_replies(Some(record));
    let same: Vec<&Value> = c
        .comments
        .iter()
        .skip(1)
        .filter(|m| {
            m["body"].as_str() == Some(text) && m["id"].as_u64().is_some_and(|id| own.contains(&id))
        })
        .collect();
    match same.iter().find(|m| reviewed_at(m, head)) {
        Some(made) => Ok(Some(made)),
        None if !same.is_empty() => Err(Error::FindingChanged("reply commit")),
        None => Ok(None),
    }
}

impl ForgeWrite for ForgejoForge<'_> {
    /// This client's Git transport authenticates through `gh` only: no push to a Forgejo
    /// remote is made as this provider's credential.
    fn push_credential(&self, _repo: &str, _url: &str) -> Result<Option<&str>> {
        Err(Error::Unsupported(
            "a Git push as the Forgejo writer".into(),
        ))
    }

    /// The login of this provider's own credential, the one entry for it (FORGE-2).
    async fn writer_login(&self) -> Result<String> {
        self.read_account().await
    }

    /// Forgejo makes no merge into a branch here, so there is nothing of one to finish.
    async fn finish_branch_merge(
        &self,
        _repo: &str,
        _merge: &BranchMerge,
        _fence: &Fence<'_>,
    ) -> Result<()> {
        Err(Error::Unsupported("finish_branch_merge".into()))
    }

    async fn merge_into_branch(
        &self,
        _repo: &str,
        _merge: &BranchMerge,
        _fence: &Fence<'_>,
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
        let known = self.label_ids(repo).await?;
        // A case clash makes the migration's plan ambiguous: refused here, so a plan that
        // reads it writes nothing, rather than failing partway through its renames.
        for (i, (a, _)) in known.iter().enumerate() {
            if let Some((b, _)) = known[i + 1..]
                .iter()
                .find(|(b, _)| a.eq_ignore_ascii_case(b))
            {
                return Err(invalid(format!(
                    "{repo}: labels {a} and {b} differ only in case"
                )));
            }
        }
        Ok(known.into_iter().map(|(n, _)| n).collect())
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
        crate::forge::closing::warn_pr_open(
            &self.full(repo),
            self.branch_prefix.as_deref().unwrap_or(""),
            request,
        );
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
        crate::forge::closing::warn_pr_retitle(&self.full(repo), number, title);
        let api = self.repo_api(repo)?;
        let current = self.pr_value(repo, number, MAX_JSON).await?;
        // A draft stays a draft: its mark goes before the whole title, as on open, so a
        // title that itself starts with the prefix reads back as given.
        let draft = current.get("draft").and_then(Value::as_bool) == Some(true)
            || current
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|t| t.starts_with(DRAFT_PREFIX));
        let title = if draft {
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
        _fence: &Fence<'_>,
    ) -> Result<PublishedBranch> {
        Err(Error::Unsupported("publish_gitlink_commit".into()))
    }

    async fn resolve_review_thread(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        fence: &Fence<'_>,
    ) -> Result<ThreadResolution> {
        self.resolve_at(repo, number, expected_head, thread, None, fence)
            .await
    }

    async fn resolve_review_thread_as_read(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        seen: Option<&str>,
        fence: &Fence<'_>,
    ) -> Result<ThreadResolution> {
        let seen = seen.map(Read::decode).transpose()?;
        self.resolve_at(repo, number, expected_head, thread, seen, fence)
            .await
    }

    async fn reply_to_review_thread_as_read(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        thread: &str,
        reply: crate::forge::write::ReviewReply<'_>,
        fence: &Fence<'_>,
    ) -> Result<ThreadReply> {
        input_head(expected_head)?;
        let body = reply.body;
        let marker_bytes = if self.findings.is_some() {
            REPLY_MARKER_BYTES
        } else {
            0
        };
        if body.trim().is_empty() || body.len() > MAX_REPLY - marker_bytes {
            return Err(invalid(
                "a nonempty reply of at most 32 KiB including its marker",
            ));
        }
        let expected_head = expected_head.to_ascii_lowercase();
        let head = self.head_now(repo, number).await?;
        if head != expected_head {
            return Ok(ThreadReply::HeadMoved { head });
        }
        let Some((c, _)) = self.conversation(repo, number, thread).await? else {
            return Ok(ThreadReply::NotFound);
        };
        let Some(store) = self.findings else {
            // No records: one post, with no marker to find it again (as the GitHub provider).
            fence.check("replying on the review thread").await?;
            let sent = self
                .post_reply(repo, number, &expected_head, &c, body)
                .await?;
            if !(200..300).contains(&sent.status) {
                return Err(refused("thread reply", sent.status));
            }
            self.check_thread_head_after(repo, number, &expected_head, "reply_to_review_thread")
                .await
                .map_err(Error::after_thread_reply)?;
            let created_at = json_of("thread reply", &sent)
                .ok()
                .and_then(|v| str_at(&v, "/submitted_at"))
                .filter(|s| !s.is_empty());
            return Ok(ThreadReply::Posted(PostedComment { created_at }));
        };
        let key = self.thread_key(repo, number, c.id);
        let (mut record, mut revision) = findings::ensure_open(store, &key).await?;
        let authorized = reply.seen.map(Read::decode).transpose()?;
        let changed = |c: &Conversation, r: &findings::FindingRecord| {
            authorized.as_ref().is_some_and(|v| {
                let now = c.read(Some(r), &c.own_replies(Some(r)));
                v.version != now.version || v.publication != now.publication
            })
        };
        // Bind retries to the entire authorized read, including the previous
        // publication and whether its reply was intact. Reopening a finding
        // must not resurrect a reply that lost to that publication.
        let digest = match &authorized {
            Some(seen) => {
                findings::reply_digest(&format!("resolution\n{}\n{body}", seen.encode()?))
            }
            None => findings::reply_digest(body),
        };
        let marker = findings::reply_marker(&record, &expected_head, &digest);
        let text = format!("{}\n\n{marker}", body.trim_end());
        let id_of = |made: &Value| made.get("id").and_then(Value::as_u64);
        let posted = async |c: &Conversation, made: &Value| -> Result<ThreadReply> {
            let id = id_of(made).ok_or(Error::FindingChanged("disposition id"))?;
            let rev = self
                .settle(store, &key, &expected_head, &digest, c, id)
                .await?;
            if let Some(mut read) = authorized.clone() {
                let disposition = Disposition {
                    id,
                    digest: findings::reply_digest(&text),
                };
                read.receipt = Some((disposition, rev));
                return Ok(ThreadReply::Disposition {
                    seen: read.encode()?,
                });
            }
            Ok(ThreadReply::Posted(PostedComment {
                created_at: str_at(made, "/created_at").filter(|s| !s.is_empty()),
            }))
        };
        // The publication may have changed between the authorized read and
        // the revision we would claim. Only the exact winning reply is a retry.
        let own = c.own_replies(Some(&record));
        if let Some(read) = &authorized
            && (read.publication.as_ref().map(|(id, _)| id)
                != record.publication.as_ref().map(|p| &p.attempt)
                || matches!(
                    record.coverage_at(c.newest_other(&own), Some(&expected_head), &c, &own),
                    Coverage::Resolved
                ))
        {
            let winner = record
                .publication
                .as_ref()
                .and_then(|p| p.disposition.as_ref())
                .filter(|d| d.digest == findings::reply_digest(&text))
                .ok_or(Error::FindingChanged("reply publication"))?;
            let (now, _) = self
                .conversation(repo, number, thread)
                .await?
                .ok_or(Error::FindingChanged("reply publication"))?;
            let own = now.own_replies(Some(&record));
            if now.version(&own, u64::MAX) != read.version || !now.has_disposition(Some(winner)) {
                return Err(Error::FindingChanged("reply publication"));
            }
            let mut retry = read.clone();
            retry.receipt = Some((winner.clone(), revision));
            return Ok(ThreadReply::Disposition {
                seen: retry.encode()?,
            });
        }
        if changed(&c, &record) {
            return Err(Error::FindingChanged("conversation check"));
        }
        // A pending claim's reply is known only by its marker on this provider's comment.
        // Without the login it cannot be found: nothing may settle or retire the claim.
        if c.writer_unread && record.pending.is_some() {
            return Err(login_unreadable());
        }
        // This very reply is on the thread already (an earlier attempt's answer was lost).
        if let Some(made) = exact_reply(&c, &text, &record, &expected_head)?
            && id_of(made).is_some_and(|id| own.contains(&id))
        {
            return posted(&c, made).await.map_err(Error::after_thread_reply);
        }
        // An unsettled reply is known only by its marker on this provider's comment. Without
        // the login no earlier reply can be ruled out, so nothing is posted.
        if c.writer_unread {
            return Err(login_unreadable());
        }
        // A claim already on the record, this reply's or another's: settled when its reply is
        // on the thread; dropped when it is older than the claim's time to live (abandoned
        // before its post, whatever head it was made at); otherwise live, and never taken
        // over: this attempt writes nothing.
        if let Some(p) = record.pending.clone() {
            let age = self.now().saturating_sub(p.at);
            // Judged on the thread as it is now, not the snapshot taken before the record:
            // a claim made and posted since then must be found, never retired.
            let (fresh, _) = self
                .conversation(repo, number, thread)
                .await?
                .ok_or(Error::FindingChanged("pending reply claim"))?;
            if fresh.writer_unread {
                return Err(login_unreadable());
            }
            let on_thread = match fresh.claimed(Some(&record)) {
                Claimed::Reply(made) => Some(made),
                Claimed::Unverified => return Err(Error::FindingChanged("pending reply claim")),
                Claimed::None => None,
            };
            if on_thread.is_none() && age <= findings::CLAIM_TTL {
                return Err(Error::FindingChanged("pending reply claim"));
            }
            // That reply is the provider's own: its comment is remembered in the same
            // revision-checked write that installs this claim, so it never reads as a later
            // question once its claim is gone.
            if let Some(id) = on_thread.and_then(id_of) {
                record.add_reply(id);
            }
            record.pending = None;
        }
        if record.replies.len() >= findings::MAX_REPLIES {
            return Err(resp(
                "thread reply",
                "reply history is full; nothing written",
            ));
        }
        // Claim the reply at the revision read: one owner, this attempt, for its time to live,
        // posted as this provider's login (only its comment can be the claim's reply).
        let login = self.read_account().await?;
        let owner = findings::nonce();
        let at = self.now();
        record.pending = Some(findings::Pending {
            owner: owner.clone(),
            head: expected_head.clone(),
            reply: digest.clone(),
            at,
            login: Some(login),
            text: Some(findings::reply_digest(&text)),
        });
        revision = findings::replace(store, &key, &record, revision)
            .await?
            .ok_or(Error::FindingChanged("reply claim"))?;
        let claimed = &key;
        let release = |mut record: findings::FindingRecord| async move {
            record.pending = None;
            let _ = findings::replace(store, claimed, &record, revision).await;
        };
        // The reads come first: the head, and the thread read again now that the claim is
        // ours (an identical reply that posted and settled between this attempt's first read
        // and its claim is found here, not posted twice). Then the fence, the claim's owner and
        // its age, with nothing awaited between the last of them and the request.
        let head = self.head_now(repo, number).await?;
        if head != expected_head {
            release(record).await;
            return Ok(ThreadReply::HeadMoved { head });
        }
        let Some((c, _)) = self.conversation(repo, number, thread).await? else {
            release(record).await;
            return Ok(ThreadReply::NotFound);
        };
        if changed(&c, &record) {
            release(record).await;
            return Err(Error::FindingChanged("conversation check"));
        }
        match exact_reply(&c, &text, &record, &expected_head) {
            Ok(Some(made)) => return posted(&c, made).await.map_err(Error::after_thread_reply),
            Ok(None) => {}
            Err(e) => {
                release(record).await;
                return Err(e);
            }
        }
        // Fresh identity status: without the login, or with a comment carrying this claim's
        // marker that is not verified as its reply, nothing is posted and the claim is kept.
        if c.writer_unread {
            return Err(login_unreadable());
        }
        if matches!(c.claimed(Some(&record)), Claimed::Unverified) {
            return Err(Error::FindingChanged("pending reply claim"));
        }
        if let Err(e) = fence.check("replying on the review thread").await {
            // Nothing was posted: the claim is released.
            release(record).await;
            return Err(e);
        }
        // Still the owner, and the claim young enough that nobody may yet treat it as
        // abandoned; nothing is awaited between this and the request, whose own time limit
        // ends well inside the claim's.
        match findings::read(store, &key).await? {
            Some((r, rev))
                if rev == revision && r.pending.as_ref().is_some_and(|p| p.owner == owner) => {}
            _ => return Err(Error::FindingChanged("reply ownership")),
        }
        if self.now().saturating_sub(at) > findings::CLAIM_TTL / 2 {
            return Err(Error::FindingChanged("reply claim aged"));
        }
        let sent = self
            .post_reply(repo, number, &expected_head, &c, &text)
            .await?;
        if !(200..300).contains(&sent.status) {
            if (400..500).contains(&sent.status) {
                // Refused: nothing was written, so the claim is released.
                release(record).await;
            }
            return Err(refused("thread reply", sent.status));
        }
        self.check_thread_head_after(repo, number, &expected_head, "reply_to_review_thread")
            .await
            .map_err(Error::after_thread_reply)?;
        // The reply is known by its marker on the thread, not by the write's answer. Not
        // found: the claim stays, and a retry of this reply settles it.
        let (c, _) = self
            .conversation(repo, number, thread)
            .await
            .map_err(Error::after_thread_reply)?
            .ok_or_else(|| resp("thread reply", "the thread is gone").after_thread_reply())?;
        let made = match c.claimed(Some(&record)) {
            Claimed::Reply(made) => made,
            // Our marker on another text: the reply was changed after the POST.
            Claimed::None
                if c.comments
                    .iter()
                    .chain(
                        c.elsewhere
                            .get(&marker)
                            .into_iter()
                            .flatten()
                            .map(|(_, m)| m),
                    )
                    .any(|m| {
                        m["body"]
                            .as_str()
                            .is_some_and(|b| b.ends_with(&format!("\n\n{marker}")))
                    }) =>
            {
                return Err(Error::FindingChanged("disposition check").after_thread_reply());
            }
            _ => {
                return Err(
                    resp("thread reply", "the reply is not on the thread").after_thread_reply()
                );
            }
        };
        if made["body"].as_str() != Some(&text) {
            return Err(Error::FindingChanged("disposition check").after_thread_reply());
        }
        posted(&c, made).await.map_err(Error::after_thread_reply)
    }

    async fn submit_review(
        &self,
        repo: &str,
        number: u64,
        expected_head: &str,
        verdict: ReviewVerdict,
        body: &str,
        fence: &Fence<'_>,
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
        // What was recorded is what was asked for, by the state Forgejo reports: an approval
        // is not a request for changes, and a pending review is not a published comment.
        let recorded = matches!(
            (verdict, made.get("state").and_then(Value::as_str)),
            (ReviewVerdict::Approve, Some("APPROVED"))
                | (ReviewVerdict::RequestChanges, Some("REQUEST_CHANGES"))
                | (ReviewVerdict::Comment, Some("COMMENT"))
        );
        if !recorded {
            return Err(resp("review", "recorded with another verdict"));
        }
        Ok(ReviewSubmission::Submitted(review))
    }

    async fn create_issue(
        &self,
        repo: &str,
        issue: &NewIssue,
        fence: &Fence<'_>,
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
        let writer = self.writer_login().await?;
        for item in &items {
            if item.get("pull_request").is_some_and(|p| !p.is_null()) {
                continue;
            }
            // An earlier attempt's issue is this writer's, with the marker on a line of
            // its own: not another author's, nor a quotation of the marker.
            let mine = item
                .pointer("/user/login")
                .and_then(Value::as_str)
                .is_some_and(|login| login.eq_ignore_ascii_case(&writer));
            let marked = item["body"]
                .as_str()
                // The footer this provider appended: the last line, not a quotation.
                .is_some_and(|b| {
                    b.trim_end().lines().next_back().map(str::trim_end) == Some(marker.as_str())
                });
            if mine && marked {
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
        _fence: &Fence<'_>,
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
